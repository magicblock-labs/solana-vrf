use anyhow::Result;
use clap::{Parser, Subcommand};
use solana_client::rpc_client::RpcClient;
use solana_commitment_config::CommitmentConfig;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_sdk::{
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    transaction::Transaction,
};
use solana_vrf::vrf::generate_vrf_keypair;
use solana_vrf_api::prelude::*;
use std::process::exit;
use std::str::FromStr;

/// VRF CLI - A tool to interact with the SolanaVrf program
#[derive(Parser, Debug)]
#[command(author, version, about)]
struct Args {
    /// Solana RPC URL
    #[arg(short, long, env = "RPC_URL", default_value = "http://localhost:8899")]
    rpc_url: String,

    /// Base58 encoded keypair
    #[arg(short, long, env = "KEYPAIR_BASE58")]
    keypair: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Initialize the program state
    Initialize {},

    /// Add an oracle
    AddOracle {
        /// Oracle identity pubkey
        #[arg(short, long)]
        identity: String,

        /// Oracle pubkey
        #[arg(short, long)]
        oracle_pubkey: String,
    },

    /// Remove an oracle
    RemoveOracle {
        /// Oracle identity pubkey
        #[arg(short, long)]
        identity: String,
    },

    /// Initialize an oracle queue
    InitializeOracleQueue {
        /// Oracle identity pubkey
        #[arg(short, long)]
        identity: String,

        /// Queue index
        #[arg(long)]
        index: u8,

        /// Bytes to allocate
        #[arg(short, long)]
        bytes_to_allocate: Option<u32>,

        /// Restrict queue to a single callback program ID
        #[arg(long)]
        allowed_program: Option<String>,
    },

    /// Delegate an oracle queue
    DelegateOracleQueue {
        /// Queue pubkey
        #[arg(short, long)]
        queue: String,
    },

    /// Close an oracle queue
    CloseOracleQueue {
        /// Queue pubkey
        #[arg(short, long)]
        queue: String,
    },

    /// Derive the current oracle pubkey for the given identity.
    DerivePubkey {},

    /// List all existing oracle's queues.
    ListQueue {},
}

fn get_signer(keypair: &str) -> Keypair {
    Keypair::from_base58_string(keypair)
}

