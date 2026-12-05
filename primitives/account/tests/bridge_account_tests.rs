use nimiq_account::{
    Account, AccountsError, BasicAccount, BlockLogger, BlockState, BridgeContract, BurnProofError,
    OperationReceipt, OracleContract, Receipts, ReservedBalance, RevertInfo, TransactionLog,
};
use nimiq_database::traits::{Database, WriteTransaction};
use nimiq_hash::{Blake2bHash, Blake2bHasher, HashOutput, Hasher, Sha256Hash};
use nimiq_keys::{Address, KeyPair, PrivateKey};
use nimiq_primitives::{
    account::{AccountError, AccountType},
    coin::Coin,
    networks::NetworkId,
    policy::Policy,
    transaction::TransactionError,
};
use nimiq_serde::Serialize;
use nimiq_test_log::test;
use nimiq_test_utils::{accounts_revert::TestCommitRevert, bridge::put_oracle_slots};
use nimiq_transaction::{
    account::{
        bridge_contract::OutgoingBridgeTransactionData,
        htlc_contract::{AnyHash, AnyHash32, HashType},
        oracle_contract::{
            CreationTransactionData as OracleCreationData, IncomingOracleTransactionData,
        },
    },
    bridge_contract::{
        AddressFormat, AnyMerkleProof, ChainConfig, CreationTransactionData as BridgeCreationData,
        Endianness, OutgoingTransaction, ValidationOp, ValidationProgram,
    },
    SignatureProof, Transaction,
};
use nimiq_utils::{key_rng::SecureGenerate, merkle::MerklePath};

// =====================================================================
// Shared constants and helpers
// =====================================================================

const SOURCE_CHAIN_ID: u32 = 1;
const RELEASE_AMOUNT: u64 = 500;
const BURN_BLOCK_HEIGHT: u32 = 42;
const BRIDGE_DEPOSIT: u64 = 10_000;
/// The contract on the source chain whose records the bridge releases.
const SOURCE_CONTRACT: [u8; 20] = [0x5Cu8; 20];

/// The key of `nimiq_target()`. Only the target can sign its releases.
fn target_key() -> KeyPair {
    KeyPair::from(PrivateKey::from([0xAAu8; 32]))
}

fn nimiq_target() -> Address {
    Address::from(&target_key().public)
}

fn oracle_addr() -> Address {
    Address::from([0x0Eu8; 20])
}

fn bridge_addr() -> Address {
    Address::from([0x0Bu8; 20])
}

fn chain_config() -> ChainConfig {
    ChainConfig {
        chain_id: SOURCE_CHAIN_ID,
        hash_function: AnyHash::Blake2b(AnyHash32::default()),
        address_format: AddressFormat::Nimiq,
        endianness: Endianness::LittleEndian,
        block_time: std::time::Duration::from_secs(60),
        validation_program: standard_program(),
        max_proof_depth: 64,
        source_contract: SOURCE_CONTRACT.to_vec(),
    }
}

/// ValidationProgram that reads all required fields from burn_data:
///   [0..20]  target_address  [20..28] amount  [28..36] nonce
///   [36..40] burn_block_height  [40..44] target_chain_id
///   [44..64] source_contract  [64..84] bridge_address
fn standard_program() -> ValidationProgram {
    ValidationProgram::new(vec![
        ValidationOp::PushConst(0),
        ValidationOp::LoadAddress,
        ValidationOp::Store("target_address".to_string()),
        ValidationOp::PushConst(20),
        ValidationOp::LoadU64(Endianness::LittleEndian),
        ValidationOp::Store("amount".to_string()),
        ValidationOp::PushConst(28),
        ValidationOp::LoadU64(Endianness::LittleEndian),
        ValidationOp::Store("target_nonce".to_string()),
        ValidationOp::PushConst(36),
        ValidationOp::LoadU32(Endianness::LittleEndian),
        ValidationOp::Store("burn_block_height".to_string()),
        ValidationOp::PushConst(40),
        ValidationOp::LoadU32(Endianness::LittleEndian),
        ValidationOp::Store("target_chain_id".to_string()),
        ValidationOp::PushConst(44),
        ValidationOp::LoadAddress,
        ValidationOp::Store("source_contract".to_string()),
        ValidationOp::PushConst(64),
        ValidationOp::LoadAddress,
        ValidationOp::Store("bridge_address".to_string()),
    ])
}

/// A burn record from `SOURCE_CONTRACT`, releasable by the bridge at `bridge_addr()`.
fn make_burn_data(target: &Address, amount: u64, nonce: u64, chain_id: u32) -> Vec<u8> {
    let mut d = Vec::with_capacity(84);
    d.extend_from_slice(target.as_bytes());
    d.extend_from_slice(&amount.to_le_bytes());
    d.extend_from_slice(&nonce.to_le_bytes());
    d.extend_from_slice(&BURN_BLOCK_HEIGHT.to_le_bytes());
    d.extend_from_slice(&chain_id.to_le_bytes());
    d.extend_from_slice(&SOURCE_CONTRACT);
    d.extend_from_slice(bridge_addr().as_bytes());
    d
}

fn blake2b(data: &[u8]) -> AnyHash {
    let h = Blake2bHasher::default().digest(data);
    AnyHash::Blake2b(AnyHash32::from(<[u8; 32]>::try_from(h.as_bytes()).unwrap()))
}

/// The record-tree leaf of a burn record, `blake2b(blake2b(record))`.
fn record_leaf(record: &[u8]) -> AnyHash {
    blake2b(blake2b(record).as_bytes())
}

/// A Blake2b Merkle path from `(sibling, sibling_is_left)` nodes, leaf first.
fn blake2b_path(nodes: &[(&AnyHash, bool)]) -> MerklePath<Blake2bHash> {
    let (siblings, left) = nodes
        .iter()
        .map(|(hash, left)| {
            let bytes = <[u8; 32]>::try_from(hash.as_bytes()).unwrap();
            (Blake2bHash::from(bytes), *left)
        })
        .unzip();
    MerklePath::from_sibling_hashes(siblings, left)
}

/// The proof of a single-leaf tree whose root was written once, to a slot used for the first time:
/// its only node is the slot's previous value, the zero hash, on the left.
fn first_write_path() -> MerklePath<Blake2bHash> {
    MerklePath::from_sibling_hashes(vec![Blake2bHash::default()], vec![true])
}

/// Build an oracle whose first state-hash is derived from `burn_data`; its slots are
/// `single_state_slots(burn_data)`.
fn make_single_state_oracle(_burn_data: &[u8]) -> OracleContract {
    OracleContract {
        owner: Address::from([0x01u8; 20]),
        balance: Coin::from_u64_unchecked(10 * Policy::ORACLE_SLOT_DEPOSIT),
        hash_count: 10,
        hash_algorithm: HashType::Blake2b,
        latest_index: Some(0),
    }
}

/// The slots of `make_single_state_oracle(burn_data)`: slot 0 = zero.digest(Blake2b(burn_data)).
fn single_state_slots(burn_data: &[u8]) -> Vec<AnyHash> {
    let leaf = record_leaf(burn_data);
    vec![leaf.zero_of_same_type().digest(&leaf)]
}

/// Build a signed outgoing bridge transaction.
fn make_outgoing_tx(
    bridge: &Address,
    target: &Address,
    amount: u64,
    burn_data: Vec<u8>,
    oracle_state_index: u64,
    owner: &KeyPair,
) -> Transaction {
    make_outgoing_tx_with_fee(
        bridge,
        target,
        amount,
        Coin::ZERO,
        burn_data,
        oracle_state_index,
        owner,
    )
}

/// Like `make_outgoing_tx`, with a fee. The fee comes out of the burned amount, so the release is
/// only valid if `value + fee` is the amount in `burn_data`.
fn make_outgoing_tx_with_fee(
    bridge: &Address,
    target: &Address,
    value: u64,
    fee: Coin,
    burn_data: Vec<u8>,
    oracle_state_index: u64,
    owner: &KeyPair,
) -> Transaction {
    make_outgoing_tx_with_path(
        bridge,
        target,
        value,
        fee,
        burn_data,
        first_write_path(),
        oracle_state_index,
        owner,
    )
}

/// Like `make_outgoing_tx_with_fee`, with the Merkle path through the record tree and the oracle
/// slot's buffer levels.
#[allow(clippy::too_many_arguments)]
fn make_outgoing_tx_with_path(
    bridge: &Address,
    target: &Address,
    value: u64,
    fee: Coin,
    burn_data: Vec<u8>,
    path: MerklePath<Blake2bHash>,
    oracle_state_index: u64,
    owner: &KeyPair,
) -> Transaction {
    let outgoing = OutgoingTransaction {
        burn_transaction_data: burn_data,
        merkle_proof: AnyMerkleProof::Blake2bPath(path),
        oracle_state_index,
    };
    let mut bridge_data = OutgoingBridgeTransactionData {
        burn_proof: outgoing,
        proof: SignatureProof::default(),
    };
    let mut tx = Transaction::new_extended(
        bridge.clone(),
        AccountType::Bridge,
        bridge_data.serialize_to_vec(),
        target.clone(),
        AccountType::Basic,
        vec![],
        Coin::from_u64_unchecked(value),
        fee,
        1,
        NetworkId::UnitAlbatross,
    );
    let sig = owner.sign(&tx.serialize_content());
    bridge_data.set_signature(SignatureProof::from_ed25519(owner.public.clone(), sig));
    tx.sender_data = bridge_data.serialize_to_vec();
    tx
}

fn commit_block(test: &TestCommitRevert, txs: &[Transaction], bs: &BlockState) -> Receipts {
    let env = test.env();
    let mut raw = env.write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut raw).into();
    let r = test
        .commit(&mut txn, txs, &[], bs, &mut BlockLogger::empty())
        .unwrap();
    raw.commit();
    r
}

fn revert_block(test: &TestCommitRevert, txs: &[Transaction], r: Receipts, bs: &BlockState) {
    let env = test.env();
    let mut raw = env.write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut raw).into();
    test.revert(
        &mut txn,
        txs,
        &[],
        bs,
        RevertInfo::Receipts(r),
        &mut BlockLogger::empty_reverted(),
    )
    .unwrap();
    raw.commit();
}

/// Commits `txs` in a block that a failing release makes invalid, and returns why the release
/// fails. A release is never committed as failed, so the bridge is never debited for one.
fn rejected_block(test: &TestCommitRevert, txs: &[Transaction], bs: &BlockState) -> AccountError {
    match try_commit_block(test, txs, bs) {
        Err(AccountsError::InvalidTransaction(error, tx)) => {
            assert_eq!(
                tx.sender_type,
                AccountType::Bridge,
                "the block must be invalid because of a release"
            );
            error
        }
        other => panic!("a block containing a failing release must be invalid, got {other:?}"),
    }
}

/// Like `rejected_block`, but also returns the bridge and the last nonce it released to `target`.
///
/// Both are read inside the block's write transaction, right after the commit fails and before the
/// transaction is dropped. Once dropped, the store is back to its state before the block, so a
/// read then would pass even if the failing release had written something. A read inside the
/// transaction sees anything the release wrote, so callers can assert that it wrote nothing.
fn rejected_block_state(
    test: &TestCommitRevert,
    txs: &[Transaction],
    bs: &BlockState,
    target: &Address,
) -> (AccountError, BridgeContract, u64) {
    let env = test.env();
    let mut raw = env.write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut raw).into();
    let error = match test.commit(&mut txn, txs, &[], bs, &mut BlockLogger::empty()) {
        Err(AccountsError::InvalidTransaction(error, tx)) => {
            assert_eq!(
                tx.sender_type,
                AccountType::Bridge,
                "the block must be invalid because of a release"
            );
            error
        }
        other => panic!("a block containing a failing release must be invalid, got {other:?}"),
    };

    let bridge = match test.get_complete(&bridge_addr(), Some(&txn)) {
        Account::Bridge(bridge) => bridge,
        other => panic!("the bridge must stay a bridge, found {other:?}"),
    };
    let nonce = bridge
        .get_nonce(&test.data_store(&bridge_addr()).read(&txn), target)
        .expect("the accounts tree is complete");
    (error, bridge, nonce)
}

// =====================================================================
// Bridge: create_new_contract
// =====================================================================

/// Success path: oracle present in trie with matching hash type.
#[test]
fn bridge_create_success_with_matching_oracle() {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let oracle = make_single_state_oracle(&burn_data);

    let test = TestCommitRevert::with_initial_state(&[(oracle_addr(), Account::Oracle(oracle))]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));

    let creation_data = BridgeCreationData {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
    };
    let tx = Transaction::new_contract_creation(
        Address::from(&owner.public),
        AccountType::Basic,
        vec![],
        AccountType::Bridge,
        creation_data.serialize_to_vec(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );

    let mut logger = TransactionLog::empty();
    let account = test
        .test_create_new_contract::<BridgeContract>(
            &tx,
            Coin::ZERO,
            &BlockState::new(1, 1, Policy::max_supported_version()),
            &mut logger,
            false,
        )
        .expect("creation should succeed");

    let bridge = match account {
        Account::Bridge(b) => b,
        _ => panic!("wrong account type"),
    };
    assert_eq!(bridge.owner, Address::from(&owner.public));
    assert_eq!(bridge.oracle_address, oracle_addr());
    assert_eq!(bridge.source_chain_id, SOURCE_CHAIN_ID);
    assert_eq!(bridge.balance, Coin::from_u64_unchecked(BRIDGE_DEPOSIT));
    assert_eq!(bridge.transaction_count, 0);
}

