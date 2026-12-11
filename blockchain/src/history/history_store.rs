use std::{cmp, ops::Range};

use nimiq_block::MicroBlock;
use nimiq_database::{
    declare_table,
    mdbx::{
        MdbxDatabase, MdbxReadTransaction, MdbxWriteTransaction, OptionalTransaction,
        MAX_DUP_VALUE_SIZE,
    },
    traits::{
        Database, DupReadCursor, DupWriteCursor, ReadCursor, ReadTransaction, WriteCursor,
        WriteTransaction,
    },
};
use nimiq_genesis::NetworkId;
use nimiq_hash::{Blake2bHash, Hash, HashOutput, Keccak256Hash, Keccak256Hasher};
use nimiq_mmr::{
    error::Error as MMRError,
    mmr::{position::leaf_number_to_index, proof::SizeProof, MerkleMountainRange},
    store::memory::MemoryStore,
};
use nimiq_primitives::policy::Policy;
use nimiq_serde::Serialize;
use nimiq_transaction::{
    historic_transaction::{
        EquivocationEvent, HistoricTransaction, HistoricTransactionData, RawTransactionHash,
    },
    history_proof::HistoryTreeProof,
    inherent::Inherent,
    EquivocationLocator, Transaction,
};
use nimiq_utils::merkle::MerklePath;

use super::{
    interface::HistoryInterface,
    utils::{EpochBasedIndex, IndexedTransaction, StoredHistoricTransaction},
    validity_store::ValidityStore,
};
use crate::history::{mmr_store::MMRStore, HistoryTreeChunk};

// `u32` (epoch number) -> `IndexedHash` (`node_index || Blake2bHash`)
declare_table!(HistoryTreeTable, "HistoryTrees", u32 => u32 => Blake2bHash);
// `u32` (epoch number) -> `IndexedTransaction` (`leaf_index || StoredHistoricTransaction`)
declare_table!(HistoricTransactionTable, "HistoricTransactions", u32 => u32 => StoredHistoricTransaction);
// `EpochBasedIndex` (`epoch number || leaf_index`) -> `HistoricTransaction`
// Only holds the historic transactions that are too large for the `HistoricTransactions` dup table
declare_table!(OversizedHistoricTransactionTable, "OversizedHistoricTransactions", EpochBasedIndex => HistoricTransaction);
declare_table!(LastLeafTable, "LastLeafIndexesByBlock", u32 => u32);

/// A struct that contains databases to store history trees (which are Merkle Mountain Ranges
/// constructed from the list of historic transactions in an epoch) and historic transactions (which
/// are representations of transactions).
/// The history trees allow a node in possession of a transaction to prove to another node (that
/// only has macro block headers) that that given transaction happened.
#[derive(Debug)]
pub struct HistoryStore {
    /// Database handle.
    db: MdbxDatabase,
    /// A database of all history trees indexed by their epoch number.
    hist_tree_table: HistoryTreeTable,
    /// A database of all historic transactions indexed by their epoch number and leaf index.
    pub(super) hist_tx_table: HistoricTransactionTable,
    /// A database of the historic transactions that are too large to be stored in
    /// `hist_tx_table`, indexed by their epoch number and leaf index.
    oversized_tx_table: OversizedHistoricTransactionTable,
    /// A database of the last leaf index for each block number.
    last_leaf_table: LastLeafTable,

    /// The validity store is used by nodes to keep track of which
    /// transactions have occurred within the validity window.
    pub(crate) validity_store: Option<ValidityStore>,

    /// The network ID. It determines if this is the mainnet or one of the testnets.
    pub(crate) network_id: NetworkId,

    /// Keccak256 merkle tree computation and proofs enabled
    pub(crate) keccak256_proofs: bool,
}

impl HistoryStore {
    /// Creates a new HistoryStore.
    pub fn new(db: MdbxDatabase, network_id: NetworkId, keccak256_proofs: bool) -> Self {
        let store = HistoryStore {
            validity_store: Some(ValidityStore::new(db.clone())),
            db,
            network_id,
            hist_tree_table: HistoryTreeTable,
            hist_tx_table: HistoricTransactionTable,
            oversized_tx_table: OversizedHistoricTransactionTable,
            last_leaf_table: LastLeafTable,
            keccak256_proofs,
        };

        store.create_tables();

        store
    }

    /// Creates a new HistoryStore.
    pub fn new_pre_genesis(
        db: MdbxDatabase,
        network_id: NetworkId,
        keccak256_proofs: bool,
    ) -> Self {
        let store = HistoryStore {
            validity_store: None,
            db,
            network_id,
            hist_tree_table: HistoryTreeTable,
            hist_tx_table: HistoricTransactionTable,
            oversized_tx_table: OversizedHistoricTransactionTable,
            last_leaf_table: LastLeafTable,
            keccak256_proofs,
        };

        store.create_tables();

        store
    }

    /// Creates the tables for the history store.
    fn create_tables(&self) {
        self.db.create_dup_table(&self.hist_tree_table);
        self.db.create_dup_table(&self.hist_tx_table);
        self.db.create_regular_table(&self.oversized_tx_table);
        self.db.create_regular_table(&self.last_leaf_table);
    }

