//! A release that names a recipient type other than `Basic`.
//!
//! The target signs its release, so the recipient is the address of a key and holds a basic account
//! (or none). A release naming it as a `Bridge` would fail on the recipient's side in every block,
//! while the mempool runs only the bridge's checks. A failing release makes its block invalid, so
//! the producer would drop it and hand it back to the mempool, block after block. The producer also
//! puts every release ahead of every other transaction, and once dropping costs more than
//! `MAX_REEXECUTED_TRANSACTIONS` re-executions it cuts the body at the first unappliable one, which
//! leaves every transaction behind it out. `Transaction::verify` therefore admits a release only to
//! a basic account, and these tests pin what that prevents.

use std::{collections::HashSet, sync::Arc};

use nimiq_block::{Block, MicroBlock};
use nimiq_hash::{Blake2bHash, Hash};
use nimiq_keys::{Address, KeyPair, PrivateKey};
use nimiq_mempool::{config::MempoolConfig, mempool::Mempool, verify::VerifyErr};
use nimiq_primitives::{account::AccountType, coin::Coin};
use nimiq_serde::Serialize;
use nimiq_test_log::test;
use nimiq_test_utils::bridge::{
    blake2b, blake2b_path, burn_proof, funds, record_leaf, release_tx_with_fee, BridgeChain,
};
use nimiq_transaction::{
    account::{
        bridge_contract::{AnyMerkleProof, OutgoingBridgeTransactionData, OutgoingTransaction},
        htlc_contract::{AnyHash, AnyHash32},
    },
    SignatureProof, Transaction,
};
use nimiq_transaction_builder::TransactionBuilder;

/// Releases that succeed. Each pays 1 luna to its target and a 1 luna fee, so they sort ahead of
/// the zero-fee releases below.
const SUCCEEDING: usize = 40;
/// Releases that name their recipient as a bridge. Each releases 1 luna, without a fee.
const NEVER_APPLIABLE: usize = 60;
/// Oracle slots: every record gets its own index and none is overwritten.
const HASH_COUNT: u16 = 160;
/// Hashes per oracle update, so that an update's data stays within the recipient data limit.
const HASHES_PER_UPDATE: usize = 40;

fn keypair(kind: u8, index: usize) -> KeyPair {
    let mut seed = [0x5Au8; 32];
    seed[0] = kind;
    seed[1] = index as u8;
    KeyPair::from(PrivateKey::from(seed))
}

fn succeeding_target(index: usize) -> KeyPair {
    keypair(0xA1, index)
}

fn never_appliable_target(index: usize) -> KeyPair {
    keypair(0xB2, index)
}

fn address(key: &KeyPair) -> Address {
    Address::from(&key.public)
}

/// `release_tx_with_fee` with the recipient named as a bridge instead of a basic account. Signed by
/// the target, as every release is.
fn release_to_a_bridge_recipient(
    chain: &BridgeChain,
    target: &KeyPair,
    amount: u64,
    oracle_state_index: u64,
) -> Transaction {
    let burn = chain.burn(&address(target), amount, 1);
    signed_release_to_a_bridge_recipient(
        chain,
        target,
        amount,
        burn_proof(burn, oracle_state_index, &[]),
    )
}

/// A release of `amount` luna without a fee, carrying `burn_proof`, whose recipient is named as a
/// bridge. Signed by `target`.
fn signed_release_to_a_bridge_recipient(
    chain: &BridgeChain,
    target: &KeyPair,
    amount: u64,
    burn_proof: OutgoingTransaction,
) -> Transaction {
    let mut bridge_data = OutgoingBridgeTransactionData {
        burn_proof,
        proof: SignatureProof::default(),
    };
    let mut tx = Transaction::new_extended(
        chain.bridge.clone(),
        AccountType::Bridge,
        bridge_data.serialize_to_vec(),
        address(target),
        AccountType::Bridge,
        vec![],
        Coin::from_u64_unchecked(amount),
        Coin::ZERO,
        chain.validity_start_height,
        chain.node.blockchain.read().network_id,
    );
    bridge_data.set_signature(SignatureProof::from_ed25519(
        target.public,
        target.sign(&tx.serialize_content()),
    ));
    tx.sender_data = bridge_data.serialize_to_vec();
    tx
}

/// A plain transfer that pays a high fee: it outbids every release.
fn transfer(chain: &BridgeChain, value: u64) -> Transaction {
    TransactionBuilder::new_basic(
        &funds(),
        Address::from([0x77u8; 20]),
        Coin::from_u64_unchecked(value),
        Coin::from_u64_unchecked(1_000),
        chain.validity_start_height,
        chain.node.blockchain.read().network_id,
    )
    .unwrap()
}