/// Oracle address doesn't exist in trie → creation rejected.
#[test]
fn bridge_create_rejects_when_oracle_missing() {
    let owner = KeyPair::generate_default_csprng();

    // No oracle in initial state
    let test = TestCommitRevert::with_initial_state(&[]);

    let creation_data = BridgeCreationData {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
    };
    let tx = Transaction::new_contract_creation(
        Address::from(&owner.public),
        AccountType::Basic,
        vec![],
        AccountType::Bridge,
        creation_data.serialize_to_vec(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );

    let result = test.test_create_new_contract::<BridgeContract>(
        &tx,
        Coin::ZERO,
        &BlockState::new(1, 1, Policy::max_supported_version()),
        &mut TransactionLog::empty(),
        false,
    );
    assert!(result.is_err(), "creation must fail when oracle is absent");
}

/// Oracle address points to a basic account, not an oracle contract → rejected.
#[test]
fn bridge_create_rejects_when_oracle_addr_is_not_oracle_contract() {
    let owner = KeyPair::generate_default_csprng();

    // Put a basic account at the oracle address
    let test = TestCommitRevert::with_initial_state(&[(
        oracle_addr(),
        Account::Basic(BasicAccount {
            balance: Coin::from_u64_unchecked(1_000),
        }),
    )]);

    let creation_data = BridgeCreationData {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
    };
    let tx = Transaction::new_contract_creation(
        Address::from(&owner.public),
        AccountType::Basic,
        vec![],
        AccountType::Bridge,
        creation_data.serialize_to_vec(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );

    let result = test.test_create_new_contract::<BridgeContract>(
        &tx,
        Coin::ZERO,
        &BlockState::new(1, 1, Policy::max_supported_version()),
        &mut TransactionLog::empty(),
        false,
    );
    assert!(
        result.is_err(),
        "creation must fail when oracle addr is a basic account"
    );
}

/// Oracle exists but uses a different hash type than the bridge ChainConfig → rejected.
#[test]
fn bridge_create_rejects_hash_type_mismatch_with_oracle() {
    let owner = KeyPair::generate_default_csprng();

    // Oracle has a Keccak256 hash stored
    use nimiq_hash::Keccak256Hasher;
    let keccak_hash = {
        let h = Keccak256Hasher::default().digest(b"state");
        AnyHash::Keccak256(AnyHash32::from(<[u8; 32]>::try_from(h.as_bytes()).unwrap()))
    };
    let zero = keccak_hash.zero_of_same_type();
    let hash_count: u16 = 5;
    let oracle = OracleContract {
        owner: Address::from([0x01u8; 20]),
        balance: Coin::from_u64_unchecked(u64::from(hash_count) * Policy::ORACLE_SLOT_DEPOSIT),
        hash_count,
        hash_algorithm: HashType::Keccak256,
        latest_index: Some(0),
    };

    let test = TestCommitRevert::with_initial_state(&[(oracle_addr(), Account::Oracle(oracle))]);
    put_oracle_slots(&test, &oracle_addr(), &[zero.digest(&keccak_hash)]);

    // Bridge ChainConfig uses Blake2b — mismatch with oracle's Keccak256
    let creation_data = BridgeCreationData {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(), // Blake2b
    };
    let tx = Transaction::new_contract_creation(
        Address::from(&owner.public),
        AccountType::Basic,
        vec![],
        AccountType::Bridge,
        creation_data.serialize_to_vec(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );

    let result = test.test_create_new_contract::<BridgeContract>(
        &tx,
        Coin::ZERO,
        &BlockState::new(1, 1, Policy::max_supported_version()),
        &mut TransactionLog::empty(),
        false,
    );
    assert!(result.is_err(), "creation must fail when hash types differ");
}

/// An oracle that has never been written still has an algorithm, declared at its creation, and a
/// bridge whose hash function differs is rejected. Before, an empty oracle accepted any bridge and
/// took the algorithm of its first update, so a first update in another algorithm left the bridge
/// unable to release anything, permanently, since a bridge's oracle cannot be changed.
#[test]
fn bridge_create_checks_the_declared_algorithm_of_an_empty_oracle() {
    let owner = KeyPair::generate_default_csprng();

    for hash_algorithm in [
        HashType::Blake2b,
        HashType::Sha256,
        HashType::Sha512,
        HashType::Keccak256,
    ] {
        let oracle = OracleContract {
            owner: Address::from([0x01u8; 20]),
            balance: Coin::from_u64_unchecked(5 * Policy::ORACLE_SLOT_DEPOSIT),
            hash_count: 5,
            hash_algorithm,
            latest_index: None,
        };

        let test =
            TestCommitRevert::with_initial_state(&[(oracle_addr(), Account::Oracle(oracle))]);

        let creation_data = BridgeCreationData {
            owner: Address::from(&owner.public),
            oracle_address: oracle_addr(),
            source_chain_id: SOURCE_CHAIN_ID,
            chain_config: chain_config(), // Blake2b
        };
        let tx = Transaction::new_contract_creation(
            Address::from(&owner.public),
            AccountType::Basic,
            vec![],
            AccountType::Bridge,
            creation_data.serialize_to_vec(),
            Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
            Coin::ZERO,
            1,
            NetworkId::UnitAlbatross,
        );

        let result = test.test_create_new_contract::<BridgeContract>(
            &tx,
            Coin::ZERO,
            &BlockState::new(1, 1, Policy::max_supported_version()),
            &mut TransactionLog::empty(),
            false,
        );
        if hash_algorithm == HashType::Blake2b {
            assert!(
                result.is_ok(),
                "an empty Blake2b oracle must accept a Blake2b bridge, got {result:?}"
            );
        } else {
            assert_eq!(
                result.err(),
                Some(AccountError::InvalidTransaction(
                    TransactionError::InvalidData
                )),
                "an empty {} oracle must reject a Blake2b bridge",
                hash_algorithm.name()
            );
        }
    }
}

/// A release runs the validation program on its record with nothing expected of it, so `Assert`
/// and every `PushExpected*` operation fail on every record. A bridge running one could take locks
/// but never release them. Creation refuses each, both when the transaction is verified and when
/// the bridge would be created, while the same program without it creates the bridge.
#[test]
fn bridge_creation_rejects_a_program_that_needs_expected_values() {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let test = TestCommitRevert::with_initial_state(&[(
        oracle_addr(),
        Account::Oracle(make_single_state_oracle(&burn_data)),
    )]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    // The standard program followed by `op`.
    let creation = |op: Option<ValidationOp>| {
        let mut operations = standard_program().operations;
        operations.extend(op);
        bridge_creation_tx(&owner, operations)
    };
    let create = |tx: &Transaction| {
        test.test_create_new_contract::<BridgeContract>(
            tx,
            Coin::ZERO,
            &bs,
            &mut TransactionLog::empty(),
            false,
        )
    };

    let tx = creation(None);
    assert_eq!(
        tx.verify(NetworkId::UnitAlbatross, Policy::max_supported_version()),
        Ok(())
    );
    assert!(create(&tx).is_ok(), "the standard program creates a bridge");

    for op in [
        ValidationOp::PushExpectedAmount,
        ValidationOp::PushExpectedAddress,
        ValidationOp::PushExpectedNonce,
        ValidationOp::PushExpectedValidityHeight,
        ValidationOp::Assert,
    ] {
        let tx = creation(Some(op.clone()));
        assert_eq!(
            tx.verify(NetworkId::UnitAlbatross, Policy::max_supported_version()),
            Err(TransactionError::InvalidData),
            "a program with {op:?} must not pass verification",
        );
        assert_eq!(
            create(&tx).err(),
            Some(AccountError::InvalidTransaction(
                TransactionError::InvalidData
            )),
            "a program with {op:?} must not create a bridge",
        );
    }
}

/// Every release runs its bridge's program, and an operation can copy the whole payload, so
/// creation caps the program's length. A program at the cap still creates the bridge, while one
/// operation more is refused both when the transaction is verified and when the bridge would be
/// created.
#[test]
fn bridge_creation_rejects_a_program_over_the_operation_cap() {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let test = TestCommitRevert::with_initial_state(&[(
        oracle_addr(),
        Account::Oracle(make_single_state_oracle(&burn_data)),
    )]);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    // The standard program padded to `len` operations; the padding is left on the stack.
    let creation = |len: usize| {
        let mut operations = standard_program().operations;
        operations.resize(len, ValidationOp::PushConst(0));
        bridge_creation_tx(&owner, operations)
    };
    let create = |tx: &Transaction| {
        test.test_create_new_contract::<BridgeContract>(
            tx,
            Coin::ZERO,
            &bs,
            &mut TransactionLog::empty(),
            false,
        )
    };

    let at_cap = creation(Policy::MAX_BRIDGE_PROGRAM_OPERATIONS);
    assert_eq!(
        at_cap.verify(NetworkId::UnitAlbatross, Policy::max_supported_version()),
        Ok(())
    );
    assert!(
        create(&at_cap).is_ok(),
        "a program at the cap creates a bridge"
    );

    let over_cap = creation(Policy::MAX_BRIDGE_PROGRAM_OPERATIONS + 1);
    assert_eq!(
        over_cap.verify(NetworkId::UnitAlbatross, Policy::max_supported_version()),
        Err(TransactionError::InvalidData),
        "a program over the cap must not pass verification",
    );
    assert_eq!(
        create(&over_cap).err(),
        Some(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        )),
        "a program over the cap must not create a bridge",
    );
}

/// A creation transaction, signed by `owner`, for a bridge running `operations`.
fn bridge_creation_tx(owner: &KeyPair, operations: Vec<ValidationOp>) -> Transaction {
    let creation_data = BridgeCreationData {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: ChainConfig {
            validation_program: ValidationProgram::new(operations),
            ..chain_config()
        },
    };
    let mut tx = Transaction::new_contract_creation(
        Address::from(&owner.public),
        AccountType::Basic,
        vec![],
        AccountType::Bridge,
        creation_data.serialize_to_vec(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );
    tx.proof = SignatureProof::from_ed25519(owner.public, owner.sign(&tx.serialize_content()))
        .serialize_to_vec();
    tx
}

// =====================================================================
// Bridge: commit/revert incoming transaction
// =====================================================================

fn make_bridge_state(owner: &KeyPair) -> (TestCommitRevert, OracleContract) {
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let oracle = make_single_state_oracle(&burn_data);
    let bridge = BridgeContract {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        balance: Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
        transaction_count: 0,
    };
    let test = TestCommitRevert::with_initial_state(&[
        (oracle_addr(), Account::Oracle(oracle.clone())),
        (bridge_addr(), Account::Bridge(bridge)),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));
    (test, oracle)
}

/// commit_incoming_transaction increments balance and transaction_count; revert restores both.
#[test]
fn bridge_incoming_commit_revert_roundtrip() {
    let owner = KeyPair::generate_default_csprng();
    let sender_addr = Address::from(&owner.public);
    let deposit = Coin::from_u64_unchecked(300);

    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let oracle = make_single_state_oracle(&burn_data);
    let bridge = BridgeContract {
        owner: sender_addr.clone(),
        oracle_address: oracle_addr(),
        balance: Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
        transaction_count: 0,
    };
    // Sender must have enough balance to cover the deposit
    let test = TestCommitRevert::with_initial_state(&[
        (oracle_addr(), Account::Oracle(oracle)),
        (bridge_addr(), Account::Bridge(bridge)),
        (
            sender_addr.clone(),
            Account::Basic(BasicAccount {
                balance: Coin::from_u64_unchecked(10_000),
            }),
        ),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));

    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let tx = Transaction::new_extended(
        sender_addr,
        AccountType::Basic,
        vec![],
        bridge_addr(),
        AccountType::Bridge,
        vec![],
        deposit,
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );

    // commit_and_test commits, verifies revert is clean, and keeps the commit
    let receipts = test
        .commit_and_test(&[tx], &[], &bs, &mut BlockLogger::empty())
        .expect("incoming commit should succeed");

    assert!(
        matches!(receipts.transactions[0], OperationReceipt::Ok(_)),
        "incoming transaction must succeed"
    );
}

// =====================================================================
// Bridge: commit_outgoing_transaction rejection paths
// =====================================================================

fn setup_outgoing_env() -> (TestCommitRevert, KeyPair, Vec<u8>) {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let oracle = make_single_state_oracle(&burn_data);
    let bridge = BridgeContract {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        balance: Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
        transaction_count: 0,
    };
    let test = TestCommitRevert::with_initial_state(&[
        (oracle_addr(), Account::Oracle(oracle)),
        (bridge_addr(), Account::Bridge(bridge)),
        (
            nimiq_target(),
            Account::Basic(BasicAccount {
                balance: Coin::ZERO,
            }),
        ),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));
    (test, owner, burn_data)
}

/// Happy path: valid outgoing tx is committed and balance decremented.
#[test]
fn bridge_outgoing_commit_success() {
    let (test, _, burn_data) = setup_outgoing_env();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let tx = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data,
        0,
        &target_key(),
    );
    let receipts = commit_block(&test, &[tx], &bs);
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
}

/// The sum of the balances of `addresses`.
fn total_balance(test: &TestCommitRevert, addresses: &[Address]) -> Coin {
    addresses
        .iter()
        .map(|address| test.get_complete(address, None).balance())
        .fold(Coin::ZERO, |total, balance| total + balance)
}

/// The fee comes out of the burned amount: the bridge is debited exactly the amount, the target
/// receives `value`, and the fee goes to the block reward. The target signs but pays nothing from
/// its own funds, and no NIM is minted or destroyed: account balances drop by exactly the fee,
/// which the block reward pays out again. `commit_and_test` also checks that the revert restores
/// the state and mirrors the logs.
#[test]
fn a_release_takes_its_fee_from_the_burned_amount() {
    for fee in [0, 1, 10, RELEASE_AMOUNT - 1] {
        let owner = KeyPair::generate_default_csprng();
        let target_funds = Coin::from_u64_unchecked(1_000);
        let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);

        // The target holds funds of its own, so that any charge to the signer would show.
        let test = TestCommitRevert::with_initial_state(&[
            (
                oracle_addr(),
                Account::Oracle(make_single_state_oracle(&burn_data)),
            ),
            (
                bridge_addr(),
                Account::Bridge(bridge_with(&oracle_addr(), &owner)),
            ),
            (
                nimiq_target(),
                Account::Basic(BasicAccount {
                    balance: target_funds,
                }),
            ),
        ]);
        put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));
        let accounts = [oracle_addr(), bridge_addr(), nimiq_target()];
        let supply_before = total_balance(&test, &accounts);

        let fee = Coin::from_u64_unchecked(fee);
        let value = Coin::from_u64_unchecked(RELEASE_AMOUNT) - fee;
        let tx = make_outgoing_tx_with_fee(
            &bridge_addr(),
            &nimiq_target(),
            u64::from(value),
            fee,
            burn_data,
            0,
            &target_key(),
        );
        let bs = BlockState::new(1, 1, Policy::max_supported_version());
        let receipts = test
            .commit_and_test(&[tx], &[], &bs, &mut BlockLogger::empty())
            .expect("a release whose value and fee add up to the burned amount succeeds");
        assert!(
            matches!(receipts.transactions[0], OperationReceipt::Ok(_)),
            "fee {fee}: {receipts:?}",
        );

        assert_eq!(
            test.get_complete(&bridge_addr(), None).balance(),
            Coin::from_u64_unchecked(BRIDGE_DEPOSIT - RELEASE_AMOUNT),
            "fee {fee}: the bridge is debited exactly the burned amount",
        );
        assert_eq!(
            test.get_complete(&nimiq_target(), None).balance(),
            target_funds + value,
            "fee {fee}: the target receives the value and pays nothing",
        );
        assert_eq!(
            total_balance(&test, &accounts) + fee,
            supply_before,
            "fee {fee}: only the fee leaves the accounts, and only into the block reward",
        );
    }
}

