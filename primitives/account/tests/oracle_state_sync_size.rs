//! An oracle's ring buffer is one trie leaf, so its size follows `hash_count`, not the transactions
//! that wrote it. These tests measure it against the 10 MiB response limit for state chunks and
//! block diffs; their asserts hold while the issue is present.

use std::time::Instant;

use nimiq_account::{Account, Accounts, BasicAccount, BlockLogger, BlockState, OracleContract};
use nimiq_database::{
    mdbx::MdbxDatabase,
    traits::{Database, WriteTransaction},
};
use nimiq_hash::{sha512::Sha512Hasher, Hasher, Keccak256Hasher, Sha256Hasher};
use nimiq_keys::{Address, KeyPair};
use nimiq_primitives::{
    account::AccountType, coin::Coin, key_nibbles::KeyNibbles, networks::NetworkId, policy::Policy,
};
use nimiq_serde::Serialize;
use nimiq_test_utils::test_rng;
use nimiq_transaction::{
    account::{
        htlc_contract::{AnyHash, AnyHash32, HashType},
        oracle_contract::CreationTransactionData,
    },
    Transaction,
};
use nimiq_transaction_builder::TransactionBuilder;
use nimiq_trie::WriteTransactionProxy;
use nimiq_utils::key_rng::SecureGenerate;

/// `network_interface::network::MIN_SUPPORTED_RESP_SIZE`, the codec's `MAX_RESPONSE_SIZE`.
const MAX_RESPONSE_SIZE: usize = 10 * 1024 * 1024;

fn value_of(algorithm: HashType) -> AnyHash {
    match algorithm {
        HashType::Blake2b => AnyHash::Blake2b(AnyHash32::from([7u8; 32])),
        HashType::Sha256 => AnyHash::from(Sha256Hasher::default().digest(&[7u8; 32])),
        HashType::Sha512 => AnyHash::from(Sha512Hasher::default().digest(&[7u8; 32])),
        HashType::Keccak256 => AnyHash::from(Keccak256Hasher::default().digest(&[7u8; 32])),
    }
}

fn update_tx(contract: Address, owner: &KeyPair, algorithm: HashType) -> Transaction {
    // As the RPC builds it: the owner's basic account pays the fee, the owner signs the data.
    TransactionBuilder::new_update_oracle(
        owner,
        owner,
        contract,
        vec![value_of(algorithm)],
        Coin::from_u64_unchecked(1000),
        1,
        NetworkId::UnitAlbatross,
    )
}

/// An oracle as creation leaves it: `u16::MAX` slots, a 1 Luna deposit, nothing written yet.
fn fresh_oracle(owner: &KeyPair, algorithm: HashType) -> Account {
    Account::Oracle(OracleContract {
        balance: Coin::from_u64_unchecked(1),
        owner: Address::from(&owner.public),
        hash_count: u16::MAX,
        hash_algorithm: algorithm,
        hashes: Vec::new(),
        latest_index: None,
    })
}

#[test]
fn oracle_creation_accepts_max_hash_count_with_1_luna() {
    let mut rng = test_rng(true);
    let owner = KeyPair::generate(&mut rng);
    let data = CreationTransactionData {
        owner: Address::from(&owner.public),
        hash_count: u16::MAX,
        hash_algorithm: HashType::Sha512,
    };
    data.verify().expect("u16::MAX slots accepted");
    let tx = Transaction::new_contract_creation(
        Address::from(&owner.public),
        AccountType::Basic,
        vec![],
        AccountType::Oracle,
        data.serialize_to_vec(),
        Coin::from_u64_unchecked(1),
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );
    println!(
        "creation tx: {} bytes, deposit 1 Luna, hash_count {}",
        tx.serialized_size(),
        u16::MAX
    );
}

