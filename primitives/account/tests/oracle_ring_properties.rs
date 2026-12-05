//! Property tests of the oracle's ring buffer for deterministic consensus: oracle state
//! transitions revert byte for byte, and two nodes that apply the same blocks reach the same
//! accounts-tree root.
//!
//! Each case creates an oracle of one to six slots and runs a random sequence of steps: blocks of
//! owner-signed updates, reverts of the latest blocks, and re-applications of reverted blocks, as a
//! rebranch to the same chain does. Updates of random sizes wrap the ring and straddle its boundary
//! at every offset, and the values come from a small alphabet, so the same root is often written
//! again. Updates the oracle must refuse are mixed in: more values than slots, a value in another
//! algorithm, a signature from someone other than the owner. Each fails, its fee is paid, and the
//! ring stays as it was.
//!
//! The blocks are applied to a real accounts tree and reverted with the receipts they produced,
//! read back from their serialized form (`AccountsChain`). After every step the oracle in the tree
//! must hold the ring computed from the written values alone (`OracleRing`), every revert must
//! restore the root the tree had before the block, and at the end a fresh node that applies the
//! surviving blocks must reach the same root after each of them.

use nimiq_account::{Account, BasicAccount, OperationReceipt};
use nimiq_hash::Blake2bHash;
use nimiq_keys::{Address, KeyPair};
use nimiq_primitives::coin::Coin;
use nimiq_test_utils::{
    accounts_revert::AccountsChain,
    bridge::{
        funds_address, key, oracle_update_tx_with_fee, OracleRing, ORACLE_OWNER_KEY, TARGET_KEY,
    },
};
use nimiq_transaction::{
    account::htlc_contract::{AnyHash, AnyHash32, AnyHash64, HashType},
    Transaction,
};
use proptest::{collection::vec, prelude::*};

const ORACLE: Address = Address([0x0E; 20]);
const ORACLE_DEPOSIT: u64 = 1_000;
const RELAYER_FUNDS: u64 = 1_000_000;
/// The relayer pays this for every update, also for one the oracle refuses.
const FEE: u64 = 3;
/// Values are made from seeds below this, so that the same root is written again often.
const SEEDS: u8 = 6;

const ALGORITHMS: [HashType; 4] = [
    HashType::Blake2b,
    HashType::Sha256,
    HashType::Sha512,
    HashType::Keccak256,
];

#[derive(Clone, Debug)]
enum Update {
    /// The owner writes the values made from these seeds, at most one per slot.
    Write(Vec<u8>),
    /// The owner writes one value more than the ring has slots.
    TooMany,
    /// The owner writes a value in another algorithm than the oracle's.
    OtherAlgorithm(u8),
    /// Someone who does not own the oracle signs these values.
    NotTheOwner(Vec<u8>),
}

#[derive(Clone, Debug)]
enum Step {
    /// A block of updates, possibly empty.
    Block(Vec<Update>),
    /// Reverts this many of the latest blocks, or all of them if there are fewer.
    Revert(usize),
    /// Applies the most recently reverted block again, if no other block was applied since.
    Reapply,
}

fn update(hash_count: u16) -> impl Strategy<Value = Update> {
    let values = vec(0..SEEDS, 0..=hash_count as usize);
    prop_oneof![
        8 => values.clone().prop_map(Update::Write),
        1 => Just(Update::TooMany),
        1 => (0..SEEDS).prop_map(Update::OtherAlgorithm),
        1 => values.prop_map(Update::NotTheOwner),
    ]
}

fn step(hash_count: u16) -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => vec(update(hash_count), 0..=3).prop_map(Step::Block),
        3 => (1usize..=3).prop_map(Step::Revert),
        2 => Just(Step::Reapply),
    ]
}

/// The number of slots, the oracle's algorithm, and the steps.
fn scenario() -> impl Strategy<Value = (u16, HashType, Vec<Step>)> {
    (1u16..=6, proptest::sample::select(&ALGORITHMS[..])).prop_flat_map(
        |(hash_count, algorithm)| {
            (
                Just(hash_count),
                Just(algorithm),
                vec(step(hash_count), 1..=40),
            )
        },
    )
}

fn value(algorithm: HashType, seed: u8) -> AnyHash {
    match algorithm {
        HashType::Blake2b => AnyHash::Blake2b(AnyHash32::from([seed; 32])),
        HashType::Sha256 => AnyHash::Sha256(AnyHash32::from([seed; 32])),
        HashType::Sha512 => AnyHash::Sha512(AnyHash64::from([seed; 64])),
        HashType::Keccak256 => AnyHash::Keccak256(AnyHash32::from([seed; 32])),
    }
}

/// An algorithm the oracle does not use.
fn other_than(algorithm: HashType) -> HashType {
    let position = ALGORITHMS.iter().position(|a| *a == algorithm).unwrap();
    ALGORITHMS[(position + 1) % ALGORITHMS.len()]
}

/// What applying a block did, as far as the model tracks it.
#[derive(Clone)]
struct Effect {
    /// The values the block's successful updates wrote, in order.
    written: Vec<AnyHash>,
    transactions: usize,
}

struct Run {
    chain: AccountsChain,
    owner: KeyPair,
    stranger: KeyPair,
    ring: OracleRing,
    /// One entry per applied block.
    applied: Vec<Effect>,
    /// Blocks reverted since the last new block, the latest last, with the root each took the
    /// chain to.
    reverted: Vec<(Vec<Transaction>, Effect, Blake2bHash)>,
    /// Gives every update its own validity start height, so that no two transactions are equal.
    next_validity_start_height: u32,
}