/// The value and the fee of a release must add up to exactly the burned amount. Every other split
/// is rejected.
#[test]
fn a_release_whose_value_and_fee_do_not_add_up_to_the_burned_amount_is_rejected() {
    let (test, owner, burn_data) = setup_outgoing_env();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let bridge = bridge_with(&oracle_addr(), &owner);

    for (value, fee) in [
        (RELEASE_AMOUNT, 1),
        (RELEASE_AMOUNT - 10, 9),
        (RELEASE_AMOUNT - 10, 11),
        (RELEASE_AMOUNT + 1, 0),
        (RELEASE_AMOUNT - 1, 0),
        (1, 1),
    ] {
        let tx = make_outgoing_tx_with_fee(
            &bridge_addr(),
            &nimiq_target(),
            value,
            Coin::from_u64_unchecked(fee),
            burn_data.clone(),
            0,
            &target_key(),
        );
        assert_eq!(
            outgoing_error(&test, &bridge, &tx, &bs),
            AccountError::InvalidTransaction(TransactionError::InvalidValue),
            "value {value} and fee {fee} must not release a burn of {RELEASE_AMOUNT}",
        );
    }
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
    );
}

/// A fee of the whole burned amount adds up, but leaves nothing to release. Every transaction
/// apart from a signaling one must carry a value, so the release never reaches the bridge: the
/// fee must be strictly less than the burned amount.
#[test]
fn a_release_whose_fee_is_the_whole_burned_amount_is_rejected() {
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let tx = make_outgoing_tx_with_fee(
        &bridge_addr(),
        &nimiq_target(),
        0,
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
        burn_data,
        0,
        &target_key(),
    );

    assert_eq!(
        tx.verify(NetworkId::UnitAlbatross, Policy::max_supported_version()),
        Err(TransactionError::ZeroValue),
    );
}

/// Wrong chain_id in burn data → rejected.
#[test]
fn bridge_outgoing_rejects_wrong_chain_id() {
    let (test, _, _) = setup_outgoing_env();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let wrong_chain_id = SOURCE_CHAIN_ID + 1;
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, wrong_chain_id);
    let tx = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data,
        0,
        &target_key(),
    );
    assert_eq!(
        rejected_block(&test, &[tx], &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidData),
    );
}

/// Transaction recipient doesn't match burn data target address → rejected.
#[test]
fn bridge_outgoing_rejects_wrong_recipient() {
    let (test, _, burn_data) = setup_outgoing_env();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let wrong_recipient = Address::from([0xBBu8; 20]);
    // burn_data names nimiq_target(), who signs, but tx recipient is [0xBB; 20]
    let tx = make_outgoing_tx(
        &bridge_addr(),
        &wrong_recipient,
        RELEASE_AMOUNT,
        burn_data,
        0,
        &target_key(),
    );
    assert_eq!(
        rejected_block(&test, &[tx], &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidData),
    );
}

/// Transaction value doesn't match burn data amount → rejected.
#[test]
fn bridge_outgoing_rejects_wrong_value() {
    let (test, _, burn_data) = setup_outgoing_env();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let wrong_amount = RELEASE_AMOUNT + 1;
    // burn_data says RELEASE_AMOUNT, but tx sends wrong_amount
    let tx = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        wrong_amount,
        burn_data,
        0,
        &target_key(),
    );
    assert_eq!(
        rejected_block(&test, &[tx], &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidValue),
    );
}

/// Nonce gap: nonce=2 submitted when no prior nonce exists (expected nonce=1) → rejected.
#[test]
fn bridge_outgoing_rejects_nonce_gap() {
    let owner = KeyPair::generate_default_csprng();
    // Build oracle for nonce=2 burn data
    let burn_data_2 = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 2, SOURCE_CHAIN_ID);
    let oracle = make_single_state_oracle(&burn_data_2);
    let bridge = BridgeContract {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        balance: Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
        transaction_count: 0,
    };
    let test = TestCommitRevert::with_initial_state(&[
        (oracle_addr(), Account::Oracle(oracle)),
        (bridge_addr(), Account::Bridge(bridge)),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data_2));
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    // No nonce=1 has been processed; submitting nonce=2 directly is a gap
    let tx = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data_2,
        0,
        &target_key(),
    );
    assert_eq!(
        rejected_block(&test, &[tx], &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidData),
    );
}

/// A released burn released again is refused, and the replay leaves the bridge and its nonce store
/// as the first release left them.
#[test]
fn bridge_outgoing_rejects_duplicate_nonce() {
    let (test, owner, burn_data) = setup_outgoing_env();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let tx = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data,
        0,
        &target_key(),
    );
    // First submission succeeds
    let r1 = commit_block(&test, &[tx.clone()], &bs);
    assert!(matches!(r1.transactions[0], OperationReceipt::Ok(_)));
    let released = BridgeContract {
        balance: Coin::from_u64_unchecked(BRIDGE_DEPOSIT - RELEASE_AMOUNT),
        transaction_count: 1,
        ..bridge_with(&oracle_addr(), &owner)
    };
    assert_eq!(stored_bridge(&test), released);
    assert_eq!(released_nonce(&test, &nimiq_target()), 1);

    // Second identical submission must fail (nonce=1 already used)
    let (error, bridge, nonce) = rejected_block_state(&test, &[tx], &bs, &nimiq_target());
    assert_eq!(
        error,
        AccountError::InvalidTransaction(TransactionError::InvalidData),
    );
    assert_eq!(bridge, released, "the replay must not debit the bridge");
    assert_eq!(nonce, 1, "the replay must leave the target's nonce at 1");
}

/// Oracle state index out of bounds → rejected.
#[test]
fn bridge_outgoing_rejects_oracle_index_out_of_bounds() {
    let (test, _, burn_data) = setup_outgoing_env();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    // Oracle has only index 0; submitting index 5 is out of bounds
    let tx = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data,
        5,
        &target_key(),
    );
    assert_eq!(
        rejected_block(&test, &[tx], &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidData),
    );
}

/// Regression: once the oracle ring buffer wraps, valid global indices are
/// `>= hash_count`. The old `oracle_state_index >= oracle.hashes.len()` guard
/// rejected them, permanently locking every withdrawal. Here `hash_count = 2`
/// and the buffer has wrapped (`latest_index = 2`), so the burn's root was
/// written at global index 2, into slot 0 over the entry of index 0; the release
/// against index 2 must commit, with that entry as its first buffer node.
#[test]
fn bridge_outgoing_succeeds_with_wrapped_oracle_index() {
    let owner = KeyPair::generate_default_csprng();

    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let leaf = record_leaf(&burn_data);
    let zero = leaf.zero_of_same_type();
    // Each write folds into its slot: hashes[i mod 2] = H(hashes[i mod 2] || state_i). state_2 is
    // the burn's leaf; state_0/state_1 are arbitrary.
    let entry_0 = zero.digest(&blake2b(b"state0"));
    let entry_1 = zero.digest(&blake2b(b"state1"));
    let entry_2 = entry_0.digest(&leaf);
    // Ring buffer of size 2 after writing indices 0,1,2: pos0 = index 2, pos1 = index 1.
    let oracle = OracleContract {
        owner: Address::from([0x01u8; 20]),
        balance: Coin::from_u64_unchecked(2 * Policy::ORACLE_SLOT_DEPOSIT),
        hash_count: 2,
        hash_algorithm: HashType::Blake2b,
        latest_index: Some(2),
    };
    let bridge = BridgeContract {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        balance: Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
        transaction_count: 0,
    };
    let test = TestCommitRevert::with_initial_state(&[
        (oracle_addr(), Account::Oracle(oracle)),
        (bridge_addr(), Account::Bridge(bridge)),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &[entry_2, entry_1]);

    // Release against global oracle index 2 (== hash_count, i.e. past the wrap). The root
    // overwrote the entry of index 0, which is its left sibling.
    let tx = make_outgoing_tx_with_path(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        Coin::ZERO,
        burn_data,
        blake2b_path(&[(&entry_0, true)]),
        2,
        &target_key(),
    );
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let receipts = test
        .commit_and_test(&[tx], &[], &bs, &mut BlockLogger::empty())
        .expect("release against a wrapped-oracle index must commit");

    assert!(
        matches!(receipts.transactions[0], OperationReceipt::Ok(_)),
        "release against global index >= hash_count must succeed after wrap",
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT - RELEASE_AMOUNT),
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
    );
}

/// A path to a root no oracle slot holds is refused, and the release leaves the bridge and its
/// nonce store as they were.
#[test]
fn bridge_outgoing_rejects_wrong_merkle_proof() {
    let (test, owner, _) = setup_outgoing_env();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    // Use burn_data for a completely different transaction — leaf hash won't match oracle
    let wrong_burn_data = make_burn_data(&second_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let tx = make_outgoing_tx(
        &bridge_addr(),
        &second_target(),
        RELEASE_AMOUNT,
        wrong_burn_data,
        0,
        &second_target_key(),
    );
    let (error, bridge, nonce) = rejected_block_state(&test, &[tx], &bs, &second_target());
    assert_eq!(
        error,
        AccountError::InvalidTransaction(TransactionError::InvalidProof),
    );
    assert_eq!(
        bridge,
        bridge_with(&oracle_addr(), &owner),
        "the refused release must not debit the bridge",
    );
    assert_eq!(
        nonce, 0,
        "the refused release must not take the target's nonce"
    );
}

/// `max_proof_depth` bounds the record tree only. A path two tree levels deep, through a slot
/// written once, would verify: a bridge allowing two levels releases it, so the slot's own level
/// is not counted, and a bridge allowing one refuses it for its depth alone. The bound is checked
/// before the path is folded: the same nodes as a SHA-256 path, which cannot fold onto the
/// record's Blake2b leaf, are refused as too deep where the depth is exceeded and as a mismatch
/// only where it is not.
#[test]
fn a_release_that_would_verify_but_for_its_tree_depth_is_refused() {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);

    // The record is the leftmost leaf of a tree two levels deep, whose root was written once, to
    // slot 0.
    let siblings = [blake2b(b"a later burn"), blake2b(b"two later burns")];
    let root = record_leaf(&burn_data)
        .digest(&siblings[0])
        .digest(&siblings[1]);
    let zero = root.zero_of_same_type();
    let oracle = make_single_state_oracle(&burn_data);
    let slot_0 = zero.digest(&root);
    let path = blake2b_path(&[(&siblings[0], false), (&siblings[1], false), (&zero, true)]);

    let bridge_allowing = |max_proof_depth| BridgeContract {
        chain_config: ChainConfig {
            max_proof_depth,
            ..chain_config()
        },
        ..bridge_with(&oracle_addr(), &owner)
    };
    let env = |max_proof_depth| {
        let test = TestCommitRevert::with_initial_state(&[
            (oracle_addr(), Account::Oracle(oracle.clone())),
            (
                bridge_addr(),
                Account::Bridge(bridge_allowing(max_proof_depth)),
            ),
        ]);
        put_oracle_slots(&test, &oracle_addr(), std::slice::from_ref(&slot_0));
        test
    };
    let release = make_outgoing_tx_with_path(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        Coin::ZERO,
        burn_data.clone(),
        path,
        0,
        &target_key(),
    );
    let proof = OutgoingBridgeTransactionData::parse(&release)
        .expect("the release must parse")
        .burn_proof;
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    // One tree level too many: the block is invalid, and the bridge refuses the proof as too deep.
    let test = env(1);
    let (error, bridge, nonce) =
        rejected_block_state(&test, std::slice::from_ref(&release), &bs, &nimiq_target());
    assert_eq!(
        error,
        AccountError::InvalidTransaction(TransactionError::InvalidProof),
    );
    assert_eq!(bridge, bridge_allowing(1));
    assert_eq!(nonce, 0);
    assert!(
        matches!(
            bridge_allowing(1).verify_burn_proof(&oracle, &slot_0, &proof),
            Err(BurnProofError::TooDeep {
                depth: 2,
                max_depth: 1
            })
        ),
        "the path has two tree levels, and its slot level is not counted",
    );

    // Allowed two levels, the same release commits: only its depth stood in its way.
    let test = env(2);
    let receipts = test
        .commit_and_test(&[release], &[], &bs, &mut BlockLogger::empty())
        .expect("the release must commit where its depth is allowed");
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
    assert_eq!(
        stored_bridge(&test).balance,
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT - RELEASE_AMOUNT),
    );
    assert_eq!(released_nonce(&test, &nimiq_target()), 1);

    // Checked before folding: a path that cannot fold onto the leaf is refused as too deep first.
    let unfoldable = OutgoingTransaction {
        merkle_proof: AnyMerkleProof::Sha256Path(MerklePath::from_sibling_hashes(
            vec![Sha256Hash::default(); 3],
            vec![false, false, true],
        )),
        ..proof
    };
    assert!(matches!(
        bridge_allowing(1).verify_burn_proof(&oracle, &slot_0, &unfoldable),
        Err(BurnProofError::TooDeep {
            depth: 2,
            max_depth: 1
        })
    ));
    assert!(matches!(
        bridge_allowing(2).verify_burn_proof(&oracle, &slot_0, &unfoldable),
        Err(BurnProofError::SlotMismatch(0))
    ));
}