/// The records of the scenario, attested by the oracle, each at its own index.
struct Scenario {
    chain: BridgeChain,
    /// Oracle index of the record of `succeeding_target(i)` with nonce `n`, at `[n - 1][i]`.
    succeeding_index: Vec<Vec<u64>>,
    /// Oracle index of the record of `never_appliable_target(i)`.
    never_appliable_index: Vec<u64>,
}

impl Scenario {
    /// Attests, before anything else, nonces 1 and 2 of every succeeding target and nonce 1 of
    /// every never-appliable one.
    fn new() -> Self {
        let chain = BridgeChain::new(HASH_COUNT);
        let mut leaves = vec![];
        let mut next_index = 0u64;
        let mut succeeding_index = vec![];
        for nonce in 1..=2u64 {
            let mut indices = vec![];
            for i in 0..SUCCEEDING {
                leaves.push(record_leaf(&chain.burn(
                    &address(&succeeding_target(i)),
                    2,
                    nonce,
                )));
                indices.push(next_index);
                next_index += 1;
            }
            succeeding_index.push(indices);
        }
        let mut never_appliable_index = vec![];
        for i in 0..NEVER_APPLIABLE {
            leaves.push(record_leaf(&chain.burn(
                &address(&never_appliable_target(i)),
                1,
                1,
            )));
            never_appliable_index.push(next_index);
            next_index += 1;
        }
        assert!(leaves.len() <= HASH_COUNT as usize);
        let updates = leaves
            .chunks(HASHES_PER_UPDATE)
            .map(|hashes| chain.update(hashes.to_vec()))
            .collect();
        chain.push_block(updates);
        Scenario {
            chain,
            succeeding_index,
            never_appliable_index,
        }
    }

    fn succeeding_release(&self, i: usize, nonce: u64) -> Transaction {
        let target = succeeding_target(i);
        release_tx_with_fee(
            &self.chain.bridge,
            &address(&target),
            1,
            1,
            burn_proof(
                self.chain.burn(&address(&target), 2, nonce),
                self.succeeding_index[nonce as usize - 1][i],
                &[],
            ),
            &target,
            self.chain.validity_start_height,
        )
    }

    fn never_appliable_release(&self, i: usize) -> Transaction {
        release_to_a_bridge_recipient(
            &self.chain,
            &never_appliable_target(i),
            1,
            self.never_appliable_index[i],
        )
    }
}

/// One block slot as a validator fills it (`validator/src/micro.rs`): takes the transactions from
/// the mempool, produces the block, hands back what it left out, and the block is then applied and
/// reported to the mempool, as consensus does. Returns the hashes of the transactions in the block.
fn produce_and_adopt(chain: &BridgeChain, mempool: &Mempool) -> HashSet<Blake2bHash> {
    let (selected, _) = mempool.get_transactions_for_block(MicroBlock::get_available_bytes(&[]));
    let block = chain.produce_block(selected.clone());
    let included: HashSet<Blake2bHash> = block
        .unwrap_micro_ref()
        .body
        .as_ref()
        .unwrap()
        .transactions
        .iter()
        .map(|tx| tx.get_raw_transaction().hash::<Blake2bHash>())
        .collect();
    let returned: Vec<Transaction> = selected
        .into_iter()
        .filter(|tx| !included.contains(&tx.hash::<Blake2bHash>()))
        .collect();
    {
        let blockchain = chain.node.blockchain.read();
        mempool.return_transactions_locked(&blockchain, returned);
    }
    let block: Block = chain.push_block_produced(block);
    mempool.update(&[(block.hash(), block)], &[]);
    included
}

trait PushProduced {
    fn push_block_produced(&self, block: Block) -> Block;
}

impl PushProduced for BridgeChain {
    fn push_block_produced(&self, block: Block) -> Block {
        assert_eq!(
            self.node.push(block.clone()),
            Ok(nimiq_blockchain_interface::PushResult::Extended)
        );
        block
    }
}

fn mempool(chain: &BridgeChain) -> Mempool {
    Mempool::new(Arc::clone(&chain.node.blockchain), MempoolConfig::default())
}

