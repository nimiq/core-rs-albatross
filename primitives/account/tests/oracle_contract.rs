use std::convert::TryInto;

use nimiq_account::{
    Account, AccountPruningInteraction, AccountReceipt, AccountTransactionInteraction,
    BasicAccount, BlockState, DataStoreReadOps, Log, OracleContract, OracleContractStore,
    ReservedBalance, TransactionLog,
};
use nimiq_database::traits::{Database, WriteTransaction};
use nimiq_hash::{sha512::Sha512Hasher, Hasher, Keccak256Hasher, Sha256Hasher};
use nimiq_keys::{Address, KeyPair};
use nimiq_primitives::{
    account::{AccountError, AccountType},
    coin::Coin,
    networks::NetworkId,
    policy::Policy,
    transaction::TransactionError,
};
use nimiq_serde::Serialize;
use nimiq_test_log::test;
use nimiq_test_utils::{accounts_revert::TestCommitRevert, bridge::oracle_slots, test_rng};
use nimiq_transaction::{
    account::{
        htlc_contract::{AnyHash, AnyHash32, HashType},
        oracle_contract::{CreationTransactionData, IncomingOracleTransactionData},
    },
    SignatureProof, Transaction,
};
use nimiq_utils::key_rng::SecureGenerate;

/// One slot's deposit.
const SLOT: u64 = Policy::ORACLE_SLOT_DEPOSIT;

/// The deposit of the ten-slot oracle of `init_tree`.
const DEPOSIT: u64 = 10 * SLOT;

fn init_tree() -> (TestCommitRevert, OracleContract, KeyPair, KeyPair) {
    init_oracle(10)
}

/// An oracle of `hash_count` slots at `Address([1u8; 20])`, owned by `key_1` and holding its
/// deposit.
fn init_oracle(hash_count: u16) -> (TestCommitRevert, OracleContract, KeyPair, KeyPair) {
    let mut rng = test_rng(true);
    let key_1 = KeyPair::generate(&mut rng);
    let key_2 = KeyPair::generate(&mut rng);
    let oracle_contract = OracleContract {
        balance: Coin::from_u64_unchecked(u64::from(hash_count) * SLOT),
        owner: Address::from(&key_1.public),
        hash_count,
        hash_algorithm: HashType::Blake2b,
        latest_index: None,
    };

    let accounts = TestCommitRevert::with_initial_state(&[
        (
            Address::from(&key_1.public),
            Account::Basic(BasicAccount {
                balance: Coin::from_u64_unchecked(10000),
            }),
        ),
        (Address([1u8; 20]), Account::Oracle(oracle_contract.clone())),
    ]);

    (accounts, oracle_contract, key_1, key_2)
}

fn make_signed_transaction(key: &KeyPair, recipient: Address, value: u64) -> Transaction {
    let mut tx = Transaction::new_basic(
        Address([1u8; 20]), // Contract address
        recipient,
        Coin::from_u64_unchecked(value),
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );
    tx.sender_type = AccountType::Oracle;
    let signature = key.sign(&tx.serialize_content());
    let signature_proof = SignatureProof::from_ed25519(key.public.clone(), signature);
    tx.proof = signature_proof.serialize_to_vec();

    tx
}

fn make_hash(value: u8) -> AnyHash {
    AnyHash::Blake2b(AnyHash32::from([value; 32]))
}

fn make_hash_blake2b(value: u8) -> AnyHash {
    AnyHash::Blake2b(AnyHash32::from([value; 32]))
}

fn make_hash_sha256(value: u8) -> AnyHash {
    AnyHash::from(Sha256Hasher::default().digest(&[value; 32]))
}

fn make_hash_sha512(value: u8) -> AnyHash {
    AnyHash::from(Sha512Hasher::default().digest(&[value; 32]))
}

fn make_hash_keccak256(value: u8) -> AnyHash {
    AnyHash::from(Keccak256Hasher::default().digest(&[value; 32]))
}

/// The ring buffer after writing `values` at global indices 0, 1, 2, …, computed independently of
/// the contract: every slot starts at the zero hash, and writing `value` at index `i` replaces
/// slot `i mod hash_count` with `H(slot || value)`.
fn expected_ring(hash_count: usize, values: &[AnyHash]) -> Vec<AnyHash> {
    let mut ring = vec![values[0].zero_of_same_type(); hash_count];
    for (index, value) in values.iter().enumerate() {
        let slot = index % hash_count;
        ring[slot] = ring[slot].digest(value);
    }
    ring
}

/// The entries of a ring that has not wrapped yet, in index order: each slot was written once,
/// so it holds `H(0 || value)`.
fn first_writes(values: &[AnyHash]) -> Vec<AnyHash> {
    values
        .iter()
        .map(|value| value.zero_of_same_type().digest(value))
        .collect()
}

/// The values of all slots of the oracle at `address`, as committed to the accounts tree.
fn ring_at(
    accounts: &TestCommitRevert,
    address: &Address,
    oracle: &OracleContract,
) -> Vec<AnyHash> {
    oracle_slots(accounts, address, oracle)
}

/// The values of all slots of the oracle at `Address([1u8; 20])`.
fn ring(accounts: &TestCommitRevert, oracle: &OracleContract) -> Vec<AnyHash> {
    ring_at(accounts, &Address([1u8; 20]), oracle)
}

/// A ten-slot ring that was never written.
fn zero_ring() -> Vec<AnyHash> {
    vec![make_hash(0).zero_of_same_type(); 10]
}

/// The current value of the slot that `index` was written to, if it was written.
fn entry_at(accounts: &TestCommitRevert, oracle: &OracleContract, index: u64) -> Option<AnyHash> {
    let slot = oracle.slot_of_index(index)?;
    Some(ring(accounts, oracle)[slot as usize].clone())
}

/// The slot values in the order of the indices that last wrote them, oldest first.
fn chronological(oracle: &OracleContract, ring: &[AnyHash]) -> Vec<AnyHash> {
    let Some(latest) = oracle.latest_index else {
        return Vec::new();
    };
    (oracle.earliest_index().unwrap()..=latest)
        .map(|index| ring[oracle.slot_of_index(index).unwrap() as usize].clone())
        .collect()
}

/// The slots of the oracle at `Address([1u8; 20])` that have a leaf in its data store.
fn slots_with_leaves(accounts: &TestCommitRevert, oracle: &OracleContract) -> Vec<u16> {
    let txn = accounts.env().read_transaction();
    let data_store = accounts.data_store(&Address([1u8; 20]));
    let data_store = data_store.read(&txn);
    (0..oracle.hash_count)
        .filter(|slot| {
            data_store
                .get::<AnyHash>(&OracleContractStore::slot_key(*slot))
                .is_some()
        })
        .collect()
}

fn make_update_transaction(
    contract_address: Address,
    key: &KeyPair,
    hashes: Vec<AnyHash>,
) -> Transaction {
    // Create update data without signature first
    let update_data = IncomingOracleTransactionData::Update {
        hashes,
        proof: SignatureProof::default(),
    };

    let mut tx = Transaction::new_signaling(
        contract_address.clone(),
        AccountType::Oracle,
        contract_address,
        AccountType::Oracle,
        Coin::ZERO,
        update_data.serialize_to_vec(),
        0,
        NetworkId::UnitAlbatross,
    );

    // Create signature proof by signing the transaction with the data (but without signature)
    let signature = key.sign(&tx.serialize_content());
    let signature_proof = SignatureProof::from_ed25519(key.public, signature);

    // Set the signature in the recipient_data
    tx.recipient_data =
        IncomingOracleTransactionData::set_signature_on_data(&tx.recipient_data, signature_proof)
            .expect("Failed to set signature on data");

    tx
}

fn make_change_owner_transaction(
    contract_address: Address,
    key: &KeyPair,
    new_owner: Address,
) -> Transaction {
    // Create change owner data without signature first
    let change_owner_data = IncomingOracleTransactionData::ChangeOwner {
        new_owner,
        proof: SignatureProof::default(),
    };

    let mut tx = Transaction::new_signaling(
        contract_address.clone(),
        AccountType::Oracle,
        contract_address,
        AccountType::Oracle,
        Coin::ZERO,
        change_owner_data.serialize_to_vec(),
        0,
        NetworkId::UnitAlbatross,
    );

    // Create signature proof by signing the transaction with the data (but without signature)
    let signature = key.sign(&tx.serialize_content());
    let signature_proof = SignatureProof::from_ed25519(key.public, signature);

    // Set the signature in the recipient_data
    tx.recipient_data =
        IncomingOracleTransactionData::set_signature_on_data(&tx.recipient_data, signature_proof)
            .expect("Failed to set signature on data");

    tx
}

