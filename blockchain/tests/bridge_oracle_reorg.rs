//! Micro-block reorgs across bridge and oracle transactions.
//!
//! Bridge and oracle state lives inside consensus, so a revert that does not restore it exactly is
//! not a lost transfer but a chain fork: two honest nodes that reached the same chain by different
//! routes end up with different accounts-tree roots. These tests drive real micro-block rebranches
//! — not account-layer `revert_*` calls — through releases, locks, ring-wrapping oracle updates,
//! releases whose proofs cross a wrap, and the contract creations themselves. Each scenario runs four nodes: one that applies the doomed
//! blocks and has to rebranch, one that authors the winning fork and never saw them, one that
//! mirrors the first, and a late joiner that only ever receives the canonical chain in order. All
//! four must agree on the head and the accounts root at every step, and the accounts a reorg puts
//! back must match what was there before, byte for byte.

use nimiq_account::{Account, BridgeContract, OracleContract};
use nimiq_block::Block;
use nimiq_blockchain_interface::{AbstractBlockchain, PushResult};
use nimiq_hash::Blake2bHash;
use nimiq_keys::Address;
use nimiq_primitives::policy::upgrades;
use nimiq_serde::Serialize;
use nimiq_test_log::test;
use nimiq_test_utils::{
    block_production::TemporaryBlockProducer,
    bridge::{
        blake2b, burn_data, burn_proof, create_bridge_tx, create_oracle_tx, funds_address, key,
        lock_tx, oracle_deposit, oracle_slots, oracle_update_tx, record_leaf, release_tx,
        BRIDGE_DEPOSIT, ORACLE_OWNER_KEY, TARGET_KEY,
    },
};
use nimiq_transaction::{
    account::htlc_contract::AnyHash, bridge_contract::OutgoingTransaction, Transaction,
};

const LOCK_AMOUNT: u64 = 1_000;
const RELEASE_AMOUNT: u64 = 500;

// ---------------------------------------------------------------------------------------------
// Nodes
// ---------------------------------------------------------------------------------------------

fn node() -> TemporaryBlockProducer {
    TemporaryBlockProducer::new_with_protocol_version(upgrades::v3::BRIDGE_ORACLE_CONTRACTS)
}

fn height(node: &TemporaryBlockProducer) -> u32 {
    node.blockchain.read().block_number()
}

fn head(node: &TemporaryBlockProducer) -> Blake2bHash {
    node.blockchain.read().head_hash()
}

fn root(node: &TemporaryBlockProducer) -> Blake2bHash {
    node.blockchain
        .read()
        .state
        .accounts
        .get_root_hash_assert(None)
}

fn account(node: &TemporaryBlockProducer, address: &Address) -> Option<Account> {
    node.blockchain.read().get_account_if_complete(address)
}

/// The account exactly as it sits in the tree.
fn account_bytes(node: &TemporaryBlockProducer, address: &Address) -> Vec<u8> {
    account(node, address)
        .expect("the accounts tree is complete")
        .serialize_to_vec()
}

fn luna(node: &TemporaryBlockProducer, address: &Address) -> u64 {
    account(node, address)
        .map(|account| u64::from(account.balance()))
        .unwrap_or(0)
}

fn oracle_contract(node: &TemporaryBlockProducer, address: &Address) -> OracleContract {
    match account(node, address) {
        Some(Account::Oracle(oracle)) => oracle,
        other => panic!("expected an oracle contract at {address}, found {other:?}"),
    }
}

fn slots(node: &TemporaryBlockProducer, address: &Address) -> Vec<AnyHash> {
    let oracle = oracle_contract(node, address);
    oracle_slots(&node.blockchain.read().state.accounts, address, &oracle)
}

/// The oracle exactly as it sits in the tree: its account and the value of every slot.
fn oracle_bytes(node: &TemporaryBlockProducer, address: &Address) -> Vec<u8> {
    let mut bytes = account_bytes(node, address);
    bytes.extend(slots(node, address).serialize_to_vec());
    bytes
}

fn bridge_contract(node: &TemporaryBlockProducer, address: &Address) -> BridgeContract {
    match account(node, address) {
        Some(Account::Bridge(bridge)) => bridge,
        other => panic!("expected a bridge contract at {address}, found {other:?}"),
    }
}

