//! An oracle transaction changes the accounts tree, and keeps a receipt, in proportion to its own
//! size: whatever the oracle's `hash_count`, a commit or a revert writes and removes only the
//! slots the transaction names. This bounds what one block can put into a state-sync chunk or a
//! block diff.

use nimiq_account::{
    Account, Accounts, BasicAccount, BlockLogger, BlockState, OperationReceipt, Receipts,
};
use nimiq_database::{
    mdbx::MdbxDatabase,
    traits::{Database, WriteTransaction},
};
use nimiq_hash::{sha512::Sha512Hasher, Blake2bHash, Hasher};
use nimiq_keys::{Address, KeyPair};
use nimiq_primitives::{
    coin::Coin,
    key_nibbles::KeyNibbles,
    networks::NetworkId,
    policy::{upgrades, Policy},
};
use nimiq_serde::Serialize;
use nimiq_test_utils::test_rng;
use nimiq_transaction::{
    account::htlc_contract::{AnyHash, AnyHash32, HashType},
    Transaction,
};
use nimiq_transaction_builder::TransactionBuilder;
use nimiq_trie::WriteTransactionProxy;
use nimiq_utils::key_rng::SecureGenerate;
use rand::RngExt;

/// Oracles exist from this protocol version on.
const VERSION: u16 = upgrades::v3::BRIDGE_ORACLE_CONTRACTS;

/// The most values of each algorithm one update carries within the recipient-data limit.
fn max_values(algorithm: HashType) -> usize {
    match algorithm {
        HashType::Blake2b => 60,
        HashType::Sha512 => 30,
        _ => unreachable!(),
    }
}

/// A diff or receipt may be this many times the transaction's size, plus a constant for the
/// sender's and the oracle's account leaves.
const FACTOR: usize = 2;
const SLACK: usize = 512;

fn value(algorithm: HashType, seed: u64) -> AnyHash {
    match algorithm {
        HashType::Blake2b => {
            let mut hash = [0u8; 32];
            hash[..8].copy_from_slice(&seed.to_be_bytes());
            AnyHash::Blake2b(AnyHash32::from(hash))
        }
        HashType::Sha512 => AnyHash::from(Sha512Hasher::default().digest(&seed.to_be_bytes())),
        _ => unreachable!(),
    }
}

struct Oracle {
    address: Address,
    hash_count: u16,
    algorithm: HashType,
}

/// A block of one transaction, as committed.
struct Applied {
    tx: Transaction,
    receipts: Receipts,
    block_state: BlockState,
    root_before: Blake2bHash,
    created: bool,
}

struct World {
    env: MdbxDatabase,
    accounts: Accounts,
    owner: KeyPair,
    height: u32,
}

impl World {
    fn new(owner: KeyPair) -> Self {
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let accounts = Accounts::new(env.clone());
        let mut raw = env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw).into();
        accounts
            .tree
            .put(
                &mut txn,
                &KeyNibbles::from(&Address::from(&owner.public)),
                Account::Basic(BasicAccount {
                    balance: Coin::from_u64_unchecked(Coin::MAX_SAFE_VALUE / 2),
                }),
            )
            .unwrap();
        accounts.tree.update_root(&mut txn).unwrap();
        raw.commit();
        World {
            env,
            accounts,
            owner,
            height: 1,
        }
    }

    /// Applies `tx` as a block of its own and checks its footprint.
    fn commit(&mut self, tx: Transaction, created: bool) -> Applied {
        assert_eq!(tx.verify(NetworkId::UnitAlbatross, VERSION), Ok(()));
        self.height += 1;
        let block_state = BlockState::new(self.height, u64::from(self.height), VERSION);
        let mut raw = self.env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw).into();
        let root_before = self.accounts.get_root_hash_assert(Some(&txn));
        txn.start_recording();
        let receipts = self
            .accounts
            .commit(
                &mut txn,
                std::slice::from_ref(&tx),
                &[],
                &block_state,
                &mut BlockLogger::empty(),
            )
            .expect("the block must apply");
        let diff = txn.stop_recording().into_forward_diff();
        raw.commit();
        assert!(
            matches!(receipts.transactions[0], OperationReceipt::Ok(_)),
            "the transaction must succeed: {:?}",
            receipts.transactions[0]
        );
        within_bounds(&tx, diff.serialize_to_vec().len(), "commit diff");
        within_bounds(&tx, receipts.serialize_to_vec().len(), "receipt");
        Applied {
            tx,
            receipts,
            block_state,
            root_before,
            created,
        }
    }

    /// Reverts `applied`, the newest block, and checks its footprint and the restored root.
    fn revert(&mut self, applied: Applied) {
        let mut raw = self.env.write_transaction();
        let mut txn: WriteTransactionProxy = (&mut raw).into();
        txn.start_recording();
        self.accounts
            .revert(
                &mut txn,
                std::slice::from_ref(&applied.tx),
                &[],
                &applied.block_state,
                applied.receipts.into(),
                &mut BlockLogger::empty_reverted(),
            )
            .expect("the block must revert");
        let diff = txn.stop_recording().into_forward_diff();
        assert_eq!(
            self.accounts.get_root_hash_assert(Some(&txn)),
            applied.root_before,
            "the revert must restore the tree"
        );
        raw.commit();
        self.height -= 1;
        within_bounds(&applied.tx, diff.serialize_to_vec().len(), "revert diff");
    }
}