#[test]
fn it_can_create_contract_from_transaction() {
    let (accounts, _oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Create transaction data
    let creation_data = CreationTransactionData {
        owner: Address::from(&key_1.public),
        hash_count: 5,
        hash_algorithm: HashType::Keccak256,
    };

    let tx = Transaction::new_contract_creation(
        Address::from(&key_1.public),
        AccountType::Basic,
        vec![],
        AccountType::Oracle,
        creation_data.serialize_to_vec(),
        1000.try_into().unwrap(), // Deposit
        0.try_into().unwrap(),    // Fee
        0,
        NetworkId::UnitAlbatross,
    );

    let mut tx_logger = TransactionLog::empty();
    let contract = accounts
        .test_create_new_contract::<OracleContract>(
            &tx,
            Coin::ZERO,
            &block_state,
            &mut tx_logger,
            true,
        )
        .expect("Failed to create contract");

    assert_eq!(
        tx_logger.logs,
        vec![Log::OracleCreate {
            contract_address: tx.contract_creation_address(),
            owner: Address::from(&key_1.public),
            hash_count: 5,
            deposit: 1000.try_into().unwrap(),
        }]
    );

    let contract = match contract {
        Account::Oracle(contract) => contract,
        _ => panic!("Wrong account type created"),
    };

    assert_eq!(contract.balance, 1000.try_into().unwrap());
    assert_eq!(contract.owner, Address::from(&key_1.public));
    assert_eq!(contract.hash_count, 5);
    assert_eq!(contract.hash_algorithm, HashType::Keccak256);
    assert_eq!(contract.latest_index, None);
}

#[test]
fn it_rejects_contract_creation_with_zero_hash_count() {
    let (accounts, _oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Create transaction data with zero hash_count
    let creation_data = CreationTransactionData {
        owner: Address::from(&key_1.public),
        hash_count: 0, // Invalid
        hash_algorithm: HashType::Blake2b,
    };

    let tx = Transaction::new_contract_creation(
        Address::from(&key_1.public),
        AccountType::Basic,
        vec![],
        AccountType::Oracle,
        creation_data.serialize_to_vec(),
        1000.try_into().unwrap(),
        0.try_into().unwrap(),
        0,
        NetworkId::UnitAlbatross,
    );

    let mut tx_logger = TransactionLog::empty();
    let result = accounts.test_create_new_contract::<OracleContract>(
        &tx,
        Coin::ZERO,
        &block_state,
        &mut tx_logger,
        true,
    );

    assert!(result.is_err());
    assert!(matches!(
        result,
        Err(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        ))
    ));
}

#[test]
fn it_can_update_contract_with_hashes() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Create update transaction
    let hashes = vec![make_hash(1), make_hash(2), make_hash(3)];
    let tx = make_update_transaction(Address([1u8; 20]), &key_1, hashes.clone());

    let mut tx_logger = TransactionLog::empty();
    let receipt = accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx,
            &block_state,
            &mut tx_logger,
            true,
        )
        .expect("Failed to update contract");

    assert_eq!(receipt, None);
    assert_eq!(oracle_contract.latest_index, Some(2));
    // Each value went into a slot of its own, folded onto the slot's zero hash, and the unused
    // slots are still zero.
    let slots = ring(&accounts, &oracle_contract);
    assert_eq!(slots, expected_ring(10, &hashes));
    assert_eq!(
        chronological(&oracle_contract, &slots),
        first_writes(&hashes)
    );
    assert!(slots[3..]
        .iter()
        .all(|slot| *slot == make_hash(0).zero_of_same_type()));
    // Only the written slots have a leaf.
    assert_eq!(
        slots_with_leaves(&accounts, &oracle_contract),
        vec![0, 1, 2]
    );

    assert_eq!(
        tx_logger.logs,
        vec![Log::OracleUpdate {
            contract_address: Address([1u8; 20]),
            hashes: hashes.clone(),
        }]
    );

    // Reverting the first update removes every slot leaf it wrote.
    let mut db_txn = accounts.env().write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
    let data_store = accounts.data_store(&Address([1u8; 20]));
    oracle_contract
        .revert_incoming_transaction(
            &tx,
            &block_state,
            receipt,
            data_store.write(&mut txn),
            &mut TransactionLog::empty(),
        )
        .expect("Failed to revert the first update");
    db_txn.commit();
    assert_eq!(oracle_contract.latest_index, None);
    assert_eq!(ring(&accounts, &oracle_contract), zero_ring());
    assert!(slots_with_leaves(&accounts, &oracle_contract).is_empty());
}

#[test]
fn it_implements_ring_buffer() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // First, fill the contract to capacity (hash_count = 10)
    let initial_hashes: Vec<AnyHash> = (0..10).map(make_hash).collect();
    let tx1 = make_update_transaction(Address([1u8; 20]), &key_1, initial_hashes.clone());
    let mut tx_logger = TransactionLog::empty();
    accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx1,
            &block_state,
            &mut tx_logger,
            true,
        )
        .expect("Failed to add initial hashes");
    assert_eq!(oracle_contract.latest_index, Some(9));

    // Now add 3 more hashes - they go into slots 0-2 again, each folded onto the entry it
    // overwrites.
    // Note: This update starts at index 10 (== hash_count), so every write overwrites; removed_hashes
    // align with (start_index + i) % hash_count. For the straddle case (some overwrites, some not),
    // see it_reverts_update_straddling_hash_count_boundary.
    let new_hashes: Vec<AnyHash> = (10..13).map(make_hash).collect();
    let tx2 = make_update_transaction(Address([1u8; 20]), &key_1, new_hashes.clone());
    let mut tx_logger2 = TransactionLog::empty();
    let receipt = accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx2,
            &block_state,
            &mut tx_logger2,
            true,
        )
        .expect("Failed to add new hashes");

    assert_eq!(oracle_contract.latest_index, Some(12));
    // With ring buffer, after writing indices 0-9, then 10-12:
    // - Slots 0-2 hold H(entry_i || value_{i+10}) for i in 0-2: a Merkle node over the entry
    //   written at index i and the value written at index i + 10
    // - Slots 3-9 still hold the entries written at indices 3-9
    let first_entries = first_writes(&initial_hashes);
    let slots = ring(&accounts, &oracle_contract);
    for slot in 0..3 {
        assert_eq!(
            slots[slot],
            first_entries[slot].digest(&new_hashes[slot]),
            "slot {slot} must fold the value written at index {} onto its previous entry",
            slot + 10
        );
    }
    assert_eq!(slots[3..], first_entries[3..]);
    let all_hashes: Vec<AnyHash> = initial_hashes.iter().chain(&new_hashes).cloned().collect();
    assert_eq!(slots, expected_ring(10, &all_hashes));

    // Should have a receipt with the overwritten hashes
    assert!(receipt.is_some());

    // Test revert - should restore the removed hashes
    let mut db_txn = accounts.env().write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
    let data_store = accounts.data_store(&Address([1u8; 20]));
    oracle_contract
        .revert_incoming_transaction(
            &tx2,
            &block_state,
            receipt,
            data_store.write(&mut txn),
            &mut tx_logger2,
        )
        .expect("Failed to revert");
    db_txn.commit();
    // Should be back to the original 10 entries
    assert_eq!(oracle_contract.latest_index, Some(9));
    assert_eq!(ring(&accounts, &oracle_contract), first_entries);
}

/// Revert when an update **straddles** the hash_count boundary: some writes use a slot for the first time
/// (index < hash_count), some overwrite one. The only revert test above uses start_index = hash_count (all
/// overwrites), so (start_index + i) % hash_count accidentally matches the correct (hash_count + i) % hash_count.
/// This test uses start_index = 9, add 3 hashes (indices 9, 10, 11) so only indices 10 and 11 overwrite; revert
/// must restore removed_hashes to positions 0 and 1, and the zero hash to position 9.
#[test]
fn it_reverts_update_straddling_hash_count_boundary() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Fill to 9 hashes (indices 0..8), so latest_index = 8 and next start_index = 9
    let initial_hashes: Vec<AnyHash> = (0..9).map(make_hash).collect();
    let tx1 = make_update_transaction(Address([1u8; 20]), &key_1, initial_hashes.clone());
    let mut tx_logger = TransactionLog::empty();
    accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx1,
            &block_state,
            &mut tx_logger,
            true,
        )
        .expect("Failed to add initial hashes");
    assert_eq!(oracle_contract.latest_index, Some(8));
    assert_eq!(
        slots_with_leaves(&accounts, &oracle_contract),
        (0..9).collect::<Vec<_>>()
    );

    // Add 3 hashes (indices 9, 10, 11): index 9 uses slot 9 for the first time (9 < 10), indices 10 and 11
    // overwrite slots 0 and 1
    let straddle_hashes: Vec<AnyHash> = (9..12).map(make_hash).collect();
    let tx2 = make_update_transaction(Address([1u8; 20]), &key_1, straddle_hashes.clone());
    let mut tx_logger2 = TransactionLog::empty();
    let receipt = accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx2,
            &block_state,
            &mut tx_logger2,
            true,
        )
        .expect("Failed to add straddle hashes");

    assert_eq!(oracle_contract.latest_index, Some(11));
    assert!(receipt.is_some());

    // After commit: slots 2-8 hold the entries of indices 2-8, slot 9 the first entry of index 9, and
    // slots 0-1 nodes over the entries of indices 0-1 and the values of indices 10-11
    let all_hashes: Vec<AnyHash> = initial_hashes
        .iter()
        .chain(&straddle_hashes)
        .cloned()
        .collect();
    assert_eq!(
        ring(&accounts, &oracle_contract),
        expected_ring(10, &all_hashes)
    );

    // Revert: must restore removed_hashes[0] to pos 0 and removed_hashes[1] to pos 1 (not to pos 9 and 0)
    let mut db_txn = accounts.env().write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
    let data_store = accounts.data_store(&Address([1u8; 20]));
    oracle_contract
        .revert_incoming_transaction(
            &tx2,
            &block_state,
            receipt,
            data_store.write(&mut txn),
            &mut tx_logger2,
        )
        .expect("Failed to revert");
    db_txn.commit();

    // Slot 9 is back to the zero hash, with no leaf, and slots 0-1 to their previous entries
    assert_eq!(oracle_contract.latest_index, Some(8));
    let slots = ring(&accounts, &oracle_contract);
    assert_eq!(slots, expected_ring(10, &initial_hashes));
    assert_eq!(slots[9], make_hash(0).zero_of_same_type());
    assert_eq!(
        slots_with_leaves(&accounts, &oracle_contract),
        (0..9).collect::<Vec<_>>()
    );
}

