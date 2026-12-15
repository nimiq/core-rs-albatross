// Only the config is used here.
#[allow(dead_code)]
mod amoy;
mod common;

use amoy::amoy_chain_config;
use common::for_each_protocol_version;
use nimiq_hash::{Blake2bHash, Hash};
use nimiq_keys::{Address, KeyPair, PrivateKey};
use nimiq_primitives::{
    account::AccountType,
    coin::Coin,
    networks::NetworkId,
    policy::{upgrades, Policy},
    transaction::TransactionError,
};
use nimiq_serde::{Deserialize, Serialize};
use nimiq_transaction::{
    account::{
        htlc_contract::{AnyHash, AnyHash32, AnyHash64, HashType},
        oracle_contract::{
            CreationTransactionData as OracleCreationData, IncomingOracleTransactionData,
        },
        AccountTransactionVerification,
    },
    bridge_contract::{
        AddressFormat, AnyMerkleProof, ChainConfig, CreationTransactionData as BridgeCreationData,
        Endianness, OutgoingBridgeTransactionData, OutgoingTransaction, ValidationOp,
        ValidationProgram,
    },
    SignatureProof, Transaction, TransactionFlags,
};
use nimiq_utils::merkle::MerklePath;

const ACTIVATION: u16 = upgrades::v3::BRIDGE_ORACLE_CONTRACTS;

fn key_pair() -> KeyPair {
    KeyPair::from(
        PrivateKey::deserialize_from_vec(
            &hex::decode("9d5bd02379e7e45cf515c788048f5cf3c454ffabd3e83bd1d7667716c325c3c0")
                .unwrap(),
        )
        .unwrap(),
    )
}

#[test]
fn oracle_creation_is_version_gated() {
    let data = OracleCreationData {
        owner: Address::from(&key_pair().public),
        hash_count: 5,
        hash_algorithm: HashType::Blake2b,
    };

    let tx = Transaction::new_contract_creation(
        Address::from([1u8; 20]),
        AccountType::Basic,
        vec![],
        AccountType::Oracle,
        data.serialize_to_vec(),
        data.deposit(),
        0.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    );

    for_each_protocol_version(|v| {
        let result = AccountType::verify_incoming_transaction(&tx, v);
        if v < ACTIVATION {
            assert_eq!(result, Err(TransactionError::InvalidForRecipient));
        } else {
            assert_eq!(result, Ok(()));
        }
    });
}

/// Each slot can become a leaf of the accounts tree, so the creation deposits for every slot.
#[test]
fn oracle_creation_requires_a_deposit_per_slot() {
    for hash_count in [1, 5, Policy::ORACLE_MAX_HASH_COUNT] {
        let data = OracleCreationData {
            owner: Address::from(&key_pair().public),
            hash_count,
            hash_algorithm: HashType::Sha512,
        };
        assert_eq!(
            u64::from(data.deposit()),
            u64::from(hash_count) * Policy::ORACLE_SLOT_DEPOSIT
        );
        let creation = |value: u64| {
            Transaction::new_contract_creation(
                Address::from([1u8; 20]),
                AccountType::Basic,
                vec![],
                AccountType::Oracle,
                data.serialize_to_vec(),
                value.try_into().unwrap(),
                0.try_into().unwrap(),
                1,
                NetworkId::UnitAlbatross,
            )
        };
        let deposit = u64::from(data.deposit());
        for (value, expected) in [
            (1, Err(TransactionError::InvalidValue)),
            (deposit - 1, Err(TransactionError::InvalidValue)),
            (deposit, Ok(())),
            (deposit + 1, Ok(())),
        ] {
            assert_eq!(
                AccountType::verify_incoming_transaction(&creation(value), ACTIVATION),
                expected,
                "{hash_count} slots, {value} Luna"
            );
        }
    }
}

/// A ring of more than `Policy::ORACLE_MAX_HASH_COUNT` slots is refused, whatever it deposits.
#[test]
fn oracle_creation_is_capped_in_slots() {
    for hash_count in [Policy::ORACLE_MAX_HASH_COUNT + 1, u16::MAX] {
        let data = OracleCreationData {
            owner: Address::from(&key_pair().public),
            hash_count,
            hash_algorithm: HashType::Blake2b,
        };
        assert_eq!(data.verify(), Err(TransactionError::InvalidData));
        let tx = Transaction::new_contract_creation(
            Address::from([1u8; 20]),
            AccountType::Basic,
            vec![],
            AccountType::Oracle,
            data.serialize_to_vec(),
            data.deposit(),
            0.try_into().unwrap(),
            1,
            NetworkId::UnitAlbatross,
        );
        assert_eq!(
            AccountType::verify_incoming_transaction(&tx, ACTIVATION),
            Err(TransactionError::InvalidData),
            "{hash_count} slots"
        );
    }
}