/// A release must be appliable in a block if the mempool admits it: a release that fails makes its
/// block invalid. One that names its recipient, a basic account, as a bridge can never be applied,
/// so the mempool refuses it.
#[test(tokio::test)]
async fn a_release_to_a_recipient_that_cannot_take_it_is_refused_by_the_mempool() {
    let scenario = Scenario::new();
    let mempool = mempool(&scenario.chain);

    let release = scenario.never_appliable_release(0);
    let admitted = mempool.add_transaction(release.clone(), None).await;

    // The same release produced into a block: the producer must drop it, whatever the mempool did.
    let block = scenario.chain.produce_block(vec![release.clone()]);
    let in_block = block
        .unwrap_micro_ref()
        .body
        .as_ref()
        .unwrap()
        .transactions
        .len();
    assert_eq!(in_block, 0, "the release can never be applied in a block");

    assert!(
        admitted.is_err(),
        "the mempool admitted a release that no block can hold: {admitted:?}",
    );
}

/// Control: releases that succeed and a high-fee transfer, with nothing unappliable among them. The
/// transfer lands in the next block next to the releases.
#[test(tokio::test)]
async fn control_releases_and_a_transfer_land_together() {
    let scenario = Scenario::new();
    let chain = &scenario.chain;
    let mempool = mempool(chain);

    for i in 0..SUCCEEDING {
        mempool
            .add_transaction(scenario.succeeding_release(i, 1), None)
            .await
            .unwrap();
    }
    let transfer = transfer(chain, 100);
    mempool
        .add_transaction(transfer.clone(), None)
        .await
        .unwrap();

    let included = produce_and_adopt(chain, &mempool);
    assert!(included.contains(&transfer.hash::<Blake2bHash>()));
    assert_eq!(included.len(), SUCCEEDING + 1);
}

/// Anyone who can get a record attested (here: with a bridge and oracle of their own) can sign
/// releases that can never be applied. If the mempool held them behind a few dozen releases that
/// succeed, every block producer would cut its body after the releases, and no other transaction
/// would land, however high its fee, block after block, at no cost to the never-appliable releases.
/// A high-fee transfer lands in both blocks.
#[test(tokio::test)]
async fn releases_that_can_never_land_do_not_keep_other_transactions_out_of_blocks() {
    let scenario = Scenario::new();
    let chain = &scenario.chain;
    let mempool = mempool(chain);

    // Whether the mempool admits these is the other test's question; here only what follows counts.
    let mut admitted = 0;
    for i in 0..NEVER_APPLIABLE {
        if mempool
            .add_transaction(scenario.never_appliable_release(i), None)
            .await
            .is_ok()
        {
            admitted += 1;
        }
    }

    let mut rounds = vec![];
    for round in 1..=2u64 {
        for i in 0..SUCCEEDING {
            mempool
                .add_transaction(scenario.succeeding_release(i, round), None)
                .await
                .unwrap();
        }
        let transfer = transfer(chain, 100 + round);
        mempool
            .add_transaction(transfer.clone(), None)
            .await
            .unwrap();

        let included = produce_and_adopt(chain, &mempool);
        let pending_never_appliable = (0..NEVER_APPLIABLE)
            .filter(|i| {
                mempool.contains_transaction_by_hash(&scenario.never_appliable_release(*i).hash())
            })
            .count();
        rounds.push(format!(
            "round {round}: block holds {} transactions, transfer included: {}, \
             never-appliable releases still pending: {pending_never_appliable}",
            included.len(),
            included.contains(&transfer.hash::<Blake2bHash>()),
        ));
    }

    assert!(
        rounds
            .iter()
            .all(|round| round.contains("transfer included: true")),
        "a high-fee transfer must land in the next block; never-appliable releases admitted: \
         {admitted} of {NEVER_APPLIABLE}\n{}",
        rounds.join("\n"),
    );
}

// Every release of a bridge has the bridge as its sender, and the mempool holds at most
// `Mempool::DEFAULT_TX_PER_SENDER_LIMIT` transactions per sender. Releases that never landed would
// never leave the mempool either, so enough of them would shut every other target of the bridge
// out.

/// Targets of releases that never land: as many as the mempool holds per sender.
const SENDER_LIMIT: usize = Mempool::DEFAULT_TX_PER_SENDER_LIMIT;
/// The record tree holds `2^TREE_DEPTH` leaves: the burns of every target and padding.
const TREE_DEPTH: usize = 11;

fn crowding_target(index: usize) -> KeyPair {
    let mut seed = [0x3Cu8; 32];
    seed[0] = 0xC3;
    seed[1..3].copy_from_slice(&(index as u16).to_le_bytes());
    KeyPair::from(PrivateKey::from(seed))
}

fn honest_target() -> KeyPair {
    keypair(0xD4, 0)
}