impl Run {
    fn new(hash_count: u16, algorithm: HashType) -> Self {
        let owner = key(ORACLE_OWNER_KEY);
        let ring = OracleRing::new(hash_count, algorithm);
        let chain = AccountsChain::new(&[
            (
                ORACLE,
                Account::Oracle(ring.contract(&Address::from(&owner.public), ORACLE_DEPOSIT)),
            ),
            (
                funds_address(),
                Account::Basic(BasicAccount {
                    balance: Coin::from_u64_unchecked(RELAYER_FUNDS),
                }),
            ),
        ]);
        Run {
            chain,
            owner,
            stranger: key(TARGET_KEY),
            ring,
            applied: Vec::new(),
            reverted: Vec::new(),
            next_validity_start_height: 1,
        }
    }

    fn update_tx(&mut self, signer: &KeyPair, hashes: Vec<AnyHash>) -> Transaction {
        self.next_validity_start_height += 1;
        oracle_update_tx_with_fee(
            &ORACLE,
            signer,
            hashes,
            FEE,
            self.next_validity_start_height,
        )
    }

    fn block(&mut self, updates: Vec<Update>) {
        let algorithm = self.ring.algorithm;
        let hash_count = self.ring.hash_count as usize;
        let values = |seeds: &[u8]| -> Vec<AnyHash> {
            seeds.iter().map(|seed| value(algorithm, *seed)).collect()
        };

        let mut transactions = Vec::new();
        let mut written = Vec::new();
        // Per update: whether it succeeds, and if so whether it overwrites a slot, which is when
        // it needs a receipt to be reverted.
        let mut expected = Vec::new();
        for update in updates {
            let (signer, hashes, succeeds) = match update {
                Update::Write(seeds) => (self.owner.clone(), values(&seeds), true),
                Update::TooMany => (self.owner.clone(), values(&vec![0; hash_count + 1]), false),
                Update::OtherAlgorithm(seed) => (
                    self.owner.clone(),
                    vec![value(other_than(algorithm), seed)],
                    false,
                ),
                Update::NotTheOwner(seeds) => (self.stranger.clone(), values(&seeds), false),
            };
            let before = self.ring.written.len() + written.len();
            expected
                .push(succeeds.then_some(before + hashes.len() > hash_count && !hashes.is_empty()));
            if succeeds {
                written.extend(hashes.iter().cloned());
            }
            transactions.push(self.update_tx(&signer, hashes));
        }

        let receipts = self
            .chain
            .push(transactions.clone())
            .expect("an update the oracle refuses fails; it does not invalidate the block");
        assert_eq!(receipts.transactions.len(), transactions.len());
        for (index, (receipt, expected)) in receipts.transactions.iter().zip(expected).enumerate() {
            match (receipt, expected) {
                (OperationReceipt::Ok(receipt), Some(overwrites)) => assert_eq!(
                    receipt.recipient_receipt.is_some(),
                    overwrites,
                    "update {index} gets a receipt exactly when it overwrites a slot",
                ),
                (OperationReceipt::Err(..), None) => {}
                (receipt, expected) => panic!(
                    "update {index}: expected {}, got {receipt:?}",
                    if expected.is_some() {
                        "success"
                    } else {
                        "failure"
                    },
                ),
            }
        }

        self.ring.write(written.iter().cloned());
        self.applied.push(Effect {
            written,
            transactions: transactions.len(),
        });
        self.reverted.clear();
    }

    fn revert(&mut self, blocks: usize) {
        for _ in 0..blocks.min(self.chain.height()) {
            let root = self.chain.root();
            let transactions = self.chain.pop();
            let effect = self.applied.pop().unwrap();
            let len = self.ring.written.len() - effect.written.len();
            self.ring.written.truncate(len);
            self.reverted.push((transactions, effect, root));
        }
    }

    fn reapply(&mut self) {
        let Some((transactions, effect, root)) = self.reverted.pop() else {
            return;
        };
        self.chain
            .push(transactions)
            .expect("a block that was applied before applies again");
        assert_eq!(
            self.chain.root(),
            root,
            "a block applied again reaches the root it reached the first time"
        );
        self.ring.write(effect.written.iter().cloned());
        self.applied.push(effect);
    }

    /// The oracle holds the modelled ring and nothing else changed, and the relayer paid the fee
    /// of every update in the applied blocks.
    fn check(&self) {
        let Account::Oracle(oracle) = self.chain.account(&ORACLE) else {
            panic!("the oracle must stay an oracle");
        };
        self.ring.assert_held_by(&oracle);
        assert_eq!(oracle.owner, Address::from(&self.owner.public));
        assert_eq!(oracle.balance, Coin::from_u64_unchecked(ORACLE_DEPOSIT));

        let updates: usize = self.applied.iter().map(|effect| effect.transactions).sum();
        assert_eq!(
            self.chain.account(&funds_address()).balance(),
            Coin::from_u64_unchecked(RELAYER_FUNDS - FEE * updates as u64),
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Any sequence of updates, reverts and re-applications keeps the oracle on the ring rule, and
    /// each revert restores the accounts tree byte for byte.
    #[test]
    fn any_sequence_of_updates_and_reverts_follows_the_ring_and_reverts_exactly(
        (hash_count, algorithm, steps) in scenario(),
    ) {
        let mut run = Run::new(hash_count, algorithm);
        for step in steps {
            match step {
                Step::Block(updates) => run.block(updates),
                Step::Revert(blocks) => run.revert(blocks),
                Step::Reapply => run.reapply(),
            }
            run.check();
        }

        // Reverting everything returns to the fresh oracle, and a fresh node replays the chain.
        run.chain.replay();
        run.revert(usize::MAX);
        run.check();
        assert_eq!(run.ring.latest_index(), None);
    }
}