/// Whether `proof` ends in the current value of its oracle slot on `node`'s chain.
fn proves(
    node: &TemporaryBlockProducer,
    bridge: &Address,
    oracle: &Address,
    proof: &OutgoingTransaction,
) -> bool {
    let oracle_contract = oracle_contract(node, oracle);
    let slot_value = match oracle_contract.slot_of_index(proof.oracle_state_index) {
        Some(slot) => slots(node, oracle)[slot as usize].clone(),
        None => oracle_contract.hash_algorithm.zero(),
    };
    bridge_contract(node, bridge)
        .verify_burn_proof(&oracle_contract, &slot_value, proof)
        .is_ok()
}

fn extend(label: &str, node: &TemporaryBlockProducer, block: &Block) {
    assert_eq!(
        node.push(block.clone()),
        Ok(PushResult::Extended),
        "{label} must extend its chain with {block}"
    );
}

fn rebranch(label: &str, node: &TemporaryBlockProducer, block: &Block) {
    assert_eq!(
        node.push(block.clone()),
        Ok(PushResult::Rebranched),
        "{label} must rebranch onto {block}"
    );
}

fn assert_same_chain(nodes: &[&TemporaryBlockProducer], context: &str) {
    let (reference_height, reference_head, reference_root) =
        (height(nodes[0]), head(nodes[0]), root(nodes[0]));
    for (i, node) in nodes.iter().enumerate().skip(1) {
        assert_eq!(height(node), reference_height, "{context}: node {i} height");
        assert_eq!(head(node), reference_head, "{context}: node {i} head");
        assert_eq!(
            root(node),
            reference_root,
            "{context}: node {i} accounts-tree root"
        );
    }
}

/// Four nodes that will end up on the same chain by different routes.
struct World {
    /// Applies the doomed blocks and has to rebranch away from them.
    main: TemporaryBlockProducer,
    /// Never sees the doomed blocks; authors the fork that wins.
    fork: TemporaryBlockProducer,
    /// Mirrors `main` block for block, including the rebranch.
    follower: TemporaryBlockProducer,
    /// Only ever receives the canonical chain, in order.
    late: TemporaryBlockProducer,
    /// Validity start height shared by every transaction. The unit-test validity window is two
    /// blocks, but a transaction is also valid for a whole batch *before* its start height, so
    /// dating them ahead lets the same signed transaction be reverted by a reorg and re-included
    /// a few blocks later.
    validity_start_height: u32,
}

impl World {
    fn new() -> Self {
        let main = node();
        let validity_start_height = height(&main) + 16;
        World {
            main,
            fork: node(),
            follower: node(),
            late: node(),
            validity_start_height,
        }
    }

    fn all(&self) -> [&TemporaryBlockProducer; 4] {
        [&self.main, &self.fork, &self.follower, &self.late]
    }

    /// A block on the common prefix: produced by `main`, applied everywhere.
    fn common_block(&self, transactions: Vec<Transaction>) -> Block {
        let block = self.main.next_block_with_txs(vec![], false, transactions);
        extend("fork", &self.fork, &block);
        extend("follower", &self.follower, &block);
        extend("late joiner", &self.late, &block);
        block
    }

    /// A block that only the doomed branch sees.
    fn doomed_block(&self, transactions: Vec<Transaction>) -> Block {
        let block = self.main.next_block_with_txs(vec![], false, transactions);
        extend("follower", &self.follower, &block);
        block
    }

    /// A block on the canonical chain after the reorg: produced by `fork`, applied everywhere.
    fn canonical_block(&self, transactions: Vec<Transaction>) -> Block {
        let block = self.fork.next_block_with_txs(vec![], false, transactions);
        extend("main", &self.main, &block);
        extend("follower", &self.follower, &block);
        extend("late joiner", &self.late, &block);
        block
    }

    /// The fork overtakes the doomed branch. Its first block is a skip block at the divergence
    /// height — the validators attesting that the slot owner was offline — which beats the
    /// doomed branch outright however long it grew; the fork then extends past the doomed tip.
    fn overtake(&self, doomed_blocks: usize) {
        let skip_block = self.fork.next_block(vec![], true);
        rebranch("main", &self.main, &skip_block);
        rebranch("follower", &self.follower, &skip_block);
        extend("late joiner", &self.late, &skip_block);
        for _ in 0..doomed_blocks {
            self.canonical_block(vec![]);
        }
        assert_same_chain(&self.all(), "after the reorg");
    }
}

