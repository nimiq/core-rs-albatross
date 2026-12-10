//! Property tests of the bridge's nonce store: a target's nonce never regresses, and releases
//! revert byte for byte, as consensus needs to stay deterministic.
//!
//! A bridge serves three targets, and an oracle holds a burn of each of the first six nonces of
//! each target. Each case runs a random sequence of steps: blocks of releases, reverts of the
//! latest blocks, and re-applications of reverted blocks. Most releases pay a target's next nonce;
//! some replay a nonce already paid, or skip ahead. A release that fails makes its block invalid,
//! so the block is refused and the chain stays where it was.
//!
//! The blocks are applied to a real accounts tree and reverted with the receipts they produced,
//! read back from their serialized form (`AccountsChain`). After every step each target's nonce
//! and balance, the bridge's balance and its count of releases must match a model, and the store
//! must hold an entry exactly for each target paid at least once: reverting nonce 1 removes the
//! entry, while reverting a higher nonce puts the one below it back. Every revert must restore the
//! accounts-tree root byte for byte, and at the end a fresh node that applies the surviving blocks
//! must reach the same root after each of them.

use std::sync::LazyLock;

use nimiq_account::{Account, AccountsError, BridgeContract, OperationReceipt, Receipts};
use nimiq_database::traits::Database;
use nimiq_hash::Blake2bHash;
use nimiq_keys::{Address, KeyPair, PrivateKey};
use nimiq_primitives::{
    account::AccountError, coin::Coin, key_nibbles::KeyNibbles, transaction::TransactionError,
};
use nimiq_test_utils::{
    accounts_revert::AccountsChain,
    bridge::{
        burn_data, burn_proof, chain_config, record_leaf, release_tx_with_fee, OracleRing,
        SOURCE_CHAIN_ID,
    },
};
use nimiq_transaction::{account::htlc_contract::HashType, Transaction};
use proptest::{collection::vec, prelude::*};

const ORACLE: Address = Address([0x0E; 20]);
const BRIDGE: Address = Address([0x0B; 20]);
const BRIDGE_FUNDS: u64 = 1_000_000;
const TARGETS: usize = 3;
/// The oracle holds a burn of each nonce from 1 to this for each target.
const NONCES: u64 = 6;

fn target_key(target: usize) -> KeyPair {
    KeyPair::from(PrivateKey::from([0xA0 + target as u8; 32]))
}

fn target_address(target: usize) -> Address {
    Address::from(&target_key(target).public)
}

/// A burn, and the release of it that its target signed.
struct Burn {
    amount: u64,
    value: u64,
    release: Transaction,
}

/// Every burn the oracle holds, by target and nonce, and the oracle that holds them: the root of
/// each burn's single-record tree, written once, at index `target * NONCES + nonce - 1`.
struct Burns {
    burns: Vec<Vec<Burn>>,
    oracle: OracleRing,
}

impl Burns {
    fn get(&self, target: usize, nonce: u64) -> &Burn {
        &self.burns[target][nonce as usize - 1]
    }
}

static BURNS: LazyLock<Burns> = LazyLock::new(|| {
    let mut oracle = OracleRing::new(TARGETS as u16 * NONCES as u16, HashType::Blake2b);
    let burns = (0..TARGETS)
        .map(|target| {
            (1..=NONCES)
                .map(|nonce| {
                    let amount = 1_000 + 10 * nonce + target as u64;
                    // Some releases pay part of the burn to the block reward.
                    let fee = nonce % 3;
                    let record = burn_data(&BRIDGE, &target_address(target), amount, nonce);
                    let index = oracle.write([record_leaf(&record)]);
                    let release = release_tx_with_fee(
                        &BRIDGE,
                        &target_address(target),
                        amount - fee,
                        fee,
                        burn_proof(record, index, &[]),
                        &target_key(target),
                        1,
                    );
                    Burn {
                        amount,
                        value: amount - fee,
                        release,
                    }
                })
                .collect()
        })
        .collect();
    Burns { burns, oracle }
});

#[derive(Clone, Debug)]
enum Release {
    /// The target's next nonce, unless it was paid all of its burns.
    Next(usize),
    /// A nonce already paid to the target, this many below its last one, if it was paid one.
    Replay(usize, u64),
    /// A nonce this many above the target's next one, if the oracle holds a burn of it.
    Skip(usize, u64),
}

