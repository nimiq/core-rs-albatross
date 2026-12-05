//! Bridge releases in the mempool.
//!
//! A release that fails makes its block invalid, so the mempool admits a release only if it would
//! succeed against the current state, holds one release per target, and evicts a pending release
//! once a block uses its nonce or overwrites the oracle slot its proof ends in. After a block, it
//! checks a pending release again from what admitting it found, without its program or path.
//! Another release to the same target replaces the pending one if it pays enough more.
//! A copy of a release with bytes in its `proof` field is refused.

use std::sync::Arc;

use nimiq_block::Block;
use nimiq_hash::{Blake2bHash, Hash};
use nimiq_keys::{Address, KeyPair, PrivateKey};
use nimiq_mempool::{config::MempoolConfig, mempool::Mempool, verify::VerifyErr};
use nimiq_primitives::{
    account::AccountError, coin::Coin, key_nibbles::KeyNibbles, transaction::TransactionError,
};
use nimiq_test_log::test;
use nimiq_test_utils::bridge::{
    blake2b, burn_proof, key, oracle_deposit, record_leaf, release_tx, BridgeChain, BRIDGE_DEPOSIT,
    TARGET_KEY,
};
use nimiq_transaction::Transaction;
use nimiq_transaction_builder::TransactionBuilder;

const AMOUNT: u64 = 500;

fn target() -> KeyPair {
    key(TARGET_KEY)
}

fn second_target() -> KeyPair {
    KeyPair::from(PrivateKey::from([0xBBu8; 32]))
}

fn address(key: &KeyPair) -> Address {
    Address::from(&key.public)
}

fn mempool(chain: &BridgeChain) -> Mempool {
    Mempool::new(Arc::clone(&chain.node.blockchain), MempoolConfig::default())
}

/// Applies a block with `transactions` and tells the mempool about it, as consensus does.
fn adopt(chain: &BridgeChain, mempool: &Mempool, transactions: Vec<Transaction>) {
    let block: Block = chain.push_block(transactions);
    mempool.update(&[(block.hash(), block)], &[]);
}

fn pending(mempool: &Mempool) -> Vec<Transaction> {
    let mut transactions = mempool.get_transactions();
    transactions.sort();
    transactions
}

fn sorted(mut transactions: Vec<Transaction>) -> Vec<Transaction> {
    transactions.sort();
    transactions
}

fn luna(amount: u64) -> Coin {
    Coin::from_u64_unchecked(amount)
}

/// A target can only release its next nonce, so the mempool holds one release per target. Another
/// release to the target, here the same burn's at the same fee, is refused, while another target's
/// release is admitted. A release that would fail is refused outright.
#[test(tokio::test)]
async fn the_mempool_holds_one_release_per_target() {
    let chain = BridgeChain::new(10);
    let burn = chain.burn(&address(&target()), AMOUNT, 1);
    let other_burn = chain.burn(&address(&second_target()), AMOUNT, 1);
    chain.push_block(vec![
        chain.update(vec![record_leaf(&burn), record_leaf(&other_burn)])
    ]);
    let mempool = mempool(&chain);

    let release = chain.release(&target(), AMOUNT, burn.clone(), 0, &[]);
    assert_eq!(mempool.add_transaction(release.clone(), None).await, Ok(()));

    // Another transaction for the same burn, differing only in its validity start height.
    let variant = release_tx(
        &chain.bridge,
        &address(&target()),
        AMOUNT,
        burn_proof(burn, 0, &[]),
        &target(),
        chain.validity_start_height + 1,
    );
    assert_eq!(
        mempool.add_transaction(variant, None).await,
        Err(VerifyErr::FeeTooLowToReplace { needed: luna(1) }),
        "a second release for the same target must be refused",
    );

    // The other target's second burn is not attested, and its nonce is not the next one.
    let unattested = chain.burn(&address(&second_target()), AMOUNT, 2);
    assert_eq!(
        mempool
            .add_transaction(
                chain.release(&second_target(), AMOUNT, unattested, 2, &[]),
                None
            )
            .await,
        Err(VerifyErr::InvalidAccount(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        ))),
    );

    let other_release = chain.release(&second_target(), AMOUNT, other_burn, 1, &[]);
    assert_eq!(
        mempool.add_transaction(other_release.clone(), None).await,
        Ok(())
    );

    assert_eq!(pending(&mempool), sorted(vec![release, other_release]));
}