/// Revert after the ring buffer has already wrapped multiple times.
#[test]
fn it_reverts_update_after_multiple_wraps() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Fill the buffer twice plus one entry, so latest_index = 20 and the next write starts at pos 1.
    // No update may carry more than hash_count hashes, so this takes three.
    let initial_hashes: Vec<AnyHash> = (0..21).map(make_hash).collect();
    for chunk in initial_hashes.chunks(10) {
        apply_update(
            &accounts,
            &mut oracle_contract,
            &key_1,
            chunk.to_vec(),
            &block_state,
        );
    }

    assert_eq!(oracle_contract.latest_index, Some(20));
    assert_eq!(
        ring(&accounts, &oracle_contract),
        expected_ring(10, &initial_hashes)
    );

    let wrap_hashes: Vec<AnyHash> = (21..24).map(make_hash).collect();
    let tx2 = make_update_transaction(Address([1u8; 20]), &key_1, wrap_hashes.clone());
    let mut tx_logger2 = TransactionLog::empty();
    let receipt = {
        let mut db_txn = accounts.env().write_transaction();
        let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
        let data_store = accounts.data_store(&Address([1u8; 20]));
        let receipt = oracle_contract
            .commit_incoming_transaction(
                &tx2,
                &block_state,
                data_store.write(&mut txn),
                &mut tx_logger2,
            )
            .expect("Failed to add post-wrap hashes");
        db_txn.commit();
        receipt
    };

    assert_eq!(oracle_contract.latest_index, Some(23));
    assert!(receipt.is_some());

    // Slots 1-3 have now been written three times each.
    let all_hashes: Vec<AnyHash> = initial_hashes.iter().chain(&wrap_hashes).cloned().collect();
    let slots = ring(&accounts, &oracle_contract);
    assert_eq!(slots, expected_ring(10, &all_hashes));
    let zero = make_hash(0).zero_of_same_type();
    assert_eq!(
        slots[1],
        zero.digest(&make_hash(1))
            .digest(&make_hash(11))
            .digest(&make_hash(21)),
    );

    let mut db_txn = accounts.env().write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
    let data_store = accounts.data_store(&Address([1u8; 20]));
    oracle_contract
        .revert_incoming_transaction(
            &tx2,
            &block_state,
            receipt,
            data_store.write(&mut txn),
            &mut tx_logger2,
        )
        .expect("Failed to revert multi-wrap update");
    db_txn.commit();

    assert_eq!(oracle_contract.latest_index, Some(20));
    assert_eq!(
        ring(&accounts, &oracle_contract),
        expected_ring(10, &initial_hashes)
    );
}

/// Regression: an update carrying more hashes than `hash_count` wraps over its own
/// ring positions, so `removed_hashes` captures a value written earlier in the same
/// update. The revert then restores that wrong value instead of the true prior one,
/// diverging the accounts-tree root on a reorg (consensus fork). Such an update must
/// be rejected, the first update included. Concretely, with `hash_count = 3` and a
/// full buffer, a follow-up 4-hash update folds into position 0 twice; the revert
/// would restore `H(entry_0 || value_3)` there instead of `entry_0`.
#[test]
fn oracle_rejects_any_update_exceeding_hash_count() {
    let mut rng = test_rng(true);
    let key = KeyPair::generate(&mut rng);
    let contract_addr = Address([1u8; 20]);

    let oracle = OracleContract {
        balance: Coin::from_u64_unchecked(3 * SLOT),
        owner: Address::from(&key.public),
        hash_count: 3,
        hash_algorithm: HashType::Blake2b,
        latest_index: None,
    };
    let accounts = TestCommitRevert::with_initial_state(&[
        (
            Address::from(&key.public),
            Account::Basic(BasicAccount {
                balance: Coin::from_u64_unchecked(10_000),
            }),
        ),
        (contract_addr.clone(), Account::Oracle(oracle.clone())),
    ]);
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let mut oracle = oracle;

    // Not even the first update may exceed hash_count, and the rejection must not
    // initialize the ring buffer.
    let too_many_first = make_update_transaction(
        contract_addr.clone(),
        &key,
        vec![make_hash(1), make_hash(2), make_hash(3), make_hash(4)],
    );
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle,
        &too_many_first,
        &block_state,
        &mut TransactionLog::empty(),
        false,
    );
    assert_eq!(
        result,
        Err(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        )),
        "a first update exceeding hash_count must be rejected",
    );
    assert_eq!(oracle.latest_index, None);
    assert_eq!(
        oracle_slots(&accounts, &contract_addr, &oracle),
        vec![make_hash(0).zero_of_same_type(); 3]
    );

    // Fill the buffer to capacity (an update of exactly hash_count is allowed),
    // so every position holds real data and the next update is *non-first*.
    let fill = make_update_transaction(
        contract_addr.clone(),
        &key,
        vec![make_hash(1), make_hash(2), make_hash(3)],
    );
    accounts
        .test_commit_incoming_transaction(
            &mut oracle,
            &fill,
            &block_state,
            &mut TransactionLog::empty(),
            true,
        )
        .expect("initial fill of exactly hash_count hashes must succeed");
    assert_eq!(oracle.latest_index, Some(2));

    // A follow-up update of 4 hashes (> hash_count = 3) would wrap over its own
    // positions and corrupt the revert; it must be rejected before any mutation.
    let too_many = make_update_transaction(
        contract_addr,
        &key,
        vec![make_hash(4), make_hash(5), make_hash(6), make_hash(7)],
    );
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle,
        &too_many,
        &block_state,
        &mut TransactionLog::empty(),
        false,
    );
    assert!(
        matches!(
            result,
            Err(AccountError::InvalidTransaction(
                TransactionError::InvalidData
            ))
        ),
        "a non-first update exceeding hash_count must be rejected, got {result:?}",
    );
}

#[test]
fn it_can_change_owner() {
    let (accounts, mut oracle_contract, key_1, key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let old_owner = oracle_contract.owner.clone();
    let new_owner = Address::from(&key_2.public);

    // Create owner change transaction
    let tx = make_change_owner_transaction(Address([1u8; 20]), &key_1, new_owner.clone());

    let mut tx_logger = TransactionLog::empty();
    let receipt = accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx,
            &block_state,
            &mut tx_logger,
            true,
        )
        .expect("Failed to change owner");

    assert!(receipt.is_some()); // Should return a receipt for owner change
    assert_eq!(oracle_contract.owner, new_owner.clone());

    assert_eq!(
        tx_logger.logs,
        vec![Log::OracleChangeOwner {
            contract_address: Address([1u8; 20]),
            old_owner,
            new_owner: new_owner.clone(),
        }]
    );
}

#[test]
fn it_rejects_owner_change_with_invalid_signature() {
    let (accounts, mut oracle_contract, key_1, key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let new_owner = Address::from(&key_2.public);

    // Create owner change transaction signed by wrong key
    let tx = make_change_owner_transaction(Address([1u8; 20]), &key_2, new_owner);

    let mut tx_logger = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx,
        &block_state,
        &mut tx_logger,
        true,
    );

    assert_eq!(result, Err(AccountError::InvalidSignature));
    assert_eq!(oracle_contract.owner, Address::from(&key_1.public)); // Owner should not change
}

/// A transaction from the oracle at `Address([1u8; 20])` to `key_2`, signed by `key`.
fn make_send(key: &KeyPair, value: u64, fee: u64) -> Transaction {
    let mut tx = make_signed_transaction(key, Address([2u8; 20]), value);
    tx.fee = Coin::from_u64_unchecked(fee);
    tx.proof = SignatureProof::from_ed25519(key.public, key.sign(&tx.serialize_content()))
        .serialize_to_vec();
    tx
}