#[test]
fn max_oracles_overflow_state_chunk_and_block_diff() {
    let mut rng = test_rng(true);
    let owner = KeyPair::generate(&mut rng);
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    for algorithm in [HashType::Blake2b, HashType::Sha512] {
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let accounts = Accounts::new(env.clone());

        // Five oracles at adjacent addresses, the owner's account and one more.
        let addresses: Vec<Address> = (1u8..=5).map(|i| Address([i; 20])).collect();
        {
            let mut raw = env.write_transaction();
            let mut txn: WriteTransactionProxy = (&mut raw).into();
            for address in &addresses {
                accounts
                    .tree
                    .put(
                        &mut txn,
                        &KeyNibbles::from(address),
                        fresh_oracle(&owner, algorithm),
                    )
                    .unwrap();
            }
            accounts
                .tree
                .put(
                    &mut txn,
                    &KeyNibbles::from(&Address::from(&owner.public)),
                    Account::Basic(BasicAccount {
                        balance: Coin::from_u64_unchecked(1_000_000),
                    }),
                )
                .unwrap();
            accounts
                .tree
                .put(
                    &mut txn,
                    &KeyNibbles::from(&Address([9u8; 20])),
                    Account::Basic(BasicAccount {
                        balance: Coin::from_u64_unchecked(1),
                    }),
                )
                .unwrap();
            accounts.tree.update_root(&mut txn).unwrap();
            raw.commit();
        }

        let before = accounts
            .get_complete(&addresses[0], None)
            .serialize_to_vec()
            .len();

        // One block with a one-value update to each oracle, recorded as push.rs records it.
        let txs: Vec<Transaction> = addresses
            .iter()
            .map(|a| update_tx(a.clone(), &owner, algorithm))
            .collect();
        let tx_bytes: usize = txs.iter().map(|tx| tx.serialized_size()).sum();
        let started = Instant::now();
        let diff = {
            let mut raw = env.write_transaction();
            let mut txn: WriteTransactionProxy = (&mut raw).into();
            txn.start_recording();
            let receipts = accounts
                .commit(&mut txn, &txs, &[], &block_state, &mut BlockLogger::empty())
                .unwrap();
            for r in &receipts.transactions {
                assert!(
                    matches!(r, nimiq_account::TransactionOperationReceipt::Ok(..)),
                    "update failed: {r:?}"
                );
            }
            let diff = txn.stop_recording().into_forward_diff();
            raw.commit();
            diff
        };
        let commit_time = started.elapsed();

        let leaf = accounts
            .get_complete(&addresses[0], None)
            .serialize_to_vec()
            .len();
        let diff_size = diff.serialize_to_vec().len();
        let chunk = accounts.get_chunk(
            KeyNibbles::ROOT,
            1000, // MAINNET_POLICY.state_chunks_max_size
            None,
        );
        let chunk_size = chunk.serialize_to_vec().len();

        println!(
            "{algorithm:?}: oracle leaf {before} B before the first update, {leaf} B after; \
             5 update txs = {tx_bytes} B, committed in {commit_time:?}; \
             block diff = {diff_size} B; 1000-item chunk ({} items) = {chunk_size} B; \
             limit = {MAX_RESPONSE_SIZE} B; oracles per chunk to exceed = {}",
            chunk.items.len(),
            MAX_RESPONSE_SIZE / leaf + 1,
        );

        let needed = MAX_RESPONSE_SIZE / leaf + 1;
        if needed <= addresses.len() {
            assert!(chunk_size > MAX_RESPONSE_SIZE);
            assert!(diff_size > MAX_RESPONSE_SIZE);
        }
    }
}

/// Cost of one block of updates, each to its own full Sha512 oracle.
#[test]
fn block_of_updates_to_max_oracles() {
    let mut rng = test_rng(true);
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    for n in [10usize, 50] {
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let accounts = Accounts::new(env.clone());
        let owners: Vec<KeyPair> = (0..n).map(|_| KeyPair::generate(&mut rng)).collect();
        let full = |owner: &KeyPair| {
            let algorithm = HashType::Sha512;
            Account::Oracle(OracleContract {
                balance: Coin::from_u64_unchecked(1),
                owner: Address::from(&owner.public),
                hash_count: u16::MAX,
                hash_algorithm: algorithm,
                hashes: vec![algorithm.zero(); u16::MAX as usize],
                latest_index: Some(0),
            })
        };
        let addresses: Vec<Address> = (0..n)
            .map(|i| {
                let mut a = [0u8; 20];
                a[..8].copy_from_slice(&(i as u64 + 1).to_be_bytes());
                Address(a)
            })
            .collect();
        {
            let mut raw = env.write_transaction();
            let mut txn: WriteTransactionProxy = (&mut raw).into();
            for (address, owner) in addresses.iter().zip(&owners) {
                accounts
                    .tree
                    .put(&mut txn, &KeyNibbles::from(address), full(owner))
                    .unwrap();
                accounts
                    .tree
                    .put(
                        &mut txn,
                        &KeyNibbles::from(&Address::from(&owner.public)),
                        Account::Basic(BasicAccount {
                            balance: Coin::from_u64_unchecked(1_000_000),
                        }),
                    )
                    .unwrap();
            }
            accounts.tree.update_root(&mut txn).unwrap();
            raw.commit();
        }
        let txs: Vec<Transaction> = addresses
            .iter()
            .zip(&owners)
            .map(|(a, o)| update_tx(a.clone(), o, HashType::Sha512))
            .collect();
        let tx_bytes: usize = txs.iter().map(|tx| tx.serialized_size()).sum();
        let started = Instant::now();
        let mut raw = env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw).into();
        txn.start_recording();
        let receipts = accounts
            .commit(&mut txn, &txs, &[], &block_state, &mut BlockLogger::empty())
            .unwrap();
        assert!(receipts
            .transactions
            .iter()
            .all(|r| matches!(r, nimiq_account::OperationReceipt::Ok(..))));
        let diff = txn.stop_recording().into_forward_diff();
        let diff_size = diff.serialize_to_vec().len();
        raw.commit();
        let elapsed = started.elapsed();
        println!(
            "{n} updates ({tx_bytes} B of transactions): commit + diff + db commit {elapsed:?} \
             ({:?} per update), diff {diff_size} B",
            elapsed / n as u32
        );
    }
}