const DEFAULT_IDENTITY: &str =
    "D4fURjsRpMj1vzfXqHgL94UeJyXR8DFyfyBDmbY647PnpuDzszvbRocMQu6Tzr1LUzBTQvXjarCxeb94kSTqvYx";

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let rpc_client = RpcClient::new_with_commitment(&args.rpc_url, CommitmentConfig::confirmed());
    let signer = get_signer(
        args.keypair
            .unwrap_or(DEFAULT_IDENTITY.to_string())
            .as_str(),
    );

    println!("Using signer: {}", signer.pubkey());
    println!("Rpc: {}", args.rpc_url);

    let mut step_offset = 0usize;
    let mut expected_queue = None;

    let instructions = match &args.command {
        Commands::Initialize {} => {
            println!("Initializing program state...");
            vec![initialize(signer.pubkey())]
        }
        Commands::AddOracle {
            identity,
            oracle_pubkey,
        } => {
            let identity = Pubkey::from_str(identity)?;
            let oracle_pubkey_bytes = Pubkey::from_str(oracle_pubkey)?.to_bytes();
            println!("Adding oracle with identity: {identity}");
            vec![add_oracle(signer.pubkey(), identity, oracle_pubkey_bytes)]
        }
        Commands::RemoveOracle { identity } => {
            let identity = Pubkey::from_str(identity)?;
            println!("Removing oracle with identity: {identity}");
            vec![remove_oracle(signer.pubkey(), identity)]
        }
        Commands::InitializeOracleQueue {
            identity,
            index,
            bytes_to_allocate,
            allowed_program,
        } => {
            let identity = Pubkey::from_str(identity)?;
            println!("Initializing oracle queue for identity: {identity} with index: {index}");
            let queue = oracle_queue_pda(&identity, *index).0;
            let target = bytes_to_allocate.unwrap_or(9500) as usize;
            let allowed = allowed_program
                .as_deref()
                .map(Pubkey::from_str)
                .transpose()?;
            let mut ixs = match allowed {
                Some(p) => initialize_dedicated_oracle_queue(
                    signer.pubkey(),
                    identity,
                    *index,
                    *bytes_to_allocate,
                    p,
                ),
                None => {
                    initialize_oracle_queue(signer.pubkey(), identity, *index, *bytes_to_allocate)
                }
            };
            if let Some(account) = rpc_client
                .get_account_with_commitment(&queue, CommitmentConfig::confirmed())?
                .value
            {
                if account.data.iter().take(8).any(|&b| b != 0) {
                    anyhow::bail!("Oracle queue {queue} is already initialized");
                }
                let remaining = target
                    .saturating_sub(account.data.len())
                    .div_ceil(10_240)
                    .max(1);
                step_offset = ixs.len().saturating_sub(remaining);
                ixs.truncate(remaining);
            }
            expected_queue = Some((queue, target, allowed));
            ixs
        }
        Commands::DelegateOracleQueue { queue } => {
            let queue = Pubkey::from_str(queue)?;
            let queue_account = rpc_client.get_account(&queue)?;
            let queue_struct = Queue::try_from_bytes(queue_account.data.as_slice())?;
            println!(
                "Delegating oracle queue: {} with index: {}",
                queue, queue_struct.index
            );
            vec![delegate_oracle_queue(
                signer.pubkey(),
                queue,
                queue_struct.index,
            )]
        }
        Commands::CloseOracleQueue { queue } => {
            let queue = Pubkey::from_str(queue)?;
            let queue_account = rpc_client.get_account(&queue)?;
            let queue_struct = Queue::try_from_bytes(queue_account.data.as_slice())?;
            println!(
                "Closing oracle queue: {} with index: {}",
                queue, queue_struct.index
            );
            vec![close_oracle_queue(signer.pubkey(), queue_struct.index)]
        }
        Commands::DerivePubkey {} => {
            let (_, oracle_vrf_pk) = generate_vrf_keypair(&signer);
            let pk = Pubkey::from(oracle_vrf_pk.compress().to_bytes());
            println!("Derived pubkey for ({}): {}", signer.pubkey(), pk);
            exit(0)
        }
        Commands::ListQueue {} => {
            for i in 0..20 {
                let queue = oracle_queue_pda(&signer.pubkey(), i).0;
                let acc = rpc_client.get_account(&queue);
                if acc.is_ok() {
                    let account = acc?;
                    let queue_struct = match Queue::try_from_bytes(account.data.as_slice()) {
                        Ok(q) => q,
                        Err(_) => {
                            println!("Failed to parse queue account: {}", queue);
                            continue;
                        }
                    };
                    println!(
                        "Queue address: {}, items: {}, index: {}, delegated: {}",
                        queue,
                        queue_struct.item_count,
                        queue_struct.index,
                        !account.owner.eq(&solana_vrf_api::ID)
                    );
                }
            }
            exit(0)
        }
    };

    // Distinct CU limit per chunk prevents duplicate signatures on reused blockhashes.
    for (i, ix) in instructions.into_iter().enumerate() {
        let cu_limit = 1_400_000u32.saturating_sub((step_offset + i) as u32);
        let compute_budget_ix = ComputeBudgetInstruction::set_compute_unit_limit(cu_limit);
        let transaction = Transaction::new_signed_with_payer(
            &[compute_budget_ix, ix],
            Some(&signer.pubkey()),
            &[&signer],
            rpc_client.get_latest_blockhash()?,
        );
        let signature = rpc_client.send_and_confirm_transaction(&transaction)?;
        println!("Transaction signature: {signature}");
    }

    if let Some((queue, target_size, expected_allowed)) = expected_queue {
        let mut data = rpc_client.get_account(&queue)?.data;
        let len = data.len();
        let qacc = QueueAccount::load(&mut data)?;
        if len != target_size || qacc.allowed_program != expected_allowed {
            anyhow::bail!(
                "Oracle queue {queue} mismatch: size {len}/{target_size}, allowed {:?}/{:?}",
                qacc.allowed_program,
                expected_allowed
            );
        }
    }

    Ok(())
}