/// Writes `count` values to the oracle at `Address([1u8; 20])`, in updates of at most ten.
fn write_values(
    accounts: &TestCommitRevert,
    oracle_contract: &mut OracleContract,
    owner: &KeyPair,
    count: u8,
) {
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let values: Vec<AnyHash> = (0..count).map(make_hash).collect();
    for chunk in values.chunks(10) {
        apply_update(
            accounts,
            oracle_contract,
            owner,
            chunk.to_vec(),
            &block_state,
        );
    }
}

/// Commits `tx`, a withdrawal from the oracle at `Address([1u8; 20])`, keeping it. The harness
/// first reverts it and checks that the slots and the balance come back.
fn withdraw(
    accounts: &TestCommitRevert,
    oracle_contract: &mut OracleContract,
    tx: &Transaction,
) -> Result<Option<AccountReceipt>, AccountError> {
    accounts.test_commit_outgoing_transaction(
        oracle_contract,
        tx,
        &BlockState::new(1, 1, Policy::max_supported_version()),
        &mut TransactionLog::empty(),
        true,
    )
}

/// The owner can take the whole deposit of a ring of at most 50 written slots at once, a wrapped
/// ring's included: the withdrawal deletes every slot leaf, and the oracle can be pruned.
#[test]
fn the_owner_withdraws_the_whole_balance_deleting_every_slot() {
    for writes in [0u8, 3, 12] {
        let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();
        write_values(&accounts, &mut oracle_contract, &key_1, writes);
        let ring_before = ring(&accounts, &oracle_contract);

        let tx = make_send(&key_1, DEPOSIT, 0);
        let mut tx_logger = TransactionLog::empty();
        let block_state = BlockState::new(1, 1, Policy::max_supported_version());
        let receipt = accounts
            .test_commit_outgoing_transaction(
                &mut oracle_contract,
                &tx,
                &block_state,
                &mut tx_logger,
                true,
            )
            .expect("the owner withdraws the whole balance");

        assert_eq!(receipt.is_some(), writes > 0, "{writes} writes");
        assert_eq!(oracle_contract.balance, Coin::ZERO);
        assert!(oracle_contract.can_be_pruned());
        assert_eq!(ring(&accounts, &oracle_contract), zero_ring());
        assert_eq!(
            slots_with_leaves(&accounts, &oracle_contract),
            Vec::<u16>::new()
        );
        assert_eq!(
            tx_logger.logs,
            vec![Log::pay_fee_log(&tx), Log::transfer_log(&tx)]
        );

        // The withdrawal's revert, applied for good, gives the ring back.
        let mut db_txn = accounts.env().write_transaction();
        let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
        let data_store = accounts.data_store(&Address([1u8; 20]));
        oracle_contract
            .revert_outgoing_transaction(
                &tx,
                &block_state,
                receipt,
                data_store.write(&mut txn),
                &mut TransactionLog::empty(),
            )
            .unwrap();
        accounts.tree.update_root(&mut txn).unwrap();
        db_txn.commit();
        assert_eq!(oracle_contract.balance, Coin::from_u64_unchecked(DEPOSIT));
        assert_eq!(ring(&accounts, &oracle_contract), ring_before);
    }
}

/// A withdrawal below the deposit closes the oracle for good and deletes the written slots it no
/// longer pays for, from the top; less than a slot's deposit already costs a slot.
#[test]
fn a_withdrawal_below_the_deposit_closes_the_oracle() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();
    write_values(&accounts, &mut oracle_contract, &key_1, 10);
    let full = ring(&accounts, &oracle_contract);
    assert!(oracle_contract.is_open());

    withdraw(&accounts, &mut oracle_contract, &make_send(&key_1, 1, 0)).unwrap();
    assert!(!oracle_contract.is_open());
    assert_eq!(
        slots_with_leaves(&accounts, &oracle_contract),
        (0..9).collect::<Vec<_>>()
    );
    assert_eq!(ring(&accounts, &oracle_contract)[..9], full[..9]);

    // Closed for good: no more updates, even with the deposit's worth still there.
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let update = make_update_transaction(Address([1u8; 20]), &key_1, vec![make_hash(42)]);
    assert_eq!(
        accounts.test_commit_incoming_transaction(
            &mut oracle_contract,
            &update,
            &block_state,
            &mut TransactionLog::empty(),
            true,
        ),
        Err(AccountError::InvalidForRecipient)
    );

    withdraw(
        &accounts,
        &mut oracle_contract,
        &make_send(&key_1, 3 * SLOT - 1, 0),
    )
    .unwrap();
    assert_eq!(
        slots_with_leaves(&accounts, &oracle_contract),
        (0..7).collect::<Vec<_>>()
    );

    withdraw(
        &accounts,
        &mut oracle_contract,
        &make_send(&key_1, 7 * SLOT, 0),
    )
    .unwrap();
    assert_eq!(oracle_contract.balance, Coin::ZERO);
    assert_eq!(
        slots_with_leaves(&accounts, &oracle_contract),
        Vec::<u16>::new()
    );
}

/// One withdrawal deletes at most `ORACLE_SLOTS_PER_WITHDRAWAL` slots, so a ring of more takes
/// several.
#[test]
fn a_withdrawal_deletes_at_most_its_share_of_slots() {
    assert_eq!(Policy::ORACLE_SLOTS_PER_WITHDRAWAL, 50);
    let (accounts, mut oracle_contract, key_1, _key_2) = init_oracle(60);
    write_values(&accounts, &mut oracle_contract, &key_1, 60);

    assert_eq!(
        oracle_contract.max_withdrawal(),
        Coin::from_u64_unchecked(50 * SLOT)
    );
    assert_eq!(
        withdraw(
            &accounts,
            &mut oracle_contract,
            &make_send(&key_1, 60 * SLOT, 0)
        ),
        Err(AccountError::InvalidForSender)
    );
    assert_eq!(
        withdraw(
            &accounts,
            &mut oracle_contract,
            &make_send(&key_1, 50 * SLOT + 1, 0)
        ),
        Err(AccountError::InvalidForSender)
    );
    assert_eq!(slots_with_leaves(&accounts, &oracle_contract).len(), 60);

    withdraw(
        &accounts,
        &mut oracle_contract,
        &make_send(&key_1, 50 * SLOT, 0),
    )
    .unwrap();
    assert_eq!(
        slots_with_leaves(&accounts, &oracle_contract),
        (0..10).collect::<Vec<_>>()
    );
    assert_eq!(
        oracle_contract.max_withdrawal(),
        Coin::from_u64_unchecked(10 * SLOT)
    );

    withdraw(
        &accounts,
        &mut oracle_contract,
        &make_send(&key_1, 10 * SLOT, 0),
    )
    .unwrap();
    assert!(oracle_contract.can_be_pruned());
    assert_eq!(
        slots_with_leaves(&accounts, &oracle_contract),
        Vec::<u16>::new()
    );
}

/// A withdrawal carries no fee, and only the owner withdraws.
#[test]
fn it_rejects_a_fee_or_another_signer() {
    let (accounts, mut oracle_contract, key_1, key_2) = init_tree();
    write_values(&accounts, &mut oracle_contract, &key_1, 2);
    let ring_before = ring(&accounts, &oracle_contract);

    for (signer, value, fee, error) in [
        (&key_1, DEPOSIT - 1, 1, AccountError::InvalidForSender),
        (&key_1, SLOT, 1, AccountError::InvalidForSender),
        (&key_2, DEPOSIT, 0, AccountError::InvalidSignature),
    ] {
        assert_eq!(
            withdraw(
                &accounts,
                &mut oracle_contract,
                &make_send(signer, value, fee)
            ),
            Err(error),
            "value {value}, fee {fee}"
        );
        assert_eq!(oracle_contract.balance, Coin::from_u64_unchecked(DEPOSIT));
        assert_eq!(ring(&accounts, &oracle_contract), ring_before);
    }
}

/// A withdrawal has no fee, so a failed one changes nothing; one with a fee is invalid.
#[test]
fn a_failed_withdrawal_changes_nothing() {
    let (accounts, mut oracle_contract, key_1, key_2) = init_tree();
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    let receipt = accounts
        .test_commit_failed_transaction(
            &mut oracle_contract,
            &make_send(&key_1, DEPOSIT, 0),
            &block_state,
            &mut TransactionLog::empty(),
            true,
        )
        .expect("a failed withdrawal is fine");
    assert_eq!(receipt, None);
    assert_eq!(oracle_contract.balance, Coin::from_u64_unchecked(DEPOSIT));

    for (signer, fee, error) in [
        (&key_1, 1, AccountError::InvalidForSender),
        (&key_2, 0, AccountError::InvalidSignature),
    ] {
        let result = accounts.test_commit_failed_transaction(
            &mut oracle_contract,
            &make_send(signer, DEPOSIT - fee, fee),
            &block_state,
            &mut TransactionLog::empty(),
            true,
        );
        assert_eq!(result, Err(error), "fee {fee}");
        assert_eq!(oracle_contract.balance, Coin::from_u64_unchecked(DEPOSIT));
    }
}