/// A copy of a release with bytes in its `proof` field has the release's hash, since the hash
/// leaves that field out. If the mempool admitted it, whoever relays a release first could pad it,
/// the signed release would then be refused as known, and blocks would carry the padding. The
/// mempool refuses the copy, and admits the release as signed.
#[test(tokio::test)]
async fn the_mempool_refuses_a_release_with_bytes_in_its_proof() {
    let chain = BridgeChain::new(10);
    let burn = chain.burn(&address(&target()), AMOUNT, 1);
    chain.push_block(vec![chain.update(vec![record_leaf(&burn)])]);
    let mempool = mempool(&chain);

    let release = chain.release(&target(), AMOUNT, burn, 0, &[]);
    let mut padded = release.clone();
    padded.proof = vec![0xAB; 90_000];
    assert_eq!(padded.hash::<Blake2bHash>(), release.hash::<Blake2bHash>());

    assert_eq!(
        mempool.add_transaction(padded, None).await,
        Err(VerifyErr::InvalidTransaction(
            TransactionError::InvalidProof
        )),
    );
    assert_eq!(mempool.add_transaction(release.clone(), None).await, Ok(()));

    // Equality leaves `proof` out too, so compare it on its own.
    let pending = pending(&mempool);
    assert_eq!(pending, vec![release]);
    assert!(pending[0].proof.is_empty());
}

/// Another release to a target replaces its pending release if it pays a fee higher by a tenth,
/// rounded up, and by one luna at least. The replaced release gives its reservation back: the
/// bridge holds exactly the two pending burns, and the replacement still fits. A release that
/// pays enough but would fail leaves the pending one, and a replaced release cannot come back.
/// After a block, the replacement is checked again from what admitting it found.
#[test(tokio::test)]
async fn a_release_paying_enough_more_replaces_the_pending_one() {
    let amount = BRIDGE_DEPOSIT / 2;
    let chain = BridgeChain::new(10);
    let burn = chain.burn(&address(&target()), amount, 1);
    let other_burn = chain.burn(&address(&second_target()), amount, 1);
    chain.push_block(vec![
        chain.update(vec![record_leaf(&burn), record_leaf(&other_burn)])
    ]);
    let mempool = mempool(&chain);

    let release_paying = |fee| chain.release_with_fee(&target(), amount, fee, burn.clone(), 0, &[]);
    let free = release_paying(0);
    let other_release = chain.release(&second_target(), amount, other_burn, 1, &[]);
    assert_eq!(mempool.add_transaction(free.clone(), None).await, Ok(()));
    assert_eq!(
        mempool.add_transaction(other_release.clone(), None).await,
        Ok(())
    );

    assert_eq!(
        mempool.add_transaction(release_paying(1), None).await,
        Ok(())
    );
    assert_eq!(
        mempool.add_transaction(release_paying(100), None).await,
        Ok(())
    );
    assert_eq!(
        mempool.add_transaction(release_paying(109), None).await,
        Err(VerifyErr::FeeTooLowToReplace { needed: luna(110) }),
    );
    let bumped = release_paying(110);
    assert_eq!(mempool.add_transaction(bumped.clone(), None).await, Ok(()));
    assert_eq!(
        pending(&mempool),
        sorted(vec![bumped.clone(), other_release.clone()])
    );

    // The target's next burn is not attested, so its release would fail, whatever it pays.
    let next = chain.burn(&address(&target()), amount, 2);
    assert_eq!(
        mempool
            .add_transaction(
                chain.release_with_fee(&target(), amount, 1_000, next, 0, &[]),
                None
            )
            .await,
        Err(VerifyErr::InvalidAccount(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        ))),
    );
    assert_eq!(
        mempool.add_transaction(free, None).await,
        Err(VerifyErr::FeeTooLowToReplace { needed: luna(121) }),
        "a replaced release must not come back, as from a peer that still holds it",
    );
    assert_eq!(
        pending(&mempool),
        sorted(vec![bumped.clone(), other_release.clone()])
    );

    adopt(&chain, &mempool, vec![chain.lock(AMOUNT)]);
    assert_eq!(
        pending(&mempool),
        sorted(vec![bumped.clone(), other_release.clone()])
    );

    // The next block takes the replacement.
    let (transactions, _) = mempool.get_transactions_for_block(usize::MAX);
    assert_eq!(
        sorted(transactions.clone()),
        sorted(vec![bumped, other_release])
    );
    adopt(&chain, &mempool, transactions);
    assert_eq!(chain.luna(&address(&target())), amount - 110);
    assert_eq!(chain.luna(&address(&second_target())), amount);
    assert_eq!(chain.luna(&chain.bridge), AMOUNT);
    assert_eq!(pending(&mempool), vec![]);
}