// =====================================================================
// Bridge: revert_outgoing_transaction — nonce=1 direct round-trip
// =====================================================================

/// commit(nonce=1) then revert(nonce=1): nonce entry must be fully removed.
/// Verifies the `receipt.nonce == 1 → remove_nonce` branch of the fix.
#[test]
fn bridge_outgoing_revert_nonce1_removes_entry() {
    let (test, _, burn_data) = setup_outgoing_env();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let tx = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data,
        0,
        &target_key(),
    );

    // Commit nonce=1 then revert it
    let receipts = commit_block(&test, &[tx.clone()], &bs);
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
    revert_block(&test, &[tx.clone()], receipts, &bs);

    // After revert, nonce=1 must be accepted again (entry was cleanly removed)
    let burn_data_again = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let oracle = make_single_state_oracle(&burn_data_again);
    // Re-build oracle state (same as initial since we're re-using same burn data)
    // Re-submit nonce=1 — should succeed because the revert cleaned up correctly
    let tx2 = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data_again,
        0,
        &target_key(),
    );
    let r2 = commit_block(&test, &[tx2], &bs);
    assert!(
        matches!(r2.transactions[0], OperationReceipt::Ok(_)),
        "nonce=1 should be accepted again after clean revert"
    );
    let _ = oracle; // suppress unused warning
}

// =====================================================================
// Bridge: drained to zero
// =====================================================================

/// The bridge at `bridge_addr()`. Fails if the address holds anything else, as it does once the
/// bridge is pruned.
fn stored_bridge(test: &TestCommitRevert) -> BridgeContract {
    match test.get_complete(&bridge_addr(), None) {
        Account::Bridge(bridge) => bridge,
        other => panic!("the bridge must stay a bridge, found {other:?}"),
    }
}

/// The last nonce the bridge released to `target`, read as `getBridgeNonce` reads it.
fn released_nonce(test: &TestCommitRevert, target: &Address) -> u64 {
    let db_txn = test.env().read_transaction();
    stored_bridge(test)
        .get_nonce(&test.data_store(&bridge_addr()).read(&db_txn), target)
        .expect("the accounts tree is complete")
}

/// A lock: `value` luna sent from `sender` into the bridge.
fn make_lock_tx(sender: &Address, value: u64) -> Transaction {
    Transaction::new_extended(
        sender.clone(),
        AccountType::Basic,
        vec![],
        bridge_addr(),
        AccountType::Bridge,
        vec![],
        Coin::from_u64_unchecked(value),
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    )
}

/// A bridge is never pruned, not even when a release drains it to zero. Honest releases never take
/// the creation deposit, but a compromised oracle owner can take everything the bridge holds, and
/// the bridge must outlive that: it takes locks again, the target's next burn releases once there
/// is enough to pay it, and the nonce store still refuses the burn already paid. Pruning removed
/// the account but not its nonce store, after which no lock or release could reach the bridge.
#[test]
fn a_bridge_drained_to_zero_takes_locks_and_releases_again() {
    let owner = KeyPair::generate_default_csprng();
    let locker = Address::from([0x1Cu8; 20]);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    let everything = make_burn_data(&nimiq_target(), BRIDGE_DEPOSIT, 1, SOURCE_CHAIN_ID);
    let next = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 2, SOURCE_CHAIN_ID);
    let test = TestCommitRevert::with_initial_state(&[
        (
            oracle_addr(),
            Account::Oracle(make_multi_root_oracle(&[&everything, &next])),
        ),
        (
            bridge_addr(),
            Account::Bridge(bridge_with(&oracle_addr(), &owner)),
        ),
        (
            locker.clone(),
            Account::Basic(BasicAccount {
                balance: Coin::from_u64_unchecked(2 * BRIDGE_DEPOSIT),
            }),
        ),
    ]);
    put_oracle_slots(
        &test,
        &oracle_addr(),
        &multi_root_slots(&[&everything, &next]),
    );
    let drain = || {
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            BRIDGE_DEPOSIT,
            everything.clone(),
            0,
            &target_key(),
        )
    };
    let release_next = || {
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            next.clone(),
            1,
            &target_key(),
        )
    };

    // The drain leaves an empty bridge. `commit_and_test` also reverts it and checks that the
    // accounts tree, nonce store included, is back byte for byte.
    let receipts = test
        .commit_and_test(&[drain()], &[], &bs, &mut BlockLogger::empty())
        .expect("a release of everything the bridge holds commits");
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
    assert_eq!(
        stored_bridge(&test),
        BridgeContract {
            balance: Coin::ZERO,
            transaction_count: 1,
            ..bridge_with(&oracle_addr(), &owner)
        },
    );
    assert_eq!(released_nonce(&test, &nimiq_target()), 1);

    // The next burn is refused for want of funds, as by any bridge that holds too little.
    assert_eq!(
        rejected_block(&test, &[release_next()], &bs),
        AccountError::InsufficientFunds {
            needed: Coin::from_u64_unchecked(RELEASE_AMOUNT),
            balance: Coin::ZERO,
        },
    );

    // A lock refills the bridge.
    let receipts = test
        .commit_and_test(
            &[make_lock_tx(&locker, BRIDGE_DEPOSIT)],
            &[],
            &bs,
            &mut BlockLogger::empty(),
        )
        .expect("a lock into a drained bridge commits");
    assert!(
        matches!(receipts.transactions[0], OperationReceipt::Ok(_)),
        "a drained bridge must take locks",
    );
    assert_eq!(
        stored_bridge(&test).balance,
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT)
    );

    // The burn it paid stays paid, although the bridge could pay it again.
    assert_eq!(
        rejected_block(&test, &[drain()], &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidData),
    );

    // And the next one releases.
    let receipts = test
        .commit_and_test(&[release_next()], &[], &bs, &mut BlockLogger::empty())
        .expect("the next release commits");
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
    assert_eq!(
        stored_bridge(&test).balance,
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT - RELEASE_AMOUNT)
    );
    assert_eq!(released_nonce(&test, &nimiq_target()), 2);
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT + RELEASE_AMOUNT),
    );
}

// =====================================================================
// Oracle: revert_new_contract
// =====================================================================

/// revert_new_contract must undo the deposit.
#[test]
fn oracle_revert_new_contract_removes_deposit() {
    let owner = KeyPair::generate_default_csprng();

    let test = TestCommitRevert::with_initial_state(&[(
        Address::from(&owner.public),
        Account::Basic(BasicAccount {
            balance: Coin::from_u64_unchecked(10_000),
        }),
    )]);

    let creation_data = OracleCreationData {
        owner: Address::from(&owner.public),
        hash_count: 5,
        hash_algorithm: HashType::Blake2b,
    };
    let tx = Transaction::new_contract_creation(
        Address::from(&owner.public),
        AccountType::Basic,
        vec![],
        AccountType::Oracle,
        creation_data.serialize_to_vec(),
        Coin::from_u64_unchecked(1_000),
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );

    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let mut logger = TransactionLog::empty();

    // keep_commit=false → commit then immediately revert and assert state is restored
    let result =
        test.test_create_new_contract::<OracleContract>(&tx, Coin::ZERO, &bs, &mut logger, false);
    // If revert didn't work, the trie root check inside test_create_new_contract would panic.
    assert!(result.is_ok(), "create+revert must both succeed");
}

// =====================================================================
// Oracle: successful ChangeOwner revert restores old owner
// =====================================================================

fn oracle_addr_for_test() -> Address {
    Address::from([0x01u8; 20])
}

fn make_oracle_with_owner(owner: &KeyPair) -> OracleContract {
    OracleContract {
        owner: Address::from(&owner.public),
        balance: Coin::from_u64_unchecked(10 * Policy::ORACLE_SLOT_DEPOSIT),
        hash_count: 10,
        hash_algorithm: HashType::Blake2b,
        latest_index: None,
    }
}

fn make_change_owner_tx(
    contract_address: Address,
    key: &KeyPair,
    new_owner: Address,
) -> Transaction {
    let data = IncomingOracleTransactionData::ChangeOwner {
        new_owner,
        proof: SignatureProof::default(),
    };
    let mut tx = Transaction::new_signaling(
        contract_address.clone(),
        AccountType::Oracle,
        contract_address,
        AccountType::Oracle,
        Coin::ZERO,
        data.serialize_to_vec(),
        0,
        NetworkId::UnitAlbatross,
    );
    let sig = key.sign(&tx.serialize_content());
    let proof = SignatureProof::from_ed25519(key.public, sig);
    tx.recipient_data =
        IncomingOracleTransactionData::set_signature_on_data(&tx.recipient_data, proof).unwrap();
    tx
}

/// ChangeOwner commit sets new owner; revert restores old owner.
///
/// `test_commit_incoming_transaction(keep_commit=false)` commits, internally
/// asserts the revert brings the account back to `initial_account`, then
/// returns leaving `oracle_mut` in the initial (pre-commit) state.
/// If no panic occurs the revert is proven correct.
#[test]
fn oracle_change_owner_revert_restores_old_owner() {
    let old_owner = KeyPair::generate_default_csprng();
    let new_owner_kp = KeyPair::generate_default_csprng();
    let new_owner_addr = Address::from(&new_owner_kp.public);
    let old_owner_addr = Address::from(&old_owner.public);

    let oracle = make_oracle_with_owner(&old_owner);
    let contract_addr = oracle_addr_for_test();

    let test = TestCommitRevert::with_initial_state(&[(
        contract_addr.clone(),
        Account::Oracle(oracle.clone()),
    )]);

    let tx = make_change_owner_tx(contract_addr.clone(), &old_owner, new_owner_addr.clone());
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let mut logger = TransactionLog::empty();
    let mut oracle_mut = oracle.clone();

    // keep_commit=false: the framework internally checks that after the revert
    // oracle_mut == initial state (old owner). A panic here means revert is broken.
    test.test_commit_incoming_transaction(&mut oracle_mut, &tx, &bs, &mut logger, false)
        .expect("ChangeOwner commit+revert must succeed without panic");

    // After keep_commit=false the framework leaves oracle_mut in the initial state.
    assert_eq!(
        oracle_mut.owner, old_owner_addr,
        "after revert, owner must be the original owner"
    );
}

// =====================================================================
// ValidationProgram: missing opcode coverage
// =====================================================================

fn run_program(
    ops: Vec<ValidationOp>,
    burn_data: &[u8],
) -> Vec<(String, nimiq_transaction::bridge_contract::StackValue)> {
    use nimiq_transaction::bridge_contract::ValidationProgram;
    let prog = ValidationProgram::new(ops);
    let result = prog
        .extract_only(burn_data)
        .expect("program should succeed");
    result.extracted_values.into_iter().collect()
}

/// LoadBytes: load a slice from burn_data.
#[test]
fn validation_op_load_bytes() {
    let data: Vec<u8> = (0u8..32).collect();
    // stack before LoadBytes: [offset=2, length=4] (offset pushed first, length pushed last → length is on top)
    let ops = vec![
        ValidationOp::PushConst(2), // offset
        ValidationOp::PushConst(4), // length (top)
        ValidationOp::LoadBytes,
        ValidationOp::Store("slice".to_string()),
    ];
    let result = run_program(ops, &data);
    let val = result
        .iter()
        .find(|(k, _)| k == "slice")
        .map(|(_, v)| v)
        .unwrap();
    assert_eq!(val.as_bytes().unwrap(), vec![2u8, 3, 4, 5]);
}

/// LoadU32: reads a 4-byte little-endian u32.
#[test]
fn validation_op_load_u32() {
    let value: u32 = 0x01020304;
    let mut data = vec![0u8; 8];
    data[2..6].copy_from_slice(&value.to_le_bytes());
    let ops = vec![
        ValidationOp::PushConst(2),
        ValidationOp::LoadU32(Endianness::LittleEndian),
        ValidationOp::Store("val".to_string()),
    ];
    let result = run_program(ops, &data);
    let v = result
        .iter()
        .find(|(k, _)| k == "val")
        .unwrap()
        .1
        .as_u64()
        .unwrap();
    assert_eq!(v, value as u64);
}

/// Mod: remainder operation.
#[test]
fn validation_op_mod() {
    let data = vec![0u8; 4];
    let ops = vec![
        ValidationOp::PushConst(10),
        ValidationOp::PushConst(3),
        ValidationOp::Mod,
        ValidationOp::Store("r".to_string()),
    ];
    let result = run_program(ops, &data);
    assert_eq!(
        result
            .iter()
            .find(|(k, _)| k == "r")
            .unwrap()
            .1
            .as_u64()
            .unwrap(),
        1
    );
}

/// IsZero: 0 → 1, non-zero → 0.
#[test]
fn validation_op_is_zero() {
    let data = vec![0u8; 4];
    let ops_zero = vec![
        ValidationOp::PushConst(0),
        ValidationOp::IsZero,
        ValidationOp::Store("z".to_string()),
    ];
    let ops_nonzero = vec![
        ValidationOp::PushConst(5),
        ValidationOp::IsZero,
        ValidationOp::Store("z".to_string()),
    ];
    let r1 = run_program(ops_zero, &data);
    let r2 = run_program(ops_nonzero, &data);
    assert_eq!(r1[0].1.as_u64().unwrap(), 1);
    assert_eq!(r2[0].1.as_u64().unwrap(), 0);
}