/// The mempool admits withdrawals as the chain applies them, each from what the pending ones
/// before it leave, so each deletes at most its share of slots.
#[test]
fn the_mempool_reserves_withdrawals_step_by_step() {
    let (accounts, mut oracle_contract, key_1, key_2) = init_oracle(60);
    write_values(&accounts, &mut oracle_contract, &key_1, 60);
    let db_txn = accounts.env().read_transaction();
    let sender_address = Address([1u8; 20]);
    let data_store = accounts.data_store(&sender_address);
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let reserve = |tx: &Transaction, reserved_balance: &mut ReservedBalance| {
        oracle_contract.reserve_balance(
            tx,
            reserved_balance,
            &block_state,
            data_store.read(&db_txn),
        )
    };

    let mut reserved_balance = ReservedBalance::new(sender_address.clone());
    for (tx, error) in [
        (
            make_send(&key_1, 60 * SLOT, 0),
            AccountError::InvalidForSender,
        ),
        (make_send(&key_2, SLOT, 0), AccountError::InvalidSignature),
    ] {
        assert_eq!(reserve(&tx, &mut reserved_balance), Err(error));
        assert_eq!(reserved_balance.balance(), Coin::ZERO);
    }

    let first = make_send(&key_1, 50 * SLOT, 0);
    reserve(&first, &mut reserved_balance).expect("the first step deletes 50 slots");
    let second = make_send(&key_1, 10 * SLOT, 0);
    reserve(&second, &mut reserved_balance).expect("the second deletes the last 10");
    assert_eq!(
        reserved_balance.balance(),
        Coin::from_u64_unchecked(60 * SLOT)
    );
    assert!(reserve(&make_send(&key_1, 1, 0), &mut reserved_balance).is_err());

    oracle_contract
        .release_balance(&first, &mut reserved_balance, data_store.read(&db_txn))
        .unwrap();
    assert_eq!(
        reserved_balance.balance(),
        Coin::from_u64_unchecked(10 * SLOT)
    );
}

/// Only the last withdrawal reaches zero balance, and the slots are gone by then: the oracle is pruned to
/// a receipt of its account fields, and restored from it.
#[test]
fn an_oracle_is_pruned_at_zero_balance_to_its_account_fields() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();
    assert!(!oracle_contract.can_be_pruned());
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    apply_update(
        &accounts,
        &mut oracle_contract,
        &key_1,
        vec![make_hash(1)],
        &block_state,
    );
    assert!(!oracle_contract.can_be_pruned());

    accounts
        .test_commit_outgoing_transaction(
            &mut oracle_contract,
            &make_send(&key_1, DEPOSIT, 0),
            &block_state,
            &mut TransactionLog::empty(),
            true,
        )
        .unwrap();
    assert!(oracle_contract.can_be_pruned());

    let db_txn = accounts.env().read_transaction();
    let data_store = accounts.data_store(&Address([1u8; 20]));
    let receipt = oracle_contract
        .clone()
        .prune(data_store.read(&db_txn))
        .expect("a pruned oracle leaves a receipt");
    drop(db_txn);
    assert!(
        receipt.serialize_to_vec().len() < 64,
        "the receipt holds the account fields, not the ring"
    );

    let mut db_txn = accounts.env().write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
    let restored = OracleContract::restore(
        AccountType::Oracle,
        Some(&receipt),
        data_store.write(&mut txn),
    )
    .unwrap();
    assert_eq!(restored, Account::Oracle(oracle_contract));
}

#[test]
fn it_does_not_support_regular_incoming_transactions() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    let mut tx = Transaction::new_basic(
        Address::from(&key_1.public),
        Address([1u8; 20]),
        1.try_into().unwrap(),
        1000.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    );
    tx.recipient_type = AccountType::Oracle;
    // Not a signaling transaction

    let mut tx_logger = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx,
        &block_state,
        &mut tx_logger,
        true,
    );

    assert_eq!(result, Err(AccountError::InvalidForRecipient));
    assert_eq!(tx_logger.logs.len(), 0);
}

#[test]
fn it_can_apply_and_revert_transaction() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // First, add some hashes
    let hashes = vec![make_hash(1), make_hash(2)];
    let tx = make_update_transaction(Address([1u8; 20]), &key_1, hashes.clone());

    let mut tx_logger = TransactionLog::empty();
    let _receipt = accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx,
            &block_state,
            &mut tx_logger,
            true,
        )
        .expect("Failed to update contract");

    let slots = ring(&accounts, &oracle_contract);
    assert_eq!(slots, expected_ring(10, &hashes));
    assert_eq!(
        chronological(&oracle_contract, &slots),
        first_writes(&hashes)
    );
}

#[test]
fn it_rejects_mixing_hash_types() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // First, add Blake2b hashes
    let blake2b_hashes = vec![make_hash_blake2b(1), make_hash_blake2b(2)];
    let tx1 = make_update_transaction(Address([1u8; 20]), &key_1, blake2b_hashes.clone());
    let mut tx_logger = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx1,
        &block_state,
        &mut tx_logger,
        true,
    );
    assert!(result.is_ok(), "Should accept Blake2b hashes");
    assert_eq!(
        chronological(&oracle_contract, &ring(&accounts, &oracle_contract)).len(),
        2
    );
    assert_eq!(oracle_contract.latest_index, Some(1));

    // Try to add Sha256 hashes - should fail
    let sha256_hashes = vec![make_hash_sha256(3)];
    let tx2 = make_update_transaction(Address([1u8; 20]), &key_1, sha256_hashes);
    let mut tx_logger2 = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx2,
        &block_state,
        &mut tx_logger2,
        true,
    );
    assert_eq!(
        result,
        Err(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        )),
        "Should reject Sha256 hashes when contract uses Blake2b"
    );
    assert_eq!(
        chronological(&oracle_contract, &ring(&accounts, &oracle_contract)).len(),
        2
    );

    // Try to add Sha512 hashes - should fail
    let sha512_hashes = vec![make_hash_sha512(4)];
    let tx3 = make_update_transaction(Address([1u8; 20]), &key_1, sha512_hashes);
    let mut tx_logger3 = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx3,
        &block_state,
        &mut tx_logger3,
        true,
    );
    assert_eq!(
        result,
        Err(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        )),
        "Should reject Sha512 hashes when contract uses Blake2b"
    );
    assert_eq!(
        chronological(&oracle_contract, &ring(&accounts, &oracle_contract)).len(),
        2
    );

    // Try to add Keccak256 hashes - should fail
    let keccak256_hashes = vec![make_hash_keccak256(5)];
    let tx4 = make_update_transaction(Address([1u8; 20]), &key_1, keccak256_hashes);
    let mut tx_logger4 = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx4,
        &block_state,
        &mut tx_logger4,
        true,
    );
    assert_eq!(
        result,
        Err(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        )),
        "Should reject Keccak256 hashes when contract uses Blake2b"
    );
    assert_eq!(
        chronological(&oracle_contract, &ring(&accounts, &oracle_contract)).len(),
        2
    );

    // Adding more Blake2b hashes should still work
    let more_blake2b_hashes = vec![make_hash_blake2b(6), make_hash_blake2b(7)];
    let tx5 = make_update_transaction(Address([1u8; 20]), &key_1, more_blake2b_hashes.clone());
    let mut tx_logger5 = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx5,
        &block_state,
        &mut tx_logger5,
        true,
    );
    assert!(result.is_ok(), "Should accept more Blake2b hashes");
    assert_eq!(
        chronological(&oracle_contract, &ring(&accounts, &oracle_contract)).len(),
        4
    );
}

