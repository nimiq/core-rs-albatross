use nimiq_block::Block;
use nimiq_database::mdbx::MdbxReadTransaction;
use nimiq_hash::{Blake2bHash, Keccak256Hash};
use nimiq_primitives::policy::Policy;
use nimiq_transaction::{
    historic_transaction::{HistoricTransaction, HistoricTransactionData},
    ExecutedTransaction,
};
use nimiq_utils::merkle::MerklePath;
use thiserror::Error;

use crate::{
    interface::{HistoryIndexInterface, HistoryInterface},
    Blockchain,
};

/// A proof that a transaction is in the Keccak256 history tree at a macro block.
#[derive(Clone, Debug)]
pub struct Keccak256TransactionProof {
    /// The proven transaction, as stored in the history.
    pub historic_transaction: HistoricTransaction,
    /// The Keccak256 Merkle proof (sorted tree, OpenZeppelin-compatible).
    pub proof: MerklePath<Keccak256Hash>,
    /// The Keccak256 history root at the macro block, which the proof verifies against.
    pub root: Keccak256Hash,
    /// The macro block the proof is for, without its body.
    pub block: Block,
}

/// Why a Keccak256 history root or transaction proof could not be served.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum Keccak256ProofError {
    #[error("Keccak256 proofs are disabled on this node")]
    Disabled,
    #[error("Block {0} is not a macro block")]
    NotAMacroBlock(u32),
    #[error("Block {0} not found")]
    BlockNotFound(u32),
    #[error("The Keccak256 history tree at block {0} is empty")]
    EmptyTree(u32),
    #[error("Keccak256 transaction proofs need the history index")]
    NoHistoryIndex,
    #[error("Transaction {0} not found in the history")]
    TransactionNotFound(Blake2bHash),
    #[error("Transaction {0} is not in the Keccak256 history tree at block {1}")]
    NotInTreeAt(Blake2bHash, u32),
    #[error("Only successful basic transactions are in the Keccak256 history tree")]
    NotProvable,
    #[error("Couldn't build the Keccak256 proof")]
    ProofFailed,
}

impl Blockchain {
    /// Returns the Keccak256 history root at the given macro block of the main chain.
    pub fn get_keccak256_history_root(
        &self,
        block_number: u32,
    ) -> Result<Keccak256Hash, Keccak256ProofError> {
        let txn = self.read_transaction();
        self.keccak256_macro_block(block_number, &txn)?;
        self.history_store
            .get_keccak256_history_root(block_number, Some(&txn))
            .ok_or(Keccak256ProofError::EmptyTree(block_number))
    }

    /// Proves that the transaction with the given hash is in the Keccak256 history tree at the
    /// given macro block of the main chain.
    ///
    /// The tree at a macro block holds the successful basic transactions of the block's epoch up
    /// to the block. A transaction of another epoch or after the block, a failed transaction and
    /// an inherent are refused, and the proof is checked against the root before it is returned.
    ///
    /// The RPC method and the network request both serve proofs through this function, because
    /// `HistoryInterface::get_keccak256_proof` proves whatever transaction sits at a leaf index
    /// in the block's epoch, whichever epoch the index came from.
    pub fn get_keccak256_transaction_proof(
        &self,
        tx_hash: &Blake2bHash,
        block_number: u32,
    ) -> Result<Keccak256TransactionProof, Keccak256ProofError> {
        let txn = self.read_transaction();
        let block = self.keccak256_macro_block(block_number, &txn)?;
        let history_index = self
            .history_store
            .history_index()
            .ok_or(Keccak256ProofError::NoHistoryIndex)?;

        let not_found = || Keccak256ProofError::TransactionNotFound(tx_hash.clone());
        let leaf = history_index
            .get_leaf_index_by_tx_hash(tx_hash, Some(&txn))
            .ok_or_else(not_found)?;
        let historic_transaction = history_index
            .get_hist_tx_by_hash(tx_hash, Some(&txn))
            .ok_or_else(not_found)?;

        if leaf.epoch_number != Policy::epoch_at(block_number)
            || historic_transaction.block_number > block_number
        {
            return Err(Keccak256ProofError::NotInTreeAt(
                tx_hash.clone(),
                block_number,
            ));
        }
        let HistoricTransactionData::Basic(ExecutedTransaction::Ok(transaction)) =
            &historic_transaction.data
        else {
            return Err(Keccak256ProofError::NotProvable);
        };

        let proof = self
            .history_store
            .get_keccak256_proof(block_number, leaf.index as usize, Some(&txn))
            .ok_or(Keccak256ProofError::ProofFailed)?;
        let root = self
            .history_store
            .get_keccak256_history_root(block_number, Some(&txn))
            .ok_or(Keccak256ProofError::ProofFailed)?;
        if proof.compute_root_sorted(transaction) != root {
            return Err(Keccak256ProofError::ProofFailed);
        }

        Ok(Keccak256TransactionProof {
            historic_transaction,
            proof,
            root,
            block,
        })
    }

    /// The macro block of the main chain at `block_number`, if this node serves Keccak256 roots
    /// and proofs. A macro block past the head is refused: the history store would otherwise
    /// answer with the tree of the epoch so far.
    fn keccak256_macro_block(
        &self,
        block_number: u32,
        txn: &MdbxReadTransaction,
    ) -> Result<Block, Keccak256ProofError> {
        if !self.config.keccak256_proofs {
            return Err(Keccak256ProofError::Disabled);
        }
        if !Policy::is_macro_block_at(block_number) {
            return Err(Keccak256ProofError::NotAMacroBlock(block_number));
        }
        self.get_block_at(block_number, false, Some(txn))
            .map_err(|_| Keccak256ProofError::BlockNotFound(block_number))
    }
}