#[test]
fn oracle_outgoing_is_version_gated() {
    let key_pair = key_pair();

    let mut tx = Transaction::new_extended(
        Address::from([2u8; 20]),
        AccountType::Oracle,
        vec![],
        Address::from([3u8; 20]),
        AccountType::Basic,
        vec![],
        1000.try_into().unwrap(),
        0.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    );
    let signature = key_pair.sign(&tx.serialize_content());
    tx.proof = SignatureProof::from_ed25519(key_pair.public, signature).serialize_to_vec();

    for_each_protocol_version(|v| {
        let result = AccountType::verify_outgoing_transaction(&tx, v);
        if v < ACTIVATION {
            assert_eq!(result, Err(TransactionError::InvalidForSender));
        } else {
            assert_eq!(result, Ok(()));
        }
    });
}

#[test]
fn bridge_creation_is_version_gated() {
    let data = BridgeCreationData {
        owner: Address::from(&key_pair().public),
        oracle_address: Address::from([4u8; 20]),
        source_chain_id: 1,
        chain_config: ChainConfig {
            chain_id: 1,
            hash_function: AnyHash::Keccak256(AnyHash32::from([0u8; 32])),
            address_format: AddressFormat::Ethereum,
            endianness: Endianness::LittleEndian,
            block_time: std::time::Duration::from_secs(60),
            validation_program: amoy_chain_config().validation_program,
            max_proof_depth: 64,
            source_contract: vec![0x5C; 20],
        },
    };

    let tx = Transaction::new_contract_creation(
        Address::from([1u8; 20]),
        AccountType::Basic,
        vec![],
        AccountType::Bridge,
        data.serialize_to_vec(),
        1000.try_into().unwrap(),
        0.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    );

    for_each_protocol_version(|v| {
        let result = AccountType::verify_incoming_transaction(&tx, v);
        if v < ACTIVATION {
            assert_eq!(result, Err(TransactionError::InvalidForRecipient));
        } else {
            assert_eq!(result, Ok(()));
        }
    });
}

/// A bridge configured with `hash_function = Sha512` must be rejected at creation:
/// Sha512 has no `AnyMerkleProof` variant and `extract_burn_transaction_hash`
/// returns `UnsupportedHashFunction`, so such a bridge could accept deposits but
/// never process a burn-proof release — a permanent fund lock.
#[test]
fn bridge_creation_rejects_unsupported_hash_function() {
    let make_tx = |hash_function: AnyHash| {
        let data = BridgeCreationData {
            owner: Address::from(&key_pair().public),
            oracle_address: Address::from([4u8; 20]),
            source_chain_id: 1,
            chain_config: ChainConfig {
                chain_id: 1,
                hash_function,
                address_format: AddressFormat::Ethereum,
                endianness: Endianness::LittleEndian,
                block_time: std::time::Duration::from_secs(60),
                validation_program: amoy_chain_config().validation_program,
                max_proof_depth: 64,
                source_contract: vec![0x5C; 20],
            },
        };
        Transaction::new_contract_creation(
            Address::from([1u8; 20]),
            AccountType::Basic,
            vec![],
            AccountType::Bridge,
            data.serialize_to_vec(),
            1000.try_into().unwrap(),
            0.try_into().unwrap(),
            1,
            NetworkId::UnitAlbatross,
        )
    };

    // Sha512 is unsupported by the release path → rejected at an activated version.
    let sha512_tx = make_tx(AnyHash::Sha512(AnyHash64::from([0u8; 64])));
    assert_eq!(
        AccountType::verify_incoming_transaction(&sha512_tx, ACTIVATION),
        Err(TransactionError::InvalidData),
    );

    // The three supported hash functions are accepted at an activated version.
    for supported in [
        AnyHash::Blake2b(AnyHash32::from([0u8; 32])),
        AnyHash::Sha256(AnyHash32::from([0u8; 32])),
        AnyHash::Keccak256(AnyHash32::from([0u8; 32])),
    ] {
        let tx = make_tx(supported);
        assert_eq!(
            AccountType::verify_incoming_transaction(&tx, ACTIVATION),
            Ok(()),
        );
    }
}

/// The creation of a bridge to chain 1 with `program`.
fn bridge_creation_with(program: ValidationProgram) -> Transaction {
    let data = BridgeCreationData {
        owner: Address::from(&key_pair().public),
        oracle_address: Address::from([4u8; 20]),
        source_chain_id: 1,
        chain_config: ChainConfig {
            chain_id: 1,
            hash_function: AnyHash::Blake2b(AnyHash32::from([0u8; 32])),
            address_format: AddressFormat::Ethereum,
            endianness: Endianness::LittleEndian,
            block_time: std::time::Duration::from_secs(60),
            validation_program: program,
            max_proof_depth: 64,
            source_contract: vec![0x5C; 20],
        },
    };
    Transaction::new_contract_creation(
        Address::from([1u8; 20]),
        AccountType::Basic,
        vec![],
        AccountType::Bridge,
        data.serialize_to_vec(),
        1000.try_into().unwrap(),
        0.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    )
}