#[test]
fn it_allows_different_hash_types_in_different_contracts() {
    let (accounts, mut oracle_contract1, key_1, _key_2) = init_tree();
    let mut rng = test_rng(true);
    let key_3 = KeyPair::generate(&mut rng);
    let oracle_contract2 = OracleContract {
        balance: Coin::from_u64_unchecked(DEPOSIT),
        owner: Address::from(&key_3.public),
        hash_count: 10,
        hash_algorithm: HashType::Sha256,
        latest_index: None,
    };

    let accounts2 = TestCommitRevert::with_initial_state(&[
        (
            Address::from(&key_3.public),
            Account::Basic(BasicAccount {
                balance: Coin::from_u64_unchecked(10000),
            }),
        ),
        (
            Address([2u8; 20]),
            Account::Oracle(oracle_contract2.clone()),
        ),
    ]);

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Contract 1 uses Blake2b
    let blake2b_hashes = vec![make_hash_blake2b(1)];
    let tx1 = make_update_transaction(Address([1u8; 20]), &key_1, blake2b_hashes);
    let mut tx_logger1 = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract1,
        &tx1,
        &block_state,
        &mut tx_logger1,
        true,
    );
    assert!(result.is_ok(), "Contract 1 should accept Blake2b hashes");

    // Contract 2 uses Sha256
    let mut oracle_contract2_mut = oracle_contract2;
    let sha256_hashes = vec![make_hash_sha256(1)];
    let tx2 = make_update_transaction(Address([2u8; 20]), &key_3, sha256_hashes);
    let mut tx_logger2 = TransactionLog::empty();
    let result = accounts2.test_commit_incoming_transaction(
        &mut oracle_contract2_mut,
        &tx2,
        &block_state,
        &mut tx_logger2,
        true,
    );
    assert!(result.is_ok(), "Contract 2 should accept Sha256 hashes");

    let entries1 = chronological(&oracle_contract1, &ring(&accounts, &oracle_contract1));
    let entries2 = chronological(
        &oracle_contract2_mut,
        &ring_at(&accounts2, &Address([2u8; 20]), &oracle_contract2_mut),
    );
    assert_eq!(entries1.len(), 1);
    assert_eq!(oracle_contract1.latest_index, Some(0));
    assert_eq!(entries2.len(), 1);
    assert_eq!(oracle_contract2_mut.latest_index, Some(0));
    match (&entries1[0], &entries2[0]) {
        (AnyHash::Blake2b(_), AnyHash::Sha256(_)) => {
            // Correct - different hash types in different contracts
        }
        _ => panic!("Contracts should have different hash types"),
    }
}

#[test]
fn it_handles_empty_hash_update_with_existing_hashes() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // First, add some hashes in the contract's algorithm, Blake2b
    let blake2b_hashes = vec![make_hash_blake2b(1), make_hash_blake2b(2)];
    let tx1 = make_update_transaction(Address([1u8; 20]), &key_1, blake2b_hashes.clone());
    let mut tx_logger1 = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx1,
        &block_state,
        &mut tx_logger1,
        true,
    );
    assert!(result.is_ok(), "Should accept Blake2b hashes");
    assert_eq!(
        chronological(&oracle_contract, &ring(&accounts, &oracle_contract)).len(),
        2
    );
    assert_eq!(oracle_contract.latest_index, Some(1));

    // Save the state before empty update
    let hashes_before = ring(&accounts, &oracle_contract);
    let latest_index_before = oracle_contract.latest_index;

    // Now try to update with an empty hash array
    // This should be allowed and should preserve the contract's hash type
    let empty_hashes: Vec<AnyHash> = vec![];
    let tx2 = make_update_transaction(Address([1u8; 20]), &key_1, empty_hashes);
    let mut tx_logger2 = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx2,
        &block_state,
        &mut tx_logger2,
        true,
    );
    assert!(result.is_ok(), "Should accept empty hash update");

    // Contract state should remain unchanged
    assert_eq!(ring(&accounts, &oracle_contract), hashes_before);
    assert_eq!(oracle_contract.latest_index, latest_index_before);

    // The contract still accepts its own algorithm after the empty update
    let new_blake2b_hashes = vec![make_hash_blake2b(3)];
    let tx3 = make_update_transaction(Address([1u8; 20]), &key_1, new_blake2b_hashes.clone());
    let mut tx_logger3 = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx3,
        &block_state,
        &mut tx_logger3,
        true,
    );
    assert!(
        result.is_ok(),
        "Should still accept Blake2b hashes after empty update"
    );
    assert_eq!(
        chronological(&oracle_contract, &ring(&accounts, &oracle_contract)).len(),
        3
    );
    assert_eq!(oracle_contract.latest_index, Some(2));

    // Try to add Sha256 - should fail (type mismatch)
    let sha256_hashes = vec![make_hash_sha256(4)];
    let tx4 = make_update_transaction(Address([1u8; 20]), &key_1, sha256_hashes);
    let mut tx_logger4 = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx4,
        &block_state,
        &mut tx_logger4,
        true,
    );
    assert_eq!(
        result,
        Err(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        )),
        "Should reject Sha256 hashes when contract uses Blake2b"
    );
}

/// An empty update changes nothing, logs nothing and has no receipt, and its revert likewise
/// changes and logs nothing: on an oracle never written to as on one holding hashes. The revert on
/// an oracle never written to used to log an update its commit never logged.
#[test]
fn an_empty_update_and_its_revert_change_nothing_and_log_nothing() {
    let (accounts, never_written, key_1, _key_2) = init_tree();
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let mut holding_hashes = never_written.clone();
    apply_update(
        &accounts,
        &mut holding_hashes,
        &key_1,
        vec![make_hash(1), make_hash(2)],
        &block_state,
    );
    let empty = make_update_transaction(Address([1u8; 20]), &key_1, vec![]);

    for (state, mut oracle) in [
        ("never written to", never_written),
        ("holding hashes", holding_hashes),
    ] {
        let before = oracle.clone();
        let mut db_txn = accounts.env().write_transaction();
        let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
        let data_store = accounts.data_store(&Address([1u8; 20]));

        let mut commit_log = TransactionLog::empty();
        let receipt = oracle
            .commit_incoming_transaction(
                &empty,
                &block_state,
                data_store.write(&mut txn),
                &mut commit_log,
            )
            .expect("an empty update commits");
        assert_eq!(receipt, None, "{state}: an empty update has no receipt");
        assert_eq!(
            commit_log.logs,
            vec![],
            "{state}: an empty update logs nothing"
        );
        assert_eq!(oracle, before, "{state}: an empty update changes nothing");

        let mut revert_log = TransactionLog::empty();
        oracle
            .revert_incoming_transaction(
                &empty,
                &block_state,
                receipt,
                data_store.write(&mut txn),
                &mut revert_log,
            )
            .expect("an empty update reverts");
        assert_eq!(revert_log.logs, vec![], "{state}: its revert logs nothing");
        assert_eq!(oracle, before, "{state}: its revert changes nothing");
    }
}

/// The algorithm is fixed at creation, so the first update cannot choose another one. Before,
/// an empty contract took the algorithm of whatever was written to it first, and a bridge created
/// against it had nothing to check its own hash function against.
#[test]
fn it_rejects_a_first_update_in_another_algorithm() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();
    assert_eq!(oracle_contract.hash_algorithm, HashType::Blake2b);
    assert_eq!(oracle_contract.latest_index, None);

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    for hashes in [
        vec![make_hash_sha256(1)],
        vec![make_hash_sha512(1)],
        vec![make_hash_keccak256(1)],
        // One foreign hash spoils the whole update.
        vec![make_hash_blake2b(1), make_hash_keccak256(2)],
    ] {
        let tx = make_update_transaction(Address([1u8; 20]), &key_1, hashes);
        let result = accounts.test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx,
            &block_state,
            &mut TransactionLog::empty(),
            true,
        );
        assert_eq!(
            result,
            Err(AccountError::InvalidTransaction(
                TransactionError::InvalidData
            )),
        );
        assert_eq!(ring(&accounts, &oracle_contract), zero_ring());
        assert_eq!(oracle_contract.latest_index, None);
    }

    // The first write in the declared algorithm builds the ring from that algorithm's zero hash.
    let tx = make_update_transaction(Address([1u8; 20]), &key_1, vec![make_hash_blake2b(1)]);
    accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx,
            &block_state,
            &mut TransactionLog::empty(),
            true,
        )
        .unwrap();
    assert_eq!(
        ring(&accounts, &oracle_contract),
        expected_ring(10, &[make_hash_blake2b(1)])
    );
}

/// Reverting an update of more hashes than were ever written cannot describe any commit, so it is
/// refused and the ring is left alone.
#[test]
fn it_rejects_reverting_more_hashes_than_were_written() {
    let (accounts, mut oracle_contract, key_1, _key_2) = init_tree();
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Put exactly one hash, so latest_index = 0.
    apply_update(
        &accounts,
        &mut oracle_contract,
        &key_1,
        vec![make_hash(1)],
        &block_state,
    );
    assert_eq!(oracle_contract.latest_index, Some(0));
    let before = ring(&accounts, &oracle_contract);

    let revert_tx = make_update_transaction(
        Address([1u8; 20]),
        &key_1,
        vec![make_hash(10), make_hash(11)],
    );
    assert_eq!(
        revert_with(&accounts, &mut oracle_contract, &revert_tx, None),
        Err(AccountError::InvalidReceipt)
    );

    assert_eq!(oracle_contract.latest_index, Some(0));
    assert_eq!(ring(&accounts, &oracle_contract), before);
}