/// And / Or / Not logical operations.
#[test]
fn validation_op_logical() {
    let data = vec![0u8; 4];
    // AND: 1 && 0 → 0
    let and_ops = vec![
        ValidationOp::PushConst(1),
        ValidationOp::PushConst(0),
        ValidationOp::And,
        ValidationOp::Store("r".to_string()),
    ];
    // OR: 0 || 1 → 1
    let or_ops = vec![
        ValidationOp::PushConst(0),
        ValidationOp::PushConst(1),
        ValidationOp::Or,
        ValidationOp::Store("r".to_string()),
    ];
    // NOT: !0 → 1
    let not_ops = vec![
        ValidationOp::PushConst(0),
        ValidationOp::Not,
        ValidationOp::Store("r".to_string()),
    ];
    assert_eq!(run_program(and_ops, &data)[0].1.as_u64().unwrap(), 0);
    assert_eq!(run_program(or_ops, &data)[0].1.as_u64().unwrap(), 1);
    assert_eq!(run_program(not_ops, &data)[0].1.as_u64().unwrap(), 1);
}

/// Pop discards the top stack value.
#[test]
fn validation_op_pop() {
    let data = vec![0u8; 4];
    let ops = vec![
        ValidationOp::PushConst(99),
        ValidationOp::PushConst(42),
        ValidationOp::Pop,                      // remove 42
        ValidationOp::Store("top".to_string()), // should store 99
    ];
    let result = run_program(ops, &data);
    assert_eq!(result[0].1.as_u64().unwrap(), 99);
}

/// JumpIfZero: skips N operations when condition is zero.
#[test]
fn validation_op_jump_if_zero_taken() {
    let data = vec![0u8; 4];
    // Condition=0 → skip next 2 ops → Store(99) is never reached → Store(1) is
    let ops = vec![
        ValidationOp::PushConst(0),           // condition = 0
        ValidationOp::JumpIfZero(2),          // skip 2 ops if zero
        ValidationOp::PushConst(99),          // skipped
        ValidationOp::Store("v".to_string()), // skipped
        ValidationOp::PushConst(1),
        ValidationOp::Store("v".to_string()),
    ];
    let result = run_program(ops, &data);
    assert_eq!(
        result[0].1.as_u64().unwrap(),
        1,
        "jump should have been taken"
    );
}

#[test]
fn validation_op_jump_if_zero_not_taken() {
    let data = vec![0u8; 4];
    // Condition=1 → do NOT skip → Store(99) runs
    let ops = vec![
        ValidationOp::PushConst(1),  // condition = 1 (non-zero)
        ValidationOp::JumpIfZero(2), // NOT taken
        ValidationOp::PushConst(99),
        ValidationOp::Store("v".to_string()),
        ValidationOp::PushConst(0), // never stored (would overwrite)
        ValidationOp::Pop,
    ];
    let result = run_program(ops, &data);
    assert_eq!(
        result[0].1.as_u64().unwrap(),
        99,
        "jump should not have been taken"
    );
}

/// Store / Load named variable round-trip.
#[test]
fn validation_op_store_load_roundtrip() {
    let data = vec![0u8; 4];
    let ops = vec![
        ValidationOp::PushConst(77),
        ValidationOp::Store("x".to_string()),
        ValidationOp::Load("x".to_string()),
        ValidationOp::Store("y".to_string()),
    ];
    let result = run_program(ops, &data);
    // x should still be 77 and y should also be 77
    let x = result
        .iter()
        .find(|(k, _)| k == "x")
        .unwrap()
        .1
        .as_u64()
        .unwrap();
    let y = result
        .iter()
        .find(|(k, _)| k == "y")
        .unwrap()
        .1
        .as_u64()
        .unwrap();
    assert_eq!(x, 77);
    assert_eq!(y, 77);
}

/// extract_only errors on all four PushExpected* variants.
#[test]
fn extract_only_rejects_push_expected_variants() {
    use nimiq_transaction::bridge_contract::ValidationProgram;
    let data = vec![0u8; 4];
    for op in [
        ValidationOp::PushExpectedAmount,
        ValidationOp::PushExpectedAddress,
        ValidationOp::PushExpectedNonce,
        ValidationOp::PushExpectedValidityHeight,
    ] {
        let prog = ValidationProgram::new(vec![op.clone()]);
        assert!(
            prog.extract_only(&data).is_err(),
            "extract_only must reject {:?}",
            op
        );
    }
}

// =====================================================================
// Safe reaction
// =====================================================================
//
// These cover *degrading safely* rather than rejecting: the
// bridge must stall, fail closed, or let the user retry, but never mis-pay. Each scenario ends by
// showing the user's funds are still reachable, because a clean rejection that strands money is
// not a safe reaction.

/// Builds an oracle whose owner is a real key, so updates can be submitted as transactions.
fn make_empty_oracle(owner: &KeyPair, hash_count: u16) -> OracleContract {
    OracleContract {
        owner: Address::from(&owner.public),
        balance: Coin::from_u64_unchecked(u64::from(hash_count) * Policy::ORACLE_SLOT_DEPOSIT),
        hash_count,
        hash_algorithm: HashType::Blake2b,
        latest_index: None,
    }
}

/// An owner-signed oracle `Update` publishing `hashes`, as the relayer submits it.
fn make_oracle_update_tx(owner: &KeyPair, hashes: Vec<AnyHash>) -> Transaction {
    let data = IncomingOracleTransactionData::Update {
        hashes,
        proof: SignatureProof::default(),
    };
    // The owner's basic account sends it, as the relayer does: an oracle sends nothing.
    let mut tx = Transaction::new_signaling(
        Address::from(&owner.public),
        AccountType::Basic,
        oracle_addr(),
        AccountType::Oracle,
        Coin::ZERO,
        data.serialize_to_vec(),
        1,
        NetworkId::UnitAlbatross,
    );
    // The update itself is authenticated by a signature inside `recipient_data`, checked by the
    // oracle's incoming path.
    let proof = SignatureProof::from_ed25519(owner.public, owner.sign(&tx.serialize_content()));
    tx.recipient_data =
        IncomingOracleTransactionData::set_signature_on_data(&tx.recipient_data, proof)
            .expect("failed to set signature on data");
    // The sender's proof is signed over the finalized content.
    let sender_proof =
        SignatureProof::from_ed25519(owner.public, owner.sign(&tx.serialize_content()));
    tx.proof = sender_proof.serialize_to_vec();
    tx
}

fn bridge_with(oracle: &Address, owner: &KeyPair) -> BridgeContract {
    BridgeContract {
        owner: Address::from(&owner.public),
        oracle_address: oracle.clone(),
        balance: Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
        transaction_count: 0,
    }
}

/// Commits `tx` directly against `bridge` so the exact `AccountError` is visible; the block-level
/// helpers only surface a coarse fail reason.
fn outgoing_error(
    test: &TestCommitRevert,
    bridge: &BridgeContract,
    tx: &Transaction,
    bs: &BlockState,
) -> AccountError {
    let mut bridge = bridge.clone();
    test.test_commit_outgoing_transaction(&mut bridge, tx, bs, &mut TransactionLog::empty(), false)
        .expect_err("expected the release to be rejected")
}

/// The most common real-world user path — the user submits their release before the relayer
/// has published the root that proves it. The release must be refused without consuming anything,
/// and must succeed unchanged once the root lands.
#[test]
fn release_submitted_before_the_root_lands_is_rejected_and_then_succeeds_on_retry() {
    let bridge_owner = KeyPair::generate_default_csprng();
    let oracle_owner = KeyPair::generate_default_csprng();

    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let test = TestCommitRevert::with_initial_state(&[
        // The oracle exists but has never been updated: the relayer has not published yet.
        (
            oracle_addr(),
            Account::Oracle(make_empty_oracle(&oracle_owner, 10)),
        ),
        (
            bridge_addr(),
            Account::Bridge(bridge_with(&oracle_addr(), &bridge_owner)),
        ),
    ]);

    let release = || {
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            burn_data.clone(),
            0,
            &target_key(),
        )
    };

    // Block 1: the release arrives too early.
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    assert!(matches!(
        outgoing_error(
            &test,
            &bridge_with(&oracle_addr(), &bridge_owner),
            &release(),
            &bs
        ),
        AccountError::InvalidTransaction(TransactionError::InvalidData)
    ));

    assert_eq!(
        rejected_block(&test, &[release()], &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidData),
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        "a premature release must not move custody",
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::ZERO,
        "and must not credit the target",
    );

    // Block 2: the relayer publishes the burn tree's root.
    let bs = BlockState::new(2, 2, Policy::max_supported_version());
    let update = make_oracle_update_tx(&oracle_owner, vec![record_leaf(&burn_data)]);
    let receipts = commit_block(&test, &[update], &bs);
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));

    // Block 3: the identical release now goes through. That it still uses nonce 1 is the proof
    // that the failed attempt consumed nothing — a stored nonce would reject this as a gap.
    let bs = BlockState::new(3, 3, Policy::max_supported_version());
    let receipts = commit_block(&test, &[release()], &bs);
    assert!(
        matches!(receipts.transactions[0], OperationReceipt::Ok(_)),
        "the retry must succeed once the root is on chain",
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT - RELEASE_AMOUNT),
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
    );
}

/// The oracle window rotates past the index the user's proof was built against, and the slot that
/// index names is written again. The original proof now ends in a superseded slot value and is
/// refused, but the release is never stranded: the same index extended by one node per rotation
/// still verifies, and so does a fresh proof against the newest root, which the relayer's
/// append-only burn tree always allows.
#[test]
fn a_release_whose_oracle_slot_was_overwritten_succeeds_with_one_more_node() {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);

    // The burn's leaf, and the tree as it looked when the burn was first attested (alone) and
    // after another burn joined it.
    let leaf =
        Blake2bHasher::default().digest(Blake2bHasher::default().digest(&burn_data).as_bytes());
    let sibling = Blake2bHasher::default().digest(b"a later burn");
    let newest_tree_path =
        MerklePath::<Blake2bHash>::from_sibling_hashes(vec![sibling.clone()], vec![false]);
    let root_when_alone = AnyHash::from(leaf.clone());
    let root_now = AnyHash::from(newest_tree_path.compute_root_from_hash(leaf));

    // Three updates into a two-slot ring: index 0 attested the burn alone, index 1 something
    // unrelated, index 2 the tree the burn now lives in. Index 2 went into slot 0 again, so the
    // window is [1, 2] and slot 0 now holds a node over index 0's entry and the newest root.
    let zero = root_when_alone.zero_of_same_type();
    let entry_0 = zero.digest(&root_when_alone);
    let entry_1 = zero.digest(&blake2b(b"an unrelated root"));
    let entry_2 = entry_0.digest(&root_now);
    let oracle = OracleContract {
        owner: Address::from([0x01u8; 20]),
        balance: Coin::from_u64_unchecked(2 * Policy::ORACLE_SLOT_DEPOSIT),
        hash_count: 2,
        hash_algorithm: HashType::Blake2b,
        latest_index: Some(2),
    };
    assert_eq!(oracle.earliest_index(), Some(1));
    let test = TestCommitRevert::with_initial_state(&[
        (oracle_addr(), Account::Oracle(oracle.clone())),
        (
            bridge_addr(),
            Account::Bridge(bridge_with(&oracle_addr(), &owner)),
        ),
    ]);
    // Ring positions 0 and 1 hold indices 2 and 1.
    put_oracle_slots(&test, &oracle_addr(), &[entry_2.clone(), entry_1]);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    // The proof the user originally built against index 0. It ends in index 0's entry, which slot
    // 0 no longer holds.
    let stale = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data.clone(),
        0,
        &target_key(),
    );
    assert!(
        matches!(
            outgoing_error(&test, &bridge_with(&oracle_addr(), &owner), &stale, &bs),
            AccountError::InvalidTransaction(TransactionError::InvalidProof)
        ),
        "a proof ending in a superseded slot value must be refused",
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        "the refused release must not move custody",
    );

    // The newest root, re-proved through the newest tree and then the entry it overwrote, also
    // ends in slot 0's current value.
    let fresh_path = blake2b_path(&[(&AnyHash::from(sibling), false), (&entry_0, true)]);
    let fresh_proof = OutgoingTransaction {
        burn_transaction_data: burn_data.clone(),
        merkle_proof: AnyMerkleProof::Blake2bPath(fresh_path),
        oracle_state_index: 2,
    };
    assert!(bridge_with(&oracle_addr(), &owner)
        .verify_burn_proof(&oracle, &entry_2, &fresh_proof)
        .is_ok());

    // The original proof, extended by the root written to its slot since, still releases.
    let extended = make_outgoing_tx_with_path(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        Coin::ZERO,
        burn_data,
        blake2b_path(&[(&zero, true), (&root_now, false)]),
        0,
        &target_key(),
    );
    let receipts = test
        .commit_and_test(&[extended], &[], &bs, &mut BlockLogger::empty())
        .expect("the extended proof must commit");
    assert!(
        matches!(receipts.transactions[0], OperationReceipt::Ok(_)),
        "window rotation must delay a release, never strand it",
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT - RELEASE_AMOUNT),
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
    );
}

/// A withdrawal below its deposit closes an oracle for good, before the last one prunes it. Its
/// bridge reads a closed oracle as gone: releases fail closed even against the slots it still holds.
#[test]
fn releases_fail_closed_once_the_oracle_is_closed() {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let release = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data.clone(),
        0,
        &target_key(),
    );

    for (balance, open) in [
        (10 * Policy::ORACLE_SLOT_DEPOSIT, true),
        (10 * Policy::ORACLE_SLOT_DEPOSIT - 1, false),
    ] {
        let oracle = OracleContract {
            balance: Coin::from_u64_unchecked(balance),
            ..make_single_state_oracle(&burn_data)
        };
        assert_eq!(oracle.is_open(), open);
        let test = TestCommitRevert::with_initial_state(&[
            (oracle_addr(), Account::Oracle(oracle)),
            (
                bridge_addr(),
                Account::Bridge(bridge_with(&oracle_addr(), &owner)),
            ),
        ]);
        put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));

        if open {
            let receipts = commit_block(&test, std::slice::from_ref(&release), &bs);
            assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
        } else {
            assert_eq!(
                outgoing_error(&test, &bridge_with(&oracle_addr(), &owner), &release, &bs),
                AccountError::InvalidForSender,
            );
            assert_eq!(
                rejected_block(&test, std::slice::from_ref(&release), &bs),
                AccountError::InvalidForSender,
            );
            assert_eq!(
                test.get_complete(&bridge_addr(), None).balance(),
                Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
            );
        }
    }
}

