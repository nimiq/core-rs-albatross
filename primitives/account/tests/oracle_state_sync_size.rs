//! An oracle keeps one accounts-tree leaf per written slot, so neither its size nor `hash_count`
//! can push a state-sync chunk or a block diff past the 10 MiB response limit of the network codec.

use std::time::Instant;

use nimiq_account::{Account, Accounts, BasicAccount, BlockLogger, BlockState, OracleContract};
use nimiq_database::{
    mdbx::MdbxDatabase,
    traits::{Database, WriteTransaction},
};
use nimiq_hash::{sha512::Sha512Hasher, Hasher};
use nimiq_keys::{Address, KeyPair};
use nimiq_primitives::{coin::Coin, key_nibbles::KeyNibbles, networks::NetworkId, policy::Policy};
use nimiq_serde::Serialize;
use nimiq_test_utils::{bridge::put_oracle_slots, test_rng};
use nimiq_transaction::{
    account::htlc_contract::{AnyHash, AnyHash32, HashType},
    Transaction,
};
use nimiq_transaction_builder::TransactionBuilder;
use nimiq_trie::WriteTransactionProxy;
use nimiq_utils::key_rng::SecureGenerate;

/// `network_interface::network::MIN_SUPPORTED_RESP_SIZE`, the codec's `MAX_RESPONSE_SIZE`.
const MAX_RESPONSE_SIZE: usize = 10 * 1024 * 1024;

/// `MAINNET_POLICY.state_chunks_max_size`, the items a syncing node asks for.
const CHUNK_ITEMS: usize = 1000;

/// The most Sha512 values one update carries within the recipient-data limit.
const MAX_SHA512_VALUES: usize = 30;

fn value(algorithm: HashType, seed: u64) -> AnyHash {
    let bytes = seed.to_be_bytes();
    match algorithm {
        HashType::Blake2b => {
            let mut hash = [0u8; 32];
            hash[..8].copy_from_slice(&bytes);
            AnyHash::Blake2b(AnyHash32::from(hash))
        }
        HashType::Sha512 => AnyHash::from(Sha512Hasher::default().digest(&bytes)),
        _ => unreachable!("only the smallest and the largest hash are measured"),
    }
}

/// The most slots an oracle can have.
const MAX_SLOTS: u16 = Policy::ORACLE_MAX_HASH_COUNT;

/// A full-size oracle, `MAX_SLOTS` slots, that has written every slot once.
fn full_oracle(owner: &KeyPair, algorithm: HashType) -> (Account, Vec<AnyHash>) {
    let oracle = Account::Oracle(OracleContract {
        balance: Coin::from_u64_unchecked(u64::from(MAX_SLOTS) * Policy::ORACLE_SLOT_DEPOSIT),
        owner: Address::from(&owner.public),
        hash_count: MAX_SLOTS,
        hash_algorithm: algorithm,
        latest_index: Some(u64::from(MAX_SLOTS) - 1),
    });
    let slots = (0..u64::from(MAX_SLOTS))
        .map(|seed| value(algorithm, seed))
        .collect();
    (oracle, slots)
}

/// Accounts holding a full oracle at each of `addresses` and a funded basic account for `owner`.
fn accounts_with_full_oracles(
    owner: &KeyPair,
    algorithm: HashType,
    addresses: &[Address],
) -> (MdbxDatabase, Accounts) {
    let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
    let accounts = Accounts::new(env.clone());
    let (oracle, slots) = full_oracle(owner, algorithm);
    {
        let mut raw = env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw).into();
        for address in addresses {
            accounts
                .tree
                .put(&mut txn, &KeyNibbles::from(address), oracle.clone())
                .unwrap();
        }
        accounts
            .tree
            .put(
                &mut txn,
                &KeyNibbles::from(&Address::from(&owner.public)),
                Account::Basic(BasicAccount {
                    balance: Coin::from_u64_unchecked(1_000_000_000),
                }),
            )
            .unwrap();
        accounts.tree.update_root(&mut txn).unwrap();
        raw.commit();
    }
    for address in addresses {
        put_oracle_slots(&accounts, address, &slots);
    }
    (env, accounts)
}