#[test]
fn it_rejects_revert_owner_change_without_receipt() {
    let (accounts, mut oracle_contract, key_1, key_2) = init_tree();
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Commit owner change first.
    let tx =
        make_change_owner_transaction(Address([1u8; 20]), &key_1, Address::from(&key_2.public));
    let mut tx_logger = TransactionLog::empty();
    let receipt = accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &tx,
            &block_state,
            &mut tx_logger,
            true,
        )
        .expect("Failed to change owner");
    assert!(receipt.is_some());

    // Now try to revert without receipt: should be rejected.
    let mut db_txn = accounts.env().write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
    let data_store = accounts.data_store(&Address([1u8; 20]));
    let mut revert_logger = TransactionLog::empty();
    let result = oracle_contract.revert_incoming_transaction(
        &tx,
        &block_state,
        None,
        data_store.write(&mut txn),
        &mut revert_logger,
    );

    assert_eq!(result, Err(AccountError::InvalidReceipt));
    assert_eq!(oracle_contract.owner, Address::from(&key_2.public));
}

#[test]
fn it_rejects_revert_owner_change_with_invalid_receipt_serialization() {
    let (accounts, mut oracle_contract, key_1, key_2) = init_tree();
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Commit owner change.
    let owner_change_tx =
        make_change_owner_transaction(Address([1u8; 20]), &key_1, Address::from(&key_2.public));
    let mut owner_change_logger = TransactionLog::empty();
    let receipt = accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &owner_change_tx,
            &block_state,
            &mut owner_change_logger,
            true,
        )
        .expect("Failed to change owner");
    assert!(receipt.is_some());

    // Revert owner change with an invalidly encoded receipt.
    let mut db_txn = accounts.env().write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
    let data_store = accounts.data_store(&Address([1u8; 20]));
    let mut revert_logger = TransactionLog::empty();
    let result = oracle_contract.revert_incoming_transaction(
        &owner_change_tx,
        &block_state,
        Some(AccountReceipt(vec![0xff])),
        data_store.write(&mut txn),
        &mut revert_logger,
    );

    assert!(
        matches!(result, Err(AccountError::InvalidSerialization(_))),
        "Expected invalid serialization error, got: {result:?}"
    );
    assert_eq!(oracle_contract.owner, Address::from(&key_2.public));
}

// =====================================================================
// Update authenticity: only the owner may attest state hashes
// =====================================================================
//
// The owner signature on an `Update` is the oracle's entire authenticity boundary: every root
// the bridge later verifies burn proofs against enters the ring buffer through this one check
// (`proof.is_signed_by(&self.owner)` in `OracleContract::commit_incoming_transaction`). If it
// could be bypassed, anyone could attest an arbitrary Merkle root and drain the bridge up to its
// locked balance. Owner *changes* were already covered by
// `it_rejects_owner_change_with_invalid_signature`; these cover the update path itself.

/// A non-owner cannot attest state hashes: the existing ring buffer, its entries and
/// `latest_index` must all survive untouched, so they cannot overwrite or extend the slots the
/// bridge verifies against.
#[test]
fn it_rejects_update_from_non_owner_without_disturbing_existing_hashes() {
    let (accounts, mut oracle_contract, key_1, key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // A legitimate owner update first.
    let owner_hashes = vec![make_hash(1), make_hash(2), make_hash(3)];
    let owner_tx = make_update_transaction(Address([1u8; 20]), &key_1, owner_hashes.clone());
    accounts
        .test_commit_incoming_transaction(
            &mut oracle_contract,
            &owner_tx,
            &block_state,
            &mut TransactionLog::empty(),
            true,
        )
        .expect("owner update should succeed");

    let hashes_before = ring(&accounts, &oracle_contract);
    let latest_before = oracle_contract.latest_index;
    assert_eq!(latest_before, Some(2));

    // Now the attacker tries to append their own hashes.
    let attacker_tx = make_update_transaction(Address([1u8; 20]), &key_2, vec![make_hash(0xEE)]);

    let mut tx_logger = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &attacker_tx,
        &block_state,
        &mut tx_logger,
        true,
    );

    assert_eq!(result, Err(AccountError::InvalidSignature));
    assert_eq!(ring(&accounts, &oracle_contract), hashes_before);
    assert_eq!(oracle_contract.latest_index, latest_before);
    assert_eq!(
        chronological(&oracle_contract, &hashes_before),
        first_writes(&owner_hashes),
        "the attested entries must be exactly what the owner attested"
    );
    assert!(tx_logger.logs.is_empty());
}

/// An update carrying no signature at all (the default, all-zero proof) is rejected. Without this
/// check the update path would be permissionless.
#[test]
fn it_rejects_unsigned_update() {
    let (accounts, mut oracle_contract, _key_1, _key_2) = init_tree();

    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let contract_address = Address([1u8; 20]);

    // Built exactly like `make_update_transaction`, but the default proof is left in place.
    let update_data = IncomingOracleTransactionData::Update {
        hashes: vec![make_hash(1)],
        proof: SignatureProof::default(),
    };
    let tx = Transaction::new_signaling(
        contract_address.clone(),
        AccountType::Oracle,
        contract_address,
        AccountType::Oracle,
        Coin::ZERO,
        update_data.serialize_to_vec(),
        0,
        NetworkId::UnitAlbatross,
    );

    let mut tx_logger = TransactionLog::empty();
    let result = accounts.test_commit_incoming_transaction(
        &mut oracle_contract,
        &tx,
        &block_state,
        &mut tx_logger,
        true,
    );

    assert_eq!(result, Err(AccountError::InvalidSignature));
    assert_eq!(oracle_contract.latest_index, None);
    assert!(
        slots_with_leaves(&accounts, &oracle_contract).is_empty(),
        "a rejected update must not write any slot"
    );
    assert!(tx_logger.logs.is_empty(), "no log for a rejected update");
}

// Signature *integrity* for updates (a valid owner signature lifted onto different hashes) is
// enforced one layer up, in `OracleContractVerifier::verify_incoming_transaction`: the account
// layer's `is_signed_by` only checks that the proof's public key derives to the owner address.
// That half is covered by `oracle_update_rejects_signature_over_different_hashes` in
// `primitives/transaction/tests/bridge_oracle_contract_verify.rs`.

// =====================================================================
// Append-only history
// =====================================================================
//
// A compromised oracle owner can attest anything they like *next*, but they must not be able to
// change what they already attested: a burn proof verified against index `i` yesterday must still
// verify against it today, extended by the values written to its slot since, or a release that
// consensus already accepted could be retroactively invalidated. The ring-buffer tests imply this;
// these assert it directly.
//
// Three properties together make an in-place rewrite impossible: the update payload carries only
// hashes and no index, `latest_index` only ever moves forward, and each write replaces its slot
// with `H(slot || attested_root)`, so a slot's value commits to every value ever written to it.

/// Applies an owner-signed update and leaves the contract in the committed state.
fn apply_update(
    accounts: &TestCommitRevert,
    oracle: &mut OracleContract,
    owner: &KeyPair,
    hashes: Vec<AnyHash>,
    block_state: &BlockState,
) {
    accounts
        .test_commit_incoming_transaction(
            oracle,
            &make_update_transaction(Address([1u8; 20]), owner, hashes),
            block_state,
            &mut TransactionLog::empty(),
            true,
        )
        .expect("owner update should commit");
}

#[test]
fn oracle_updates_are_append_only_and_never_rewrite_a_retained_index() {
    let (accounts, mut oracle, key_1, _key_2) = init_tree();
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Six entries into a ten-slot ring: indices 0..=5, no slot written twice yet.
    let first: Vec<AnyHash> = (1..=6).map(make_hash).collect();
    apply_update(&accounts, &mut oracle, &key_1, first.clone(), &block_state);
    assert_eq!(oracle.latest_index, Some(5));

    let before: Vec<AnyHash> = (0..=5)
        .map(|i| entry_at(&accounts, &oracle, i).unwrap())
        .collect();

    // Six more. The ring now holds twelve writes in ten slots, so slots 0 and 1 are written again.
    let second: Vec<AnyHash> = (7..=12).map(make_hash).collect();
    apply_update(&accounts, &mut oracle, &key_1, second.clone(), &block_state);

    assert_eq!(
        oracle.latest_index,
        Some(11),
        "the index must only ever move forward"
    );
    assert_eq!(oracle.earliest_index(), Some(2));

    // Everything inside the window still holds exactly the value it was written with. The owner's
    // second update could not touch them.
    for index in 2..=5u64 {
        assert_eq!(
            entry_at(&accounts, &oracle, index),
            Some(before[index as usize].clone()),
            "index {index} was rewritten by a later update"
        );
    }

    // Indices 0 and 1 are older than the window but still name their slots. The slots were not
    // replaced with unrelated content: each now holds a node over the entry written at the old index
    // and the value written at index 10 or 11, so a proof for the old index extends by one node.
    for index in [0u64, 1] {
        assert_eq!(
            entry_at(&accounts, &oracle, index),
            Some(before[index as usize].digest(&second[index as usize + 4])),
            "index {index} must resolve to its slot, folded onto the entry written at it"
        );
        assert_eq!(
            entry_at(&accounts, &oracle, index),
            entry_at(&accounts, &oracle, index + 10),
            "index {index} and index {} share a slot",
            index + 10
        );
    }

    // The appended entries in slots never written before fold onto the zero hash.
    for (offset, attested) in second[..4].iter().enumerate() {
        assert_eq!(
            entry_at(&accounts, &oracle, 6 + offset as u64),
            Some(attested.zero_of_same_type().digest(attested)),
            "entry {} is not the fold of its slot's zero hash and the attested root",
            6 + offset
        );
    }

    // An index not written yet does not resolve.
    assert_eq!(entry_at(&accounts, &oracle, 12), None);
}