/// The oracle a bridge points at is deleted (its balance is withdrawn to zero, pruning the
/// account). Releases must fail closed rather than verify against nothing, and the locked funds
/// must stay put. A release reads whatever oracle is at the bridge's oracle address, so it goes
/// through once a valid oracle is there again. Only the initial state can put one there: on a
/// chain a withdrawn oracle never returns, since a contract's address is the hash of its creation
/// (`releases_fail_closed_for_good_once_the_oracle_is_withdrawn` in the blockchain tests).
#[test]
fn releases_fail_closed_when_the_oracle_contract_is_gone_and_recover_when_it_returns() {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    let release = || {
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            burn_data.clone(),
            0,
            &target_key(),
        )
    };

    // The oracle address holds nothing: the contract was pruned when its balance hit zero.
    let test = TestCommitRevert::with_initial_state(&[(
        bridge_addr(),
        Account::Bridge(bridge_with(&oracle_addr(), &owner)),
    )]);
    assert!(
        matches!(
            outgoing_error(&test, &bridge_with(&oracle_addr(), &owner), &release(), &bs),
            AccountError::InvalidForSender
        ),
        "a missing oracle must fail closed, not verify against nothing",
    );
    assert_eq!(
        rejected_block(&test, &[release()], &bs),
        AccountError::InvalidForSender,
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        "the locked funds must remain intact while the oracle is gone",
    );

    // Someone later sends plain funds to the address, so it exists but is not an oracle. The
    // release must still fail closed rather than treat it as one.
    let test = TestCommitRevert::with_initial_state(&[
        (
            oracle_addr(),
            Account::Basic(BasicAccount {
                balance: Coin::from_u64_unchecked(500),
            }),
        ),
        (
            bridge_addr(),
            Account::Bridge(bridge_with(&oracle_addr(), &owner)),
        ),
    ]);
    assert!(
        matches!(
            outgoing_error(&test, &bridge_with(&oracle_addr(), &owner), &release(), &bs),
            AccountError::InvalidForSender
        ),
        "a non-oracle account at the oracle address must fail closed too",
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
    );

    // With a valid oracle attesting the burn at the address, the same release goes through: the
    // bridge's checks hold nothing against it from the oracle's absence.
    let test = TestCommitRevert::with_initial_state(&[
        (
            oracle_addr(),
            Account::Oracle(make_single_state_oracle(&burn_data)),
        ),
        (
            bridge_addr(),
            Account::Bridge(bridge_with(&oracle_addr(), &owner)),
        ),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));
    let receipts = test
        .commit_and_test(&[release()], &[], &bs, &mut BlockLogger::empty())
        .expect("release must commit once a valid oracle exists");
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT - RELEASE_AMOUNT),
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
    );
}

// =====================================================================
// Compromised oracle owner
// =====================================================================
//
// Oracle owners are trusted by design: nothing in consensus stops one from attesting a root for a
// burn that never happened. These tests do not prevent that. They pin the *blast radius* so it is
// known and bounded, and so a refactor that widened it would fail here.
//
// The bound has two halves. A forged root buys the attacker exactly one thing — the Merkle
// inclusion check — and every other release rule still binds; and whatever they construct, the
// bridge can only ever pay out NIM it already holds.
//
// Only the target can sign a release, so the forged burns pay `nimiq_target()`, an address the
// attacker controls.

/// Builds a bridge whose oracle attests `burn_data`, i.e. a compromised owner has published a root
/// for it. `burn_data` need not correspond to anything that happened on the source chain.
fn env_with_attested_burn(
    burn_data: &[u8],
    owner: &KeyPair,
    bridge_balance: u64,
) -> TestCommitRevert {
    let bridge = BridgeContract {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        balance: Coin::from_u64_unchecked(bridge_balance),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
        transaction_count: 0,
    };
    let test = TestCommitRevert::with_initial_state(&[
        (
            oracle_addr(),
            Account::Oracle(make_single_state_oracle(burn_data)),
        ),
        (bridge_addr(), Account::Bridge(bridge)),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(burn_data));
    test
}

/// A compromised oracle owner attests a burn that never happened. The loss is real — that is
/// the trust assumption — but it is bounded to what the forged payload itself declares. Forging
/// the root does not excuse the value, recipient, chain-id or nonce rules, all of which are
/// checked before the oracle is even consulted.
#[test]
fn a_forged_oracle_root_still_only_pays_out_well_formed_releases() {
    let attacker = KeyPair::generate_default_csprng();
    // A burn that never occurred on the source chain, invented by the oracle owner.
    let forged = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    // Taking more than the forged payload declares is refused: the root proves inclusion, not
    // amount.
    let test = env_with_attested_burn(&forged, &attacker, BRIDGE_DEPOSIT);
    // Signed for one luna more than the payload declares; the value has to be set before signing,
    // since the burn proof commits to the transaction content.
    let greedy = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT + 1,
        forged.clone(),
        0,
        &target_key(),
    );
    assert!(matches!(
        outgoing_error(&test, &bridge_with(&oracle_addr(), &attacker), &greedy, &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidValue)
    ));

    // Redirecting the payout elsewhere is refused: the recipient is fixed by the payload.
    let elsewhere = make_outgoing_tx(
        &bridge_addr(),
        &Address::from([0xEEu8; 20]),
        RELEASE_AMOUNT,
        forged.clone(),
        0,
        &target_key(),
    );
    assert!(matches!(
        outgoing_error(
            &test,
            &bridge_with(&oracle_addr(), &attacker),
            &elsewhere,
            &bs
        ),
        AccountError::InvalidTransaction(TransactionError::InvalidData)
    ));

    // A payload naming another chain is refused even though its root is genuinely attested: the
    // owner can forge roots, not the bridge's identity.
    let wrong_chain = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID + 1);
    let other_chain_env = env_with_attested_burn(&wrong_chain, &attacker, BRIDGE_DEPOSIT);
    let cross_chain = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        wrong_chain,
        0,
        &target_key(),
    );
    assert!(matches!(
        outgoing_error(
            &other_chain_env,
            &bridge_with(&oracle_addr(), &attacker),
            &cross_chain,
            &bs
        ),
        AccountError::InvalidTransaction(TransactionError::InvalidData)
    ));

    // Skipping the nonce sequence is refused: forged burns queue behind the target's real ones.
    let nonce_gap = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 2, SOURCE_CHAIN_ID);
    let gap_env = env_with_attested_burn(&nonce_gap, &attacker, BRIDGE_DEPOSIT);
    let skipped = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        nonce_gap,
        0,
        &target_key(),
    );
    assert!(matches!(
        outgoing_error(
            &gap_env,
            &bridge_with(&oracle_addr(), &attacker),
            &skipped,
            &bs
        ),
        AccountError::InvalidTransaction(TransactionError::InvalidData)
    ));

    // None of the above moved custody.
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
    );

    // And the well-formed release does succeed — the blast radius is real, not theoretical.
    let well_formed = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        forged,
        0,
        &target_key(),
    );
    let receipts = test
        .commit_and_test(&[well_formed], &[], &bs, &mut BlockLogger::empty())
        .expect("a well-formed release against a forged root commits");
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT - RELEASE_AMOUNT),
        "the forged burn drains exactly what it declared, and no more",
    );
}

/// The ceiling on that loss is the NIM the bridge actually holds. A forged burn for more
/// than the locked balance is refused with `InsufficientFunds` — the bridge cannot mint NIM to
/// satisfy it — while a forged burn for exactly the balance succeeds, which is what
/// makes "at most the locked balance" the precise bound.
#[test]
fn a_forged_oracle_root_cannot_pay_out_more_nim_than_the_bridge_holds() {
    let attacker = KeyPair::generate_default_csprng();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    // One luna more than the bridge holds.
    let too_much = make_burn_data(&nimiq_target(), BRIDGE_DEPOSIT + 1, 1, SOURCE_CHAIN_ID);
    let test = env_with_attested_burn(&too_much, &attacker, BRIDGE_DEPOSIT);
    let overdraw = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        BRIDGE_DEPOSIT + 1,
        too_much,
        0,
        &target_key(),
    );
    assert!(
        matches!(
            outgoing_error(
                &test,
                &bridge_with(&oracle_addr(), &attacker),
                &overdraw,
                &bs
            ),
            AccountError::InsufficientFunds { .. }
        ),
        "the bridge must refuse to pay out NIM it does not hold",
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        "and must not partially pay out either",
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::ZERO,
    );

    // Exactly the locked balance is the ceiling, and it is reachable.
    let everything = make_burn_data(&nimiq_target(), BRIDGE_DEPOSIT, 1, SOURCE_CHAIN_ID);
    let test = env_with_attested_burn(&everything, &attacker, BRIDGE_DEPOSIT);
    let before = stored_bridge(&test);
    let drain = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        BRIDGE_DEPOSIT,
        everything,
        0,
        &target_key(),
    );
    // A reorg undoes the drain exactly: `commit_and_test` reverts it and compares the accounts tree.
    let receipts = test
        .commit_and_test(&[drain], &[], &bs, &mut BlockLogger::empty())
        .expect("a release of the whole balance commits");
    assert!(
        matches!(receipts.transactions[0], OperationReceipt::Ok(_)),
        "draining the full locked balance is within the blast radius",
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
        "the whole custody, and not one luna more, can be taken",
    );
    assert_eq!(
        stored_bridge(&test),
        BridgeContract {
            balance: Coin::ZERO,
            transaction_count: 1,
            ..before
        },
        "the drained bridge stays, with nothing else changed",
    );
    assert_eq!(
        released_nonce(&test, &nimiq_target()),
        1,
        "and its nonce store records the forged burn as paid",
    );
}

// =====================================================================
// Release-path adversarial cases
// =====================================================================

fn second_target_key() -> KeyPair {
    KeyPair::from(PrivateKey::from([0xBBu8; 32]))
}

fn second_target() -> Address {
    Address::from(&second_target_key().public)
}

/// An oracle that attested one root per update: global index `i` commits to `burns[i]`'s leaf in a
/// slot of its own, so a release for that burn verifies against index `i` with `first_write_path`.
/// Its slots are `multi_root_slots(burns)`.
fn make_multi_root_oracle(burns: &[&[u8]]) -> OracleContract {
    assert!(!burns.is_empty());
    let hash_count: u16 = 10;
    assert!(burns.len() <= hash_count as usize);
    OracleContract {
        owner: Address::from([0x01u8; 20]),
        balance: Coin::from_u64_unchecked(u64::from(hash_count) * Policy::ORACLE_SLOT_DEPOSIT),
        hash_count,
        hash_algorithm: HashType::Blake2b,
        latest_index: Some(burns.len() as u64 - 1),
    }
}

/// The slots of `make_multi_root_oracle(burns)`: slot `i` holds `H(0 || leaf(burns[i]))`.
fn multi_root_slots(burns: &[&[u8]]) -> Vec<AnyHash> {
    burns
        .iter()
        .map(|burn| {
            let leaf = record_leaf(burn);
            leaf.zero_of_same_type().digest(&leaf)
        })
        .collect()
}

fn env_with_multi_root_oracle(burns: &[&[u8]], owner: &KeyPair) -> TestCommitRevert {
    let test = TestCommitRevert::with_initial_state(&[
        (
            oracle_addr(),
            Account::Oracle(make_multi_root_oracle(burns)),
        ),
        (
            bridge_addr(),
            Account::Bridge(bridge_with(&oracle_addr(), owner)),
        ),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &multi_root_slots(burns));
    test
}

/// A burn payload declaring a zero amount is refused. Paying out nothing would still consume the
/// target's nonce, stranding every later burn behind a number that can never be reused.
#[test]
fn a_release_for_a_zero_amount_burn_is_rejected() {
    let owner = KeyPair::generate_default_csprng();
    let zero_burn = make_burn_data(&nimiq_target(), 0, 1, SOURCE_CHAIN_ID);
    let test = env_with_multi_root_oracle(&[&zero_burn], &owner);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    let tx = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        0,
        zero_burn,
        0,
        &target_key(),
    );
    assert!(matches!(
        outgoing_error(&test, &bridge_with(&oracle_addr(), &owner), &tx, &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidData)
    ));
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
    );
}

/// Nonces are per target address, not global. Two users whose burns happen to carry the same nonce
/// must both be releasable — a global counter would make one user's activity block another's.
#[test]
fn two_targets_may_release_the_same_nonce_in_one_block() {
    let owner = KeyPair::generate_default_csprng();
    let first = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let second = make_burn_data(&second_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let test = env_with_multi_root_oracle(&[&first, &second], &owner);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    let txs = [
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            first,
            0,
            &target_key(),
        ),
        make_outgoing_tx(
            &bridge_addr(),
            &second_target(),
            RELEASE_AMOUNT,
            second,
            1,
            &second_target_key(),
        ),
    ];
    let receipts = commit_block(&test, &txs, &bs);

    assert!(
        receipts
            .transactions
            .iter()
            .all(|r| matches!(r, OperationReceipt::Ok(_))),
        "both targets must release at nonce 1: {receipts:?}",
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
    );
    assert_eq!(
        test.get_complete(&second_target(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
    );
}

/// Two releases to the same target in one block are fine when their nonces are sequential, and a
/// block in which the second reuses the first's is invalid. The nonce store has to be updated within
/// the block, not just between blocks, or a target's burns could be replayed inside a single block.
#[test]
fn two_releases_to_one_target_in_a_block_must_be_sequential() {
    let owner = KeyPair::generate_default_csprng();
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    // Sequential nonces: both settle, and the target is credited twice.
    let first = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let second = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 2, SOURCE_CHAIN_ID);
    let test = env_with_multi_root_oracle(&[&first, &second], &owner);
    let txs = [
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            first,
            0,
            &target_key(),
        ),
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            second,
            1,
            &target_key(),
        ),
    ];
    let receipts = commit_block(&test, &txs, &bs);
    assert!(
        receipts
            .transactions
            .iter()
            .all(|r| matches!(r, OperationReceipt::Ok(_))),
        "sequential nonces must both apply: {receipts:?}",
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(2 * RELEASE_AMOUNT),
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT - 2 * RELEASE_AMOUNT),
    );

    // The same nonce twice: the second fails inside the same block, so the block is invalid.
    let burn = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let test = env_with_multi_root_oracle(&[&burn, &burn], &owner);
    let txs = [
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            burn.clone(),
            0,
            &target_key(),
        ),
        // A second, distinct transaction carrying the very same burn.
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            burn,
            1,
            &target_key(),
        ),
    ];
    match try_commit_block(&test, &txs, &bs) {
        Err(AccountsError::InvalidTransaction(error, tx)) => {
            assert_eq!(
                tx, txs[1],
                "the repeated nonce must be refused within the block"
            );
            assert_eq!(
                error,
                AccountError::InvalidTransaction(TransactionError::InvalidData)
            );
        }
        other => panic!("a block repeating a nonce must be invalid, got {other:?}"),
    }
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::ZERO,
        "the invalid block credits the target nothing",
    );
}