/// A zero divisor makes `LoadEvmU64Scaled` fail on every burn payload, so the bridge would accept
/// deposits and never complete a release — the same permanent fund lock the `Assert` and
/// `PushExpected*` screen exists to prevent. The divisor is an immediate operand, so it is known
/// at creation time and the program can be refused while that is still recoverable; a divisor
/// taken from the stack could not be screened this way.
#[test]
fn bridge_creation_rejects_a_program_that_divides_by_zero() {
    // The Amoy program, reading the amount with `divisor`.
    let reading_amount_with = |divisor| {
        let mut operations = amoy_chain_config().validation_program.operations;
        let store = operations
            .iter()
            .position(|op| *op == ValidationOp::Store("amount".to_string()))
            .unwrap();
        assert_eq!(operations[store - 1], ValidationOp::LoadEvmU64);
        operations[store - 1] = ValidationOp::LoadEvmU64Scaled(divisor);
        ValidationProgram::new(operations)
    };

    let zero_divisor = bridge_creation_with(reading_amount_with(0));
    assert_eq!(
        AccountType::verify_incoming_transaction(&zero_divisor, ACTIVATION),
        Err(TransactionError::InvalidData),
    );

    // Any other divisor is a usable program, so the rejection is about the zero and not about the
    // operation itself.
    let usable = bridge_creation_with(reading_amount_with(10_000_000_000_000));
    assert_eq!(
        AccountType::verify_incoming_transaction(&usable, ACTIVATION),
        Ok(())
    );
}

/// A program that no record can pass, or that stores no usable value under a name the release
/// reads, would let the bridge take deposits it can never release.
#[test]
fn bridge_creation_rejects_a_program_that_can_never_release() {
    let make_tx = |operations| bridge_creation_with(ValidationProgram::new(operations));
    let amoy = amoy_chain_config().validation_program.operations;
    let replacing = |old: ValidationOp, new: ValidationOp| {
        let mut operations = amoy.clone();
        let index = operations.iter().position(|op| *op == old).unwrap();
        operations[index] = new;
        operations
    };

    let unreleasable = [
        vec![],
        // The amount stored under another name.
        replacing(
            ValidationOp::Store("amount".to_string()),
            ValidationOp::Store("ammount".to_string()),
        ),
        // The source contract read as a number.
        replacing(ValidationOp::LoadAddress, ValidationOp::LoadEvmU64),
        // A value popped before anything is pushed.
        [vec![ValidationOp::Pop], amoy.clone()].concat(),
    ];
    for operations in unreleasable {
        assert_eq!(
            AccountType::verify_incoming_transaction(&make_tx(operations.clone()), ACTIVATION),
            Err(TransactionError::InvalidData),
            "{operations:?}"
        );
    }
    assert_eq!(
        AccountType::verify_incoming_transaction(&make_tx(amoy), ACTIVATION),
        Ok(())
    );
}

#[test]
fn bridge_incoming_transfer_is_version_gated() {
    // A regular transfer to a bridge contract (user locking funds).
    let tx = Transaction::new_extended(
        Address::from([1u8; 20]),
        AccountType::Basic,
        vec![],
        Address::from([2u8; 20]),
        AccountType::Bridge,
        vec![],
        1000.try_into().unwrap(),
        0.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    );

    for_each_protocol_version(|v| {
        let result = AccountType::verify_incoming_transaction(&tx, v);
        if v < ACTIVATION {
            assert_eq!(result, Err(TransactionError::InvalidForRecipient));
        } else {
            assert_eq!(result, Ok(()));
        }
    });
}

#[test]
fn bridge_outgoing_is_version_gated() {
    // Empty sender_data fails to parse as OutgoingBridgeTransactionData, but
    // the version gate must fire before any parsing is attempted.
    let tx = Transaction::new_extended(
        Address::from([2u8; 20]),
        AccountType::Bridge,
        vec![],
        Address::from([3u8; 20]),
        AccountType::Basic,
        vec![],
        1000.try_into().unwrap(),
        0.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    );

    for_each_protocol_version(|v| {
        let result = AccountType::verify_outgoing_transaction(&tx, v);
        if v < ACTIVATION {
            assert_eq!(result, Err(TransactionError::InvalidForSender));
        } else {
            assert!(matches!(
                result,
                Err(TransactionError::InvalidSerialization(_))
            ));
        }
    });
}

