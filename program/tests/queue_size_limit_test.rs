//! Live test for the 512 KiB queue size cap (MAX_QUEUE_ACCOUNT_SIZE).
//!
//! Runs the real `initialize_oracle_queue` instruction: an over-limit
//! `target_size` must be rejected with `QueueSizeTooLarge`, while a valid
//! size must still initialize the queue correctly.

use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_curve25519::ristretto::PodRistrettoPoint;
use solana_program_test::{processor, ProgramTest};
use solana_sdk::account::Account;
use solana_sdk::{signature::Keypair, signer::Signer, transaction::Transaction};
use solana_vrf_api::prelude::*;

fn oracle_data_account(
    identity: &solana_program::pubkey::Pubkey,
) -> (solana_program::pubkey::Pubkey, Account) {
    let oracle = Oracle {
        vrf_pubkey: PodRistrettoPoint([0; 32]),
        registration_slot: 0,
        open_queues: 0,
    };
    let mut data = AccountDiscriminator::Oracle.to_bytes().to_vec();
    data.extend_from_slice(oracle.to_bytes());
    (
        oracle_data_pda(identity).0,
        Account {
            lamports: 1_000_000_000,
            data,
            owner: solana_vrf_api::ID,
            executable: false,
            rent_epoch: 0,
        },
    )
}

#[tokio::test]
async fn queue_size_is_capped_at_max() {
    let mut program_test = ProgramTest::new(
        "solana_vrf_program",
        solana_vrf_api::ID,
        processor!(solana_vrf_program::process_instruction),
    );

    let oracle_keypair = Keypair::new();
    program_test.add_account(
        oracle_keypair.pubkey(),
        Account {
            lamports: 1_000_000_000,
            data: vec![],
            owner: solana_sdk_ids::system_program::id(),
            executable: false,
            rent_epoch: 0,
        },
    );
    let (oracle_data_address, oracle_data) = oracle_data_account(&oracle_keypair.pubkey());
    program_test.add_account(oracle_data_address, oracle_data);

    let mut context = program_test.start_with_context().await;
    let banks = context.banks_client.clone();

    // Oracle must have been registered for at least 200 slots.
    context.warp_to_slot(250).unwrap();

    // Over-limit target size must be rejected with QueueSizeTooLarge.
    // (The guard runs before any realloc, so a single ix is enough even
    // though the SDK would emit one ix per 10 KiB step.)
    let ixs = initialize_oracle_queue(
        context.payer.pubkey(),
        oracle_keypair.pubkey(),
        0,
        Some(MAX_QUEUE_ACCOUNT_SIZE + 1),
    );
    let blockhash = banks.get_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(
        &[ixs[0].clone()],
        Some(&context.payer.pubkey()),
        &[&context.payer, &oracle_keypair],
        blockhash,
    );
    let err = banks
        .process_transaction(tx)
        .await
        .expect_err("over-limit queue size must be rejected");
    assert_eq!(
        err.unwrap(),
        solana_sdk::transaction::TransactionError::InstructionError(
            0,
            solana_program::instruction::InstructionError::Custom(
                SolanaVrfError::QueueSizeTooLarge as u32
            )
        )
    );

    // A valid size still initializes the queue correctly.
    let target_size = 9_500u32;
    let ixs = initialize_oracle_queue(
        context.payer.pubkey(),
        oracle_keypair.pubkey(),
        1,
        Some(target_size),
    );
    let blockhash = banks.get_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(
        &[ixs[0].clone()],
        Some(&context.payer.pubkey()),
        &[&context.payer, &oracle_keypair],
        blockhash,
    );
    banks
        .process_transaction(tx)
        .await
        .expect("valid queue init failed");

    let (queue_address, _) = oracle_queue_pda(&oracle_keypair.pubkey(), 1);
    let queue_account = banks.get_account(queue_address).await.unwrap().unwrap();
    assert_eq!(queue_account.data.len(), target_size as usize);
    let header = Queue::try_from_bytes(&queue_account.data).unwrap();
    assert_eq!(header.index, 1);
    assert_eq!(header.len(), 0);

    // The oracle's open queue count was incremented.
    let oracle_account = banks
        .get_account(oracle_data_address)
        .await
        .unwrap()
        .unwrap();
    let expected = Oracle {
        vrf_pubkey: PodRistrettoPoint([0; 32]),
        registration_slot: 0,
        open_queues: 1,
    };
    assert_eq!(&oracle_account.data[8..], expected.to_bytes());

    let unregistered = Keypair::new();
    let ixs = initialize_oracle_queue(
        context.payer.pubkey(),
        unregistered.pubkey(),
        0,
        Some(30_000),
    );
    let blockhash = banks.get_latest_blockhash().await.unwrap();
    let tx = Transaction::new_signed_with_payer(
        &[ixs[0].clone()],
        Some(&context.payer.pubkey()),
        &[&context.payer, &unregistered],
        blockhash,
    );
    assert!(banks.process_transaction(tx).await.is_err());
    let (unregistered_queue, _) = oracle_queue_pda(&unregistered.pubkey(), 0);
    assert!(banks
        .get_account(unregistered_queue)
        .await
        .unwrap()
        .is_none());

    let max_ixs = initialize_oracle_queue(
        context.payer.pubkey(),
        oracle_keypair.pubkey(),
        2,
        Some(MAX_QUEUE_ACCOUNT_SIZE),
    );
    assert_eq!(max_ixs.len(), 52);
    for (step, ix) in max_ixs.iter().enumerate() {
        let budget = ComputeBudgetInstruction::set_compute_unit_limit(200_000 + step as u32);
        let blockhash = banks.get_latest_blockhash().await.unwrap();
        let tx = Transaction::new_signed_with_payer(
            &[budget, ix.clone()],
            Some(&context.payer.pubkey()),
            &[&context.payer, &oracle_keypair],
            blockhash,
        );
        banks
            .process_transaction(tx)
            .await
            .unwrap_or_else(|e| panic!("max queue init failed at step {step}: {e}"));
    }
    let (max_queue_addr, _) = oracle_queue_pda(&oracle_keypair.pubkey(), 2);
    let max_queue = banks.get_account(max_queue_addr).await.unwrap().unwrap();
    assert_eq!(max_queue.data.len(), MAX_QUEUE_ACCOUNT_SIZE as usize);
    let max_header = Queue::try_from_bytes(&max_queue.data).unwrap();
    assert_eq!(max_header.index, 2);
    assert_eq!(max_header.len(), 0);

    let blockhash = banks.get_latest_blockhash().await.unwrap();
    let reinit_tx = Transaction::new_signed_with_payer(
        &[max_ixs[0].clone()],
        Some(&context.payer.pubkey()),
        &[&context.payer, &oracle_keypair],
        blockhash,
    );
    assert_eq!(
        banks
            .process_transaction(reinit_tx)
            .await
            .unwrap_err()
            .unwrap(),
        solana_sdk::transaction::TransactionError::InstructionError(
            0,
            solana_program::instruction::InstructionError::AccountAlreadyInitialized,
        )
    );
}