/// A replacement takes the place of the release it replaces, so it is admitted when the bridge has
/// as many pending transactions as the mempool holds per sender.
#[test(tokio::test)]
async fn a_replacement_is_admitted_at_the_sender_limit() {
    let chain = BridgeChain::new(10);
    let burn = chain.burn(&address(&target()), AMOUNT, 1);
    let other_burn = chain.burn(&address(&second_target()), AMOUNT, 1);
    chain.push_block(vec![
        chain.update(vec![record_leaf(&burn), record_leaf(&other_burn)])
    ]);
    let mempool = Mempool::new(
        Arc::clone(&chain.node.blockchain),
        MempoolConfig {
            tx_per_sender_limit: 1,
            ..Default::default()
        },
    );

    let release = chain.release(&target(), AMOUNT, burn.clone(), 0, &[]);
    assert_eq!(mempool.add_transaction(release, None).await, Ok(()));
    let bumped = chain.release_with_fee(&target(), AMOUNT, 1, burn, 0, &[]);
    assert_eq!(mempool.add_transaction(bumped.clone(), None).await, Ok(()));
    assert_eq!(
        mempool
            .add_transaction(
                chain.release(&second_target(), AMOUNT, other_burn, 1, &[]),
                None
            )
            .await,
        Err(VerifyErr::SenderLimitReached),
    );
    assert_eq!(pending(&mempool), vec![bumped]);
}

/// A pending release is evicted once a block uses its nonce, here through another release of the
/// same burn that reached the block producer first. Other targets' releases stay.
#[test(tokio::test)]
async fn the_mempool_evicts_a_release_once_its_nonce_is_used() {
    let chain = BridgeChain::new(10);
    let burn = chain.burn(&address(&target()), AMOUNT, 1);
    let other_burn = chain.burn(&address(&second_target()), AMOUNT, 1);
    chain.push_block(vec![
        chain.update(vec![record_leaf(&burn), record_leaf(&other_burn)])
    ]);
    let mempool = mempool(&chain);

    let release = chain.release(&target(), AMOUNT, burn.clone(), 0, &[]);
    let other_release = chain.release(&second_target(), AMOUNT, other_burn, 1, &[]);
    assert_eq!(mempool.add_transaction(release, None).await, Ok(()));
    assert_eq!(
        mempool.add_transaction(other_release.clone(), None).await,
        Ok(())
    );

    let variant = chain.release_with_fee(&target(), AMOUNT, 10, burn, 0, &[]);
    adopt(&chain, &mempool, vec![variant]);

    assert_eq!(pending(&mempool), vec![other_release]);
}