// =====================================================================
// Oracle update signature integrity
// =====================================================================
//
// Authenticating an oracle `Update` takes two checks in two layers:
//
//   * this layer verifies the *signature* over the transaction content
//     (`IncomingOracleTransactionData::verify` -> `verify_transaction_signature`);
//   * `OracleContract::commit_incoming_transaction` then checks the signer *is the owner*
//     (`proof.is_signed_by(&self.owner)`, which only compares the derived address).
//
// Neither check is sufficient alone: without this one a valid owner signature could be lifted onto
// someone else's hashes; without the other, any well-signed update would be accepted. The owner
// half is covered by `it_rejects_update_from_non_owner` and friends in
// `primitives/account/tests/oracle_contract.rs`.

fn oracle_contract_address() -> Address {
    Address::from([1u8; 20])
}

fn any_hash(value: u8) -> AnyHash {
    AnyHash::Blake2b(AnyHash32::from([value; 32]))
}

/// Builds a signalling oracle `Update` carrying `hashes`. The signature is taken over the
/// transaction content with the proof field blanked, matching `verify_transaction_signature`.
fn oracle_update_tx(key: &KeyPair, hashes: Vec<AnyHash>) -> Transaction {
    let mut tx = unsigned_oracle_update_tx(hashes);
    let proof = SignatureProof::from_ed25519(key.public, key.sign(&tx.serialize_content()));
    tx.recipient_data =
        IncomingOracleTransactionData::set_signature_on_data(&tx.recipient_data, proof)
            .expect("failed to set signature on data");
    tx
}

/// The same transaction with the default (all-zero) proof left in place.
fn unsigned_oracle_update_tx(hashes: Vec<AnyHash>) -> Transaction {
    let data = IncomingOracleTransactionData::Update {
        hashes,
        proof: SignatureProof::default(),
    };
    Transaction::new_signaling(
        oracle_contract_address(),
        AccountType::Oracle,
        oracle_contract_address(),
        AccountType::Oracle,
        0.try_into().unwrap(),
        data.serialize_to_vec(),
        1,
        NetworkId::UnitAlbatross,
    )
}

/// Control: a correctly signed update passes, so the rejections below cannot be vacuous.
#[test]
fn oracle_update_accepts_a_correctly_signed_update() {
    let tx = oracle_update_tx(&key_pair(), vec![any_hash(1), any_hash(2)]);
    assert_eq!(
        AccountType::verify_incoming_transaction(&tx, ACTIVATION),
        Ok(())
    );
}

/// A signature is bound to the hashes it was made over. Lifting a valid signature onto a
/// different set of hashes must fail — otherwise anyone who observed one legitimate update could
/// attest arbitrary Merkle roots, and every burn proof verified against them would be forgeable.
#[test]
fn oracle_update_rejects_signature_over_different_hashes() {
    let key = key_pair();

    // A legitimate update, and the proof it carries.
    let signed_tx = oracle_update_tx(&key, vec![any_hash(1)]);
    let lifted_proof = match IncomingOracleTransactionData::parse(&signed_tx).unwrap() {
        IncomingOracleTransactionData::Update { proof, .. } => proof,
        other => panic!("expected an Update, got {other:?}"),
    };
    assert!(
        lifted_proof.is_signed_by(&Address::from(&key.public)),
        "sanity: the lifted proof really is the owner's"
    );

    // The attacker's hashes, carrying the owner's signature.
    let mut forged_tx = unsigned_oracle_update_tx(vec![any_hash(0xEE)]);
    forged_tx.recipient_data = IncomingOracleTransactionData::set_signature_on_data(
        &forged_tx.recipient_data,
        lifted_proof,
    )
    .expect("failed to set signature on data");

    assert_eq!(
        AccountType::verify_incoming_transaction(&forged_tx, ACTIVATION),
        Err(TransactionError::InvalidProof),
    );
}

/// An update carrying the default, all-zero proof must be rejected here rather than relying on the
/// account layer's owner-address comparison to catch it. The default Ed25519 key is a known
/// verification-wildcard hazard, so this pins that it never satisfies signature verification.
#[test]
fn oracle_update_rejects_unsigned_update() {
    let tx = unsigned_oracle_update_tx(vec![any_hash(1)]);
    assert_eq!(
        AccountType::verify_incoming_transaction(&tx, ACTIVATION),
        Err(TransactionError::InvalidProof),
    );
}