#[derive(Clone, Debug)]
enum Step {
    /// A block of releases, possibly empty.
    Block(Vec<Release>),
    /// Reverts this many of the latest blocks, or all of them if there are fewer.
    Revert(usize),
    /// Applies the most recently reverted block again, if no other block was applied since.
    Reapply,
}

fn release() -> impl Strategy<Value = Release> {
    prop_oneof![
        6 => (0..TARGETS).prop_map(Release::Next),
        1 => (0..TARGETS, 0..NONCES).prop_map(|(target, back)| Release::Replay(target, back)),
        1 => (0..TARGETS, 0..NONCES).prop_map(|(target, ahead)| Release::Skip(target, ahead)),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => vec(release(), 0..=4).prop_map(Step::Block),
        3 => (1usize..=3).prop_map(Step::Revert),
        2 => Just(Step::Reapply),
    ]
}

/// The state the model tracks: the last nonce paid to each target.
type Nonces = [u64; TARGETS];

struct Run {
    chain: AccountsChain,
    nonces: Nonces,
    /// The releases of each applied block, as `(target, nonce)`.
    applied: Vec<Vec<(usize, u64)>>,
    /// Blocks reverted since the last new block, the latest last, with the root each took the
    /// chain to.
    reverted: Vec<(Vec<Transaction>, Vec<(usize, u64)>, Blake2bHash)>,
}

impl Run {
    fn new() -> Self {
        let bridge = BridgeContract {
            owner: Address([0x01; 20]),
            oracle_address: ORACLE,
            balance: Coin::from_u64_unchecked(BRIDGE_FUNDS),
            source_chain_id: SOURCE_CHAIN_ID,
            chain_config: chain_config(),
            transaction_count: 0,
        };
        let chain = AccountsChain::with_oracle_slots(
            &[
                (
                    ORACLE,
                    Account::Oracle(BURNS.oracle.contract(&Address([0x01; 20]))),
                ),
                (BRIDGE, Account::Bridge(bridge)),
            ],
            &[(ORACLE, BURNS.oracle.slots())],
        );
        Run {
            chain,
            nonces: [0; TARGETS],
            applied: Vec::new(),
            reverted: Vec::new(),
        }
    }

    fn block(&mut self, releases: Vec<Release>) {
        // The nonce of each release, and whether the bridge must pay it, in order: a release is
        // valid only if it pays the next nonce, counting the releases before it in the block.
        let mut nonces = self.nonces;
        let mut block = Vec::new();
        let mut first_invalid = None;
        for release in releases {
            let (target, nonce) = match release {
                Release::Next(target) => (target, nonces[target] + 1),
                Release::Replay(target, back) if nonces[target] > 0 => {
                    (target, nonces[target].saturating_sub(back).max(1))
                }
                Release::Skip(target, ahead) => (target, nonces[target] + 2 + ahead),
                Release::Replay(..) => continue,
            };
            if nonce > NONCES {
                continue;
            }
            if nonce == nonces[target] + 1 {
                nonces[target] = nonce;
            } else {
                first_invalid.get_or_insert(block.len());
            }
            block.push((target, nonce));
        }

        let transactions: Vec<Transaction> = block
            .iter()
            .map(|(target, nonce)| BURNS.get(*target, *nonce).release.clone())
            .collect();
        let before = self.nonces;
        match (self.chain.push(transactions.clone()), first_invalid) {
            (Ok(receipts), None) => {
                assert_all_succeeded(&receipts);
                self.nonces = nonces;
                self.applied.push(block);
                self.reverted.clear();
            }
            (
                Err(AccountsError::InvalidTransaction(
                    AccountError::InvalidTransaction(TransactionError::InvalidData),
                    refused,
                )),
                Some(invalid),
            ) => {
                assert_eq!(
                    refused, transactions[invalid],
                    "the first release that skips or repeats a nonce invalidates the block"
                );
            }
            (result, first_invalid) => panic!(
                "releases {block:?} on nonces {before:?}: expected release {first_invalid:?} to \
                 invalidate the block, got {result:?}",
            ),
        }

        for target in 0..TARGETS {
            assert!(
                self.nonces[target] >= before[target],
                "a block may not lower a target's nonce"
            );
        }
    }