/// Re-attesting a root the oracle already holds appends a new entry rather than replacing the old
/// one — the update payload has no index to target. The new entry lands in the next slot, and when a
/// later write brings the same root back to the first slot, the slot records it as a second write
/// instead of staying unchanged.
#[test]
fn re_attesting_the_same_root_appends_instead_of_replacing() {
    let (accounts, mut oracle, key_1, _key_2) = init_tree();
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let root = make_hash(7);

    apply_update(
        &accounts,
        &mut oracle,
        &key_1,
        vec![root.clone()],
        &block_state,
    );
    let first_entry = entry_at(&accounts, &oracle, 0).unwrap();
    assert_eq!(first_entry, root.zero_of_same_type().digest(&root));

    apply_update(
        &accounts,
        &mut oracle,
        &key_1,
        vec![root.clone()],
        &block_state,
    );

    assert_eq!(oracle.latest_index, Some(1), "the update appended");
    let slots = ring(&accounts, &oracle);
    assert_eq!(slots[0], first_entry, "the original entry is untouched",);
    assert_eq!(
        slots[1], first_entry,
        "the same root folded onto a fresh slot gives the same entry, in a different slot",
    );

    // Indices 2..=9 fill the rest of the ring; index 10 writes the same root to slot 0 again.
    let filler: Vec<AnyHash> = (20..28).map(make_hash).collect();
    apply_update(&accounts, &mut oracle, &key_1, filler, &block_state);
    apply_update(
        &accounts,
        &mut oracle,
        &key_1,
        vec![root.clone()],
        &block_state,
    );
    assert_eq!(oracle.latest_index, Some(10));
    let slots = ring(&accounts, &oracle);
    assert_eq!(slots[0], first_entry.digest(&root));
    assert_ne!(
        slots[0], first_entry,
        "a second write of the same root still changes its slot",
    );
}

/// Every update is reverted exactly, across several wraps and with every update size from one to
/// `hash_count`: each update is committed, reverted and re-applied by the test harness, and then
/// all of them are reverted again in reverse order with the receipts they produced, passing back
/// through every intermediate ring down to the fresh, empty contract.
#[test]
fn every_update_reverts_exactly_across_wraps() {
    let (accounts, mut oracle, key_1, _key_2) = init_tree();
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let fresh = oracle.clone();

    let mut written: Vec<AnyHash> = Vec::new();
    let mut history = Vec::new();
    for (round, size) in [1usize, 10, 3, 9, 10, 7, 2, 10, 5, 1]
        .into_iter()
        .enumerate()
    {
        let hashes: Vec<AnyHash> = (0..size)
            .map(|i| make_hash((round * 10 + i) as u8))
            .collect();
        let before = (oracle.clone(), ring(&accounts, &oracle));
        let (tx, receipt) = commit_update_returning_receipt(
            &accounts,
            &mut oracle,
            &key_1,
            hashes.clone(),
            &block_state,
        );

        written.extend(hashes);
        assert_eq!(oracle.latest_index, Some(written.len() as u64 - 1));
        assert_eq!(ring(&accounts, &oracle), expected_ring(10, &written));
        assert_eq!(
            receipt.is_some(),
            written.len() > 10,
            "an update gets a receipt exactly when it overwrites a slot"
        );
        history.push((before, tx, receipt));
    }

    for ((before, ring_before), tx, receipt) in history.into_iter().rev() {
        assert_eq!(revert_with(&accounts, &mut oracle, &tx, receipt), Ok(()));
        assert_eq!(oracle, before);
        assert_eq!(ring(&accounts, &oracle), ring_before);
    }
    assert_eq!(oracle, fresh);
    assert!(slots_with_leaves(&accounts, &oracle).is_empty());
}

// =====================================================================
// Revert receipts for overwriting updates
// =====================================================================
//
// An update that wraps the ring buffer folds new values into slots that already hold entries, so
// reverting it needs the receipt to put the overwritten entries back. Getting that wrong is a
// consensus fault rather than a lost transfer: two nodes replaying the same blocks would reach
// different accounts-tree roots. Owner changes already had receipt-rejection tests; these cover
// the update receipt.

/// Commits an update and hands back the receipt it produced.
fn commit_update_returning_receipt(
    accounts: &TestCommitRevert,
    oracle: &mut OracleContract,
    owner: &KeyPair,
    hashes: Vec<AnyHash>,
    block_state: &BlockState,
) -> (Transaction, Option<AccountReceipt>) {
    let tx = make_update_transaction(Address([1u8; 20]), owner, hashes);
    let receipt = accounts
        .test_commit_incoming_transaction(
            oracle,
            &tx,
            block_state,
            &mut TransactionLog::empty(),
            true,
        )
        .expect("owner update should commit");
    (tx, receipt)
}

/// Fills the ten-slot ring and then writes `follow_up` more hashes, every one of which overwrites a
/// slot.
/// Returns the environment, the contract, the evicting transaction and its receipt.
fn evicting_update(
    follow_up: &[u8],
) -> (
    TestCommitRevert,
    OracleContract,
    Transaction,
    Option<AccountReceipt>,
) {
    let (accounts, mut oracle, key_1, _key_2) = init_tree();
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());

    // Ten hashes fill indices 0..=9 without evicting anything.
    let initial: Vec<AnyHash> = (1..=10).map(make_hash).collect();
    apply_update(&accounts, &mut oracle, &key_1, initial, &block_state);
    assert_eq!(oracle.latest_index, Some(9));

    let hashes: Vec<AnyHash> = follow_up.iter().copied().map(make_hash).collect();
    let (tx, receipt) =
        commit_update_returning_receipt(&accounts, &mut oracle, &key_1, hashes, &block_state);
    assert!(
        receipt.is_some(),
        "an update that overwrites must produce a receipt"
    );
    (accounts, oracle, tx, receipt)
}

fn revert_with(
    accounts: &TestCommitRevert,
    oracle: &mut OracleContract,
    tx: &Transaction,
    receipt: Option<AccountReceipt>,
) -> Result<(), AccountError> {
    let block_state = BlockState::new(1, 1, Policy::max_supported_version());
    let mut db_txn = accounts.env().write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut db_txn).into();
    let data_store = accounts.data_store(&Address([1u8; 20]));
    let result = oracle.revert_incoming_transaction(
        tx,
        &block_state,
        receipt,
        data_store.write(&mut txn),
        &mut TransactionLog::empty(),
    );
    // Keep the slots of a successful revert, for the caller to read.
    if result.is_ok() {
        db_txn.commit();
    }
    result
}

/// Without the receipt the overwritten entries are unrecoverable, since each slot now holds a hash
/// over them, so the revert must refuse rather than leave the ring holding the newer values.
#[test]
fn it_rejects_revert_of_an_evicting_update_without_receipt() {
    let (accounts, mut oracle, tx, receipt) = evicting_update(&[11, 12, 13]);
    let before = oracle.clone();
    let ring_before = ring(&accounts, &oracle);

    assert_eq!(
        revert_with(&accounts, &mut oracle, &tx, None),
        Err(AccountError::InvalidReceipt),
    );
    assert_eq!(oracle, before, "a refused revert must not touch the ring");
    assert_eq!(ring(&accounts, &oracle), ring_before);

    // The genuine receipt does revert it, so the refusal above is about the missing receipt.
    assert_eq!(revert_with(&accounts, &mut oracle, &tx, receipt), Ok(()));
    assert_eq!(oracle.latest_index, Some(9));
    assert_eq!(
        ring(&accounts, &oracle),
        expected_ring(10, &(1..=10).map(make_hash).collect::<Vec<_>>()),
        "the pre-update ring is restored exactly",
    );
}

/// A receipt that decodes but carries the wrong number of overwritten hashes must be refused: the
/// count is what ties the receipt to the update being reverted, and restoring a different number
/// of slots would leave the ring in a state no commit ever produced.
#[test]
fn it_rejects_revert_of_an_evicting_update_whose_receipt_has_the_wrong_length() {
    let (accounts, mut oracle, tx, _receipt) = evicting_update(&[11, 12, 13]);
    let before = oracle.clone();

    // A genuine receipt from a *different* update, which overwrote two hashes rather than three.
    let (_other_accounts, _other_oracle, _other_tx, shorter) = evicting_update(&[11, 12]);

    let ring_before = ring(&accounts, &oracle);
    assert_eq!(
        revert_with(&accounts, &mut oracle, &tx, shorter),
        Err(AccountError::InvalidReceipt),
    );
    assert_eq!(oracle, before);
    assert_eq!(ring(&accounts, &oracle), ring_before);
}