/// The burn proof's signature covers the transaction it was made for. Lifting it onto a different
/// transaction must fail, or a signed release could be replayed with its terms altered.
#[test]
fn a_burn_proof_signature_from_another_transaction_is_rejected() {
    let owner = KeyPair::generate_default_csprng();
    let burn = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let test = env_with_multi_root_oracle(&[&burn], &owner);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    // A valid release, and the proof it carries.
    let signed = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn.clone(),
        0,
        &target_key(),
    );
    let lifted = OutgoingBridgeTransactionData::parse(&signed)
        .expect("the signed release must parse")
        .proof;

    // The same release with a different validity window, carrying the other transaction's proof.
    // Everything else about it is valid, so only the signature can reject it.
    let mut bridge_data = OutgoingBridgeTransactionData {
        burn_proof: OutgoingTransaction {
            burn_transaction_data: burn,
            merkle_proof: AnyMerkleProof::Blake2bPath(first_write_path()),
            oracle_state_index: 0,
        },
        proof: SignatureProof::default(),
    };
    let mut replayed = Transaction::new_extended(
        bridge_addr(),
        AccountType::Bridge,
        bridge_data.serialize_to_vec(),
        nimiq_target(),
        AccountType::Basic,
        vec![],
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
        Coin::ZERO,
        2, // differs from the signed transaction's validity_start_height
        NetworkId::UnitAlbatross,
    );
    bridge_data.set_signature(lifted);
    replayed.sender_data = bridge_data.serialize_to_vec();

    assert!(
        matches!(
            outgoing_error(&test, &bridge_with(&oracle_addr(), &owner), &replayed, &bs),
            AccountError::InvalidTransaction(TransactionError::InvalidProof)
        ),
        "a signature made for another transaction must not authorize this one",
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
    );

    // The transaction it was actually signed for still works, so the rejection is about the
    // mismatch and not about the release itself.
    let receipts = commit_block(&test, &[signed], &bs);
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
}

// =====================================================================
// Custody limits at commit time
// =====================================================================

/// Commits a block without unwrapping, and without keeping the write, so callers can assert on a
/// rejection and on the state it left behind.
fn try_commit_block(
    test: &TestCommitRevert,
    txs: &[Transaction],
    bs: &BlockState,
) -> Result<Receipts, AccountsError> {
    let env = test.env();
    let mut raw = env.write_transaction();
    let mut txn: nimiq_trie::WriteTransactionProxy = (&mut raw).into();
    test.commit(&mut txn, txs, &[], bs, &mut BlockLogger::empty())
}

/// A release can only ever pay out what the bridge still holds, not what it held to begin with. A
/// first release drains most of the balance; a second one for more than the remainder is refused
/// and pays out nothing at all — no partial payout. Like any failing release, it makes the block
/// carrying it invalid.
#[test]
fn a_release_beyond_the_remaining_balance_is_refused_without_partial_payout() {
    let owner = KeyPair::generate_default_csprng();
    const FEE: u64 = 10;
    // Enough for one release and one luna short of a second.
    let balance = 2 * RELEASE_AMOUNT - 1;
    let first = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let second = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 2, SOURCE_CHAIN_ID);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    let bridge_holding = |bridge_balance: u64| BridgeContract {
        owner: Address::from(&owner.public),
        oracle_address: oracle_addr(),
        balance: Coin::from_u64_unchecked(bridge_balance),
        source_chain_id: SOURCE_CHAIN_ID,
        chain_config: chain_config(),
        transaction_count: 0,
    };
    let env = |bridge_balance: u64| {
        let test = TestCommitRevert::with_initial_state(&[
            (
                oracle_addr(),
                Account::Oracle(make_multi_root_oracle(&[&first, &second])),
            ),
            (
                bridge_addr(),
                Account::Bridge(bridge_holding(bridge_balance)),
            ),
        ]);
        put_oracle_slots(&test, &oracle_addr(), &multi_root_slots(&[&first, &second]));
        test
    };

    // Measured against what the bridge holds: one luna short and the release is refused outright,
    // rather than paying out what is left.
    let drained = env(RELEASE_AMOUNT - 1);
    let too_big = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        first.clone(),
        0,
        &target_key(),
    );
    assert!(
        matches!(
            outgoing_error(&drained, &bridge_holding(RELEASE_AMOUNT - 1), &too_big, &bs),
            AccountError::InsufficientFunds { .. }
        ),
        "a release is bounded by the balance the bridge still holds",
    );

    // End to end: the first release fits, the second does not, and the second pays out nothing.
    let test = env(balance);
    let receipts = commit_block(
        &test,
        &[make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            first,
            0,
            &target_key(),
        )],
        &bs,
    );
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT - 1),
    );

    let overdraw = make_outgoing_tx_with_fee(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT - FEE,
        Coin::from_u64_unchecked(FEE),
        second,
        1,
        &target_key(),
    );
    assert_eq!(
        rejected_block(&test, &[overdraw], &bs),
        AccountError::InsufficientFunds {
            needed: Coin::from_u64_unchecked(RELEASE_AMOUNT),
            balance: Coin::from_u64_unchecked(RELEASE_AMOUNT - 1),
        },
        "the second release must not be committed",
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT - 1),
        "the remainder stays put; there is no partial payout",
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
        "and the target is credited only for the release that fitted",
    );
}

/// The fee is part of the burned amount, so a bridge that still holds the value but not the fee
/// cannot pay out the release. It is refused outright: the bridge never covers part of a release.
#[test]
fn a_bridge_holding_the_value_but_not_the_fee_refuses_the_release() {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let fee = 10;
    let short_bridge = BridgeContract {
        balance: Coin::from_u64_unchecked(RELEASE_AMOUNT - 1),
        ..bridge_with(&oracle_addr(), &owner)
    };
    let test = TestCommitRevert::with_initial_state(&[
        (
            oracle_addr(),
            Account::Oracle(make_single_state_oracle(&burn_data)),
        ),
        (bridge_addr(), Account::Bridge(short_bridge.clone())),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));
    let bs = BlockState::new(1, 1, Policy::max_supported_version());

    let tx = make_outgoing_tx_with_fee(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT - fee,
        Coin::from_u64_unchecked(fee),
        burn_data,
        0,
        &target_key(),
    );
    assert_eq!(
        outgoing_error(&test, &short_bridge, &tx, &bs),
        AccountError::InsufficientFunds {
            needed: Coin::from_u64_unchecked(RELEASE_AMOUNT),
            balance: Coin::from_u64_unchecked(RELEASE_AMOUNT - 1),
        },
    );
    assert_eq!(
        rejected_block(&test, &[tx], &bs),
        AccountError::InsufficientFunds {
            needed: Coin::from_u64_unchecked(RELEASE_AMOUNT),
            balance: Coin::from_u64_unchecked(RELEASE_AMOUNT - 1),
        },
    );

    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT - 1),
        "custody is untouched",
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::ZERO,
    );
}

/// A release succeeds or is invalid, never failed. A failed transaction pays its fee from the
/// sender, but the bridge never pays for a failed release and nobody else does either. So the
/// bridge's failure handler refuses every failing release, with or without a fee, and the block
/// carrying one is invalid: the bridge is never debited for a failure.
#[test]
fn a_failing_release_is_invalid_and_never_debits_the_bridge() {
    let owner = KeyPair::generate_default_csprng();
    let burn_data = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let bridge = bridge_with(&oracle_addr(), &owner);
    let test = TestCommitRevert::with_initial_state(&[
        (
            oracle_addr(),
            Account::Oracle(make_single_state_oracle(&burn_data)),
        ),
        (bridge_addr(), Account::Bridge(bridge.clone())),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn_data));
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let unwritten_index = || AccountError::InvalidTransaction(TransactionError::InvalidData);

    // Proven against an oracle index that was never written, so the release fails.
    for fee in [10, 0] {
        let failing = make_outgoing_tx_with_fee(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT - fee,
            Coin::from_u64_unchecked(fee),
            burn_data.clone(),
            1,
            &target_key(),
        );

        // The failure handler reports why the release fails instead of charging anyone for it.
        let mut failed = bridge.clone();
        assert_eq!(
            test.test_commit_failed_transaction(
                &mut failed,
                &failing,
                &bs,
                &mut TransactionLog::empty(),
                false,
            ),
            Err(unwritten_index()),
            "a failing release with fee {fee} must not be committed as failed",
        );
        assert_eq!(failed, bridge);

        assert_eq!(
            rejected_block(&test, &[failing], &bs),
            unwritten_index(),
            "a block carrying a failing release with fee {fee} must be invalid",
        );
        assert_eq!(
            test.get_complete(&bridge_addr(), None).balance(),
            Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
            "the bridge is never debited for a failure",
        );
    }

    // A release the bridge accepts but its recipient refuses fails as well: the target is a basic
    // account, not the vesting contract the release names.
    let mut refused = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn_data,
        0,
        &target_key(),
    );
    let mut release = OutgoingBridgeTransactionData::parse(&refused).unwrap();
    release.proof = SignatureProof::default();
    refused.recipient_type = AccountType::Vesting;
    refused.sender_data = release.serialize_to_vec();
    release.set_signature(SignatureProof::from_ed25519(
        target_key().public,
        target_key().sign(&refused.serialize_content()),
    ));
    refused.sender_data = release.serialize_to_vec();
    assert_eq!(
        rejected_block(&test, &[refused], &bs),
        AccountError::InvalidForRecipient,
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::ZERO
    );
}

// =====================================================================
// A hostile validation program must not be able to hang block validation
// =====================================================================
// The bridge's validation program is chosen at creation, creation is permissionless, and the
// program is never re-screened afterwards — so the VM itself has to stay bounded. `JumpIfZero`
// only ever moves forward; the one way to loop was a `skip` large enough to wrap the program
// counter back inside the program. The VM's own tests cover the wrap; this one pins the
// consensus-layer consequence: the release is refused like any other malformed proof and the
// bridge is untouched, rather than every validating node hanging on it.

/// Runs `body` on a worker thread and fails if it has not finished within ten seconds, so a
/// regression fails this test instead of stalling the whole test binary.
fn within_timeout<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(body());
    });
    receiver
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("a release against a hostile program must be rejected, not hang")
}

#[test]
fn a_release_against_a_bridge_whose_program_wraps_the_program_counter_is_rejected_not_hung() {
    let (error, bridge_after, bridge_before) = within_timeout(|| {
        let owner = KeyPair::generate_default_csprng();
        // `pc` is 1 at the jump: `1 + (usize::MAX - 1)` parks it on `usize::MAX`, where an
        // unchecked increment wraps to 0 and the stack-balanced pair runs again, forever.
        let mut hostile = chain_config();
        hostile.validation_program = ValidationProgram::new(vec![
            ValidationOp::PushConst(0),
            ValidationOp::JumpIfZero(usize::MAX - 1),
        ]);
        let bridge_before = BridgeContract {
            owner: Address::from(&owner.public),
            oracle_address: oracle_addr(),
            balance: Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
            source_chain_id: SOURCE_CHAIN_ID,
            chain_config: hostile,
            transaction_count: 0,
        };
        let burn = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
        let test = TestCommitRevert::with_initial_state(&[
            (
                oracle_addr(),
                Account::Oracle(make_single_state_oracle(&burn)),
            ),
            (bridge_addr(), Account::Bridge(bridge_before.clone())),
        ]);
        put_oracle_slots(&test, &oracle_addr(), &single_state_slots(&burn));
        // Well-formed and correctly signed, so it clears the signature check and reaches the VM.
        let tx = make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            burn,
            0,
            &target_key(),
        );
        let bs = BlockState::new(1, 1, Policy::max_supported_version());

        let mut bridge_after = bridge_before.clone();
        let error = test
            .test_commit_outgoing_transaction(
                &mut bridge_after,
                &tx,
                &bs,
                &mut TransactionLog::empty(),
                false,
            )
            .expect_err("a program that extracts nothing cannot describe a valid burn");
        (error, bridge_after, bridge_before)
    });

    assert!(
        matches!(
            error,
            AccountError::InvalidTransaction(TransactionError::InvalidData)
        ),
        "refused as a malformed burn proof, got {error:?}",
    );
    assert_eq!(
        bridge_after, bridge_before,
        "a refused release leaves the bridge untouched",
    );
}

// =====================================================================
// A release succeeds or is invalid: mempool admission and block order
// =====================================================================
// A failing release makes its block invalid, so the mempool admits a release only if it succeeds
// against the current state, and holds one per target. The mempool re-runs `reserve_balance` for
// every pending release after each block, so these checks are also what evicts a stale release.

/// The bridge as it is in `test` now.
fn current_bridge(test: &TestCommitRevert) -> Account {
    test.get_complete(&bridge_addr(), None)
}