// ---------------------------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------------------------

/// A reorg drops a block carrying a lock and a nonce-1 release. The bridge account must come back
/// byte for byte (balance and `transaction_count`), the payout must vanish, the lock must be
/// refunded — and the nonce ledger must be empty again, which is proved by the *same* release,
/// nonce 1 and all, succeeding on the canonical chain afterwards. Had the entry survived, that
/// release would fail and make the canonical block invalid.
#[test]
fn a_reorg_that_drops_a_release_restores_the_bridge_and_its_nonce_ledger() {
    let w = World::new();
    let owner = key(ORACLE_OWNER_KEY);
    let target_key = key(TARGET_KEY);
    let target = Address::from(&target_key);

    let create_oracle = create_oracle_tx(&owner, 10, w.validity_start_height);
    let oracle = create_oracle.recipient.clone();
    let create_bridge = create_bridge_tx(&owner, &oracle, w.validity_start_height);
    let bridge = create_bridge.recipient.clone();
    let burn = burn_data(&bridge, &target, RELEASE_AMOUNT, 1);

    // Common prefix: the contracts exist and the relayer has published the burn's root.
    w.common_block(vec![create_oracle]);
    w.common_block(vec![create_bridge]);
    w.common_block(vec![oracle_update_tx(
        &oracle,
        &owner,
        vec![record_leaf(&burn)],
        w.validity_start_height,
    )]);
    let bridge_before = account_bytes(&w.main, &bridge);
    let oracle_before = oracle_bytes(&w.main, &oracle);
    let funds_before = luna(&w.main, &funds_address());
    assert_eq!(luna(&w.main, &target), 0);

    // The doomed block: a user locks NIM and the target releases the burn.
    let lock = lock_tx(&bridge, LOCK_AMOUNT, w.validity_start_height);
    let release = release_tx(
        &bridge,
        &target,
        RELEASE_AMOUNT,
        burn_proof(burn, 0, &[]),
        &target_key,
        w.validity_start_height,
    );
    w.doomed_block(vec![lock.clone(), release.clone()]);

    let bridge_after = account_bytes(&w.main, &bridge);
    assert_ne!(bridge_after, bridge_before);
    assert_eq!(
        luna(&w.main, &bridge),
        BRIDGE_DEPOSIT + LOCK_AMOUNT - RELEASE_AMOUNT
    );
    assert_eq!(luna(&w.main, &target), RELEASE_AMOUNT);
    match account(&w.main, &bridge) {
        Some(Account::Bridge(contract)) => assert_eq!(contract.transaction_count, 2),
        other => panic!("expected the bridge contract, found {other:?}"),
    }
    assert_same_chain(&[&w.main, &w.follower], "doomed branch");

    w.overtake(1);

    assert_eq!(
        account_bytes(&w.main, &bridge),
        bridge_before,
        "the bridge account must be restored byte for byte"
    );
    assert_eq!(
        oracle_bytes(&w.main, &oracle),
        oracle_before,
        "the oracle must be untouched"
    );
    assert_eq!(luna(&w.main, &target), 0, "the payout must be gone");
    assert_eq!(
        luna(&w.main, &funds_address()),
        funds_before,
        "the lock must be refunded"
    );

    // The identical lock and release on the canonical chain: nonce 1 is free again, and the
    // outcome is the same bytes the doomed branch had produced.
    w.canonical_block(vec![lock, release]);
    assert_eq!(
        account_bytes(&w.main, &bridge),
        bridge_after,
        "replaying the same lock and release must reach the same bridge bytes"
    );
    assert_eq!(luna(&w.main, &target), RELEASE_AMOUNT);
    assert_same_chain(&w.all(), "after the replay");
}