/// A record tree over `leaves` (a power of two), as the relayer builds it: its root and, for every
/// leaf, the path of `(sibling, sibling_is_left)` nodes from the leaf up.
fn record_tree(leaves: &[AnyHash]) -> (AnyHash, Vec<Vec<(AnyHash, bool)>>) {
    assert!(leaves.len().is_power_of_two());
    let mut paths = vec![vec![]; leaves.len()];
    let mut level: Vec<AnyHash> = leaves.to_vec();
    let mut positions: Vec<usize> = (0..leaves.len()).collect();
    while level.len() > 1 {
        for (leaf, position) in positions.iter_mut().enumerate() {
            let sibling = *position ^ 1;
            paths[leaf].push((level[sibling].clone(), sibling < *position));
            *position /= 2;
        }
        level = level
            .chunks(2)
            .map(|pair| blake2b(&[pair[0].as_bytes(), pair[1].as_bytes()].concat()))
            .collect();
    }
    (level.remove(0), paths)
}

/// The proof of `record` at oracle index 0, the slot's first write: the record-tree path, then the
/// slot's zero hash on the left.
fn tree_burn_proof(record: Vec<u8>, path: &[(AnyHash, bool)]) -> OutgoingTransaction {
    let zero = AnyHash::Blake2b(AnyHash32::default());
    let nodes: Vec<(AnyHash, bool)> = path
        .iter()
        .cloned()
        .chain(std::iter::once((zero, true)))
        .collect();
    OutgoingTransaction {
        burn_transaction_data: record,
        merkle_proof: AnyMerkleProof::Blake2bPath(blake2b_path(&nodes)),
        oracle_state_index: 0,
    }
}

/// The bridge's oracle commits one root over real burns: one by `SENDER_LIMIT` targets of 1 luna
/// each, and one by an honest target of 500 luna. Returns the chain, the releases that name their
/// recipient as a bridge, and the honest target's ordinary release.
fn crowded_bridge() -> (BridgeChain, Vec<Transaction>, Transaction) {
    let chain = BridgeChain::new(10);
    let mut records: Vec<Vec<u8>> = (0..SENDER_LIMIT)
        .map(|i| chain.burn(&address(&crowding_target(i)), 1, 1))
        .collect();
    records.push(chain.burn(&address(&honest_target()), 500, 1));
    let mut leaves: Vec<AnyHash> = records.iter().map(|record| record_leaf(record)).collect();
    assert!(leaves.len() <= 1 << TREE_DEPTH);
    leaves.resize_with(1 << TREE_DEPTH, || blake2b(b"padding"));
    let (root, paths) = record_tree(&leaves);
    chain.push_block(vec![chain.update(vec![root])]);

    let crowding = (0..SENDER_LIMIT)
        .map(|i| {
            signed_release_to_a_bridge_recipient(
                &chain,
                &crowding_target(i),
                1,
                tree_burn_proof(records[i].clone(), &paths[i]),
            )
        })
        .collect();
    let honest_target = honest_target();
    let honest = release_tx_with_fee(
        &chain.bridge,
        &address(&honest_target),
        500,
        0,
        tree_burn_proof(records[SENDER_LIMIT].clone(), &paths[SENDER_LIMIT]),
        &honest_target,
        chain.validity_start_height,
    );
    (chain, crowding, honest)
}

/// Control: on the same chain, the honest release is admitted while the mempool holds nothing else.
#[test(tokio::test)]
async fn control_an_honest_release_is_admitted_to_an_uncrowded_mempool() {
    let (chain, _, honest) = crowded_bridge();
    assert_eq!(mempool(&chain).add_transaction(honest, None).await, Ok(()));
}

/// Releases that never land, one per target of a real burn of 1 luna, would fill the bridge's share
/// of the mempool for good: no other target of the bridge could get a release into the mempool,
/// and so into any block, until they expired, and they could be signed again. The cost would be
/// one burn of 1 luna per release. The honest release is admitted.
#[test(tokio::test)]
async fn releases_that_never_land_do_not_lock_other_targets_out_of_the_mempool() {
    let (chain, crowding, honest) = crowded_bridge();
    let mempool = mempool(&chain);

    let mut admitted = 0;
    for release in crowding {
        if mempool.add_transaction(release, None).await.is_ok() {
            admitted += 1;
        }
    }

    // A block slot drops them all and hands them back; they stay.
    let included = produce_and_adopt(&chain, &mempool);

    let honest_result = mempool.add_transaction(honest, None).await;
    assert!(
        honest_result.is_ok(),
        "the honest target's release must be admitted; it was refused with {honest_result:?} \
         ({admitted} never-landing releases admitted, a block slot included {} transactions, \
         {} transactions still pending)",
        included.len(),
        mempool.num_transactions(),
    );
    assert_ne!(honest_result, Err(VerifyErr::SenderLimitReached));
}