#[test]
fn full_oracles_fit_a_state_chunk() {
    let mut rng = test_rng(true);
    let owner = KeyPair::generate(&mut rng);

    for algorithm in [HashType::Blake2b, HashType::Sha512] {
        // With the ring inline in the account leaf, five adjacent oracles of 65,535 Sha512
        // slots made a chunk of 21 MB.
        let addresses: Vec<Address> = (1u8..=5).map(|i| Address([i; 20])).collect();
        let (_env, accounts) = accounts_with_full_oracles(&owner, algorithm, &addresses);

        let leaf = accounts
            .get_complete(&addresses[0], None)
            .serialize_to_vec()
            .len();
        // From the start, and from inside the first oracle's slots.
        let from_root = accounts.get_chunk(KeyNibbles::ROOT, CHUNK_ITEMS, None);
        let inside = &KeyNibbles::from(&addresses[0])
            + &nimiq_account::OracleContractStore::slot_key(MAX_SLOTS / 2);
        let from_slots = accounts.get_chunk(inside, CHUNK_ITEMS, None);
        let root_size = from_root.serialize_to_vec().len();
        let slots_size = from_slots.serialize_to_vec().len();

        println!(
            "{algorithm:?}: oracle leaf {leaf} B; {}-item chunk {root_size} B from the root, \
             {slots_size} B from inside a ring; limit {MAX_RESPONSE_SIZE} B",
            from_root.items.len(),
        );
        assert!(leaf < 128, "the account leaf must not grow with hash_count");
        assert_eq!(from_root.items.len(), CHUNK_ITEMS);
        assert_eq!(from_slots.items.len(), CHUNK_ITEMS);
        for size in [root_size, slots_size] {
            assert!(size < 256 * 1024, "a chunk is {size} B");
        }
    }
}

/// A full block of the largest withdrawals, each deleting its share of a full Sha512 oracle's slots,
/// stays small: one withdrawal deletes at most `Policy::ORACLE_SLOTS_PER_WITHDRAWAL` slots.
#[test]
fn a_block_of_withdrawals_from_full_oracles_stays_small() {
    let mut rng = test_rng(true);
    let owner = KeyPair::generate(&mut rng);
    let step = u64::from(Policy::ORACLE_SLOTS_PER_WITHDRAWAL) * Policy::ORACLE_SLOT_DEPOSIT;
    let withdrawal = |oracle: &Address| {
        TransactionBuilder::new_delete_oracle(
            &owner,
            oracle.clone(),
            Address::from(&owner.public),
            Coin::from_u64_unchecked(step),
            Coin::ZERO,
            1,
            NetworkId::UnitAlbatross,
        )
        .unwrap()
    };
    let count = Policy::MAX_SIZE_MICRO_BODY / withdrawal(&Address([1u8; 20])).serialized_size();
    let addresses: Vec<Address> = (1..=count as u16)
        .map(|i| {
            let mut address = [0xA0u8; 20];
            address[..2].copy_from_slice(&i.to_be_bytes());
            Address(address)
        })
        .collect();
    let (env, accounts) = accounts_with_full_oracles(&owner, HashType::Sha512, &addresses);
    let Account::Oracle(full) = accounts.get_complete(&addresses[0], None) else {
        unreachable!()
    };
    assert_eq!(u64::from(full.max_withdrawal()), step);
    let txs: Vec<Transaction> = addresses.iter().map(withdrawal).collect();
    let tx_bytes: usize = txs.iter().map(|tx| tx.serialized_size()).sum();
    assert!(tx_bytes <= Policy::MAX_SIZE_MICRO_BODY);

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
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
    raw.commit();
    let elapsed = started.elapsed();
    let diff_size = diff.serialize_to_vec().len();
    let receipts_size = receipts.serialize_to_vec().len();

    println!(
        "{} withdrawals of {} Sha512 slots each ({tx_bytes} B of transactions): committed in \
         {elapsed:?}, diff {diff_size} B, receipts {receipts_size} B; limit {MAX_RESPONSE_SIZE} B",
        txs.len(),
        Policy::ORACLE_SLOTS_PER_WITHDRAWAL,
    );
    assert!(
        diff_size < MAX_RESPONSE_SIZE / 8,
        "the diff is {diff_size} B"
    );
    for address in &addresses {
        let Account::Oracle(oracle) = accounts.get_complete(address, None) else {
            panic!("the oracle at {address} must remain");
        };
        assert!(!oracle.is_open());
    }
}

