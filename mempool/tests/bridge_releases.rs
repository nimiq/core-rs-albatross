//! Bridge releases in the mempool.
//!
//! A release that fails makes its block invalid, so the mempool admits a release only if it would
//! succeed against the current state, holds one release per target, and evicts a pending release
//! once a block uses its nonce or overwrites the oracle slot its proof ends in. After a block, it
//! checks a pending release again from what admitting it found, without its program or path.

use std::sync::Arc;

use nimiq_block::Block;
use nimiq_keys::{Address, KeyPair, PrivateKey};
use nimiq_mempool::{config::MempoolConfig, mempool::Mempool, verify::VerifyErr};
use nimiq_primitives::{
    account::AccountError, coin::Coin, key_nibbles::KeyNibbles, transaction::TransactionError,
};
use nimiq_test_log::test;
use nimiq_test_utils::bridge::{
    blake2b, key, record_leaf, BridgeChain, ORACLE_DEPOSIT, TARGET_KEY,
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

/// A target can only release its next nonce, so the mempool holds one release per target: a second
/// release for the same target is refused, even a different transaction for the same burn, while
/// another target's release is admitted. A release that would fail is refused outright.
#[test(tokio::test)]
async fn the_mempool_refuses_a_second_release_per_target() {
    let chain = BridgeChain::new(10);
    let burn = chain.burn(&address(&target()), AMOUNT, 1);
    let other_burn = chain.burn(&address(&second_target()), AMOUNT, 1);
    chain.push_block(vec![
        chain.update(vec![record_leaf(&burn), record_leaf(&other_burn)])
    ]);
    let mempool = mempool(&chain);

    let release = chain.release(&target(), AMOUNT, burn.clone(), 0, &[]);
    assert_eq!(mempool.add_transaction(release.clone(), None).await, Ok(()));

    let variant = chain.release_with_fee(&target(), AMOUNT, 10, burn, 0, &[]);
    assert_eq!(
        mempool.add_transaction(variant, None).await,
        Err(VerifyErr::InvalidAccount(AccountError::InsufficientFunds {
            needed: Coin::from_u64_unchecked(2 * AMOUNT),
            balance: Coin::from_u64_unchecked(AMOUNT),
        })),
        "a second release for the same target must be refused",
    );

    let other_release = chain.release(&second_target(), AMOUNT, other_burn, 1, &[]);
    assert_eq!(
        mempool.add_transaction(other_release.clone(), None).await,
        Ok(())
    );

    // The target's next burn is not attested yet, so its release would fail.
    let next = chain.burn(&address(&target()), AMOUNT, 2);
    assert_eq!(
        mempool
            .add_transaction(chain.release(&target(), AMOUNT, next, 2, &[]), None)
            .await,
        Err(VerifyErr::InvalidAccount(AccountError::InvalidTransaction(
            TransactionError::InvalidData
        ))),
    );

    assert_eq!(pending(&mempool), sorted(vec![release, other_release]));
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
        Coin::from_u64_unchecked(ORACLE_DEPOSIT),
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