/// The owner signs a re-serialization of the data, but the chain refuses a repeated transaction by
/// the hash of its bytes. Data that decodes to a signed update or owner change without being its
/// canonical encoding would replay it under a new hash, so it is rejected.
#[test]
fn oracle_data_must_be_canonically_encoded() {
    let key = key_pair();
    let update = oracle_update_tx(&key, vec![any_hash(1)]);

    let mut change_owner = Transaction::new_signaling(
        oracle_contract_address(),
        AccountType::Oracle,
        oracle_contract_address(),
        AccountType::Oracle,
        0.try_into().unwrap(),
        IncomingOracleTransactionData::ChangeOwner {
            new_owner: Address::from([2u8; 20]),
            proof: SignatureProof::default(),
        }
        .serialize_to_vec(),
        1,
        NetworkId::UnitAlbatross,
    );
    let proof =
        SignatureProof::from_ed25519(key.public, key.sign(&change_owner.serialize_content()));
    change_owner.recipient_data =
        IncomingOracleTransactionData::set_signature_on_data(&change_owner.recipient_data, proof)
            .unwrap();

    // Each tx's data starts with its variant tag, and an update's then with its number of hashes,
    // both varints that also decode from an overlong encoding.
    let u = &update.recipient_data;
    let c = &change_owner.recipient_data;
    assert_eq!((u[..2].to_vec(), c[0]), (vec![0x00, 0x01], 0x01));
    let re_encodings = [
        (&update, [&[0x80, 0x00], &u[1..]].concat()),
        (&update, [&[0x00, 0x81, 0x00], &u[2..]].concat()),
        (&change_owner, [&[0x81, 0x00], &c[1..]].concat()),
    ];

    for (signed, data) in re_encodings {
        assert_eq!(
            AccountType::verify_incoming_transaction(signed, ACTIVATION),
            Ok(())
        );

        let mut tx = signed.clone();
        tx.recipient_data = data;
        assert_eq!(
            IncomingOracleTransactionData::parse(&tx)
                .unwrap()
                .serialize_to_vec(),
            signed.recipient_data,
            "decodes to the signed data"
        );
        assert_eq!(
            AccountType::verify_incoming_transaction(&tx, ACTIVATION),
            Err(TransactionError::InvalidData),
        );
    }
}

// =====================================================================
// Zero-value releases
// =====================================================================

/// A release moves NIM out of the bridge, so a zero value is meaningless — and worse than
/// meaningless, since it would consume the burn's nonce while paying nothing, permanently
/// stranding the real burn behind a nonce that can never be reused. Rejecting it at verification
/// keeps it out of a block entirely.
#[test]
fn bridge_outgoing_rejects_a_zero_value_release() {
    let key = key_pair();
    let mut bridge_data = OutgoingBridgeTransactionData {
        burn_proof: OutgoingTransaction {
            burn_transaction_data: vec![0xABu8; 44],
            merkle_proof: AnyMerkleProof::Blake2bPath(MerklePath::empty()),
            oracle_state_index: 0,
        },
        proof: SignatureProof::default(),
    };
    let mut tx = Transaction::new_extended(
        Address::from([2u8; 20]),
        AccountType::Bridge,
        bridge_data.serialize_to_vec(),
        Address::from([3u8; 20]),
        AccountType::Basic,
        vec![],
        Coin::ZERO,
        0.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    );
    let sig = key.sign(&tx.serialize_content());
    bridge_data.set_signature(SignatureProof::from_ed25519(key.public, sig));
    tx.sender_data = bridge_data.serialize_to_vec();

    assert_eq!(
        AccountType::verify_outgoing_transaction(&tx, ACTIVATION),
        Err(TransactionError::InvalidValue),
    );

    // The same transaction with a value is accepted, so the rejection is about the zero and not
    // about the rest of the shape.
    let mut funded = bridge_data.clone();
    funded.set_signature(SignatureProof::default());
    let mut tx = Transaction::new_extended(
        Address::from([2u8; 20]),
        AccountType::Bridge,
        funded.serialize_to_vec(),
        Address::from([3u8; 20]),
        AccountType::Basic,
        vec![],
        1.try_into().unwrap(),
        0.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    );
    let sig = key.sign(&tx.serialize_content());
    funded.set_signature(SignatureProof::from_ed25519(key.public, sig));
    tx.sender_data = funded.serialize_to_vec();

    assert_eq!(
        AccountType::verify_outgoing_transaction(&tx, ACTIVATION),
        Ok(())
    );
}

/// A release of 1 luna from the bridge at `[2; 20]`, signed by `key` inside its sender data and with
/// an empty `proof` field, to a recipient named as `recipient_type`, with `recipient_data` and
/// `flags`.
fn release_with(
    key: &KeyPair,
    recipient_type: AccountType,
    recipient_data: Vec<u8>,
    flags: TransactionFlags,
) -> Transaction {
    let mut bridge_data = OutgoingBridgeTransactionData {
        burn_proof: OutgoingTransaction {
            burn_transaction_data: vec![0xABu8; 44],
            merkle_proof: AnyMerkleProof::Blake2bPath(MerklePath::empty()),
            oracle_state_index: 0,
        },
        proof: SignatureProof::default(),
    };
    let mut tx = Transaction::new_extended(
        Address::from([2u8; 20]),
        AccountType::Bridge,
        bridge_data.serialize_to_vec(),
        Address::from([3u8; 20]),
        recipient_type,
        recipient_data,
        1.try_into().unwrap(),
        0.try_into().unwrap(),
        1,
        NetworkId::UnitAlbatross,
    );
    tx.flags = flags;
    let signature = key.sign(&tx.serialize_content());
    bridge_data.set_signature(SignatureProof::from_ed25519(key.public, signature));
    tx.sender_data = bridge_data.serialize_to_vec();
    tx
}

