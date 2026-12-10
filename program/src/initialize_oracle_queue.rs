use solana_program::msg;
use solana_vrf_api::prelude::*;
const MAX_EXTRA_BYTES: usize = 10_240;

/// Process the initialization of the Oracle queue
///
/// This instruction is designed to be repeated until the Oracle queue is
/// successfully created and initialized (the discriminator is set).
/// This is due to the max allocation size of 10_240 bytes per instruction and the queue possibly
/// being larger than 10_240 bytes.
///
/// The queue uses zero-copy serialization and can be as big as
/// `MAX_QUEUE_ACCOUNT_SIZE` (512 KiB).
///
///
/// Accounts:
///
/// 0; `[signer]` The payer of the transaction fees
/// 1; `[signer]` The Oracle public key
/// 2; `[]`       The Oracle data account
/// 3; `[writable]` The Oracle queue account (PDA to be created)
/// 4; `[]`       The System program
///
/// Requirements:
///
/// - The payer (account 0) must be a signer.
/// - The Oracle data account (account 2) must have the correct seeds ([ORACLE_DATA, oracle.key]).
/// - The Oracle queue account (account 3) must be empty and use the correct seeds ([QUEUE, oracle.key, index]).
///
/// 1. Parse the instruction data and extract arguments (InitializeOracleQueue).
/// 2. Create the Oracle queue PDA.
/// 3. Write the default QueueAccount data to the new PDA.
pub fn process_initialize_oracle_queue(accounts: &[AccountInfo<'_>], data: &[u8]) -> ProgramResult {
    // Parse args
    let args = InitializeOracleQueue::try_from_bytes(data)?;

    // Destructure and validate accounts
    let [signer_info, oracle_info, oracle_data_info, oracle_queue_info, system_program, rest @ ..] =
        accounts
    else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    let allowed_program = match rest {
        [] => None,
        [allowed] if *allowed.key != Pubkey::default() => Some(*allowed.key),
        _ => return Err(ProgramError::InvalidArgument),
    };
    signer_info.is_signer()?;

    // Oracle must be the signer to prevent unauthorized queue creation
    oracle_info.is_signer()?;

    let oracle_key_bytes = oracle_info.key.to_bytes();
    let oracle_key_ref = oracle_key_bytes.as_ref();

    // Validate seeds
    oracle_data_info
        .has_seeds(&[ORACLE_DATA, oracle_key_ref], &solana_vrf_api::ID)?
        .as_account_mut::<Oracle>(&solana_vrf_api::ID)?;
    oracle_queue_info
        .is_writable()?
        .has_seeds(&[QUEUE, oracle_key_ref, &[args.index]], &solana_vrf_api::ID)?;
    // Non-zero Queue discriminator is written on finalization (O(1) check).
    if oracle_queue_info
        .try_borrow_data()?
        .iter()
        .take(8)
        .any(|&b| b != 0)
    {
        return Err(trace(
            "Account already initialized",
            ProgramError::AccountAlreadyInitialized,
        ));
    }

    // PDA creation or reallocation
    let seeds: &[&[u8]] = &[QUEUE, oracle_key_ref, &[args.index]];
    let bump = Pubkey::find_program_address(seeds, &solana_vrf_api::ID).1;

    let target_size = args.target_size as usize;
    // Hard cap: keep every O(n) queue operation (above all the single-pass
    // purge) well within the per-transaction compute budget.
    if args.target_size > MAX_QUEUE_ACCOUNT_SIZE {
        return Err(SolanaVrfError::QueueSizeTooLarge.into());
    }
    if allowed_program.is_some() && target_size < 8 + 16 + 32 {
        return Err(ProgramError::AccountDataTooSmall);
    }
    let current_size = oracle_queue_info.data_len();

    let extra_bytes = target_size.saturating_sub(current_size);

    if extra_bytes > MAX_EXTRA_BYTES {
        // The account is not yet owned by the program here, so it is still empty
        // (current_size == 0) and realloc_size == MAX_EXTRA_BYTES. Use realloc_size
        // in both branches so the size increment is defined consistently.
        let realloc_size = current_size + MAX_EXTRA_BYTES;
        if oracle_queue_info.owner != &solana_vrf_api::ID {
            create_pda(
                oracle_queue_info,
                realloc_size,
                seeds,
                bump,
                system_program,
                signer_info,
            )?;
        } else {
            resize_pda(signer_info, oracle_queue_info, system_program, realloc_size)?;
        }
        msg!(
            "Reallocating oracle queue account by 10_240 bytes, execute one more time. Current size: {}, target size: {}",
            current_size,
            target_size
        );
        return Ok(());
    }

    // Finalize PDA size if needed
    if oracle_queue_info.owner != &solana_vrf_api::ID {
        create_pda(
            oracle_queue_info,
            target_size,
            seeds,
            bump,
            system_program,
            signer_info,
        )?;
    } else {
        resize_pda(signer_info, oracle_queue_info, system_program, target_size)?;
    }

    // Set discriminator and initialize queue header using zero-copy view
    {
        let mut data = oracle_queue_info.data.borrow_mut();
        let disc = AccountDiscriminator::Queue.to_bytes();
        data[..8].copy_from_slice(&disc);
        if let Some(allowed) = allowed_program {
            let split = data.len() - 32;
            data[split..].copy_from_slice(allowed.as_ref());
            Queue::try_from_bytes_mut(&mut data)?.restricted = 1;
        }
        let qacc = QueueAccount::load(&mut data)?;
        qacc.header.index = args.index;
    }

    // Increment oracle's open queue count
    let mut oracle_data_mut = oracle_data_info.as_account_mut::<Oracle>(&solana_vrf_api::ID)?;
    oracle_data_mut.open_queues = oracle_data_mut.open_queues.saturating_add(1);

    Ok(())
}