    fn revert(&mut self, blocks: usize) {
        for _ in 0..blocks.min(self.chain.height()) {
            let root = self.chain.root();
            let transactions = self.chain.pop();
            let block = self.applied.pop().unwrap();
            for (target, nonce) in block.iter().rev() {
                assert_eq!(self.nonces[*target], *nonce);
                self.nonces[*target] = nonce - 1;
            }
            self.reverted.push((transactions, block, root));
        }
    }

    fn reapply(&mut self) {
        let Some((transactions, block, root)) = self.reverted.pop() else {
            return;
        };
        let receipts = self
            .chain
            .push(transactions)
            .expect("a block that was applied before applies again");
        assert_all_succeeded(&receipts);
        assert_eq!(
            self.chain.root(),
            root,
            "a block applied again reaches the root it reached the first time"
        );
        for (target, nonce) in &block {
            self.nonces[*target] = *nonce;
        }
        self.applied.push(block);
    }

    fn bridge(&self) -> BridgeContract {
        match self.chain.account(&BRIDGE) {
            Account::Bridge(bridge) => bridge,
            other => panic!("the bridge must stay a bridge, found {other:?}"),
        }
    }

    /// The model's nonces are the bridge's, the store holds nothing else, and the bridge paid
    /// exactly the applied releases.
    fn check(&self) {
        let bridge = self.bridge();
        let accounts = self.chain.accounts();
        let db_txn = accounts.env.read_transaction();
        let store = accounts.data_store(&BRIDGE);
        for (target, nonce) in self.nonces.iter().enumerate() {
            assert_eq!(
                bridge
                    .get_nonce(&store.read(&db_txn), &target_address(target))
                    .expect("the accounts tree is complete"),
                *nonce,
                "the nonce of target {target}",
            );
        }

        // The bridge's store is the subtree under its address. An entry for a target whose nonce
        // is 0 would be one a revert of nonce 1 left behind.
        let bridge_key = KeyNibbles::from(&BRIDGE);
        let entries = accounts
            .get_chunk(KeyNibbles::ROOT, 1_000, Some(&db_txn))
            .items
            .into_iter()
            .filter(|item| bridge_key.is_prefix_of(&item.key) && item.key != bridge_key)
            .count();
        assert_eq!(
            entries,
            self.nonces.iter().filter(|nonce| **nonce > 0).count(),
            "the store holds an entry exactly for each target paid at least once",
        );

        let paid =
            |target: usize| (1..=self.nonces[target]).map(move |nonce| BURNS.get(target, nonce));
        let releases: u64 = self.nonces.iter().sum();
        let amounts: u64 = (0..TARGETS).flat_map(paid).map(|burn| burn.amount).sum();
        assert_eq!(bridge.transaction_count, releases);
        assert_eq!(
            bridge.balance,
            Coin::from_u64_unchecked(BRIDGE_FUNDS - amounts)
        );
        for target in 0..TARGETS {
            let values: u64 = paid(target).map(|burn| burn.value).sum();
            assert_eq!(
                self.chain.account(&target_address(target)).balance(),
                Coin::from_u64_unchecked(values),
                "the balance of target {target}",
            );
        }
    }
}

/// A release never fails: it succeeds or its block is invalid.
fn assert_all_succeeded(receipts: &Receipts) {
    for receipt in &receipts.transactions {
        assert!(
            matches!(receipt, OperationReceipt::Ok(_)),
            "a release in a valid block succeeds, got {receipt:?}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Any sequence of releases, reverts and re-applications keeps every target's nonce on the
    /// model, with an entry in the store exactly for each target paid, and each revert restores
    /// the accounts tree byte for byte.
    #[test]
    fn any_sequence_of_releases_and_reverts_keeps_the_nonces_and_reverts_exactly(
        steps in vec(step(), 1..=40),
    ) {
        let mut run = Run::new();
        for step in steps {
            match step {
                Step::Block(releases) => run.block(releases),
                Step::Revert(blocks) => run.revert(blocks),
                Step::Reapply => run.reapply(),
            }
            run.check();
        }

        // Reverting everything removes every entry, and a fresh node replays the chain.
        run.chain.replay();
        run.revert(usize::MAX);
        run.check();
        assert_eq!(run.nonces, [0; TARGETS]);
    }
}