/// A release in the one form it may have: to a basic account, without recipient data or flags.
fn signed_release(key: &KeyPair) -> Transaction {
    release_with(key, AccountType::Basic, vec![], TransactionFlags::empty())
}

/// The target signs its release inside `sender_data`. The transaction's own `proof` field is
/// outside the hash and nobody signs it, so anyone who relays a release could fill it: a copy
/// padded up to a block body keeps the release's hash, and every history node would store it and
/// have to send it in history sync. A release's `proof` must be empty, even when it holds the
/// target's own signature over the release.
#[test]
fn bridge_outgoing_rejects_a_release_with_bytes_in_its_proof() {
    let key = key_pair();
    let release = signed_release(&key);
    assert_eq!(
        AccountType::verify_outgoing_transaction(&release, ACTIVATION),
        Ok(())
    );
    assert_eq!(release.verify(NetworkId::UnitAlbatross, ACTIVATION), Ok(()));

    let target_signature =
        SignatureProof::from_ed25519(key.public, key.sign(&release.serialize_content()));
    for proof in [
        vec![0],
        vec![0xAB; 90_000],
        target_signature.serialize_to_vec(),
    ] {
        let mut padded = release.clone();
        padded.proof = proof;
        assert_eq!(padded.hash::<Blake2bHash>(), release.hash::<Blake2bHash>());

        assert_eq!(
            AccountType::verify_outgoing_transaction(&padded, ACTIVATION),
            Err(TransactionError::InvalidProof),
            "a release with {} bytes in its proof field",
            padded.proof.len(),
        );
        assert_eq!(
            padded.verify(NetworkId::UnitAlbatross, ACTIVATION),
            Err(TransactionError::InvalidProof),
        );
    }
}

/// A release with bytes in its proof is refused for them even when its recipient is wrong too.
/// Every refusal is logged, and the proof check logs only the proof's length, so it comes first:
/// no node a padded release reaches writes the padding to its log.
#[test]
fn bridge_outgoing_checks_a_releases_proof_before_its_recipient() {
    let key = key_pair();
    let wrong_recipients = [
        release_with(&key, AccountType::HTLC, vec![], TransactionFlags::empty()),
        release_with(
            &key,
            AccountType::Basic,
            vec![0x42; 64],
            TransactionFlags::empty(),
        ),
        release_with(
            &key,
            AccountType::Basic,
            vec![],
            TransactionFlags::SIGNALING,
        ),
    ];
    for mut release in wrong_recipients {
        release.proof = vec![0xAB; 90_000];
        assert_eq!(
            AccountType::verify_outgoing_transaction(&release, ACTIVATION),
            Err(TransactionError::InvalidProof),
            "a release to {:?} with {} bytes of recipient data and flags {:?}",
            release.recipient_type,
            release.recipient_data.len(),
            release.flags,
        );
    }
}

/// The target signs its release, so the target's address is a key's: it holds a basic account or
/// nothing, and a basic account takes any value. A release naming its recipient as any other type
/// fails on the recipient's side in every block, and a failing release makes its block invalid,
/// while the mempool checks only the bridge's side. So such a release would sit in every mempool
/// and be dropped by every block producer. It is refused when verified.
#[test]
fn bridge_outgoing_rejects_a_release_to_anything_but_a_basic_account() {
    let key = key_pair();
    for recipient_type in [
        AccountType::Vesting,
        AccountType::HTLC,
        AccountType::Staking,
        AccountType::Oracle,
        AccountType::Bridge,
    ] {
        let release = release_with(&key, recipient_type, vec![], TransactionFlags::empty());
        assert_eq!(
            AccountType::verify_outgoing_transaction(&release, ACTIVATION),
            Err(TransactionError::InvalidForRecipient),
            "a release to a recipient named as {recipient_type:?}",
        );
        assert!(release
            .verify(NetworkId::UnitAlbatross, ACTIVATION)
            .is_err());
    }
}