/// A pending release is evicted once an oracle update overwrites the slot its proof ends in. The
/// same burn's release with its proof extended by the overwriting value is admitted in its place.
#[test(tokio::test)]
async fn the_mempool_evicts_a_release_once_its_slot_is_overwritten() {
    // One slot, so every update overwrites the slot of the one before.
    let chain = BridgeChain::new(1);
    let burn = chain.burn(&address(&target()), AMOUNT, 1);
    chain.push_block(vec![chain.update(vec![record_leaf(&burn)])]);
    let mempool = mempool(&chain);

    let release = chain.release(&target(), AMOUNT, burn.clone(), 0, &[]);
    assert_eq!(mempool.add_transaction(release, None).await, Ok(()));

    let later_root = blake2b(b"a later root");
    adopt(
        &chain,
        &mempool,
        vec![chain.update(vec![later_root.clone()])],
    );
    assert_eq!(pending(&mempool), vec![]);

    let extended = chain.release(&target(), AMOUNT, burn, 0, &[later_root]);
    assert_eq!(
        mempool.add_transaction(extended.clone(), None).await,
        Ok(())
    );
    assert_eq!(pending(&mempool), vec![extended]);
}

/// The releases of one bridge are checked one by one after a block, so a block that leaves them in
/// different states evicts exactly the ones it invalidates: here the two whose slots an update
/// overwrites and the one whose nonce another release uses. An evicted release's reservation is
/// given back, so its burn's release with an extended proof is admitted again.
#[test(tokio::test)]
async fn the_mempool_checks_each_pending_release_of_a_bridge_again() {
    // Four slots, one per release, so that a two-value update overwrites the first two.
    let chain = BridgeChain::new(4);
    let targets: Vec<KeyPair> = (1..=4u8)
        .map(|i| KeyPair::from(PrivateKey::from([i; 32])))
        .collect();
    let burns: Vec<Vec<u8>> = targets
        .iter()
        .map(|target| chain.burn(&address(target), AMOUNT, 1))
        .collect();
    chain.push_block(vec![
        chain.update(burns.iter().map(|burn| record_leaf(burn)).collect())
    ]);
    let mempool = mempool(&chain);

    let releases: Vec<Transaction> = targets
        .iter()
        .zip(&burns)
        .enumerate()
        .map(|(index, (target, burn))| {
            chain.release(target, AMOUNT, burn.clone(), index as u64, &[])
        })
        .collect();
    for release in &releases {
        assert_eq!(mempool.add_transaction(release.clone(), None).await, Ok(()));
    }

    adopt(&chain, &mempool, vec![chain.lock(AMOUNT)]);
    assert_eq!(
        pending(&mempool),
        sorted(releases.clone()),
        "a lock leaves them all valid"
    );

    let later_roots = vec![blake2b(b"root 4"), blake2b(b"root 5")];
    let variant = chain.release_with_fee(&targets[2], AMOUNT, 10, burns[2].clone(), 2, &[]);
    adopt(
        &chain,
        &mempool,
        vec![variant, chain.update(later_roots.clone())],
    );
    assert_eq!(pending(&mempool), vec![releases[3].clone()]);

    let extended = chain.release(&targets[0], AMOUNT, burns[0].clone(), 0, &later_roots[..1]);
    assert_eq!(
        mempool.add_transaction(extended.clone(), None).await,
        Ok(())
    );
    assert_eq!(
        pending(&mempool),
        sorted(vec![extended, releases[3].clone()])
    );
}

/// A pending release is checked against its bridge's oracle as the chain now holds it, so it is
/// evicted once the oracle's owner withdraws the oracle, which deletes it.
#[test(tokio::test)]
async fn the_mempool_evicts_a_release_once_its_oracle_is_withdrawn() {
    let chain = BridgeChain::new(10);
    let burn = chain.burn(&address(&target()), AMOUNT, 1);
    chain.push_block(vec![chain.update(vec![record_leaf(&burn)])]);
    let mempool = mempool(&chain);

    let release = chain.release(&target(), AMOUNT, burn, 0, &[]);
    assert_eq!(mempool.add_transaction(release.clone(), None).await, Ok(()));

    let withdrawal = TransactionBuilder::new_delete_oracle(
        &chain.owner,
        chain.oracle.clone(),
        address(&chain.owner),
        Coin::from_u64_unchecked(oracle_deposit(10)),
        Coin::ZERO,
        chain.validity_start_height,
        chain.node.blockchain.read().network_id,
    )
    .unwrap();
    adopt(&chain, &mempool, vec![withdrawal]);
    assert_eq!(pending(&mempool), vec![]);

    assert_eq!(
        mempool.add_transaction(release, None).await,
        Err(VerifyErr::InvalidAccount(AccountError::InvalidForSender)),
    );
}