/// Reserves `tx` against the bridge as the mempool does, against the current state of `test`.
fn reserve(
    test: &TestCommitRevert,
    tx: &Transaction,
    reserved: &mut ReservedBalance,
) -> Result<(), AccountError> {
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    test.reserve_balance(&current_bridge(test), tx, reserved, &bs, None)
}

/// Releases what `reserve` reserved for `tx`, as the mempool does when the release leaves it.
fn release(test: &TestCommitRevert, tx: &Transaction, reserved: &mut ReservedBalance) {
    test.release_balance(&current_bridge(test), tx, reserved, None)
        .expect("a reserved release can be released");
}

/// The mempool refuses a release for exactly the reason the block would refuse it, so it never
/// admits one that would make the block invalid.
#[test]
fn the_mempool_admits_a_release_only_if_it_would_succeed() {
    let owner = KeyPair::generate_default_csprng();
    let burn = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let test = env_with_multi_root_oracle(&[&burn], &owner);
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let release_of = |burn: Vec<u8>, index: u64, signer: &KeyPair| {
        make_outgoing_tx(
            &bridge_addr(),
            &nimiq_target(),
            RELEASE_AMOUNT,
            burn,
            index,
            signer,
        )
    };

    let invalid = [
        (
            "signed by someone else",
            release_of(burn.clone(), 0, &second_target_key()),
            AccountError::InvalidSignature,
        ),
        (
            "with value and fee not adding up to the amount",
            make_outgoing_tx_with_fee(
                &bridge_addr(),
                &nimiq_target(),
                RELEASE_AMOUNT,
                Coin::from_u64_unchecked(1),
                burn.clone(),
                0,
                &target_key(),
            ),
            AccountError::InvalidTransaction(TransactionError::InvalidValue),
        ),
        (
            "for another chain",
            release_of(
                make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID + 1),
                0,
                &target_key(),
            ),
            AccountError::InvalidTransaction(TransactionError::InvalidData),
        ),
        (
            "skipping a nonce",
            release_of(
                make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 2, SOURCE_CHAIN_ID),
                0,
                &target_key(),
            ),
            AccountError::InvalidTransaction(TransactionError::InvalidData),
        ),
        (
            "proven against an unwritten index",
            release_of(burn.clone(), 1, &target_key()),
            AccountError::InvalidTransaction(TransactionError::InvalidData),
        ),
        (
            "proving a record the oracle never attested",
            // A trailing byte the program does not read changes the leaf, but no parsed field.
            release_of([&burn[..], &[0]].concat(), 0, &target_key()),
            AccountError::InvalidTransaction(TransactionError::InvalidProof),
        ),
    ];
    for (what, tx, expected) in invalid {
        let mut reserved = ReservedBalance::new(bridge_addr());
        assert_eq!(
            reserve(&test, &tx, &mut reserved),
            Err(expected),
            "the mempool must refuse a release {what}",
        );
        assert_eq!(
            reserve(&test, &tx, &mut reserved).unwrap_err(),
            outgoing_error(&test, &bridge_with(&oracle_addr(), &owner), &tx, &bs),
            "and for the reason the block would refuse it",
        );
        assert_eq!(reserved.balance(), Coin::ZERO);
        assert_eq!(reserved.balance_for(&nimiq_target()), Coin::ZERO);
    }

    // A bridge that cannot pay the release out refuses it, too.
    let short = BridgeContract {
        balance: Coin::from_u64_unchecked(RELEASE_AMOUNT - 1),
        ..bridge_with(&oracle_addr(), &owner)
    };
    let short_test = TestCommitRevert::with_initial_state(&[
        (
            oracle_addr(),
            Account::Oracle(make_multi_root_oracle(&[&burn])),
        ),
        (bridge_addr(), Account::Bridge(short)),
    ]);
    put_oracle_slots(&short_test, &oracle_addr(), &multi_root_slots(&[&burn]));
    assert_eq!(
        reserve(
            &short_test,
            &release_of(burn.clone(), 0, &target_key()),
            &mut ReservedBalance::new(bridge_addr())
        ),
        Err(AccountError::InsufficientFunds {
            needed: Coin::from_u64_unchecked(RELEASE_AMOUNT),
            balance: Coin::from_u64_unchecked(RELEASE_AMOUNT - 1),
        }),
    );

    // And so does a bridge whose oracle is gone.
    let orphan = TestCommitRevert::with_initial_state(&[(
        bridge_addr(),
        Account::Bridge(bridge_with(&oracle_addr(), &owner)),
    )]);
    assert_eq!(
        reserve(
            &orphan,
            &release_of(burn.clone(), 0, &target_key()),
            &mut ReservedBalance::new(bridge_addr())
        ),
        Err(AccountError::InvalidForSender),
    );

    // The valid release is admitted.
    let mut reserved = ReservedBalance::new(bridge_addr());
    assert_eq!(
        reserve(&test, &release_of(burn, 0, &target_key()), &mut reserved),
        Ok(())
    );
    assert_eq!(reserved.balance(), Coin::from_u64_unchecked(RELEASE_AMOUNT));
}

/// A target can only release its next nonce, so the mempool holds one release per target. A second
/// release for the same target is refused, even a different transaction for the same burn, while
/// other targets are unaffected. Once the first leaves the mempool, the target's slot is free.
#[test]
fn the_mempool_holds_one_release_per_target() {
    let owner = KeyPair::generate_default_csprng();
    let first = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let other = make_burn_data(&second_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let test = env_with_multi_root_oracle(&[&first, &other], &owner);

    let pending = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        first.clone(),
        0,
        &target_key(),
    );
    // The same burn again, with a fee: a different transaction that is valid on its own.
    let variant = make_outgoing_tx_with_fee(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT - 10,
        Coin::from_u64_unchecked(10),
        first,
        0,
        &target_key(),
    );
    let other_target = make_outgoing_tx(
        &bridge_addr(),
        &second_target(),
        RELEASE_AMOUNT,
        other,
        1,
        &second_target_key(),
    );

    let mut reserved = ReservedBalance::new(bridge_addr());
    assert_eq!(reserve(&test, &variant, &mut reserved), Ok(()));
    assert_eq!(
        reserve(&test, &pending, &mut ReservedBalance::new(bridge_addr())),
        Ok(())
    );

    assert_eq!(
        reserve(&test, &pending, &mut reserved),
        Err(AccountError::InsufficientFunds {
            needed: Coin::from_u64_unchecked(2 * RELEASE_AMOUNT),
            balance: Coin::from_u64_unchecked(RELEASE_AMOUNT),
        }),
        "a second release for the same target must be refused",
    );
    assert_eq!(
        reserved.balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
        "the refused release reserves nothing",
    );

    assert_eq!(
        reserve(&test, &other_target, &mut reserved),
        Ok(()),
        "another target's release is unaffected",
    );
    assert_eq!(
        reserved.balance(),
        Coin::from_u64_unchecked(2 * RELEASE_AMOUNT)
    );

    // The first release leaves the mempool, and the target may have one pending again.
    release(&test, &variant, &mut reserved);
    assert_eq!(reserved.balance_for(&nimiq_target()), Coin::ZERO);
    assert_eq!(reserve(&test, &pending, &mut reserved), Ok(()));
}

/// Pending releases together cannot take more than the bridge holds, fee included: the fee comes
/// out of the burned amount, so a release reserves the whole amount. A release that does not fit
/// leaves no reservation behind, not even for its target.
#[test]
fn the_mempool_bounds_pending_releases_by_what_the_bridge_holds() {
    const FEE: u64 = 10;
    let owner = KeyPair::generate_default_csprng();
    let first = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let second = make_burn_data(&second_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    // Enough for one release and a half.
    let balance = RELEASE_AMOUNT + RELEASE_AMOUNT / 2;
    let test = TestCommitRevert::with_initial_state(&[
        (
            oracle_addr(),
            Account::Oracle(make_multi_root_oracle(&[&first, &second])),
        ),
        (
            bridge_addr(),
            Account::Bridge(BridgeContract {
                balance: Coin::from_u64_unchecked(balance),
                ..bridge_with(&oracle_addr(), &owner)
            }),
        ),
    ]);
    put_oracle_slots(&test, &oracle_addr(), &multi_root_slots(&[&first, &second]));

    let mut reserved = ReservedBalance::new(bridge_addr());
    let with_fee = make_outgoing_tx_with_fee(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT - FEE,
        Coin::from_u64_unchecked(FEE),
        first,
        0,
        &target_key(),
    );
    assert_eq!(reserve(&test, &with_fee, &mut reserved), Ok(()));
    assert_eq!(reserved.balance(), Coin::from_u64_unchecked(RELEASE_AMOUNT));

    let second = make_outgoing_tx(
        &bridge_addr(),
        &second_target(),
        RELEASE_AMOUNT,
        second,
        1,
        &second_target_key(),
    );
    assert_eq!(
        reserve(&test, &second, &mut reserved),
        Err(AccountError::InsufficientFunds {
            needed: Coin::from_u64_unchecked(2 * RELEASE_AMOUNT),
            balance: Coin::from_u64_unchecked(balance),
        }),
    );
    assert_eq!(reserved.balance(), Coin::from_u64_unchecked(RELEASE_AMOUNT));
    assert_eq!(reserved.balance_for(&second_target()), Coin::ZERO);
}

/// The mempool rechecks every pending release after each block. A release whose nonce a block
/// used, or whose oracle slot a block overwrote, no longer passes and is evicted.
#[test]
fn a_pending_release_is_refused_once_its_nonce_is_used_or_its_slot_overwritten() {
    let owner = KeyPair::generate_default_csprng();
    let burn = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let pending = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn.clone(),
        0,
        &target_key(),
    );

    // Another release of the same burn lands in a block and uses the nonce.
    let test = env_with_multi_root_oracle(&[&burn], &owner);
    assert_eq!(
        reserve(&test, &pending, &mut ReservedBalance::new(bridge_addr())),
        Ok(())
    );
    let variant = make_outgoing_tx_with_fee(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT - 10,
        Coin::from_u64_unchecked(10),
        burn.clone(),
        0,
        &target_key(),
    );
    let bs = BlockState::new(1, 1, Policy::max_supported_version());
    let receipts = commit_block(&test, &[variant], &bs);
    assert!(matches!(receipts.transactions[0], OperationReceipt::Ok(_)));
    assert_eq!(
        reserve(&test, &pending, &mut ReservedBalance::new(bridge_addr())),
        Err(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        )),
        "a release whose nonce is used must be evicted",
    );

    // The relayer's updates wrap a one-slot oracle, overwriting the slot the proof ends in.
    let test = TestCommitRevert::with_initial_state(&[
        (oracle_addr(), Account::Oracle(make_empty_oracle(&owner, 1))),
        (
            bridge_addr(),
            Account::Bridge(bridge_with(&oracle_addr(), &owner)),
        ),
    ]);
    let update = make_oracle_update_tx(&owner, vec![record_leaf(&burn)]);
    commit_block(&test, &[update], &bs);
    assert_eq!(
        reserve(&test, &pending, &mut ReservedBalance::new(bridge_addr())),
        Ok(())
    );
    let overwrite = make_oracle_update_tx(&owner, vec![blake2b(b"a later root")]);
    commit_block(
        &test,
        &[overwrite],
        &BlockState::new(2, 2, Policy::max_supported_version()),
    );
    assert_eq!(
        reserve(&test, &pending, &mut ReservedBalance::new(bridge_addr())),
        Err(AccountError::InvalidTransaction(
            TransactionError::InvalidProof
        )),
        "a release whose slot is overwritten must be evicted",
    );
}

/// An oracle update that overwrites the slot a release's proof ends in invalidates the release
/// only if it runs first. Placed before the update in the same block, the release stays valid;
/// placed after it, the release fails and the block is invalid. The producer therefore puts
/// releases first.
#[test]
fn a_release_placed_before_an_oracle_update_in_the_same_block_stays_valid() {
    let owner = KeyPair::generate_default_csprng();
    let burn = make_burn_data(&nimiq_target(), RELEASE_AMOUNT, 1, SOURCE_CHAIN_ID);
    let release = make_outgoing_tx(
        &bridge_addr(),
        &nimiq_target(),
        RELEASE_AMOUNT,
        burn.clone(),
        0,
        &target_key(),
    );
    // A one-slot oracle attesting the burn, so the next update overwrites the release's slot.
    let attested = || {
        let test = TestCommitRevert::with_initial_state(&[
            (oracle_addr(), Account::Oracle(make_empty_oracle(&owner, 1))),
            (
                bridge_addr(),
                Account::Bridge(bridge_with(&oracle_addr(), &owner)),
            ),
        ]);
        let update = make_oracle_update_tx(&owner, vec![record_leaf(&burn)]);
        commit_block(
            &test,
            &[update],
            &BlockState::new(1, 1, Policy::max_supported_version()),
        );
        test
    };
    let overwrite = make_oracle_update_tx(&owner, vec![blake2b(b"a later root")]);
    let bs = BlockState::new(2, 2, Policy::max_supported_version());

    let test = attested();
    let receipts = test
        .commit_and_test(
            &[release.clone(), overwrite.clone()],
            &[],
            &bs,
            &mut BlockLogger::empty(),
        )
        .expect("a release ahead of the update must commit");
    assert!(
        receipts
            .transactions
            .iter()
            .all(|receipt| matches!(receipt, OperationReceipt::Ok(_))),
        "{receipts:?}",
    );
    assert_eq!(
        test.get_complete(&nimiq_target(), None).balance(),
        Coin::from_u64_unchecked(RELEASE_AMOUNT),
    );

    let test = attested();
    assert_eq!(
        rejected_block(&test, &[overwrite, release], &bs),
        AccountError::InvalidTransaction(TransactionError::InvalidProof),
        "a release behind the update that overwrote its slot makes the block invalid",
    );
    assert_eq!(
        test.get_complete(&bridge_addr(), None).balance(),
        Coin::from_u64_unchecked(BRIDGE_DEPOSIT),
    );
}