/// A full block of the largest updates, to full Sha512 oracles, writes only what it carries.
#[test]
fn a_block_of_updates_to_full_oracles_stays_small() {
    let mut rng = test_rng(true);
    let owner = KeyPair::generate(&mut rng);
    let addresses: Vec<Address> = (1u8..=5).map(|i| Address([i; 20])).collect();
    let (env, accounts) = accounts_with_full_oracles(&owner, HashType::Sha512, &addresses);
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    let mut txs = Vec::new();
    let mut tx_bytes = 0;
    let mut seed = u64::from(MAX_SLOTS);
    loop {
        let hashes = (0..MAX_SHA512_VALUES)
            .map(|_| {
                seed += 1;
                value(HashType::Sha512, seed)
            })
            .collect();
        let tx = TransactionBuilder::new_update_oracle(
            &owner,
            &owner,
            addresses[txs.len() % addresses.len()].clone(),
            hashes,
            Coin::from_u64_unchecked(1000),
            1,
            NetworkId::UnitAlbatross,
        );
        assert!(tx.recipient_data.len() <= Policy::MAX_TX_RECIPIENT_DATA_SIZE);
        if tx_bytes + tx.serialized_size() > Policy::MAX_SIZE_MICRO_BODY {
            break;
        }
        tx_bytes += tx.serialized_size();
        txs.push(tx);
    }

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
        "{} updates of {MAX_SHA512_VALUES} Sha512 values ({tx_bytes} B of transactions): \
         committed in {elapsed:?}, diff {diff_size} B",
        txs.len()
    );
    // With the ring inline, one 1-value update to an oracle of 65,535 Sha512 slots alone made
    // a 4.26 MB diff.
    assert!(diff_size < 3 * tx_bytes, "the diff is {diff_size} B");
}

/// A node serving state sync sends fewer items than asked for when they would not fit a response,
/// and the requester accepts the shorter chunk.
#[test]
fn a_chunk_over_its_byte_budget_has_fewer_items_and_still_verifies() {
    let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
    let accounts = Accounts::new(env.clone());
    let addresses: Vec<Address> = (0..300u16)
        .map(|i| {
            let mut address = [0u8; 20];
            address[..2].copy_from_slice(&i.to_be_bytes());
            Address(address)
        })
        .collect();
    {
        let mut raw = env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw).into();
        for address in &addresses {
            accounts
                .tree
                .put(
                    &mut txn,
                    &KeyNibbles::from(address),
                    Account::Basic(BasicAccount {
                        balance: Coin::from_u64_unchecked(1),
                    }),
                )
                .unwrap();
        }
        accounts.tree.update_root(&mut txn).unwrap();
        raw.commit();
    }
    let root = accounts.get_root_hash_assert(None);

    let full = accounts.get_chunk(KeyNibbles::ROOT, addresses.len(), None);
    let full_size = full.serialize_to_vec().len();
    assert_eq!(full.items.len(), addresses.len());
    assert_eq!(
        accounts
            .get_chunk_within(KeyNibbles::ROOT, addresses.len(), full_size, None)
            .items
            .len(),
        addresses.len(),
        "a chunk within its budget is not cut"
    );

    let budget = full_size / 3;
    let cut = accounts.get_chunk_within(KeyNibbles::ROOT, addresses.len(), budget, None);
    assert!(!cut.items.is_empty() && cut.items.len() < addresses.len());
    assert!(cut.serialize_to_vec().len() <= budget);

    // A syncing node takes the shorter chunk against the real root.
    let syncing = Accounts::new_incomplete(MdbxDatabase::new_volatile(Default::default()).unwrap());
    let mut raw = syncing.env.write_transaction();
    let mut txn: WriteTransactionProxy = (&mut raw).into();
    syncing
        .commit_chunk(&mut txn, cut, root, KeyNibbles::ROOT)
        .expect("the shorter chunk must verify");

    // One item is sent whatever its size.
    assert_eq!(
        accounts
            .get_chunk_within(KeyNibbles::ROOT, addresses.len(), 1, None)
            .items
            .len(),
        1
    );
}