// A node that is still syncing its accounts tree may hold the bridge but not every account or
// entry a release is checked against. It has to refuse the release, not panic: `pushTransaction`
// reaches the mempool without checking that consensus is established.

/// A bridge chain whose bridge sorts before its oracle in the accounts tree, so that a node syncing
/// the tree in key order can hold the bridge without the oracle.
fn chain_with_bridge_before_oracle() -> BridgeChain {
    (1..=64)
        .map(BridgeChain::new)
        .find(|chain| KeyNibbles::from(&chain.bridge) < KeyNibbles::from(&chain.oracle))
        .expect("some oracle size puts the bridge first")
}

/// A release of a burn nobody made, signed by `signer` for its own address. The record names the
/// bridge, so the release gets as far as reading the nonce store and the oracle.
fn forged_release(chain: &BridgeChain, signer: &KeyPair, nonce: u64) -> Transaction {
    let burn = chain.burn(&address(signer), AMOUNT, nonce);
    chain.release(signer, AMOUNT, burn, 0, &[])
}

/// A node that has synced the bridge but not its oracle cannot check a release, so it refuses it,
/// as a node with the whole tree refuses this one for its unwritten oracle index.
#[test(tokio::test)]
async fn a_syncing_node_refuses_a_release_whose_oracle_it_has_not_synced() {
    let chain = chain_with_bridge_before_oracle();
    let signer = KeyPair::from(PrivateKey::from([0xA7u8; 32]));

    assert_eq!(
        mempool(&chain)
            .add_transaction(forged_release(&chain, &signer, 1), None)
            .await,
        Err(VerifyErr::InvalidAccount(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        ))),
    );

    let bridge = KeyNibbles::from(&chain.bridge);
    let oracle = KeyNibbles::from(&chain.oracle);
    let node =
        chain.syncing_node(|end| bridge < *end && !bridge.is_prefix_of(end) && *end <= oracle);
    assert!(node
        .blockchain
        .read()
        .get_account_if_complete(&chain.oracle)
        .is_none());

    let mempool = Mempool::new(Arc::clone(&node.blockchain), MempoolConfig::default());
    assert_eq!(
        mempool
            .add_transaction(forged_release(&chain, &signer, 1), None)
            .await,
        Err(VerifyErr::NoConsensus),
    );
}

/// A node whose synced part of the tree ends inside the bridge's nonce store cannot read the
/// target's last nonce, so it refuses the target's release.
#[test(tokio::test)]
async fn a_syncing_node_refuses_a_release_whose_nonce_it_has_not_synced() {
    let chain = BridgeChain::new(10);
    let burn = chain.burn(&address(&target()), AMOUNT, 1);
    chain.push_block(vec![chain.update(vec![record_leaf(&burn)])]);
    chain.push_block(vec![chain.release(&target(), AMOUNT, burn, 0, &[])]);

    // The target's nonce is the only entry in the bridge's store, so a chunk ending inside the store
    // ends at it.
    let bridge = KeyNibbles::from(&chain.bridge);
    let node = chain.syncing_node(|end| bridge < *end && bridge.is_prefix_of(end));

    let mempool = Mempool::new(Arc::clone(&node.blockchain), MempoolConfig::default());
    assert_eq!(
        mempool
            .add_transaction(forged_release(&chain, &target(), 2), None)
            .await,
        Err(VerifyErr::NoConsensus),
    );
}