fn within_bounds(tx: &Transaction, size: usize, what: &str) {
    let bound = FACTOR * tx.serialized_size() + SLACK;
    assert!(
        size <= bound,
        "{what} of {size} B for a {} B transaction, more than {bound} B",
        tx.serialized_size()
    );
}

#[test]
fn every_oracle_transaction_changes_state_in_proportion_to_its_size() {
    let mut rng = test_rng(true);
    let mut world = World::new(KeyPair::generate(&mut rng));
    let mut oracles: Vec<Oracle> = vec![];
    let mut applied: Vec<Applied> = vec![];
    let mut seed = 0u64;

    for _ in 0..400 {
        let action = rng.random_range(0..10u8);
        if oracles.is_empty() || action == 0 {
            // Any size, the largest included: creating one writes a single leaf.
            let hash_count = match rng.random_range(0..4u8) {
                0 => Policy::ORACLE_MAX_HASH_COUNT,
                1 => 1,
                _ => rng.random_range(2..=200),
            };
            let algorithm = if rng.random_bool(0.5) {
                HashType::Blake2b
            } else {
                HashType::Sha512
            };
            let tx = TransactionBuilder::new_create_oracle(
                &world.owner,
                Address::from(&world.owner.public),
                hash_count,
                algorithm,
                Coin::from_u64_unchecked(u64::from(hash_count) * Policy::ORACLE_SLOT_DEPOSIT),
                Coin::ZERO,
                world.height,
                NetworkId::UnitAlbatross,
            )
            .unwrap();
            oracles.push(Oracle {
                address: tx.contract_creation_address(),
                hash_count,
                algorithm,
            });
            let block = world.commit(tx, true);
            applied.push(block);
        } else if action <= 2 && !applied.is_empty() {
            let block = applied.pop().unwrap();
            if block.created {
                oracles.pop();
            }
            world.revert(block);
        } else {
            let oracle = &oracles[rng.random_range(0..oracles.len())];
            let most = max_values(oracle.algorithm).min(usize::from(oracle.hash_count));
            let count = rng.random_range(1..=most);
            let hashes = (0..count)
                .map(|_| {
                    seed += 1;
                    value(oracle.algorithm, seed)
                })
                .collect();
            let tx = TransactionBuilder::new_update_oracle(
                &world.owner,
                &world.owner,
                oracle.address.clone(),
                hashes,
                Coin::ZERO,
                world.height,
                NetworkId::UnitAlbatross,
            );
            assert!(tx.recipient_data.len() <= Policy::MAX_TX_RECIPIENT_DATA_SIZE);
            let block = world.commit(tx, false);
            applied.push(block);
        }
    }

    // Unwinding everything leaves the tree as it began.
    while let Some(block) = applied.pop() {
        world.revert(block);
    }
}