/// A reorg drops two oracle updates, each of which had wrapped a two-slot ring buffer and folded new
/// values into slots that already held entries. The ring must come back exactly as it was when
/// full — overwritten entries included — and replaying the same updates on the canonical chain must
/// reach the same bytes the doomed branch had, on all four nodes.
#[test]
fn a_reorg_that_drops_oracle_updates_restores_the_ring_buffer_across_a_wrap() {
    let w = World::new();
    let owner = key(ORACLE_OWNER_KEY);
    let leaf = |tag: u8| blake2b(&[tag; 32]);

    let create_oracle = create_oracle_tx(&owner, 2, w.validity_start_height);
    let oracle = create_oracle.recipient.clone();
    let update =
        |hashes: Vec<AnyHash>| oracle_update_tx(&oracle, &owner, hashes, w.validity_start_height);

    // Common prefix: the ring is exactly full.
    w.common_block(vec![create_oracle]);
    w.common_block(vec![update(vec![leaf(1)])]);
    w.common_block(vec![update(vec![leaf(2)])]);
    let ring_full = oracle_contract(&w.main, &oracle);
    assert!(slots(&w.main, &oracle)
        .iter()
        .all(|slot| *slot != slot.zero_of_same_type()));
    assert_eq!(ring_full.latest_index, Some(1));
    let oracle_full = oracle_bytes(&w.main, &oracle);

    // Doomed: two updates that each wrap the ring and overwrite its oldest entry.
    let wrap_once = update(vec![leaf(3)]);
    let wrap_twice = update(vec![leaf(4), leaf(5)]);
    w.doomed_block(vec![wrap_once.clone()]);
    w.doomed_block(vec![wrap_twice.clone()]);
    let oracle_wrapped = oracle_bytes(&w.main, &oracle);
    assert_ne!(oracle_wrapped, oracle_full);
    assert_same_chain(&[&w.main, &w.follower], "doomed branch");

    w.overtake(2);

    assert_eq!(
        oracle_bytes(&w.main, &oracle),
        oracle_full,
        "the ring must be restored byte for byte, overwritten entries included"
    );

    w.canonical_block(vec![wrap_once]);
    w.canonical_block(vec![wrap_twice]);
    assert_eq!(
        oracle_bytes(&w.main, &oracle),
        oracle_wrapped,
        "replaying the same wraps must reach the same ring"
    );
    assert_same_chain(&w.all(), "after the replay");
}

/// A reorg drops the blocks that created the oracle and the bridge. Both accounts must disappear
/// and the deposits must return to the creator, and re-creating them on the canonical chain must
/// reproduce the very same accounts.
#[test]
fn a_reorg_that_drops_the_contract_creations_removes_the_accounts_and_refunds_the_deposits() {
    let w = World::new();
    let owner = key(ORACLE_OWNER_KEY);

    let create_oracle = create_oracle_tx(&owner, 4, w.validity_start_height);
    let oracle = create_oracle.recipient.clone();
    let create_bridge = create_bridge_tx(&owner, &oracle, w.validity_start_height);
    let bridge = create_bridge.recipient.clone();
    let funds_before = luna(&w.main, &funds_address());

    w.doomed_block(vec![create_oracle.clone()]);
    w.doomed_block(vec![create_bridge.clone()]);
    assert!(matches!(
        account(&w.main, &oracle),
        Some(Account::Oracle(_))
    ));
    assert!(matches!(
        account(&w.main, &bridge),
        Some(Account::Bridge(_))
    ));
    assert_eq!(
        luna(&w.main, &funds_address()),
        funds_before - oracle_deposit(4) - BRIDGE_DEPOSIT
    );
    let oracle_created = oracle_bytes(&w.main, &oracle);
    let bridge_created = account_bytes(&w.main, &bridge);
    assert_same_chain(&[&w.main, &w.follower], "doomed branch");

    w.overtake(2);

    assert!(
        !matches!(account(&w.main, &oracle), Some(Account::Oracle(_))),
        "the oracle account must be gone"
    );
    assert!(
        !matches!(account(&w.main, &bridge), Some(Account::Bridge(_))),
        "the bridge account must be gone"
    );
    assert_eq!(luna(&w.main, &oracle), 0);
    assert_eq!(luna(&w.main, &bridge), 0);
    assert_eq!(
        luna(&w.main, &funds_address()),
        funds_before,
        "both deposits must be refunded"
    );

    w.canonical_block(vec![create_oracle]);
    w.canonical_block(vec![create_bridge]);
    assert_eq!(oracle_bytes(&w.main, &oracle), oracle_created);
    assert_eq!(account_bytes(&w.main, &bridge), bridge_created);
    assert_same_chain(&w.all(), "after re-creation");
}