/// The record says everything a release does, so a release carries neither recipient data nor
/// flags.
#[test]
fn bridge_outgoing_rejects_a_release_with_recipient_data_or_flags() {
    let key = key_pair();
    for len in [1, 64] {
        let release = release_with(
            &key,
            AccountType::Basic,
            vec![0x42; len],
            TransactionFlags::empty(),
        );
        assert_eq!(
            AccountType::verify_outgoing_transaction(&release, ACTIVATION),
            Err(TransactionError::InvalidForRecipient),
            "a release with {len} bytes of recipient data",
        );
        assert_eq!(
            release.verify(NetworkId::UnitAlbatross, ACTIVATION),
            Err(TransactionError::InvalidForRecipient),
        );
    }
    for flags in [
        TransactionFlags::CONTRACT_CREATION,
        TransactionFlags::SIGNALING,
    ] {
        let release = release_with(&key, AccountType::Basic, vec![], flags);
        assert_eq!(
            AccountType::verify_outgoing_transaction(&release, ACTIVATION),
            Err(TransactionError::InvalidForRecipient),
            "a release with flags {flags:?}",
        );
    }
}

/// A bridge is bound to one source chain, and two fields name it: `source_chain_id` on the
/// creation data, which the release path compares every burn's declared chain against, and
/// `chain_id` inside the `ChainConfig`, which nothing reads once the bridge exists. Creation
/// verification requires the two to agree and refuses a zero id; this test pins both checks.
///
/// A zero `source_chain_id` would lock funds outright: `ParsedBurnData` refuses a burn declaring
/// chain 0, so no release could ever match and the bridge would take deposits it can never pay
/// out. A disagreeing `chain_id` would be quieter: since nothing reads it after creation, a config
/// describing one chain while the bridge enforces another can only be caught here.
#[test]
fn bridge_creation_rejects_a_zero_or_inconsistent_source_chain_id() {
    let make_tx = |source_chain_id: u32, config_chain_id: u32| {
        let data = BridgeCreationData {
            owner: Address::from(&key_pair().public),
            oracle_address: Address::from([4u8; 20]),
            source_chain_id,
            chain_config: ChainConfig {
                chain_id: config_chain_id,
                hash_function: AnyHash::Blake2b(AnyHash32::from([0u8; 32])),
                address_format: AddressFormat::Ethereum,
                endianness: Endianness::LittleEndian,
                block_time: std::time::Duration::from_secs(60),
                validation_program: amoy_chain_config().validation_program,
                max_proof_depth: 64,
                source_contract: vec![0x5C; 20],
            },
        };
        Transaction::new_contract_creation(
            Address::from([1u8; 20]),
            AccountType::Basic,
            vec![],
            AccountType::Bridge,
            data.serialize_to_vec(),
            1000.try_into().unwrap(),
            0.try_into().unwrap(),
            1,
            NetworkId::UnitAlbatross,
        )
    };
    let verify = |tx| AccountType::verify_incoming_transaction(&tx, ACTIVATION);

    // Zero is refused whether or not the config agrees with it.
    assert_eq!(verify(make_tx(0, 0)), Err(TransactionError::InvalidData));
    assert_eq!(verify(make_tx(0, 1)), Err(TransactionError::InvalidData));

    // So is a non-zero id the config contradicts, in either direction.
    assert_eq!(verify(make_tx(1, 2)), Err(TransactionError::InvalidData));
    assert_eq!(
        verify(make_tx(80002, 1)),
        Err(TransactionError::InvalidData)
    );
    assert_eq!(
        verify(make_tx(1, 80002)),
        Err(TransactionError::InvalidData)
    );

    // Agreeing and non-zero is what a real deployment looks like, and is accepted — so the
    // rejections above are about the chain id and not about the rest of the creation data.
    assert_eq!(verify(make_tx(1, 1)), Ok(()));
    assert_eq!(verify(make_tx(80002, 80002)), Ok(()));
    assert_eq!(verify(make_tx(u32::MAX, u32::MAX)), Ok(()));
}