    /// Returns the historic transaction for an entry of `hist_tx_table`, fetching it from the
    /// oversized transactions table if the entry is only a marker.
    pub(super) fn load_historic_tx<'db>(
        &self,
        txn: &impl ReadTransaction<'db>,
        epoch_number: u32,
        stored: IndexedTransaction,
    ) -> HistoricTransaction {
        match stored.value {
            StoredHistoricTransaction::Inline(hist_tx) => hist_tx,
            StoredHistoricTransaction::Oversized => txn
                .get(
                    &self.oversized_tx_table,
                    &EpochBasedIndex::new(epoch_number, stored.index),
                )
                .expect("Oversized historic transaction not found"),
        }
    }

    /// Gets an historic transaction by its hash. Note that this hash is the leaf hash (see MMRHash)
    /// of the transaction, not a simple Blake2b hash of the transaction.
    pub(crate) fn get_historic_tx(
        &self,
        epoch_number: u32,
        leaf_index: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Option<HistoricTransaction> {
        let txn = txn_option.or_new(&self.db);

        let mut cursor = txn.dup_cursor(&self.hist_tx_table);
        let value = cursor.set_subkey(&epoch_number, &leaf_index)?;
        Some(self.load_historic_tx(&txn, epoch_number, value))
    }

    fn get_historic_txns(
        &self,
        epoch_number: u32,
        leaf_indices: Range<u32>,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Vec<HistoricTransaction> {
        let mut hist_txs = Vec::with_capacity(leaf_indices.len());
        let txn = txn_option.or_new(&self.db);

        // Get consecutive transactions with fast cursor.
        let mut cursor = txn.dup_cursor(&self.hist_tx_table);

        for (i, leaf_index) in leaf_indices.enumerate() {
            let (epoch, hist_tx) = if i == 0 {
                (
                    epoch_number,
                    cursor
                        .set_subkey(&epoch_number, &leaf_index)
                        .expect("Transaction not found"),
                )
            } else {
                cursor.next_duplicate().expect("Transaction not found")
            };

            assert_eq!(epoch, epoch_number, "Epoch number mismatch");
            assert_eq!(hist_tx.index, leaf_index, "Index mismatch");
            hist_txs.push(self.load_historic_tx(&txn, epoch_number, hist_tx));
        }

        hist_txs
    }

    /// Internal method to remove leaves from the history tree.
    /// Returns the root and leaf indices.
    pub(crate) fn remove_leaves_from_history(
        &self,
        txn: &mut MdbxWriteTransaction,
        epoch_number: u32,
        limit: Option<usize>,
    ) -> Option<(Blake2bHash, Range<u32>)> {
        // Get the history tree.
        let mut tree = MerkleMountainRange::new(MMRStore::with_write_transaction(
            &self.hist_tree_table,
            txn,
            epoch_number,
        ));

        // Get the history root. We need to get it here because of Rust's borrowing rules.
        let root = tree.get_root().ok()?;

        // Remove all leaves from the history tree and remember the respective hashes and indexes.
        let num_leaves = tree.num_leaves();

        // Optimisation if we remove all leaves.
        if limit.is_none() || limit == Some(num_leaves) {
            txn.remove(&self.hist_tree_table, &epoch_number);
            return Some((root, 0..num_leaves as u32));
        }

        let num_hist_txs = limit.map(|l| cmp::min(l, num_leaves)).unwrap_or(num_leaves);
        let lower_limit = (num_leaves - num_hist_txs) as u32;

        for _ in 0..num_hist_txs {
            tree.remove_back().ok()?;
        }
        Some((root, lower_limit..num_leaves as u32))
    }

    pub(crate) fn remove_txns_from_history(
        &self,
        txn: &mut MdbxWriteTransaction,
        epoch_number: u32,
        leaf_indices: Range<u32>,
    ) -> u64 {
        let mut txns_size = 0u64;

        let mut cursor = WriteTransaction::dup_cursor(txn, &self.hist_tx_table);

        for (i, leaf_index) in leaf_indices.rev().enumerate() {
            let tx_opt: Option<IndexedTransaction> = if i == 0 {
                cursor.set_subkey(&epoch_number, &leaf_index)
            } else {
                // The entries should be consecutive in the database,
                // so we can just call next() without seeking.
                cursor.prev_duplicate().map(|(k, v)| {
                    assert_eq!(epoch_number, k, "Invalid order of leaf indices");
                    v
                })
            };

            let Some(hist_tx) = tx_opt else { continue };
            assert_eq!(hist_tx.index, leaf_index, "Invalid leaf index");
            let is_oversized = matches!(hist_tx.value, StoredHistoricTransaction::Oversized);
            let hist_tx = self.load_historic_tx(txn, epoch_number, hist_tx);

            // Remove it from the historic transaction database.
            cursor.remove();
            if is_oversized {
                txn.remove(
                    &self.oversized_tx_table,
                    &EpochBasedIndex::new(epoch_number, leaf_index),
                );
            }

            txns_size += hist_tx.serialized_size() as u64;

            // Remove it from the leaf index database.
            // Check if you are removing the last historic transaction for this block. If yes,
            // completely remove the block, if not just decrement the last leaf index.
            let block_number = hist_tx.block_number;
            let (start, end) = self.get_indexes_for_block(block_number, Some(txn));

            if end - start == 1 {
                txn.remove(&self.last_leaf_table, &block_number);
            } else {
                txn.put(&self.last_leaf_table, &block_number, &(leaf_index - 1));
            }
        }

        txns_size
    }

    pub(crate) fn remove_epoch_from_history(
        &self,
        txn: &mut MdbxWriteTransaction,
        epoch_number: u32,
    ) {
        // Fast removal of all transactions.
        txn.remove(&self.hist_tx_table, &epoch_number);

        // Remove the oversized transactions of this epoch, which are stored separately
        {
            let mut cursor = WriteTransaction::cursor(txn, &self.oversized_tx_table);
            let mut entry = cursor.set_lowerbound_key(&EpochBasedIndex::new(epoch_number, 0));
            while let Some((index, _)) = entry {
                if index.epoch_number != epoch_number {
                    break;
                }
                cursor.remove();
                entry = cursor.next();
            }
        }

        let mut cursor = WriteTransaction::cursor(txn, &self.last_leaf_table);

        let Some(first_block) = Policy::first_block_of(epoch_number) else {
            return;
        };

        let Some((mut block_number, _value)) = cursor.set_lowerbound_key(&first_block) else {
            return;
        };

        while Policy::epoch_at(block_number) == epoch_number {
            cursor.remove();
            let Some((block, _value)) = cursor.next() else {
                return;
            };
            block_number = block;
        }
    }

    /// Returns a proof for all the historic transactions at the given positions (leaf indexes). The
    /// proof also includes the historic transactions.
    pub(crate) fn prove_with_position(
        &self,
        epoch_number: u32,
        leaf_indices: Vec<usize>,
        verifier_state: Option<usize>,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Option<HistoryTreeProof> {
        let txn = txn_option.or_new(&self.db);

        // Get history tree for given epoch.
        let tree = MerkleMountainRange::new(MMRStore::with_read_transaction(
            &self.hist_tree_table,
            &txn,
            epoch_number,
        ));

        // Create Merkle proof.
        let proof = tree.prove(&leaf_indices, verifier_state).ok()?;

        // Get each historic transaction from the tree.
        let mut hist_txs = vec![];

        for i in &leaf_indices {
            hist_txs.push(
                self.get_historic_tx(epoch_number, *i as u32, Some(&txn))
                    .unwrap(),
            );
        }

        Some(HistoryTreeProof {
            proof,
            positions: leaf_indices,
            history: hist_txs,
        })
    }

    /// Returns the range of leaf indexes corresponding to the given block number.
    pub(crate) fn get_indexes_for_block(
        &self,
        block_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> (u32, u32) {
        let txn = txn_option.or_new(&self.db);

        // Seek to the last leaf index of the block, if it exists.
        let mut cursor = txn.cursor(&self.last_leaf_table);

        let end = match cursor.set_key(&block_number) {
            // If the block number doesn't exist in the database that's because it doesn't contain
            // any transactions or inherents. So we terminate here.
            None => return (0, 0),
            // Otherwise, we simply get the last leaf index for the block. We increment by 1 because
            // we want the range that we return to be non-inclusive, i.e. [a, b).
            Some(i) => i + 1,
        };

        let start = if Policy::epoch_index_at(block_number) == 0 {
            // If this is the first block of the epoch then it starts at zero by definition.
            0
        } else {
            // Otherwise, seek to the last leaf index of the previous block in the database.
            match cursor.prev() {
                // If it doesn't exist, then we have to start at zero.
                None => 0,
                Some((n, i)) => {
                    // If the previous block is from a different epoch, then we also have to start at zero.
                    if Policy::epoch_at(n) != Policy::epoch_at(block_number) {
                        0
                    } else {
                        i + 1
                    }
                }
            }
        };

        (start, end)
    }

    /// Calculates the history tree root from a vector of historic transactions. It doesn't use the
    /// database, it is just used to check the correctness of the history root when syncing.
    pub(crate) fn _root_from_hist_txs(hist_txs: &[HistoricTransaction]) -> Option<Blake2bHash> {
        // Create a new history tree.
        let mut tree = MerkleMountainRange::new(MemoryStore::new());

        // Append the historic transactions to the history tree.
        for tx in hist_txs {
            tree.push(tx).ok()?;
        }

        // Return the history root.
        tree.get_root().ok()
    }

    /// Internal function for `add_to_history`, which also returns leaf indices.
    pub(crate) fn put_historic_txns(
        &self,
        txn: &mut MdbxWriteTransaction,
        epoch_number: u32,
        block_number: u32,
        hist_txs: &[HistoricTransaction],
    ) -> Option<(Blake2bHash, u64, Vec<u32>)> {
        // Get the history tree.
        let mut tree = MerkleMountainRange::new(MMRStore::with_write_transaction(
            &self.hist_tree_table,
            txn,
            epoch_number,
        ));

        // Append the historic transactions to the history tree and keep the respective leaf indexes.
        let mut leaf_idx = vec![];

        for tx in hist_txs {
            let i = tree.push(tx).ok()?;
            leaf_idx.push(i as u32);
        }

        let root = tree.get_root().ok()?;
        let mut txns_size = 0u64;

        // Add the historic transactions into the respective database.
        // We need to do this separately due to the borrowing rules of Rust.
        let mut cursor = WriteTransaction::dup_cursor(txn, &self.hist_tx_table);
        for (hist_tx, &leaf_index) in hist_txs.iter().zip(leaf_idx.iter()) {
            // Reject transactions that violate the invariant: transactions must be in the same
            // epoch and the transaction's block number must not exceed the target block number
            if hist_tx.block_number > block_number
                || Policy::epoch_at(hist_tx.block_number) != Policy::epoch_at(block_number)
            {
                // Invalid transaction detected from untrusted peer.
                // We verify later the history root and emit the appropriate error.
                warn!("Inconsistent transactions when adding to history store (block #{}, tx block #{}).",
                        block_number,
                        hist_tx.block_number
                    );
                return None;
            }

            // A transaction that does not fit into a dup table value is stored separately, with
            // a marker in its place
            let hist_tx_size = hist_tx.serialized_size();
            let stored = if size_of::<u32>() + hist_tx_size > MAX_DUP_VALUE_SIZE {
                txn.put(
                    &self.oversized_tx_table,
                    &EpochBasedIndex::new(epoch_number, leaf_index),
                    hist_tx,
                );
                StoredHistoricTransaction::Oversized
            } else {
                StoredHistoricTransaction::Inline(hist_tx.clone())
            };
            let value = IndexedTransaction {
                index: leaf_index,
                value: stored,
            };
            cursor.append_dup(&epoch_number, &value);

            if let Some(ref validity_store) = self.validity_store {
                validity_store.add_transaction(txn, hist_tx.block_number, hist_tx.tx_hash());
            }

            txn.put(&self.last_leaf_table, &hist_tx.block_number, &leaf_index);

            txns_size += hist_tx_size as u64;
        }

        if let Some(ref validity_store) = self.validity_store {
            validity_store.update_validity_store(txn, block_number);
        }

        // Return the history root.
        Some((root, txns_size, leaf_idx))
    }
}

impl HistoryInterface for HistoryStore {
    fn clear(&self, txn: &mut MdbxWriteTransaction) {
        txn.clear_table(&self.hist_tree_table);
        txn.clear_table(&self.hist_tx_table);
        txn.clear_table(&self.oversized_tx_table);
        txn.clear_table(&self.last_leaf_table);
    }

    /// Returns the length (i.e. the number of leaves) of the History Tree at a given block height.
    /// Note that this returns the number of leaves for only the epoch of the given block height,
    /// this is because we have separate History Trees for separate epochs.
    /// If we dont have a block number at the given block height, we return None.
    fn length_at(
        &self,
        block_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Option<u32> {
        let txn = txn_option.or_new(&self.db);

        let mut cursor = txn.cursor(&self.last_leaf_table);

        // Seek to the last leaf index of the block, if it exists.
        match cursor.set_lowerbound_key(&block_number) {
            // If it exists, we simply get the last leaf index for the block. We increment by 1
            // because the leaf index is 0-based and we want the number of leaves.
            Some((n, i)) if n == block_number => Some(i + 1),
            // Otherwise, seek to the previous block
            // If it exists, we also need to check if the previous block is in the same epoch.
            // If it doesn't exist, then the HistoryStore is empty at this block height.
            _ => cursor.prev().map(|(n, i)| {
                if Policy::epoch_at(n) == Policy::epoch_at(block_number) {
                    i + 1
                } else {
                    0
                }
            }),
        }
    }

    /// Returns the total length of the History Tree at a given epoch number.
    /// The size of the history length is useful for getting a proof for a previous state
    /// of the history tree.
    fn total_len_at_epoch(
        &self,
        epoch_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> usize {
        let txn = txn_option.or_new(&self.db);
        // Get history tree for given epoch.
        let tree = MerkleMountainRange::new(MMRStore::with_read_transaction(
            &self.hist_tree_table,
            &txn,
            epoch_number,
        ));

        // Get the Merkle tree length
        tree.len()
    }

    /// Same as `add_to_history_for_epoch` but calculates the `epoch_number` using
    /// `Policy` functions.
    fn add_to_history(
        &self,
        txn: &mut MdbxWriteTransaction,
        block_number: u32,
        hist_txs: &[HistoricTransaction],
    ) -> Option<(Blake2bHash, u64)> {
        let epoch_number = Policy::epoch_at(block_number);
        self.add_to_history_for_epoch(txn, epoch_number, block_number, hist_txs)
    }

    /// Add a list of historic transactions to an existing history tree. It returns the root of the
    /// resulting tree and the total size of the transactions added.
    /// This function assumes that:
    ///     1. The transactions are pushed in increasing block number order.
    ///     2. All the blocks are consecutive.
    ///     3. We only push transactions for one epoch at a time.
    /// This method will fail if we try to push transactions from previous epochs.
    fn add_to_history_for_epoch(
        &self,
        txn: &mut MdbxWriteTransaction,
        epoch_number: u32,
        block_number: u32,
        hist_txs: &[HistoricTransaction],
    ) -> Option<(Blake2bHash, u64)> {
        self.put_historic_txns(txn, epoch_number, block_number, hist_txs)
            .map(|(root, size, _)| (root, size))
    }

    /// Removes a number of historic transactions from an existing history tree. It returns the root
    /// of the resulting tree and the total size of the transactions removed.
    fn remove_partial_history(
        &self,
        txn: &mut MdbxWriteTransaction,
        epoch_number: u32,
        num_hist_txs: usize,
    ) -> Option<(Blake2bHash, u64)> {
        let (root, leaf_indices) =
            self.remove_leaves_from_history(txn, epoch_number, Some(num_hist_txs))?;

        // Remove each of the historic transactions in the history tree from the extended
        // transaction database.
        let txns_size = self.remove_txns_from_history(txn, epoch_number, leaf_indices);

        // Return the history root.
        Some((root, txns_size))
    }

    /// Removes an existing history tree and all the historic transactions that were part of it.
    /// Returns None if there's no history tree corresponding to the given epoch number.
    fn remove_history(&self, txn: &mut MdbxWriteTransaction, epoch_number: u32) -> Option<()> {
        self.remove_leaves_from_history(txn, epoch_number, None)?;
        self.remove_epoch_from_history(txn, epoch_number);

        Some(())
    }

    /// Gets the history tree root for a given epoch.
    fn get_history_tree_root(
        &self,
        block_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Option<Blake2bHash> {
        let txn = txn_option.or_new(&self.db);

        // Get the history tree.
        let tree = MerkleMountainRange::new(MMRStore::with_read_transaction(
            &self.hist_tree_table,
            &txn,
            Policy::epoch_at(block_number),
        ));

        // Return the history root.
        tree.get_root().ok()
    }

    fn tx_in_validity_window(
        &self,
        raw_tx_hash: &RawTransactionHash,
        txn_opt: Option<&MdbxReadTransaction>,
    ) -> bool {
        if let Some(ref validity_store) = self.validity_store {
            validity_store.has_transaction(txn_opt, raw_tx_hash)
        } else {
            false
        }
    }

    /// Gets all historic transactions for a given block number.
    /// This method returns the transactions in the same order that they appear in the block.
    fn get_block_transactions(
        &self,
        block_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Vec<HistoricTransaction> {
        let txn = txn_option.or_new(&self.db);

        // Get the history tree.
        let epoch_number = Policy::epoch_at(block_number);

        // Get the range of leaf indexes at this height.
        let (start, end) = self.get_indexes_for_block(block_number, Some(&txn));

        self.get_historic_txns(epoch_number, start..end, Some(&txn))
    }

    /// Gets all historic transactions for a given epoch.
    fn get_epoch_transactions(
        &self,
        epoch_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Vec<HistoricTransaction> {
        let txn = txn_option.or_new(&self.db);

        // Get history tree for given epoch.
        let tree = MerkleMountainRange::new(MMRStore::with_read_transaction(
            &self.hist_tree_table,
            &txn,
            epoch_number,
        ));

        self.get_historic_txns(epoch_number, 0..tree.num_leaves() as u32, Some(&txn))
    }

    /// Returns the number of historic transactions for a given epoch.
    fn num_epoch_transactions(
        &self,
        epoch_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> usize {
        let txn = txn_option.or_new(&self.db);

        // Get history tree for given epoch.
        let tree = MerkleMountainRange::new(MMRStore::with_read_transaction(
            &self.hist_tree_table,
            &txn,
            epoch_number,
        ));

        tree.num_leaves()
    }

    /// Gets the number of historic transactions within an epoch that occurred before the given
    /// block (inclusive).
    fn num_epoch_transactions_before(
        &self,
        mut block_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> usize {
        let txn = txn_option.or_new(&self.db);

        // Find the index of the last transaction that occurred before the given block.
        let epoch_number = Policy::epoch_at(block_number);
        loop {
            // If we switched epochs, this epoch is empty.
            if Policy::epoch_at(block_number) != epoch_number {
                break 0;
            }
            // If start != end, this is the last block that contained transactions.
            let (start, end) = self.get_indexes_for_block(block_number, Some(&txn));
            if start != end {
                break end as usize;
            }
            // If we have reached the beginning of the chain, this epoch is empty.
            if block_number == 0 {
                break 0;
            }
            block_number -= 1;
        }
    }

    /// Gets all historic transactions within an epoch that occurred after the given block.
    fn get_epoch_transactions_after(
        &self,
        block_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Vec<HistoricTransaction> {
        let txn = txn_option.or_new(&self.db);

        // Get history tree for given epoch.
        let epoch_number = Policy::epoch_at(block_number);
        let tree = MerkleMountainRange::new(MMRStore::with_read_transaction(
            &self.hist_tree_table,
            &txn,
            epoch_number,
        ));

        // Return early if there are no leaves in the HistoryTree for the given epoch.
        let num_leaves = tree.num_leaves() as u32;
        if num_leaves == 0 {
            return vec![];
        }

        // Find the index of the first transaction to return.
        let start_idx = self.num_epoch_transactions_before(block_number, Some(&txn)) as u32;
        self.get_historic_txns(epoch_number, start_idx..num_leaves, Some(&txn))
    }

    /// Returns the `chunk_index`th chunk of size `chunk_size` for a given epoch.
    /// The return value consists of a vector of all the historic transactions in that chunk
    /// and a proof for these in the MMR.
    /// The `verifier_block_number` is the block the chunk proof should be verified against.
    /// That means that no leaf beyond this block is returned and that the proof should be
    /// verified with the history root from this block.
    fn prove_chunk(
        &self,
        epoch_number: u32,
        verifier_block_number: u32,
        chunk_size: usize,
        chunk_index: usize,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Option<HistoryTreeChunk> {
        let txn = txn_option.or_new(&self.db);

        // Get history tree for given epoch.
        let tree = MerkleMountainRange::new(MMRStore::with_read_transaction(
            &self.hist_tree_table,
            &txn,
            epoch_number,
        ));

        // Calculate number of nodes in the verifier's history tree.
        let leaf_count = self.length_at(verifier_block_number, Some(&txn))? as usize;
        let number_of_nodes = leaf_number_to_index(leaf_count);

        // Calculate chunk boundaries.
        // Treat overflowing chunk offsets like out-of-range requests.
        let start = chunk_size
            .checked_mul(chunk_index)
            .map(|start| cmp::min(start, leaf_count))
            .unwrap_or(leaf_count);
        // Do not go beyond the verifier's block.
        let end = cmp::min(start.saturating_add(chunk_size), leaf_count);

        // TODO: Setting `assume_previous` to false allows the proofs to be verified independently.
        //  This, however, increases the size of the proof. We might change this in the future.
        let proof = tree
            .prove_range(start..end, Some(number_of_nodes), false)
            .ok()?;

        // Get each historic transaction from the tree.
        let hist_txs = self.get_historic_txns(epoch_number, start as u32..end as u32, Some(&txn));

        Some(HistoryTreeChunk {
            proof,
            history: hist_txs,
        })
    }

    /// Returns the block number of the last leaf in the history store
    fn get_last_leaf_block_number(&self, txn_option: Option<&MdbxReadTransaction>) -> Option<u32> {
        let txn = txn_option.or_new(&self.db);

        // Seek to the last leaf index of the block, if it exists.
        let mut cursor = txn.cursor(&self.last_leaf_table);
        cursor.last().map(|(key, _)| key)
    }

    /// Check whether an equivocation proof at a given equivocation locator has
    /// already been included.
    fn has_equivocation_proof(
        &self,
        locator: EquivocationLocator,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> bool {
        let hash = HistoricTransactionData::Equivocation(EquivocationEvent { locator })
            .hash::<Blake2bHash>()
            .into();
        if let Some(ref validity_store) = self.validity_store {
            validity_store.has_transaction(txn_option, &hash)
        } else {
            false
        }
    }

    fn prove_num_leaves(
        &self,
        block_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Result<SizeProof<Blake2bHash, HistoricTransaction>, MMRError> {
        let txn = txn_option.or_new(&self.db);

        // Get the history tree.
        let epoch_number = Policy::epoch_at(block_number);
        let tree = MerkleMountainRange::new(MMRStore::with_read_transaction(
            &self.hist_tree_table,
            &txn,
            epoch_number,
        ));

        let f = |leaf_index| self.get_historic_tx(epoch_number, leaf_index as u32, txn_option);

        // Calculate number of nodes in the verifier's history tree.
        let leaf_count = match self.length_at(block_number, Some(&txn)) {
            Some(count) => count as usize,
            None => return Ok(SizeProof::EmptyTree),
        };

        let number_of_nodes = leaf_number_to_index(leaf_count);

        tree.prove_num_leaves(f, Some(number_of_nodes))
    }

    fn add_block(
        &self,
        txn: &mut MdbxWriteTransaction,
        block: &nimiq_block::Block,
        inherents: Vec<Inherent>,
    ) -> Option<(Blake2bHash, u64)> {
        match block {
            nimiq_block::Block::Macro(macro_block) => {
                // Store the the inherents into the History tree.
                let hist_txs = HistoricTransaction::from(
                    self.network_id,
                    macro_block.header.block_number,
                    macro_block.header.timestamp,
                    vec![],
                    inherents,
                    vec![],
                );

                self.add_to_history(txn, macro_block.block_number(), &hist_txs)
            }
            nimiq_block::Block::Micro(micro_block) => {
                // Get the body of the block.
                let body = micro_block
                    .body
                    .as_ref()
                    .expect("Block body must be present");

                // Store the transactions and the inherents into the History tree.
                let hist_txs = HistoricTransaction::from(
                    self.network_id,
                    micro_block.header.block_number,
                    micro_block.header.timestamp,
                    body.transactions.clone(),
                    inherents,
                    body.equivocation_proofs
                        .iter()
                        .map(|proof| proof.locator())
                        .collect(),
                );

                self.add_to_history(txn, micro_block.block_number(), &hist_txs)
            }
        }
    }

    fn remove_block(
        &self,
        txn: &mut MdbxWriteTransaction,
        block: &MicroBlock,
        inherents: Vec<Inherent>,
    ) -> Option<u64> {
        let body = block.body.as_ref().unwrap();

        // Remove the transactions from the History tree. For this you only need to calculate the
        // number of transactions that you want to remove.
        let num_txs = HistoricTransaction::count(
            body.transactions.len(),
            &inherents,
            body.equivocation_proofs
                .iter()
                .map(|proof| proof.locator())
                .collect(),
        );

        let (_, total_size) = self
            .remove_partial_history(txn, block.epoch_number(), num_txs)
            .expect("Failed to remove partial history");

        if let Some(ref validity_store) = self.validity_store {
            validity_store.delete_block_transactions(txn, block.block_number());
        }

        Some(total_size)
    }

    fn history_store_range(&self, txn_option: Option<&MdbxReadTransaction>) -> (u32, u32) {
        let txn = txn_option.or_new(&self.db);

        let mut cursor = txn.cursor(&self.last_leaf_table);

        let first = cursor.first().unwrap_or_default().0;
        let last = cursor.last().unwrap_or_default().0;

        (first, last)
    }

    /// Gets the Keccak256 history root for a macro block (election or checkpoint).
    ///
    /// This method computes a Keccak256-based Merkle tree root **on-demand** from stored
    /// historic transactions. Unlike the Blake2b MMR which is stored persistently, the
    /// Keccak256 Merkle tree is built in-memory and discarded after computation.
    ///
    /// # On-Demand Computation Approach
    ///
    /// The Keccak256 Merkle tree is not stored in the database. Instead:
    /// 1. Historic transactions are retrieved from the existing database
    /// 2. Each transaction is hashed with Keccak256
    /// 3. Hashes are sorted lexicographically to create a canonical tree structure
    /// 4. The Merkle root is computed from the sorted hashes
    /// 5. The tree is discarded after returning the root
    ///
    /// This approach:
    /// - Eliminates storage overhead (no duplicate tree structures)
    /// - Ensures consistency with the Blake2b MMR (same transaction data)
    /// - Enables Ethereum-compatible verification without database migrations
    ///
    /// # Sorted Merkle Tree Structure
    ///
    /// The Merkle tree uses lexicographically sorted hashes at each level:
    /// - At each level, sibling hashes are sorted before hashing
    /// - Hash computation: `keccak256(min(left, right) || max(left, right))`
    /// - This eliminates the need for left/right position metadata in proofs
    /// - Makes proofs more compact and compatible with Ethereum tooling
    ///
    /// # Macro Block Availability
    ///
    /// Keccak256 roots are available for **all macro blocks**:
    /// - **Election blocks**: Mark the end of an epoch and elect new validators
    /// - **Checkpoint blocks**: Intermediate macro blocks within an epoch
    ///
    /// Both types use the same epoch's transaction data for root computation.
    fn get_keccak256_history_root(
        &self,
        block_number: u32,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Option<Keccak256Hash> {
        // Check that keccak256 proofs support is enabled
        if !self.keccak256_proofs {
            return None;
        }
        // Verify the block number is a macro block
        if !Policy::is_macro_block_at(block_number) {
            return None;
        }

        let txn = txn_option.or_new(&self.db);

        // Determine epoch number from block number
        let epoch_number = Policy::epoch_at(block_number);

        // Get the number of transactions up to this block (inclusive)
        let num_txs = self.num_epoch_transactions_before(block_number, Some(&txn));

        // If there are no transactions, return None
        if num_txs == 0 {
            return None;
        }

        // Retrieve transactions up to the block number from database
        let txs: Vec<Transaction> = self
            .get_historic_txns(epoch_number, 0..num_txs as u32, Some(&txn))
            .iter()
            .filter_map(|historic_tx| {
                if historic_tx.is_not_basic() {
                    None
                } else {
                    match historic_tx.unwrap_basic() {
                        nimiq_transaction::ExecutedTransaction::Ok(transaction) => {
                            Some(transaction)
                        }
                        nimiq_transaction::ExecutedTransaction::Err(_) => None,
                    }
                }
            })
            .cloned()
            .collect();

        // Hash each transaction with Keccak256
        let mut hashes: Vec<Keccak256Hash> = Vec::with_capacity(txs.len());
        for tx in &txs {
            hashes.push(tx.hash());
        }

        // Sort hashes to create a canonical Merkle tree structure
        // This eliminates the need for left/right metadata in proofs
        hashes.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));

        // Compute root from sorted hashes using sorted Merkle tree algorithm
        // This is compatible with OpenZeppelin's MerkleProof.verify()
        let root = nimiq_utils::merkle::compute_root_from_hashes_sorted::<Keccak256Hash>(&hashes);

        Some(root.into_owned())
    }

    /// Generates a Keccak256-based Merkle proof for a specific transaction.
    ///
    /// This method generates a Merkle proof **on-demand** by rebuilding the Keccak256
    /// Merkle tree from stored historic transactions. The proof can be used to verify
    /// that a transaction is included in the epoch's history using Ethereum-compatible
    /// tools and libraries.
    ///
    /// # On-Demand Proof Generation
    ///
    /// The proof generation process:
    /// 1. Retrieve all historic transactions for the epoch from database
    /// 2. Hash each transaction with Keccak256
    /// 3. Sort hashes lexicographically (same as root computation)
    /// 4. Build the Merkle tree in-memory
    /// 5. Generate the proof path from leaf to root
    /// 6. Return the proof and discard the tree
    ///
    /// # Proof Structure
    ///
    /// The returned `MerklePath` contains:
    /// - A sequence of sibling hashes needed to compute the root
    /// - No left/right position metadata (due to sorted tree structure)
    ///
    /// To verify the proof:
    /// 1. Start with the transaction hash (leaf)
    /// 2. For each sibling hash: sort current and sibling, then hash the concatenation
    /// 3. Compare the final computed hash with the root
    ///
    /// # Important: Transaction Ordering
    ///
    /// The `transaction_index` refers to the **original transaction order** in the epoch,
    /// not the sorted order. The method:
    /// 1. Retrieves the transaction at the original index
    /// 2. Sorts all transactions by hash
    /// 3. Generates the proof for the transaction in its sorted position
    ///
    /// This ensures the proof is valid against the sorted Merkle tree root.
    fn get_keccak256_proof(
        &self,
        block_number: u32,
        transaction_index: usize,
        txn_option: Option<&MdbxReadTransaction>,
    ) -> Option<MerklePath<Keccak256Hash>> {
        // Check that keccak256 proofs support is enabled
        if !self.keccak256_proofs {
            return None;
        }
        // Verify the block number is a macro block (election or checkpoint)
        if !Policy::is_macro_block_at(block_number) {
            return None;
        }

        let txn = txn_option.or_new(&self.db);

        // Determine epoch from block number
        let epoch_number = Policy::epoch_at(block_number);

        // Get the number of transactions up to this block (inclusive)
        let num_txs = self.num_epoch_transactions_before(block_number, Some(&txn));

        // Check if transaction_index is valid
        if transaction_index >= num_txs {
            return None;
        }

        // Retrieve historic transactions up to the block number from database.
        // Fetched once and reused below; scanning the whole epoch twice per request
        // is an unnecessary I/O amplification on this network/RPC-reachable path.
        let hist_txs = self.get_historic_txns(epoch_number, 0..num_txs as u32, Some(&txn));

        // Get the transaction at transaction_index before sorting
        let target_tx = hist_txs[transaction_index].clone();
        let target_tx = if target_tx.is_not_basic() {
            return None;
        } else {
            match target_tx.unwrap_basic() {
                nimiq_transaction::ExecutedTransaction::Ok(transaction) => transaction,
                nimiq_transaction::ExecutedTransaction::Err(_) => return None,
            }
        };

        // Reuse the already-fetched historic transactions instead of re-scanning the epoch.
        let txs: Vec<Transaction> = hist_txs
            .iter()
            .filter_map(|historic_tx| {
                if historic_tx.is_not_basic() {
                    None
                } else {
                    match historic_tx.unwrap_basic() {
                        nimiq_transaction::ExecutedTransaction::Ok(transaction) => {
                            Some(transaction)
                        }
                        nimiq_transaction::ExecutedTransaction::Err(_) => None,
                    }
                }
            })
            .cloned()
            .collect();

        // Hash each transaction with Keccak256 and create pairs of (hash, transaction)
        let mut tx_hash_pairs: Vec<(Keccak256Hash, Transaction)> =
            Vec::with_capacity(hist_txs.len());
        for tx in txs {
            let hash = tx.hash();
            tx_hash_pairs.push((hash, tx));
        }

        // Sort by hash to create a canonical Merkle tree structure
        tx_hash_pairs.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        // Extract sorted transactions
        let sorted_txs: Vec<Transaction> = tx_hash_pairs.iter().map(|(_, tx)| tx.clone()).collect();

        // Generate proof using sorted Merkle tree algorithm for OpenZeppelin compatibility
        let proof = MerklePath::new_sorted::<Keccak256Hasher, Transaction>(&sorted_txs, target_tx);

        Some(proof)
    }
}

#[cfg(test)]
mod tests {
    use nimiq_database::mdbx::MdbxDatabase;
    use nimiq_keys::Address;
    use nimiq_primitives::{coin::Coin, networks::NetworkId};
    use nimiq_test_log::test;
    use nimiq_transaction::{
        historic_transaction::{JailEvent, PenalizeEvent, RewardEvent},
        ExecutedTransaction, ForkLocator, Transaction as BlockchainTransaction,
    };

    use super::*;

    #[test]
    fn oversized_transactions_are_stored_separately() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);
        let block_number_1 = Policy::genesis_block_number() + 1;
        let block_number_2 = block_number_1 + 1;
        let epoch_number = Policy::epoch_at(block_number_1);

        // The largest entry that still fits into the dup table, the smallest one that doesn't,
        // and one that exceeds the dup table limit for any page size
        let block_1 = vec![
            create_transaction(block_number_1, 0),
            create_transaction_with_entry_size(block_number_1, 1, MAX_DUP_VALUE_SIZE),
            create_transaction_with_entry_size(block_number_1, 2, MAX_DUP_VALUE_SIZE + 1),
        ];
        let block_2 = vec![
            create_transaction_with_entry_size(block_number_2, 3, 40_000),
            create_transaction(block_number_2, 4),
        ];
        let all_txs = [block_1.clone(), block_2.clone()].concat();

        let mut txn = env.write_transaction();
        history_store
            .add_to_history(&mut txn, block_number_1, &block_1)
            .unwrap();
        let (root, _) = history_store
            .add_to_history(&mut txn, block_number_2, &block_2)
            .unwrap();

        // The history tree commits to the full transactions
        assert_eq!(Some(root), HistoryStore::_root_from_hist_txs(&all_txs));

        // Only the oversized transactions are replaced by a marker
        let stored: Vec<_> = ReadTransaction::dup_cursor(&txn, &history_store.hist_tx_table)
            .into_iter_dup_of(&epoch_number)
            .map(|(_, stored)| stored.value)
            .collect();
        assert_eq!(
            stored,
            vec![
                StoredHistoricTransaction::Inline(all_txs[0].clone()),
                StoredHistoricTransaction::Inline(all_txs[1].clone()),
                StoredHistoricTransaction::Oversized,
                StoredHistoricTransaction::Oversized,
                StoredHistoricTransaction::Inline(all_txs[4].clone()),
            ]
        );
        let num_oversized = |txn: &MdbxWriteTransaction| {
            ReadTransaction::cursor(txn, &history_store.oversized_tx_table)
                .into_iter_start()
                .count()
        };
        assert_eq!(num_oversized(&txn), 2);

        // All read paths return the full transactions
        assert_eq!(
            history_store.get_block_transactions(block_number_1, Some(&txn)),
            block_1
        );
        assert_eq!(
            history_store.get_block_transactions(block_number_2, Some(&txn)),
            block_2
        );
        assert_eq!(
            history_store.get_epoch_transactions(epoch_number, Some(&txn)),
            all_txs
        );
        assert_eq!(
            history_store.get_epoch_transactions_after(block_number_1, Some(&txn)),
            block_2
        );
        assert_eq!(
            history_store.get_historic_tx(epoch_number, 3, Some(&txn)),
            Some(all_txs[3].clone())
        );
        let chunk = history_store
            .prove_chunk(epoch_number, block_number_2, 10, 0, Some(&txn))
            .unwrap();
        assert_eq!(chunk.history, all_txs);

        // Reverting the last block removes its oversized transaction
        let (_, removed_size) = history_store
            .remove_partial_history(&mut txn, epoch_number, block_2.len())
            .unwrap();
        assert_eq!(
            removed_size,
            block_2
                .iter()
                .map(|hist_tx| hist_tx.serialized_size() as u64)
                .sum::<u64>()
        );
        assert_eq!(num_oversized(&txn), 1);
        assert_eq!(
            history_store.get_epoch_transactions(epoch_number, Some(&txn)),
            block_1
        );

        // Removing the epoch removes the remaining one
        history_store
            .remove_history(&mut txn, epoch_number)
            .unwrap();
        assert_eq!(num_oversized(&txn), 0);
        assert!(history_store
            .get_epoch_transactions(epoch_number, Some(&txn))
            .is_empty());
    }

    #[test]
    fn prove_num_leaves_works() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);

        let mut txn = env.write_transaction();
        let history_root_initial = history_store.get_history_tree_root(0, Some(&txn)).unwrap();

        let size_proof = history_store
            .prove_num_leaves(0, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root_initial));
        assert_eq!(size_proof.size(), 0);

        let size_proof = history_store
            .prove_num_leaves(100, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root_initial));
        assert_eq!(size_proof.size(), 0);

        // Create historic transactions.
        let ext_0 = create_transaction(3, 0);
        let ext_1 = create_transaction(4, 1);
        let ext_2 = create_transaction(5, 2);
        let ext_3 = create_transaction(8, 3);

        // Add first historic transaction to History Store.
        let (history_root0, _) = history_store.add_to_history(&mut txn, 3, &[ext_0]).unwrap();

        let size_proof = history_store
            .prove_num_leaves(0, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root_initial));
        assert_eq!(size_proof.size(), 0);

        let size_proof = history_store
            .prove_num_leaves(100, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root0));
        assert_eq!(size_proof.size(), 1);

        // Add remaining historic transaction to History Store.
        let (history_root1, _) = history_store.add_to_history(&mut txn, 4, &[ext_1]).unwrap();
        let (history_root2, _) = history_store.add_to_history(&mut txn, 5, &[ext_2]).unwrap();
        let (history_root3, _) = history_store.add_to_history(&mut txn, 8, &[ext_3]).unwrap();

        // Prove number of leaves.
        let size_proof = history_store
            .prove_num_leaves(2, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root_initial));
        assert_eq!(size_proof.size(), 0);

        let size_proof = history_store
            .prove_num_leaves(3, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root0));
        assert_eq!(size_proof.size(), 1);

        let size_proof = history_store
            .prove_num_leaves(4, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root1));
        assert_eq!(size_proof.size(), 2);

        let size_proof = history_store
            .prove_num_leaves(5, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root2));
        assert_eq!(size_proof.size(), 3);

        let size_proof = history_store
            .prove_num_leaves(8, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root3));
        assert_eq!(size_proof.size(), 4);

        let size_proof = history_store
            .prove_num_leaves(100, Some(&txn))
            .expect("Should be able to prove number of leaves");
        assert!(size_proof.verify(&history_root3));
        assert_eq!(size_proof.size(), 4);
    }

    #[test]
    fn prove_chunk_clamps_overflowing_chunk_indices() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);

        // Create historic transactions.
        let ext_0 = create_transaction(3, 0);
        let ext_1 = create_transaction(4, 1);
        let ext_2 = create_transaction(5, 2);
        let ext_3 = create_transaction(8, 3);
        let hist_txs = vec![ext_0, ext_1, ext_2, ext_3];

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        let (history_root, _) = history_store
            .add_to_history(&mut txn, 8, &hist_txs)
            .unwrap();

        let expected = history_store.prove_chunk(0, 8, 2, 2, Some(&txn));
        let overflow = history_store.prove_chunk(0, 8, 2, usize::MAX / 2 + 1, Some(&txn));

        assert_eq!(overflow.is_some(), expected.is_some());

        if let (Some(expected), Some(overflow)) = (expected, overflow) {
            assert!(expected.history.is_empty());
            assert!(overflow.history.is_empty());
            assert_eq!(
                overflow.verify(&history_root, 4),
                expected.verify(&history_root, 4)
            );
        }
    }

    #[test]
    fn length_at_works() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);

        // Create historic transactions.
        let ext_0 = create_transaction(1, 0);
        let ext_1 = create_transaction(3, 1);
        let ext_2 = create_transaction(7, 2);
        let ext_3 = create_transaction(8, 3);

        let hist_txs = vec![ext_0, ext_1, ext_2, ext_3];

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, 8, &hist_txs);

        // Verify method works.
        assert_eq!(history_store.length_at(0, Some(&txn)), None);
        assert_eq!(history_store.length_at(1, Some(&txn)), Some(1));
        assert_eq!(history_store.length_at(3, Some(&txn)), Some(2));
        assert_eq!(history_store.length_at(5, Some(&txn)), Some(2));
        assert_eq!(history_store.length_at(7, Some(&txn)), Some(3));
        assert_eq!(history_store.length_at(8, Some(&txn)), Some(4));
        assert_eq!(history_store.length_at(9, Some(&txn)), Some(4));
    }

    #[test]
    fn transaction_in_validity_window_matches_protocol_validity() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);

        let first_inclusion_block = Policy::genesis_block_number() + 1;
        let validity_start_height = first_inclusion_block + Policy::blocks_per_batch();
        let last_valid_block =
            validity_start_height + Policy::transaction_validity_window_blocks() - 1;

        // Create a transaction that is first accepted at the earliest possible block in its
        // validity range. This is the case that used to fall out of replay protection too early.
        let replay_tx =
            create_transaction_with_validity_start(first_inclusion_block, 0, validity_start_height);
        let raw_tx = match &replay_tx.data {
            HistoricTransactionData::Basic(tx) => tx.get_raw_transaction(),
            _ => unreachable!("test helper must create a basic transaction"),
        };

        assert!(raw_tx.is_valid_at(first_inclusion_block));
        assert!(raw_tx.is_valid_at(last_valid_block));
        assert!(!raw_tx.is_valid_at(last_valid_block + 1));

        // Add the transaction to the history store at its first valid block.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, first_inclusion_block, &[replay_tx.clone()]);

        assert!(history_store.tx_in_validity_window(&replay_tx.tx_hash(), Some(&txn)));

        let validity_store = history_store.validity_store.as_ref().unwrap();
        for block_number in first_inclusion_block + 1..=last_valid_block {
            validity_store.update_validity_store(&mut txn, block_number);
        }

        assert!(history_store.tx_in_validity_window(&replay_tx.tx_hash(), Some(&txn)));

        validity_store.update_validity_store(&mut txn, last_valid_block + 1);

        assert!(!history_store.tx_in_validity_window(&replay_tx.tx_hash(), Some(&txn)));
    }

    /// A reverted block's transactions must leave the validity store even when that block is the
    /// only one the store knows about — the situation right after genesis or a fresh sync. Left
    /// behind, the hashes make this node reject the canonical block that re-includes them, which
    /// every other node accepts.
    #[test]
    fn reverting_the_only_tracked_block_frees_its_transactions() {
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);

        let block_number = Policy::genesis_block_number() + 1;
        let hist_tx = create_transaction_with_validity_start(block_number, 0, block_number);

        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, block_number, std::slice::from_ref(&hist_tx));
        assert!(history_store.tx_in_validity_window(&hist_tx.tx_hash(), Some(&txn)));

        let validity_store = history_store.validity_store.as_ref().unwrap();
        assert_eq!(
            validity_store.first_bn(&txn),
            validity_store.last_bn(&txn),
            "the block must be the only one tracked for this test to mean anything"
        );

        validity_store.delete_block_transactions(&mut txn, block_number);

        assert!(
            !history_store.tx_in_validity_window(&hist_tx.tx_hash(), Some(&txn)),
            "a reverted transaction must be admissible again"
        );
    }

    #[test]
    fn get_root_from_hist_txs_works() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);

        // Create historic transactions.
        let hist_txs = gen_hist_txs();

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs[..3]);
        history_store.add_to_history(&mut txn, Policy::genesis_block_number() + 2, &hist_txs[3..]);

        // Verify method works.
        let real_root_0 =
            history_store.get_history_tree_root(Policy::genesis_block_number(), Some(&txn));
        let calc_root_0 = HistoryStore::_root_from_hist_txs(&hist_txs[..3]);

        assert_eq!(real_root_0, calc_root_0);

        let real_root_1 =
            history_store.get_history_tree_root(Policy::genesis_block_number() + 1, Some(&txn));
        let calc_root_1 = HistoryStore::_root_from_hist_txs(&hist_txs[3..]);

        assert_eq!(real_root_1, calc_root_1);
    }

    #[test]
    fn get_block_transactions_works() {
        let genesis_block_number = Policy::genesis_block_number();
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);

        // Create historic transactions.
        let hist_txs = gen_hist_txs();

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs[..3]);
        history_store.add_to_history(&mut txn, Policy::genesis_block_number() + 2, &hist_txs[3..]);

        // Verify method works. Note that the block transactions are returned in the same
        // order they were inserted.
        let query_0 = history_store.get_block_transactions(genesis_block_number, Some(&txn));

        assert!(!query_0[0].is_not_basic());
        assert_eq!(query_0[0].block_number, genesis_block_number);
        assert_eq!(
            query_0[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(0),
        );

        assert!(!query_0[1].is_not_basic());
        assert_eq!(query_0[1].block_number, genesis_block_number);
        assert_eq!(
            query_0[1].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(1),
        );

        assert!(query_0[2].is_not_basic());
        assert_eq!(query_0[2].block_number, genesis_block_number);
        assert_eq!(
            query_0[2].unwrap_reward().value,
            Coin::from_u64_unchecked(2),
        );

        let query_1 = history_store.get_block_transactions(1 + genesis_block_number, Some(&txn));

        assert!(!query_1[0].is_not_basic());
        assert_eq!(query_1[0].block_number, 1 + genesis_block_number);
        assert_eq!(
            query_1[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(3),
        );

        assert!(query_1[1].is_not_basic());
        assert_eq!(query_1[1].block_number, 1 + genesis_block_number);
        assert_eq!(
            query_1[1].unwrap_reward().value,
            Coin::from_u64_unchecked(4),
        );

        let query_2 = history_store.get_block_transactions(2 + genesis_block_number, Some(&txn));

        assert!(!query_2[0].is_not_basic());
        assert_eq!(query_2[0].block_number, 2 + genesis_block_number);
        assert_eq!(
            query_2[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(5),
        );

        assert!(!query_2[1].is_not_basic());
        assert_eq!(query_2[1].block_number, 2 + genesis_block_number);
        assert_eq!(
            query_2[1].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(6),
        );

        assert!(query_2[2].is_not_basic());
        assert_eq!(query_2[2].block_number, 2 + genesis_block_number);
        assert_eq!(
            query_2[2].unwrap_reward().value,
            Coin::from_u64_unchecked(7),
        );

        assert!(query_2[3].is_not_basic());
        assert_eq!(query_2[3], create_jail_inherent(query_2[3].block_number));

        assert!(query_2[4].is_not_basic());
        assert_eq!(
            query_2[4],
            create_penalize_inherent(query_2[4].block_number)
        );

        assert!(query_2[5].is_not_basic());
        assert_eq!(
            query_2[5],
            create_equivocation_inherent(query_2[5].block_number)
        );

        // Remove historic transactions from History Store.
        history_store.remove_partial_history(&mut txn, 0, 2);
        history_store.remove_partial_history(&mut txn, 1, 3);

        // Verify method works. Note that the block transactions are returned in the same
        // order they were inserted.
        let query_0 = history_store.get_block_transactions(genesis_block_number, Some(&txn));

        assert_eq!(query_0.len(), 1);
        assert!(!query_0[0].is_not_basic());
        assert_eq!(query_0[0].block_number, genesis_block_number);
        assert_eq!(
            query_0[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(0),
        );

        let query_1 = history_store.get_block_transactions(1 + genesis_block_number, Some(&txn));

        assert_eq!(query_1.len(), 2);
        assert!(!query_1[0].is_not_basic());
        assert_eq!(query_1[0].block_number, 1 + genesis_block_number);
        assert_eq!(
            query_1[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(3),
        );

        assert!(query_1[1].is_not_basic());
        assert_eq!(query_1[1].block_number, 1 + genesis_block_number);
        assert_eq!(
            query_1[1].unwrap_reward().value,
            Coin::from_u64_unchecked(4),
        );

        let query_2: Vec<HistoricTransaction> =
            history_store.get_block_transactions(2 + genesis_block_number, Some(&txn));

        assert_eq!(query_2.len(), 3);
        assert!(!query_2[0].is_not_basic());
        assert_eq!(query_2[0].block_number, 2 + genesis_block_number);
        assert_eq!(
            query_2[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(5),
        );

        assert!(!query_2[1].is_not_basic());
        assert_eq!(query_2[1].block_number, 2 + genesis_block_number);
        assert_eq!(
            query_2[1].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(6),
        );

        assert!(query_2[2].is_not_basic());
        assert_eq!(query_2[2].block_number, 2 + genesis_block_number);
        assert_eq!(
            query_2[2].unwrap_reward().value,
            Coin::from_u64_unchecked(7),
        );

        // Remove all historic transactions from the last epoch.
        history_store.remove_partial_history(&mut txn, 1, 3);
        let query_2: Vec<HistoricTransaction> =
            history_store.get_block_transactions(2 + genesis_block_number, Some(&txn));

        assert!(query_2.is_empty());
    }

    #[test]
    fn get_epoch_transactions_works() {
        let genesis_block_number = Policy::genesis_block_number();
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);

        // Create historic transactions.
        let hist_txs = gen_hist_txs();

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs[..3]);
        history_store.add_to_history(&mut txn, Policy::genesis_block_number() + 2, &hist_txs[3..]);

        // Verify method works.
        let query = history_store.get_epoch_transactions(0, Some(&txn));

        assert!(!query[0].is_not_basic());
        assert_eq!(query[0].block_number, genesis_block_number);
        assert_eq!(
            query[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(0)
        );

        assert!(!query[1].is_not_basic());
        assert_eq!(query[1].block_number, genesis_block_number);
        assert_eq!(
            query[1].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(1)
        );

        assert!(query[2].is_not_basic());
        assert_eq!(query[2].block_number, genesis_block_number);
        assert_eq!(query[2].unwrap_reward().value, Coin::from_u64_unchecked(2));

        let query = history_store.get_epoch_transactions(1, Some(&txn));

        assert!(!query[0].is_not_basic());
        assert_eq!(query[0].block_number, 1 + genesis_block_number);
        assert_eq!(
            query[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(3)
        );

        assert!(query[1].is_not_basic());
        assert_eq!(query[1].block_number, 1 + genesis_block_number);
        assert_eq!(query[1].unwrap_reward().value, Coin::from_u64_unchecked(4));

        assert!(!query[2].is_not_basic());
        assert_eq!(query[2].block_number, 2 + genesis_block_number);
        assert_eq!(
            query[2].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(5)
        );

        assert!(!query[3].is_not_basic());
        assert_eq!(query[3].block_number, 2 + genesis_block_number);
        assert_eq!(
            query[3].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(6)
        );

        assert!(query[4].is_not_basic());
        assert_eq!(query[4].block_number, 2 + genesis_block_number);
        assert_eq!(query[4].unwrap_reward().value, Coin::from_u64_unchecked(7));

        // Remove historic transactions to History Store.
        history_store.remove_partial_history(&mut txn, 1, 3);

        // Verify method works.
        let query = history_store.get_epoch_transactions(0, Some(&txn));

        assert!(!query[0].is_not_basic());
        assert_eq!(query[0].block_number, genesis_block_number);
        assert_eq!(
            query[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(0)
        );

        assert!(!query[1].is_not_basic());
        assert_eq!(query[1].block_number, genesis_block_number);
        assert_eq!(
            query[1].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(1)
        );

        assert!(query[2].is_not_basic());
        assert_eq!(query[2].block_number, genesis_block_number);
        assert_eq!(query[2].unwrap_reward().value, Coin::from_u64_unchecked(2));

        let query = history_store.get_epoch_transactions(1, Some(&txn));

        assert!(!query[0].is_not_basic());
        assert_eq!(query[0].block_number, 1 + genesis_block_number);
        assert_eq!(
            query[0].unwrap_basic().get_raw_transaction().value,
            Coin::from_u64_unchecked(3)
        );

        assert!(query[1].is_not_basic());
        assert_eq!(query[1].block_number, 1 + genesis_block_number);
        assert_eq!(query[1].unwrap_reward().value, Coin::from_u64_unchecked(4));
    }

    #[test]
    fn get_num_historic_transactions_works() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);

        // Create historic transactions.
        let hist_txs = gen_hist_txs();

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs[..3]);
        history_store.add_to_history(&mut txn, Policy::genesis_block_number() + 2, &hist_txs[3..]);

        // Verify method works.
        assert_eq!(history_store.num_epoch_transactions(0, Some(&txn)), 3);

        assert_eq!(history_store.num_epoch_transactions(1, Some(&txn)), 8);

        // Remove historic transactions to History Store.
        history_store.remove_partial_history(&mut txn, 1, 3);

        // Verify method works.
        assert_eq!(history_store.num_epoch_transactions(0, Some(&txn)), 3);

        assert_eq!(history_store.num_epoch_transactions(1, Some(&txn)), 5);
    }

    #[test]
    fn get_indexes_for_block_works() {
        let genesis_block_number = Policy::genesis_block_number();
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, false);
        let mut txn = env.write_transaction();

        for i in genesis_block_number..=(16 * Policy::blocks_per_batch() + genesis_block_number) {
            if Policy::is_macro_block_at(i) {
                let hist_txs = vec![
                    create_reward_inherent(i, 1),
                    create_reward_inherent(i, 2),
                    create_reward_inherent(i, 3),
                    create_reward_inherent(i, 4),
                ];

                history_store.add_to_history(&mut txn, i, &hist_txs);
            }
        }

        assert_eq!(
            history_store.get_indexes_for_block(genesis_block_number, Some(&txn)),
            (0, 4)
        );

        for i in 1..=16 {
            assert_eq!(
                history_store.get_indexes_for_block(32 * i + genesis_block_number, Some(&txn)),
                ((i - 1) % 4 * 4, ((i - 1) % 4 + 1) * 4)
            );
        }

        // Remove historic transactions from History Store.
        for i in (1..=16).rev() {
            history_store.remove_partial_history(
                &mut txn,
                Policy::epoch_at(i * Policy::blocks_per_batch() + genesis_block_number),
                4,
            );

            for j in 1..i {
                assert_eq!(
                    history_store.get_indexes_for_block(32 * j + genesis_block_number, Some(&txn)),
                    ((j - 1) % 4 * 4, ((j - 1) % 4 + 1) * 4)
                );
            }
        }
    }

    fn create_reward_inherent(block: u32, value: u64) -> HistoricTransaction {
        let reward_address =
            Address::from_user_friendly_address("NQ04 B79B R4FF 4NGU A9H0 2PT9 9ART 5A88 J73T")
                .unwrap();
        HistoricTransaction {
            network_id: NetworkId::UnitAlbatross,
            block_number: block,
            block_time: 0,
            data: HistoricTransactionData::Reward(RewardEvent {
                validator_address: reward_address.clone(),
                reward_address,
                value: Coin::from_u64_unchecked(value),
            }),
        }
    }

    fn create_jail_inherent(block: u32) -> HistoricTransaction {
        let jail_address =
            Address::from_user_friendly_address("NQ04 B79B R4FF 4NGU A9H0 2PT9 9ART 5A88 J73T")
                .unwrap();
        HistoricTransaction {
            network_id: NetworkId::UnitAlbatross,
            block_number: block,
            block_time: 0,
            data: HistoricTransactionData::Jail(JailEvent {
                validator_address: jail_address,
                slots: 1..3,
                offense_event_block: block,
                new_epoch_slot_range: None,
            }),
        }
    }

    fn create_penalize_inherent(block: u32) -> HistoricTransaction {
        let jail_address =
            Address::from_user_friendly_address("NQ04 B79B R4FF 4NGU A9H0 2PT9 9ART 5A88 J73T")
                .unwrap();
        HistoricTransaction {
            network_id: NetworkId::UnitAlbatross,
            block_number: block,
            block_time: 0,
            data: HistoricTransactionData::Penalize(PenalizeEvent {
                validator_address: jail_address,
                offense_event_block: block,
                slot: 0,
            }),
        }
    }

    fn create_equivocation_inherent(block: u32) -> HistoricTransaction {
        let address =
            Address::from_user_friendly_address("NQ04 B79B R4FF 4NGU A9H0 2PT9 9ART 5A88 J73T")
                .unwrap();
        HistoricTransaction {
            network_id: NetworkId::UnitAlbatross,
            block_number: block,
            block_time: 0,
            data: HistoricTransactionData::Equivocation(EquivocationEvent {
                locator: EquivocationLocator::Fork(ForkLocator {
                    validator_address: address,
                    block_number: block,
                }),
            }),
        }
    }

    fn create_transaction(block: u32, value: u64) -> HistoricTransaction {
        create_transaction_with_validity_start(block, value, 0)
    }

    fn create_transaction_with_validity_start(
        block: u32,
        value: u64,
        validity_start_height: u32,
    ) -> HistoricTransaction {
        HistoricTransaction {
            network_id: NetworkId::UnitAlbatross,
            block_number: block,
            block_time: 0,
            data: HistoricTransactionData::Basic(ExecutedTransaction::Ok(
                BlockchainTransaction::new_basic(
                    Address::from_user_friendly_address(
                        "NQ09 VF5Y 1PKV MRM4 5LE1 55KV P6R2 GXYJ XYQF",
                    )
                    .unwrap(),
                    Address::burn_address(),
                    Coin::from_u64_unchecked(value),
                    Coin::from_u64_unchecked(0),
                    validity_start_height,
                    NetworkId::UnitAlbatross,
                ),
            )),
        }
    }

    /// Creates a basic historic transaction whose entry in the historic transactions table (leaf
    /// index and transaction) takes exactly `entry_size` bytes, by padding its proof.
    fn create_transaction_with_entry_size(
        block: u32,
        value: u64,
        entry_size: usize,
    ) -> HistoricTransaction {
        let entry_size_of =
            |hist_tx: &HistoricTransaction| size_of::<u32>() + hist_tx.serialized_size();
        let unpadded_size = entry_size_of(&create_transaction(block, value));

        // The length prefix of the proof grows with it, so the padding can be a bit smaller than
        // the missing size
        (0..=entry_size - unpadded_size)
            .rev()
            .map(|proof_len| {
                let mut hist_tx = create_transaction(block, value);
                if let HistoricTransactionData::Basic(ExecutedTransaction::Ok(tx)) =
                    &mut hist_tx.data
                {
                    tx.proof = vec![0; proof_len];
                }
                hist_tx
            })
            .find(|hist_tx| entry_size_of(hist_tx) == entry_size)
            .expect("Entry size not reachable")
    }

    fn gen_hist_txs() -> Vec<HistoricTransaction> {
        let genesis_block_number = Policy::genesis_block_number();
        let ext_0 = create_transaction(genesis_block_number, 0);
        let ext_1 = create_transaction(genesis_block_number, 1);
        let ext_2 = create_reward_inherent(genesis_block_number, 2);

        let ext_3 = create_transaction(genesis_block_number + 1, 3);
        let ext_4 = create_reward_inherent(genesis_block_number + 1, 4);

        let ext_5 = create_transaction(genesis_block_number + 2, 5);
        let ext_6 = create_transaction(genesis_block_number + 2, 6);
        let ext_7 = create_reward_inherent(genesis_block_number + 2, 7);
        let ext_8 = create_jail_inherent(genesis_block_number + 2);
        let ext_9 = create_penalize_inherent(genesis_block_number + 2);
        let ext_10 = create_equivocation_inherent(genesis_block_number + 2);

        vec![
            ext_0, ext_1, ext_2, ext_3, ext_4, ext_5, ext_6, ext_7, ext_8, ext_9, ext_10,
        ]
    }

    #[test]
    fn keccak256_history_root_for_election_macro_blocks() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create historic transactions.
        let hist_txs = gen_hist_txs();

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs[..3]);
        history_store.add_to_history(&mut txn, Policy::genesis_block_number() + 2, &hist_txs[3..]);

        // Get the election block number for epoch 0
        let election_block = Policy::election_block_of(0).unwrap();

        // Verify we can get Keccak256 root for election macro block
        let keccak_root = history_store.get_keccak256_history_root(election_block, Some(&txn));
        assert!(
            keccak_root.is_some(),
            "Should return Keccak256 root for election macro block"
        );

        // Verify the root is deterministic (calling again returns same result)
        let keccak_root2 = history_store.get_keccak256_history_root(election_block, Some(&txn));
        assert_eq!(
            keccak_root, keccak_root2,
            "Keccak256 root should be deterministic"
        );
    }

    #[test]
    fn keccak256_history_root_for_checkpoint_macro_blocks() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create historic transactions.
        let hist_txs = gen_hist_txs();

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs[..3]);
        history_store.add_to_history(&mut txn, Policy::genesis_block_number() + 2, &hist_txs[3..]);

        // Get a checkpoint block number (first batch of epoch 0)
        let checkpoint_block = Policy::macro_block_of(1).unwrap();

        // Verify we can get Keccak256 root for checkpoint macro block
        let keccak_root = history_store.get_keccak256_history_root(checkpoint_block, Some(&txn));
        assert!(
            keccak_root.is_some(),
            "Should return Keccak256 root for checkpoint macro block"
        );
    }

    #[test]
    fn keccak256_history_root_returns_none_for_micro_blocks() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create historic transactions.
        let hist_txs = gen_hist_txs();

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs[..3]);

        // Try to get Keccak256 root for a micro block
        let micro_block = Policy::genesis_block_number() + 1;
        assert!(
            Policy::is_micro_block_at(micro_block),
            "Block should be a micro block"
        );

        let keccak_root = history_store.get_keccak256_history_root(micro_block, Some(&txn));
        assert!(keccak_root.is_none(), "Should return None for micro blocks");
    }

    #[test]
    fn keccak256_history_root_with_empty_history() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        let txn = env.write_transaction();

        // Get the election block number for epoch 0
        let election_block = Policy::election_block_of(0).unwrap();

        // Verify we get None for empty history
        let keccak_root = history_store.get_keccak256_history_root(election_block, Some(&txn));
        assert!(
            keccak_root.is_none(),
            "Should return None for empty history"
        );
    }

    #[test]
    fn keccak256_history_root_with_various_epoch_sizes() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        let mut txn = env.write_transaction();

        // Test with 1 transaction
        let hist_tx_1 = vec![create_transaction(Policy::genesis_block_number(), 0)];
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_tx_1);

        let election_block = Policy::election_block_of(0).unwrap();
        let root_1 = history_store.get_keccak256_history_root(election_block, Some(&txn));
        assert!(root_1.is_some(), "Should compute root for 1 transaction");

        // Test with 3 transactions (different epoch)
        let hist_tx_3 = vec![
            create_transaction(Policy::genesis_block_number() + 1, 1),
            create_transaction(Policy::genesis_block_number() + 1, 2),
            create_transaction(Policy::genesis_block_number() + 1, 3),
        ];
        history_store.add_to_history(&mut txn, Policy::genesis_block_number() + 1, &hist_tx_3);

        let election_block_1 = Policy::election_block_of(1).unwrap();
        let root_3 = history_store.get_keccak256_history_root(election_block_1, Some(&txn));
        assert!(root_3.is_some(), "Should compute root for 3 transactions");

        // Verify roots are different for different epochs
        assert_ne!(
            root_1, root_3,
            "Roots should differ for different transaction sets"
        );
    }

    #[test]
    fn keccak256_history_root_matches_manually_computed_values() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create a simple set of transactions
        let hist_txs = vec![
            create_transaction(Policy::genesis_block_number(), 0),
            create_transaction(Policy::genesis_block_number(), 1),
        ];

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs);

        // Manually compute the expected root with sorting
        let mut hashes: Vec<Keccak256Hash> = Vec::new();
        for hist_tx in &hist_txs {
            // Extract the Transaction from HistoricTransaction, matching what history store does
            // create_transaction always creates basic Ok transactions, so we can unwrap directly
            let tx = hist_tx.unwrap_basic().get_raw_transaction();
            let hash = tx.hash();
            log::info!(?hash);
            hashes.push(hash);
        }
        // Sort hashes to match the implementation
        hashes.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        let expected_root =
            nimiq_utils::merkle::compute_root_from_hashes_sorted::<Keccak256Hash>(&hashes);

        // Get the root from history store
        let genesis_epoch = Policy::epoch_at(Policy::genesis_block_number());
        let election_block = Policy::election_block_of(genesis_epoch).unwrap();
        let actual_root = history_store.get_keccak256_history_root(election_block, Some(&txn));

        let proof = history_store
            .get_keccak256_proof(election_block, 0, Some(&txn))
            .unwrap();

        log::info!(?proof, ?expected_root);

        assert_eq!(
            actual_root,
            Some(expected_root.into_owned()),
            "History store root should match manually computed root"
        );
    }

    #[test]
    fn keccak256_history_root_uses_sorted_hashes() {
        use nimiq_utils::merkle::compute_root_from_hashes;

        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create transactions
        let hist_txs = vec![
            create_transaction(Policy::genesis_block_number(), 0),
            create_transaction(Policy::genesis_block_number(), 1),
            create_transaction(Policy::genesis_block_number(), 2),
        ];

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs);

        // Compute root with unsorted hashes - extract Transaction objects like history store does
        let mut unsorted_hashes: Vec<Keccak256Hash> = Vec::new();
        for hist_tx in &hist_txs {
            // create_transaction always creates basic Ok transactions, so we can unwrap directly
            let tx = hist_tx.unwrap_basic().get_raw_transaction();
            unsorted_hashes.push(tx.hash());
        }
        let unsorted_root = compute_root_from_hashes::<Keccak256Hash>(&unsorted_hashes);

        // Compute root with sorted hashes using sorted algorithm
        let mut sorted_hashes = unsorted_hashes.clone();
        sorted_hashes.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        let sorted_root =
            nimiq_utils::merkle::compute_root_from_hashes_sorted::<Keccak256Hash>(&sorted_hashes);

        // Get the root from history store
        let genesis_epoch = Policy::epoch_at(Policy::genesis_block_number());
        let election_block = Policy::election_block_of(genesis_epoch).unwrap();
        let actual_root = history_store
            .get_keccak256_history_root(election_block, Some(&txn))
            .expect("Should have root");

        // Verify that sorted and unsorted roots are different (unless hashes happened to be sorted)
        if unsorted_hashes != sorted_hashes {
            assert_ne!(
                unsorted_root.as_ref(),
                sorted_root.as_ref(),
                "Sorted and unsorted roots should differ when hash order changes"
            );
        }

        // Verify that the history store uses sorted hashes
        assert_eq!(
            actual_root,
            sorted_root.into_owned(),
            "History store should use sorted hashes"
        );
    }

    #[test]
    fn keccak256_proof_generation_for_various_transaction_indices() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create historic transactions.
        let hist_txs = vec![
            create_transaction(Policy::genesis_block_number(), 0),
            create_transaction(Policy::genesis_block_number(), 1),
            create_transaction(Policy::genesis_block_number(), 2),
            create_transaction(Policy::genesis_block_number(), 3),
        ];

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs);

        let election_block = Policy::election_block_of(0).unwrap();

        // Test proof generation for each transaction index
        for i in 0..hist_txs.len() {
            let proof = history_store.get_keccak256_proof(election_block, i, Some(&txn));
            assert!(
                proof.is_some(),
                "Should generate proof for transaction index {}",
                i
            );
        }
    }

    #[test]
    fn keccak256_proof_verification_using_generated_proofs() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create historic transactions.
        let hist_txs = vec![
            create_transaction(Policy::genesis_block_number(), 0),
            create_transaction(Policy::genesis_block_number(), 1),
            create_transaction(Policy::genesis_block_number(), 2),
        ];

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs);

        let genesis_epoch = Policy::epoch_at(Policy::genesis_block_number());
        let election_block = Policy::election_block_of(genesis_epoch).unwrap();

        // Get the root
        let root = history_store
            .get_keccak256_history_root(election_block, Some(&txn))
            .expect("Should have root");

        // Test proof verification for each transaction
        for i in 0..hist_txs.len() {
            let proof = history_store
                .get_keccak256_proof(election_block, i, Some(&txn))
                .expect("Should generate proof");

            // Compute root from proof using the transaction with sorted verification
            // Extract the Transaction from HistoricTransaction like the history store does
            // create_transaction always creates basic Ok transactions, so we can unwrap directly
            let tx = hist_txs[i].unwrap_basic().get_raw_transaction();
            let computed_root = proof.compute_root_sorted(tx);

            assert_eq!(
                computed_root, root,
                "Proof verification should succeed for transaction index {}",
                i
            );
        }
    }

    #[test]
    fn keccak256_proof_with_different_epoch_sizes() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        let mut txn = env.write_transaction();

        // Test with 1 transaction
        let hist_tx_1 = vec![create_transaction(Policy::genesis_block_number(), 0)];
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_tx_1);

        let election_block = Policy::election_block_of(0).unwrap();
        let proof_1 = history_store.get_keccak256_proof(election_block, 0, Some(&txn));
        assert!(proof_1.is_some(), "Should generate proof for 1 transaction");

        // Test with 5 transactions (different epoch)
        let hist_tx_5 = vec![
            create_transaction(Policy::genesis_block_number() + 1, 1),
            create_transaction(Policy::genesis_block_number() + 1, 2),
            create_transaction(Policy::genesis_block_number() + 1, 3),
            create_transaction(Policy::genesis_block_number() + 1, 4),
            create_transaction(Policy::genesis_block_number() + 1, 5),
        ];
        history_store.add_to_history(&mut txn, Policy::genesis_block_number() + 1, &hist_tx_5);

        let election_block_1 = Policy::election_block_of(1).unwrap();
        for i in 0..5 {
            let proof = history_store.get_keccak256_proof(election_block_1, i, Some(&txn));
            assert!(
                proof.is_some(),
                "Should generate proof for transaction {} in epoch with 5 transactions",
                i
            );
        }
    }

    #[test]
    fn keccak256_proof_with_election_and_checkpoint_blocks() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create historic transactions for epoch 0.
        let hist_txs_epoch0 = vec![
            create_transaction(Policy::genesis_block_number(), 0),
            create_transaction(Policy::genesis_block_number(), 1),
        ];

        // Create historic transactions for epoch 1.
        let hist_txs_epoch1 = vec![
            create_transaction(Policy::genesis_block_number() + 1, 2),
            create_transaction(Policy::genesis_block_number() + 1, 3),
        ];

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs_epoch0);
        history_store.add_to_history(
            &mut txn,
            Policy::genesis_block_number() + 1,
            &hist_txs_epoch1,
        );

        // Test with election block for epoch 0
        let election_block = Policy::election_block_of(0).unwrap();
        let proof_election = history_store.get_keccak256_proof(election_block, 0, Some(&txn));
        assert!(
            proof_election.is_some(),
            "Should generate proof for election block"
        );

        // Test with checkpoint block (first batch of epoch 1)
        let checkpoint_block = Policy::macro_block_of(1).unwrap();
        assert!(
            Policy::is_macro_block_at(checkpoint_block),
            "Block should be a macro block"
        );
        assert!(
            !Policy::is_election_block_at(checkpoint_block),
            "Block should not be an election block"
        );
        let proof_checkpoint = history_store.get_keccak256_proof(checkpoint_block, 0, Some(&txn));
        assert!(
            proof_checkpoint.is_some(),
            "Should generate proof for checkpoint block"
        );
    }

    #[test]
    fn keccak256_proof_error_cases() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create historic transactions.
        let hist_txs = vec![
            create_transaction(Policy::genesis_block_number(), 0),
            create_transaction(Policy::genesis_block_number(), 1),
        ];

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs);

        let election_block = Policy::election_block_of(0).unwrap();

        // Test invalid index (too large)
        let proof_invalid = history_store.get_keccak256_proof(election_block, 10, Some(&txn));
        assert!(
            proof_invalid.is_none(),
            "Should return None for invalid transaction index"
        );

        // Test micro block
        let micro_block = Policy::genesis_block_number() + 1;
        assert!(
            Policy::is_micro_block_at(micro_block),
            "Block should be a micro block"
        );
        let proof_micro = history_store.get_keccak256_proof(micro_block, 0, Some(&txn));
        assert!(proof_micro.is_none(), "Should return None for micro blocks");

        // Test empty epoch
        let election_block_empty = Policy::election_block_of(1).unwrap();
        let proof_empty = history_store.get_keccak256_proof(election_block_empty, 0, Some(&txn));
        assert!(proof_empty.is_none(), "Should return None for empty epoch");
    }

    #[test]
    fn keccak256_proof_and_root_logging() {
        // Initialize History Store.
        let env = MdbxDatabase::new_volatile(Default::default()).unwrap();
        let history_store = HistoryStore::new(env.clone(), NetworkId::UnitAlbatross, true);

        // Create 2 historic transactions.
        let hist_txs = vec![
            create_transaction(Policy::genesis_block_number(), 0),
            create_transaction(Policy::genesis_block_number(), 1),
        ];

        // Add historic transactions to History Store.
        let mut txn = env.write_transaction();
        history_store.add_to_history(&mut txn, Policy::genesis_block_number(), &hist_txs);

        let genesis_epoch = Policy::epoch_at(Policy::genesis_block_number());
        let election_block = Policy::election_block_of(genesis_epoch).unwrap();

        // Get the history root
        let root = history_store
            .get_keccak256_history_root(election_block, Some(&txn))
            .expect("Should have root");

        log::debug!("=== Keccak256 Proof and Root Test ===");
        log::debug!("History root: {:?}", root);

        // Get proof and log details for each transaction
        for i in 0..hist_txs.len() {
            let proof = history_store
                .get_keccak256_proof(election_block, i, Some(&txn))
                .expect("Should generate proof");

            // Extract the Transaction from HistoricTransaction like the history store does
            // create_transaction always creates basic Ok transactions, so we can unwrap directly
            let tx = hist_txs[i].unwrap_basic().get_raw_transaction();

            // Get the keccak256 hash of the transaction
            let keccak_hash: Keccak256Hash = tx.hash();

            log::debug!("--- Transaction {} ---", i);
            log::debug!("  Keccak256 hash: {:?}", keccak_hash);
            log::debug!("  Proof: {:?}", proof);

            // Verify the proof works (using the transaction directly)
            let computed_root = proof.compute_root_sorted(tx);
            log::debug!("  Computed root: {:?}", computed_root);

            assert_eq!(
                computed_root, root,
                "Proof verification should succeed for transaction {}",
                i
            );
        }

        log::debug!("=== Test Complete ===");
    }
}