/// A release whose proof crosses a wrap, on either side of a reorg. The burn's root sits in slot 0 of
/// a two-slot ring. On the doomed branch the relayer's next update wraps the ring onto that slot, so
/// the proof built when the root landed no longer verifies and the release goes through with one
/// more node instead. The reorg drops the wrap and the release: the slot is back to the root's own
/// entry, the short proof verifies again and the extended one does not. On the canonical chain the
/// short proof releases before the same wrap is replayed, and the bridge and the oracle end in the
/// very bytes the doomed branch reached, on all four nodes.
#[test]
fn a_reorg_across_a_wrap_moves_a_release_between_its_short_and_extended_proof() {
    let w = World::new();
    let owner = key(ORACLE_OWNER_KEY);
    let target_key = key(TARGET_KEY);
    let target = Address::from(&target_key);

    let create_oracle = create_oracle_tx(&owner, 2, w.validity_start_height);
    let oracle = create_oracle.recipient.clone();
    let create_bridge = create_bridge_tx(&owner, &oracle, w.validity_start_height);
    let bridge = create_bridge.recipient.clone();
    let burn = burn_data(&bridge, &target, RELEASE_AMOUNT, 1);
    let update =
        |hashes: Vec<AnyHash>| oracle_update_tx(&oracle, &owner, hashes, w.validity_start_height);
    let release = |proof: OutgoingTransaction| {
        release_tx(
            &bridge,
            &target,
            RELEASE_AMOUNT,
            proof,
            &target_key,
            w.validity_start_height,
        )
    };

    // Common prefix: the contracts exist and the burn's root was written at index 0, slot 0.
    w.common_block(vec![create_oracle]);
    w.common_block(vec![create_bridge]);
    w.common_block(vec![update(vec![record_leaf(&burn)])]);
    let bridge_before = account_bytes(&w.main, &bridge);
    let oracle_before = oracle_bytes(&w.main, &oracle);

    // Index 1 goes to slot 1, index 2 wraps onto slot 0.
    let wrap_values = vec![blake2b(b"index 1"), blake2b(b"index 2")];
    let short = burn_proof(burn.clone(), 0, &[]);
    let extended = burn_proof(burn.clone(), 0, &wrap_values[1..]);
    for node in w.all() {
        assert!(proves(node, &bridge, &oracle, &short));
        assert!(!proves(node, &bridge, &oracle, &extended));
    }

    // Doomed: the wrap, then the release with the extended proof.
    let wrap = update(wrap_values.clone());
    w.doomed_block(vec![wrap.clone()]);
    assert!(
        !proves(&w.main, &bridge, &oracle, &short),
        "after the wrap the short proof ends in a superseded slot value"
    );
    assert!(proves(&w.main, &bridge, &oracle, &extended));
    w.doomed_block(vec![release(extended.clone())]);
    assert_eq!(luna(&w.main, &target), RELEASE_AMOUNT);
    assert_eq!(
        luna(&w.main, &bridge),
        BRIDGE_DEPOSIT - RELEASE_AMOUNT,
        "the extended release paid out"
    );
    let bridge_released = account_bytes(&w.main, &bridge);
    let oracle_wrapped = oracle_bytes(&w.main, &oracle);
    assert_same_chain(&[&w.main, &w.follower], "doomed branch");

    w.overtake(2);

    assert_eq!(account_bytes(&w.main, &bridge), bridge_before);
    assert_eq!(
        oracle_bytes(&w.main, &oracle),
        oracle_before,
        "the slot must be back to the root's own entry"
    );
    assert_eq!(luna(&w.main, &target), 0, "the payout must be gone");
    for node in w.all() {
        assert!(proves(node, &bridge, &oracle, &short));
        assert!(!proves(node, &bridge, &oracle, &extended));
    }

    // Canonical: the short proof releases, then the same wrap lands.
    w.canonical_block(vec![release(short.clone())]);
    assert_eq!(luna(&w.main, &target), RELEASE_AMOUNT);
    w.canonical_block(vec![wrap]);
    assert_eq!(
        account_bytes(&w.main, &bridge),
        bridge_released,
        "either proof must reach the same bridge bytes"
    );
    assert_eq!(oracle_bytes(&w.main, &oracle), oracle_wrapped);
    for node in w.all() {
        assert!(!proves(node, &bridge, &oracle, &short));
        assert!(proves(node, &bridge, &oracle, &extended));
    }
    assert_same_chain(&w.all(), "after the replay");
}
