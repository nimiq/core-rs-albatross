//! A replayed oracle update is refused, on a real chain.
//!
//! An oracle update carries no nonce: the owner's signature covers the transaction, and the oracle
//! appends whatever an owner-signed update holds, the same root again included. What stops an
//! applied update from being written a second time is the chain refusing a transaction it has
//! already included within the validity window, so these tests pin that refusal for the oracle.
//!
//! The chain recognizes a transaction by the hash of its bytes, while the owner's signature is
//! checked over a re-serialization of the update. The update must therefore be canonically
//! encoded, or its sender could re-encode an applied one into bytes the chain has not seen.

use nimiq_account::{Account, OracleContract};
use nimiq_block::BlockError;
use nimiq_blockchain_interface::{AbstractBlockchain, PushError};
use nimiq_hash::{Blake2bHash, Hash};
use nimiq_primitives::{policy::Policy, transaction::TransactionError};
use nimiq_serde::{Deserialize, Serialize};
use nimiq_test_log::test;
use nimiq_test_utils::bridge::{blake2b, funds, oracle_slots, BridgeChain};
use nimiq_transaction::{
    account::{htlc_contract::AnyHash, oracle_contract::IncomingOracleTransactionData},
    SignatureProof, Transaction,
};

const HASH_COUNT: u16 = 4;

fn oracle(chain: &BridgeChain) -> OracleContract {
    match chain
        .node
        .blockchain
        .read()
        .get_account_if_complete(&chain.oracle)
    {
        Some(Account::Oracle(oracle)) => oracle,
        other => panic!("expected an oracle contract, found {other:?}"),
    }
}

/// The oracle exactly as it sits in the tree: its account and the value of every slot.
fn state(chain: &BridgeChain) -> (Vec<u8>, Vec<AnyHash>) {
    let oracle = oracle(chain);
    let slots = oracle_slots(
        &chain.node.blockchain.read().state.accounts,
        &chain.oracle,
        &oracle,
    );
    (oracle.serialize_to_vec(), slots)
}

fn root(label: &str) -> AnyHash {
    blake2b(label.as_bytes())
}

/// The update as anyone who saw it can resubmit it: the exact bytes it was included with.
fn replay_of(update: &Transaction) -> Transaction {
    let bytes = update.serialize_to_vec();
    let replay = Transaction::deserialize_from_vec(&bytes).unwrap();
    assert_eq!(replay.serialize_to_vec(), bytes);
    replay
}

/// Asserts that `replay` is, on its own, still a valid transaction that the oracle's owner signed,
/// so that only the duplicate check stands between it and the oracle.
fn assert_valid_on_its_own(chain: &BridgeChain, replay: &Transaction) {
    let owner = oracle(chain).owner;
    let blockchain = chain.node.blockchain.read();
    assert_eq!(
        replay
            .clone()
            .verify(blockchain.network_id(), blockchain.protocol_version()),
        Ok(())
    );
    let IncomingOracleTransactionData::Update { proof, .. } =
        IncomingOracleTransactionData::parse(replay).unwrap()
    else {
        panic!("expected an update");
    };
    assert!(proof.is_signed_by(&owner));
}

#[test]
fn an_applied_update_resubmitted_byte_for_byte_is_refused() {
    let chain = BridgeChain::new(HASH_COUNT);
    let first = root("first");
    let update = chain.update(vec![first.clone()]);
    chain.push_block(vec![update.clone()]);

    let applied = oracle(&chain);
    let applied_state = state(&chain);
    assert_eq!(applied.latest_index, Some(0));
    assert_eq!(applied_state.1[0], first.zero_of_same_type().digest(&first));

    let replay = replay_of(&update);
    assert_valid_on_its_own(&chain, &replay);

    let head = chain.node.blockchain.read().head_hash();
    let block = chain.produce_block(vec![replay]);
    assert_eq!(chain.node.push(block), Err(PushError::DuplicateTransaction));

    assert_eq!(chain.node.blockchain.read().head_hash(), head);
    assert_eq!(state(&chain), applied_state);
}

#[test]
fn an_applied_update_stays_refused_after_later_updates() {
    let chain = BridgeChain::new(HASH_COUNT);
    let update = chain.update(vec![root("first")]);
    chain.push_block(vec![update.clone()]);

    // Later updates move the ring on, and an empty block puts more distance between the update
    // and its replay, still inside the update's validity window.
    chain.push_block(vec![chain.update(vec![root("second")])]);
    chain.push_block(vec![]);
    chain.push_block(vec![chain.update(vec![root("third")])]);
    assert!(
        chain.node.blockchain.read().block_number()
            < update.validity_start_height + Policy::transaction_validity_window_blocks()
    );

    let before = oracle(&chain);
    let before_state = state(&chain);
    assert_eq!(before.latest_index, Some(2));

    let replay = replay_of(&update);
    assert_valid_on_its_own(&chain, &replay);

    let block = chain.produce_block(vec![replay]);
    assert_eq!(chain.node.push(block), Err(PushError::DuplicateTransaction));
    assert_eq!(state(&chain), before_state);
}

#[test]
fn an_update_included_twice_in_one_block_is_refused() {
    let chain = BridgeChain::new(HASH_COUNT);
    let update = chain.update(vec![root("first")]);
    let before_state = state(&chain);

    let block = chain.produce_block(vec![update.clone(), replay_of(&update)]);
    assert_eq!(
        chain.node.push(block),
        Err(PushError::InvalidBlock(BlockError::DuplicateTransaction))
    );
    assert_eq!(state(&chain), before_state);
}

/// `update` with its data replaced by `data`, signed again by the relayer that sent it. Only the
/// update's sender can make this transaction, and it keeps the owner's signature.
fn re_encoded(update: &Transaction, data: Vec<u8>) -> Transaction {
    let relayer = funds();
    let mut tx = update.clone();
    tx.recipient_data = data;
    tx.proof = SignatureProof::from_ed25519(relayer.public, relayer.sign(&tx.serialize_content()))
        .serialize_to_vec();
    tx
}

#[test]
fn an_applied_update_re_encoded_by_its_sender_is_refused() {
    let chain = BridgeChain::new(HASH_COUNT);
    let update = chain.update(vec![root("first")]);
    chain.push_block(vec![update.clone()]);
    let applied_state = state(&chain);

    // The data starts with the update's variant tag, 0, and its number of hashes, 1, each a
    // varint that also decodes from an overlong encoding.
    let data = &update.recipient_data;
    assert_eq!(data[..2], [0x00, 0x01]);
    let overlong_tag = [&[0x80, 0x00], &data[1..]].concat();
    let overlong_count = [&[0x00, 0x81, 0x00], &data[2..]].concat();

    for data in [overlong_tag, overlong_count] {
        let replay = re_encoded(&update, data);
        assert_eq!(
            IncomingOracleTransactionData::parse(&replay)
                .unwrap()
                .serialize_to_vec(),
            update.recipient_data,
            "the same update, owner signature included"
        );
        assert_ne!(
            replay.hash::<Blake2bHash>(),
            update.hash::<Blake2bHash>(),
            "a transaction the duplicate check has not seen"
        );

        let block = chain.produce_block(vec![replay]);
        assert_eq!(
            chain.node.push(block),
            Err(PushError::InvalidBlock(BlockError::InvalidTransaction(
                TransactionError::InvalidData
            )))
        );
        assert_eq!(state(&chain), applied_state);
    }
}
