use solana_curve25519::ristretto::PodRistrettoPoint;
use solana_program::account_info::AccountInfo;
use solana_program::entrypoint::ProgramResult;
use solana_program::instruction::{AccountMeta, Instruction};
use solana_program::program::invoke_signed;
use solana_program::pubkey::Pubkey;
use solana_program::sysvar::slot_hashes;
use solana_program_test::{processor, ProgramTest};
use solana_sdk::account::Account;
use solana_sdk::instruction::InstructionError;
use solana_sdk::transaction::TransactionError;
use solana_sdk::{signature::Keypair, signer::Signer, transaction::Transaction};
use solana_vrf_api::prelude::*;

fn mock_caller(program_id: &Pubkey, accounts: &[AccountInfo], _data: &[u8]) -> ProgramResult {
    let [payer, identity, queue, system_program, slot_hashes_acc, _vrf] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    let (_, bump) = Pubkey::find_program_address(&[IDENTITY], program_id);
    let mut data = (SolanaVrfInstruction::RequestRandomnessScoped as u64)
        .to_le_bytes()
        .to_vec();
    data.extend_from_slice(&[7u8; 32]);
    data.extend_from_slice(program_id.as_ref());
    data.extend_from_slice(&8u32.to_le_bytes());
    data.extend_from_slice(&[1u8; 8]);
    data.extend_from_slice(&0u32.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    let ix = Instruction {
        program_id: solana_vrf_api::ID,
        accounts: vec![
            AccountMeta::new(*payer.key, true),
            AccountMeta::new_readonly(*identity.key, true),
            AccountMeta::new(*queue.key, false),
            AccountMeta::new_readonly(*system_program.key, false),
            AccountMeta::new_readonly(*slot_hashes_acc.key, false),
        ],
        data,
    };
    invoke_signed(&ix, &accounts[..5], &[&[IDENTITY, &[bump]]])
}

fn call_request(caller: Pubkey, payer: Pubkey, queue: Pubkey) -> Instruction {
    let (identity, _) = Pubkey::find_program_address(&[IDENTITY], &caller);
    Instruction {
        program_id: caller,
        accounts: vec![
            AccountMeta::new(payer, true),
            AccountMeta::new_readonly(identity, false),
            AccountMeta::new(queue, false),
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(slot_hashes::ID, false),
            AccountMeta::new_readonly(solana_vrf_api::ID, false),
        ],
        data: vec![],
    }
}

#[tokio::test]
async fn dedicated_queue_enforces_allowed_program() {
    let allowed_program = Pubkey::new_unique();
    let other_program = Pubkey::new_unique();
    let oracle = Keypair::new();

    let mut program_test = ProgramTest::new(
        "solana_vrf_program",
        solana_vrf_api::ID,
        processor!(solana_vrf_program::process_instruction),
    );
    program_test.prefer_bpf(false);
    program_test.add_program("allowed", allowed_program, processor!(mock_caller));
    program_test.add_program("other", other_program, processor!(mock_caller));

    let oracle_state = Oracle {
        vrf_pubkey: PodRistrettoPoint([0; 32]),
        registration_slot: 0,
        open_queues: 0,
    };
    let mut oracle_data = AccountDiscriminator::Oracle.to_bytes().to_vec();
    oracle_data.extend_from_slice(oracle_state.to_bytes());
    program_test.add_account(
        oracle_data_pda(&oracle.pubkey()).0,
        Account {
            lamports: 1_000_000_000,
            data: oracle_data,
            owner: solana_vrf_api::ID,
            executable: false,
            rent_epoch: 0,
        },
    );

    let ctx = program_test.start_with_context().await;
    let banks = ctx.banks_client.clone();

    let ixs = initialize_dedicated_oracle_queue(
        ctx.payer.pubkey(),
        oracle.pubkey(),
        0,
        Some(9_500),
        allowed_program,
    );
    let bh = banks.get_latest_blockhash().await.unwrap();
    banks
        .process_transaction(Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer, &oracle],
            bh,
        ))
        .await
        .unwrap();

    let queue_addr = oracle_queue_pda(&oracle.pubkey(), 0).0;
    let mut qdata = banks.get_account(queue_addr).await.unwrap().unwrap().data;
    assert_eq!(
        QueueAccount::load(&mut qdata).unwrap().allowed_program,
        Some(allowed_program)
    );

    let bh = banks.get_latest_blockhash().await.unwrap();
    let err = banks
        .process_transaction(Transaction::new_signed_with_payer(
            &[call_request(other_program, ctx.payer.pubkey(), queue_addr)],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            bh,
        ))
        .await
        .unwrap_err()
        .unwrap();
    assert_eq!(
        err,
        TransactionError::InstructionError(
            0,
            InstructionError::Custom(SolanaVrfError::Unauthorized as u32)
        )
    );

    let bh = banks.get_latest_blockhash().await.unwrap();
    banks
        .process_transaction(Transaction::new_signed_with_payer(
            &[call_request(
                allowed_program,
                ctx.payer.pubkey(),
                queue_addr,
            )],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            bh,
        ))
        .await
        .unwrap();
}