/// A release requires the record's source to equal `source_contract`, so a bridge created without
/// a usable one would take deposits it can never pay out. Creation refuses an empty address, one
/// that is not an address of the chain's format, and the zero address, which no contract has and
/// which unconfigured tooling tends to hold.
#[test]
fn bridge_creation_requires_a_source_contract() {
    let make_tx = |address_format: AddressFormat, source_contract: Vec<u8>| {
        let data = BridgeCreationData {
            owner: Address::from(&key_pair().public),
            oracle_address: Address::from([4u8; 20]),
            source_chain_id: 1,
            chain_config: ChainConfig {
                chain_id: 1,
                hash_function: AnyHash::Blake2b(AnyHash32::from([0u8; 32])),
                address_format,
                endianness: Endianness::LittleEndian,
                block_time: std::time::Duration::from_secs(60),
                validation_program: amoy_chain_config().validation_program,
                max_proof_depth: 64,
                source_contract,
            },
        };
        Transaction::new_contract_creation(
            Address::from([1u8; 20]),
            AccountType::Basic,
            vec![],
            AccountType::Bridge,
            data.serialize_to_vec(),
            1000.try_into().unwrap(),
            0.try_into().unwrap(),
            1,
            NetworkId::UnitAlbatross,
        )
    };
    let verify = |tx| AccountType::verify_incoming_transaction(&tx, ACTIVATION);

    for (address_format, source_contract) in [
        (AddressFormat::Ethereum, vec![]),
        (AddressFormat::Ethereum, vec![0x00; 20]),
        (AddressFormat::Ethereum, vec![0x5C; 19]),
        (AddressFormat::Ethereum, vec![0x5C; 32]),
        (AddressFormat::Nimiq, vec![0x5C; 21]),
        (AddressFormat::Bitcoin, vec![0x5C; 19]),
        (AddressFormat::Bitcoin, vec![0x00; 32]),
        (AddressFormat::Custom("other".to_string()), vec![]),
        (AddressFormat::Custom("other".to_string()), vec![0x5C; 65]),
    ] {
        assert_eq!(
            verify(make_tx(address_format.clone(), source_contract.clone())),
            Err(TransactionError::InvalidData),
            "{address_format:?} with source contract {}",
            hex::encode(&source_contract),
        );
    }

    // An address of the chain's format is accepted, so the rejections above are about the
    // source contract and not about the rest of the creation data.
    for (address_format, source_contract) in [
        (AddressFormat::Ethereum, vec![0x5C; 20]),
        (
            AddressFormat::Ethereum,
            [vec![0x00; 19], vec![0x01]].concat(),
        ),
        (AddressFormat::Nimiq, vec![0x5C; 20]),
        (AddressFormat::Bitcoin, vec![0x5C; 32]),
        (AddressFormat::Custom("other".to_string()), vec![0x5C; 1]),
    ] {
        assert_eq!(
            verify(make_tx(address_format.clone(), source_contract.clone())),
            Ok(()),
            "{address_format:?} with source contract {}",
            hex::encode(&source_contract),
        );
    }
}

/// A creation from `key`'s basic account with `flags` added, addressed and signed.
fn signed_creation(
    key: &KeyPair,
    recipient_type: AccountType,
    recipient_data: Vec<u8>,
    value: Coin,
    flags: TransactionFlags,
) -> Transaction {
    let mut tx = Transaction::new_contract_creation(
        Address::from(&key.public),
        AccountType::Basic,
        vec![],
        recipient_type,
        recipient_data,
        value,
        Coin::ZERO,
        1,
        NetworkId::UnitAlbatross,
    );
    tx.flags |= flags;
    tx.recipient = tx.contract_creation_address();
    tx.proof = SignatureProof::from_ed25519(key.public, key.sign(&tx.serialize_content()))
        .serialize_to_vec();
    tx
}

/// A signaling transaction has value 0, so a signaling creation would make an empty contract: an
/// oracle the accounts tree refuses to store, which panicked the node applying it, or an empty
/// bridge. Neither contract takes the flag on creation, whatever the value.
#[test]
fn creation_refuses_the_signaling_flag() {
    let key = key_pair();
    let oracle = OracleCreationData {
        owner: Address::from(&key.public),
        hash_count: 1,
        hash_algorithm: HashType::Blake2b,
    };
    let bridge = BridgeCreationData {
        owner: Address::from(&key.public),
        oracle_address: Address::from([4u8; 20]),
        source_chain_id: 1,
        chain_config: ChainConfig {
            chain_id: 1,
            hash_function: AnyHash::Keccak256(AnyHash32::from([0u8; 32])),
            address_format: AddressFormat::Ethereum,
            endianness: Endianness::LittleEndian,
            block_time: std::time::Duration::from_secs(60),
            validation_program: amoy_chain_config().validation_program,
            max_proof_depth: 64,
            source_contract: vec![0x5C; 20],
        },
    };
    for (recipient_type, data, value) in [
        (
            AccountType::Oracle,
            oracle.serialize_to_vec(),
            oracle.deposit(),
        ),
        (
            AccountType::Bridge,
            bridge.serialize_to_vec(),
            Coin::from_u64_unchecked(1),
        ),
    ] {
        let creation =
            |value, flags| signed_creation(&key, recipient_type, data.clone(), value, flags);

        // Control: the same creation without the flag passes.
        assert_eq!(
            creation(value, TransactionFlags::empty()).verify(NetworkId::UnitAlbatross, ACTIVATION),
            Ok(()),
            "{recipient_type:?}"
        );
        assert_eq!(
            creation(Coin::ZERO, TransactionFlags::SIGNALING)
                .verify(NetworkId::UnitAlbatross, ACTIVATION),
            Err(TransactionError::InvalidForRecipient),
            "{recipient_type:?} with value 0"
        );
        // The flag itself is refused, not only the value it brings.
        assert_eq!(
            AccountType::verify_incoming_transaction(
                &creation(value, TransactionFlags::SIGNALING),
                ACTIVATION
            ),
            Err(TransactionError::InvalidForRecipient),
            "{recipient_type:?} with value {value}"
        );
    }
}
