//! Contains implementations of request handlers for consensus-related message types.
//!
//! Each handler defines how to respond to a specific request (e.g., block, head, macro chain,
//! missing blocks, history chunk) by interacting with the local blockchain state.
//! These handlers are registered to process incoming network requests during consensus and syncing operations.

#[cfg(feature = "full")]
use std::convert::TryFrom;
#[cfg(feature = "full")]
use std::sync::Arc;
use std::{cmp, collections::HashSet};

use nimiq_block::Block;
#[cfg(feature = "full")]
use nimiq_block::BlockInclusionProof;
#[cfg(feature = "full")]
use nimiq_blockchain::interface::{HistoryIndexInterface, HistoryInterface};
#[cfg(feature = "full")]
use nimiq_blockchain::{Blockchain, CHUNK_SIZE};
#[cfg(feature = "full")]
use nimiq_blockchain_interface::BlockchainError;
use nimiq_blockchain_interface::{AbstractBlockchain, Direction};
use nimiq_blockchain_proxy::BlockchainProxy;
use nimiq_network_interface::{network::Network, request::Handle};
use nimiq_primitives::policy::Policy;
#[cfg(feature = "full")]
use nimiq_primitives::trie::error::IncompleteTrie;
#[cfg(feature = "full")]
use parking_lot::RwLock;

use crate::messages::*;
#[cfg(feature = "full")]
use crate::sync::live::{
    diff_queue::{RequestTrieDiff, ResponseTrieDiff},
    state_queue::{Chunk, RequestChunk, ResponseChunk},
};

impl RequestMacroChain {
    const MAX_LOCATORS: usize = 100;
    const MAX_EPOCHS: u32 = 255;
}
impl<N: Network> Handle<N, BlockchainProxy> for RequestMacroChain {
    fn handle(
        &self,
        _peer_id: N::PeerId,
        blockchain: &BlockchainProxy,
    ) -> Result<MacroChain, MacroChainError> {
        // Validate request.
        if self.locators.len() > Self::MAX_LOCATORS {
            return Err(MacroChainError::TooManyLocators);
        }

        // A peer has the macro chain. Check all block locator hashes in the given order and pick
        // the first hash that is found on our main chain, ignore the rest.
        let blockchain = blockchain.read();
        let mut start_block_hash = None;
        for locator in self.locators.iter() {
            let chain_info = blockchain.get_chain_info(locator, false);
            if let Ok(chain_info) = chain_info
                && chain_info.on_main_chain
            {
                // Validate that the locator is a macro block before using it.
                // This prevents panics when get_macro_blocks() is called with a micro block hash.
                if let Ok(block) = blockchain.get_block(locator, false)
                    && block.is_macro()
                {
                    // We found a macro block on the main chain, use it.
                    start_block_hash = Some(locator.clone());
                    break;
                }
                // Skip micro blocks and continue searching for a macro block.
            }
        }
        let Some(start_block_hash) = start_block_hash else {
            return Err(MacroChainError::UnknownLocators);
        };
        // Get up to `self.max_blocks` macro blocks from our chain starting at `start_block_hash`.
        // TODO We don't need the actual macro block headers here, the hash of each block would suffice.
        let election_blocks = blockchain
            .get_macro_blocks(
                &start_block_hash,
                u32::min(self.max_epochs as u32, Self::MAX_EPOCHS),
                false,
                Direction::Forward,
                true,
            )
            .unwrap(); // Safe: We validated that start_block_hash is a macro block on our chain.
        let epochs: Vec<_> = election_blocks.iter().map(|block| block.hash()).collect();

        // Add latest checkpoint block if all of the following conditions are met:
        // * the latest macro block is a checkpoint block.
        // * the latest macro block is not the locator given by the requester.
        // * the requester has caught up, i.e. it already knows the most recent epoch (epochs.is_empty())
        //   or we are returning the most recent epoch as part of this response.
        let checkpoint_block = blockchain.macro_head();
        let checkpoint_hash = blockchain.macro_head_hash();
        let caught_up = epochs.is_empty()
            || *epochs.last().unwrap() == checkpoint_block.header.parent_election_hash;
        let checkpoint = if !checkpoint_block.is_election()
            && checkpoint_hash != start_block_hash
            && caught_up
        {
            Some(Checkpoint {
                block_number: checkpoint_block.block_number(),
                hash: checkpoint_hash,
            })
        } else {
            None
        };

        Ok(MacroChain { epochs, checkpoint })
    }
}

#[cfg(feature = "full")]
impl<N: Network> Handle<N, Arc<RwLock<Blockchain>>> for RequestBatchSet {
    fn handle(
        &self,
        _peer_id: N::PeerId,
        blockchain: &Arc<RwLock<Blockchain>>,
    ) -> Result<BatchSetInfo, BatchSetError> {
        let blockchain = blockchain.read();

        // Fetch the block corresponding to the given hash and ensure it is a macro block.
        // Return an error if it is a micro block or the hash is not found.
        let block = match blockchain.get_block(&self.hash, true, None) {
            Ok(Block::Macro(block)) => block,
            Ok(Block::Micro(_)) => return Err(BatchSetError::MicroBlockGiven),
            Err(_) => return Err(BatchSetError::TargetHashNotFound),
        };

        let prove_history_len =
            |batch_set_hash: &Blake2bHash, block_number: u32| -> Result<_, BatchSetError> {
                blockchain
                    .history_store
                    .prove_num_leaves(block_number, None)
                    .map_err(|error| {
                        log::error!(
                            error = ?error,
                            requested_hash = %self.hash,
                            batch_set_hash = %batch_set_hash,
                            block_number,
                            "Failed to prove history size for batch set request"
                        );
                        BatchSetError::CouldntProduceHistorySizeProof
                    })
            };

        // Try to get the epoch chunk hashes following the given macro block.
        // For each hash, fetch the macro block and its history length, and build a batch set.
        // If there are no chunks, create a single batch set with the provided block.
        let batch_sets = if let Ok(macro_hashes) = blockchain
            .chain_store
            .get_epoch_chunks(block.block_number(), None)
        {
            // Build a list of batch sets for the given macro blocks.
            // For each macro block in the current epoch, retrieve the full block and its associated history length.
            // These are bundled into `BatchSet` items and collected into a vector.
            let mut batch_sets = vec![];
            for macro_hash in macro_hashes {
                let macro_block = blockchain
                    .get_block(&macro_hash, true, None)
                    .expect("Macro block must exist since it can't be pruned");

                let history_len = prove_history_len(&macro_hash, macro_block.block_number())?;

                let batch_set = BatchSet {
                    macro_block: macro_block.unwrap_macro(),
                    history_len,
                };
                batch_sets.push(batch_set);
            }
            batch_sets
        } else {
            // If there are no epoch chunks, create a single batch set from the given macro block.
            let history_len = prove_history_len(&self.hash, block.block_number())?;

            let batch_set = BatchSet {
                macro_block: block.clone(),
                history_len,
            };
            vec![batch_set]
        };

        // FIXME Don't send the same macro block twice.
        let election_macro_block = if block.is_election() {
            Some(block)
        } else {
            None
        };

        Ok(BatchSetInfo {
            election_macro_block,
            batch_sets,
        })
    }
}

#[cfg(feature = "full")]
impl<N: Network> Handle<N, Arc<RwLock<Blockchain>>> for RequestHistoryChunk {
    fn handle(
        &self,
        _peer_id: N::PeerId,
        blockchain: &Arc<RwLock<Blockchain>>,
    ) -> Result<HistoryChunk, HistoryChunkError> {
        let Ok(chunk_index) = usize::try_from(self.chunk_index) else {
            return Err(HistoryChunkError::CouldntProduceProof);
        };

        // Attempt to retrieve a proof for the requested history chunk.
        if let Some(chunk) = blockchain.read().history_store.prove_chunk(
            self.epoch_number,
            self.block_number,
            CHUNK_SIZE,
            chunk_index,
            None,
        ) {
            // Return the chunk if the proof was successfully generated.
            Ok(HistoryChunk { chunk })
        } else {
            // Return an error if the proof could not be produced.
            Err(HistoryChunkError::CouldntProduceProof)
        }
    }
}

impl<N: Network> Handle<N, BlockchainProxy> for RequestBlock {
    fn handle(
        &self,
        _peer_id: N::PeerId,
        blockchain: &BlockchainProxy,
    ) -> Result<Block, BlockError> {
        // Attempt to retrieve the requested block from the blockchain.
        // The block body is included if `include_body` is true.
        // If the block is not found, return an error.
        blockchain
            .read()
            .get_block(&self.hash, self.include_body)
            .map_err(|_| BlockError::TargetHashNotFound)
    }
}

impl<N: Network> Handle<N, BlockchainProxy> for RequestMissingBlocks {
    fn handle(
        &self,
        peer_id: N::PeerId,
        blockchain: &BlockchainProxy,
    ) -> Result<ResponseBlocks, ResponseBlocksError> {
        // Validate request.
        if self.locators.len() > Self::MAX_LOCATORS {
            return Err(ResponseBlocksError::TooManyLocators);
        }

        match self.direction {
            Direction::Forward => self.handle_forward::<N>(peer_id, blockchain),
            Direction::Backward => self.handle_backward::<N>(peer_id, blockchain),
        }
    }
}
impl RequestMissingBlocks {
    const MAX_LOCATORS: usize = 100;

    fn handle_backward<N: Network>(
        &self,
        _request_id: N::PeerId,
        blockchain: &BlockchainProxy,
    ) -> Result<ResponseBlocks, ResponseBlocksError> {
        // TODO We might want to do a sanity check on the locator hashes and reject the request if
        //  they they don't match up with the given target hash.

        // Build a HashSet from the given locator hashes.
        let locators = HashSet::<Blake2bHash>::from_iter(self.locators.iter().cloned());

        // Walk the chain backwards from the target block until we find one of the locators or
        // encounter a macro block. Return all blocks between the locator block (exclusive) and the
        // target block (inclusive). If we stopped at a macro block instead of a locator, the macro
        // block is included in the result.
        let mut blocks = Vec::new();
        let mut block_hash = self.target_hash.clone();

        // Take a blockchain read lock.
        let blockchain = blockchain.read();

        while !locators.contains(&block_hash) {
            let block = blockchain.get_block(&block_hash, self.include_body);
            if let Ok(block) = block {
                let is_macro = block.is_macro();

                block_hash = block.parent_hash().clone();
                blocks.push(block);

                if is_macro {
                    break;
                }
            } else {
                // This can only happen if the target hash is unknown or after the chain was pruned.
                debug!(
                    blocks_found = blocks.len(),
                    unknown_block_hash = %block_hash,
                    "ResponseBlocks - unknown target block/predecessor",
                );
                return Err(ResponseBlocksError::TargetHashNotFound);
            }
        }

        // Blocks are returned in ascending (forward) order.
        blocks.reverse();

        Ok(ResponseBlocks { blocks })
    }

    fn handle_forward<N: Network>(
        &self,
        _peer_id: N::PeerId,
        blockchain: &BlockchainProxy,
    ) -> Result<ResponseBlocks, ResponseBlocksError> {
        let blockchain = blockchain.read();

        // Check that we know the target hash and that it is located on our main chain.
        let target_block = match blockchain.get_chain_info(&self.target_hash, false) {
            Ok(target_block) => {
                if !target_block.on_main_chain {
                    debug!(
                        target_hash = %self.target_hash,
                        "ResponseBlocks - target block not on main chain",
                    );
                    return Err(ResponseBlocksError::TargetBlockNotOnMainChain);
                }
                target_block
            }
            Err(error) => {
                debug!(
                    %error,
                    target_hash = %self.target_hash,
                    "ResponseBlocks - target hash not found",
                );
                return Err(ResponseBlocksError::TargetHashNotFound);
            }
        };

        // Find the first locator that is on our main chain.
        // The locators are ordered from newest to oldest block.
        let mut start_hash = None;
        let mut start_block_number = None;
        for locator in self.locators.iter() {
            if let Ok(chain_info) = blockchain.get_chain_info(locator, false)
                && chain_info.on_main_chain
            {
                start_hash = Some(locator.clone());
                start_block_number = Some(chain_info.head.block_number());
                break;
            }
        }

        // If there is no match, reject the request.
        if start_hash.is_none() {
            debug!("ResponseBlocks - unknown locators",);
            return Err(ResponseBlocksError::UnknownLocators);
        }
        let start_block_number = start_block_number.unwrap();
        let start_hash = start_hash.unwrap();

        // Get at most one batch of blocks from there.
        let next_macro_block = Policy::macro_block_after(start_block_number);
        let num_blocks = cmp::min(
            next_macro_block - start_block_number,
            target_block
                .head
                .block_number()
                .saturating_sub(start_block_number),
        );

        // If the number of blocks to return is 0, we return early.
        if num_blocks == 0 {
            return Ok(ResponseBlocks { blocks: vec![] });
        }

        // Fetch the requested blocks from the chain.
        let blocks = match blockchain.get_blocks(
            &start_hash,
            num_blocks,
            self.include_body,
            Direction::Forward,
        ) {
            Ok(blocks) => blocks,
            Err(error) => {
                debug!(
                    %error,
                    start_hash = %start_hash,
                    num_blocks,
                    "ResponseBlocks - Failed to get blocks",
                );
                return Err(ResponseBlocksError::FailedToGetBlocks);
            }
        };

        Ok(ResponseBlocks { blocks })
    }
}

impl<N: Network> Handle<N, BlockchainProxy> for RequestHead {
    fn handle(&self, _peer_id: N::PeerId, blockchain: &BlockchainProxy) -> ResponseHead {
        let blockchain = blockchain.read();
        // Read blockchain state and return the current head information
        ResponseHead {
            block_number: blockchain.block_number(),
            block_hash: blockchain.head_hash(),
            macro_hash: blockchain.macro_head_hash(),
            election_hash: blockchain.election_head_hash(),
        }
    }
}

/// The most a state chunk response takes, half the smallest response size a peer must accept.
#[cfg(feature = "full")]
const MAX_CHUNK_BYTES: usize = nimiq_network_interface::network::MIN_SUPPORTED_RESP_SIZE / 2;

#[cfg(feature = "full")]
impl<N: Network> Handle<N, Arc<RwLock<Blockchain>>> for RequestChunk {
    fn handle(&self, _peer_id: N::PeerId, blockchain: &Arc<RwLock<Blockchain>>) -> ResponseChunk {
        let blockchain_rg = blockchain.read();

        // Check if our state is complete.
        let txn = blockchain_rg.read_transaction();
        if !blockchain_rg.state.accounts.is_complete(Some(&txn)) {
            return ResponseChunk::IncompleteState;
        }

        // Request a chunk of the accounts state starting at the specified key, up to the
        // defined limit (bounded by the protocol maximum), and with fewer items if they would
        // not fit a response. Requesters accept a shorter chunk.
        let chunk = blockchain_rg.state.accounts.get_chunk_within(
            self.start_key.clone(),
            cmp::min(self.limit, Policy::state_chunks_max_size()) as usize,
            MAX_CHUNK_BYTES,
            Some(&txn),
        );
        ResponseChunk::Chunk(Chunk {
            block_number: blockchain_rg.block_number(),
            block_hash: blockchain_rg.head_hash(),
            chunk,
        })
    }
}

#[cfg(feature = "full")]
impl<N: Network> Handle<N, Arc<RwLock<Blockchain>>> for RequestTrieDiff {
    fn handle(&self, _peer_id: N::PeerId, context: &Arc<RwLock<Blockchain>>) -> ResponseTrieDiff {
        // TODO return the requested range only
        let blockchain = context.read();
        let txn = blockchain.read_transaction();
        match blockchain
            .chain_store
            .get_accounts_diff(&self.block_hash, Some(&txn))
        {
            Ok(diff) => ResponseTrieDiff::PartialDiff(diff),
            Err(BlockchainError::BlockNotFound(..)) => ResponseTrieDiff::UnknownBlockHash,
            Err(BlockchainError::AccountsDiffNotFound) => ResponseTrieDiff::IncompleteState,
            Err(e) => {
                error!("unexpected error while querying accounts diff: {}", e);
                ResponseTrieDiff::IncompleteState
            }
        }
    }
}

impl RequestTransactionsProof {
    const MAX_TRANSACTIONS: usize = 255;

    #[cfg(feature = "full")]
    /// Proves inclusion of transactions for a specific block number.
    fn prove_txns_with_block_number(
        blockchain: &Arc<RwLock<Blockchain>>,
        transactions: &[Blake2bHash],
        block_number: u32,
    ) -> Result<ResponseTransactionsProof, ResponseTransactionProofError> {
        let blockchain = blockchain.read();
        let Some(history_index) = blockchain.history_store.history_index() else {
            log::info!("Cannot create transaction proof without history index");
            return Err(ResponseTransactionProofError::Other);
        };
        let hashes: Vec<&Blake2bHash> = transactions.iter().collect();

        // There are three possible scenarios for creating a transaction inclusion proof:
        // A- The block number is located in a finalized epoch:
        //    We use the epoch's finalization block (election block)
        // B- The block number is located in an incomplete epoch with an already finalized checkpoint block
        //    We use the batch's checkpoint block, with the current transaction count to construct the proof
        // C- The block number is located in the current batch:
        //    We use the current transaction count to construct the proof

        let mut verifier_state = None;
        let election_head = blockchain.election_head().block_number();
        let macro_head = blockchain.macro_head().block_number();
        let current_head = blockchain.head().block_number();

        // We cannot prove transactions from the future
        if block_number > current_head {
            log::info!(
                current_head,
                requested_block_number = block_number,
                "Requested txn proof from the future",
            );
            return Err(ResponseTransactionProofError::RequestedTxnProofFromFuture(
                block_number,
                current_head,
            ));
        }

        let proving_block_number = if Policy::is_election_block_at(block_number) {
            // If we were provided the block number of an election block it has to be already finalized
            log::info!(
                election_block_number = block_number,
                len = hashes.len(),
                "Requested txn proof from finalized epoch",
            );
            block_number
        } else if Policy::is_macro_block_at(block_number) {
            log::info!(
                checkpoint_block_number = block_number,
                len = hashes.len(),
                "Requested txn proof from finalized checkpoint block",
            );
            // If we were provided a block number corresponding to a checkpoint block, it needs to correspond to the current epoch
            // Otherwise, the requester should use the latest epoch number.
            if block_number < election_head {
                log::info!(
                block_number,
                "Requested txn proof that corresponds to a finalized epoch, should use the election block instead",
            );
                return Err(
                    ResponseTransactionProofError::RequestedTxnProofFromFinalizedEpoch(
                        block_number,
                    ),
                );
            }
            block_number
        } else {
            log::info!(
                block_number = block_number,
                len = hashes.len(),
                "Requested txn proof from current batch",
            );
            // If we were provided a block number corresponding to a micro block,
            // it needs to correspond to at least the previous batch (we allow the
            // previous batch also, to not fail when the client is a few blocks behind
            // and we are already at or over a macro block).
            // If the requested block is older than the previous batch, the requester
            // should use the latest checkpoint block number instead.
            if block_number < macro_head - Policy::blocks_per_batch() {
                log::info!(
                block_number,
                "Requested txn proof from finalized batch, should use a checkpoint block instead",
            );
                return Err(
                    ResponseTransactionProofError::RequestedTxnProofFromFinalizedBatch(
                        block_number,
                    ),
                );
            }
            block_number
        };

        let block = blockchain
            .chain_store
            .get_block_at(proving_block_number, false, None)
            .ok();

        let block = if let Some(block) = block {
            // We have some extra work in the current epoch, if the block we are proving is not our current head
            if block.block_number() > election_head && block.block_number() < current_head {
                let chain_info = blockchain.get_chain_info(&block.hash(), false, None);
                let history_tree_len = chain_info.unwrap().history_tree_len;
                verifier_state = Some(history_tree_len as usize);
            }
            block
        } else {
            log::info!("Could not find the desired block to create the txn proof");
            return Err(ResponseTransactionProofError::BlockNotFound(
                proving_block_number,
            ));
        };

        let proof = match history_index.prove(
            Policy::epoch_at(proving_block_number),
            hashes,
            verifier_state,
            None,
        ) {
            Some(proof) => proof,
            None => {
                log::info!("Could not generate the txn inclusion proof");
                return Err(ResponseTransactionProofError::CouldntProveInclusion);
            }
        };

        Ok(ResponseTransactionsProof { proof, block })
    }

    #[cfg(feature = "full")]
    /// Attempts to prove inclusion of a single transaction by hash.
    fn prove_transaction(
        blockchain: &Arc<RwLock<Blockchain>>,
        transaction: &Blake2bHash,
    ) -> Result<ResponseTransactionsProof, ResponseTransactionProofError> {
        let blockchain = blockchain.read();
        let Some(history_index) = blockchain.history_store.history_index() else {
            log::info!("Cannot create transaction proof without history index");
            return Err(ResponseTransactionProofError::Other);
        };

        let mut verifier_state = None;
        let election_head = blockchain.election_head().block_number();
        let macro_head = blockchain.macro_head().block_number();
        let current_head = blockchain.head().block_number();

        // Get the historic transaction from the history store
        let historic_transaction = history_index.get_hist_tx_by_hash(transaction, None);

        if let Some(hist_txn) = historic_transaction {
            let block_number = hist_txn.block_number;

            let proving_block_number = if block_number <= election_head {
                // If the txn is in a finalized epoch, we use the election block of that epoch
                Policy::election_block_after(block_number)
            } else if block_number <= macro_head {
                // If the txn is in a finalized batch in the current epoch, we use the last checkpoint block
                macro_head
            } else {
                // If the txn is in the current batch, we use the transaction's block
                hist_txn.block_number
            };

            let block = if let Ok(block) =
                blockchain
                    .chain_store
                    .get_block_at(proving_block_number, false, None)
            {
                block
            } else {
                return Err(ResponseTransactionProofError::BlockNotFound(
                    proving_block_number,
                ));
            };

            // We have some extra work in the current epoch, if the block we are proving is not our current head
            if proving_block_number > election_head && proving_block_number < current_head {
                let chain_info = blockchain.get_chain_info(&block.hash(), false, None);
                let history_tree_len = chain_info.unwrap().history_tree_len;
                verifier_state = Some(history_tree_len as usize);
            }

            // Prove the transaction
            let proof = match history_index.prove(
                Policy::epoch_at(proving_block_number),
                vec![transaction],
                verifier_state,
                None,
            ) {
                Some(proof) => proof,
                None => {
                    log::info!("Could not generate the txn inclusion proof");
                    return Err(ResponseTransactionProofError::CouldntProveInclusion);
                }
            };

            Ok(ResponseTransactionsProof { proof, block })
        } else {
            // If we couldn't find the transaction in our history store, then we cannot prove it.
            Err(ResponseTransactionProofError::TransactionNotFound)
        }
    }
}

#[cfg(feature = "full")]
impl<N: Network> Handle<N, Arc<RwLock<Blockchain>>> for RequestTransactionsProof {
    fn handle(
        &self,
        _peer_id: N::PeerId,
        blockchain: &Arc<RwLock<Blockchain>>,
    ) -> Result<ResponseTransactionsProof, ResponseTransactionProofError> {
        // Validate request.
        if self.hashes.len() > Self::MAX_TRANSACTIONS {
            // Reject request that exceed the tx limit
            return Err(ResponseTransactionProofError::TooManyTransactionsProvided);
        }

        if self.hashes.is_empty() {
            // If we are not given a list of transactions then there is nothing to do
            return Err(ResponseTransactionProofError::NoTransactionsProvided);
        }

        // Handle the different cases: if we are provided a block number (to generate the proof) or not
        if let Some(block_number) = self.block_number {
            Self::prove_txns_with_block_number(blockchain, &self.hashes, block_number)
        } else {
            Self::prove_transaction(blockchain, &self.hashes[0])
        }
    }
}

#[cfg(feature = "full")]
impl<N: Network> Handle<N, Arc<RwLock<Blockchain>>> for RequestKeccak256TransactionProof {
    fn handle(
        &self,
        _peer_id: N::PeerId,
        blockchain: &Arc<RwLock<Blockchain>>,
    ) -> Result<ResponseKeccak256TransactionProof, ResponseKeccak256TransactionProofError> {
        // Keccak256 proof generation requires a macro block context.
        if !Policy::is_macro_block_at(self.block_number) {
            return Err(ResponseKeccak256TransactionProofError::NotAMacroBlock(
                self.block_number,
            ));
        }

        let blockchain = blockchain.read();

        // Keccak256 proof generation requires the history index (to map tx hash -> leaf index).
        let history_index = blockchain
            .history_store
            .history_index()
            .ok_or(ResponseKeccak256TransactionProofError::NotSupported)?;

        let leaf = history_index
            .get_leaf_index_by_tx_hash(&self.hash, None)
            .ok_or(ResponseKeccak256TransactionProofError::TransactionNotFound)?;

        let block = blockchain
            .chain_store
            .get_block_at(self.block_number, false, None)
            .map_err(|_| {
                ResponseKeccak256TransactionProofError::BlockNotFound(self.block_number)
            })?;

        let proof = blockchain
            .history_store
            .get_keccak256_proof(self.block_number, leaf.index as usize, None)
            .ok_or(ResponseKeccak256TransactionProofError::CouldntProveInclusion)?;

        let root = blockchain
            .history_store
            .get_keccak256_history_root(self.block_number, None)
            .ok_or(ResponseKeccak256TransactionProofError::CouldntProveInclusion)?;

        Ok(ResponseKeccak256TransactionProof { proof, root, block })
    }
}

#[cfg(feature = "full")]
impl RequestTransactionReceiptsByAddress {
    const MAX_RECEIPTS: u16 = 500;
}
#[cfg(feature = "full")]
impl<N: Network> Handle<N, Arc<RwLock<Blockchain>>> for RequestTransactionReceiptsByAddress {
    fn handle(
        &self,
        _peer_id: N::PeerId,
        blockchain: &Arc<RwLock<Blockchain>>,
    ) -> ResponseTransactionReceiptsByAddress {
        let blockchain = blockchain.read();
        let Some(history_index) = blockchain.history_store.history_index() else {
            log::info!("Cannot fetch transaction receipts by address without history index");
            return ResponseTransactionReceiptsByAddress { receipts: vec![] };
        };

        // Get the transaction hashes for this address.
        let raw_tx_hashes = history_index.get_tx_hashes_by_address(
            &self.address,
            self.max
                .unwrap_or(Self::MAX_RECEIPTS)
                .min(Self::MAX_RECEIPTS),
            self.start_at.clone(),
            None,
        );

        let mut receipts = vec![];

        for hash in raw_tx_hashes {
            // Get all the historic transactions that correspond to this hash.
            receipts.extend(
                history_index
                    .get_hist_tx_by_hash(&hash, None)
                    .iter()
                    .map(|hist_tx| (hist_tx.tx_hash().into(), hist_tx.block_number)),
            );
        }

        ResponseTransactionReceiptsByAddress { receipts }
    }
}

impl RequestTrieProof {
    const MAX_KEYS: usize = 255;
}
#[cfg(feature = "full")]
impl<N: Network> Handle<N, Arc<RwLock<Blockchain>>> for RequestTrieProof {
    fn handle(
        &self,
        _peer_id: N::PeerId,
        blockchain: &Arc<RwLock<Blockchain>>,
    ) -> Result<ResponseTrieProof, ResponseTrieProofError> {
        // Validate request.
        if self.keys.is_empty() {
            return Err(ResponseTrieProofError::EmptyKeys);
        }
        if self.keys.len() > Self::MAX_KEYS {
            return Err(ResponseTrieProofError::TooManyKeys);
        }
        let unique_keys: std::collections::BTreeSet<_> = self.keys.iter().collect();
        if unique_keys.len() != self.keys.len() {
            return Err(ResponseTrieProofError::DuplicateKeys);
        }

        // We only prove accounts that exist in our current state
        let blockchain = blockchain.read();
        match blockchain.get_accounts_proof(self.keys.iter().collect()) {
            Err(IncompleteTrie) => Err(ResponseTrieProofError::IncompleteTrie),
            Ok(proof) => Ok(ResponseTrieProof {
                proof,
                block_hash: blockchain.head_hash(),
            }),
        }
    }
}

impl RequestBlocksProof {
    const MAX_BLOCKS: usize = 255;
}
#[cfg(feature = "full")]
impl<N: Network> Handle<N, Arc<RwLock<Blockchain>>> for RequestBlocksProof {
    fn handle(
        &self,
        _peer_id: N::PeerId,
        blockchain: &Arc<RwLock<Blockchain>>,
    ) -> Result<ResponseBlocksProof, ResponseBlocksProofError> {
        // Validate request.
        if self.blocks.len() > Self::MAX_BLOCKS {
            return Err(ResponseBlocksProofError::TooManyBlocks);
        }

        // Check if the request is sane and we can answer it
        let blockchain = blockchain.read();
        for &block_number in &self.blocks {
            if !Policy::is_election_block_at(block_number)
                || block_number > self.election_head
                || self.election_head > blockchain.election_head().block_number()
                || block_number == Policy::genesis_block_number()
            {
                return Err(ResponseBlocksProofError::BadBlockNumber(block_number));
            }
        }

        // Collect all election blocks needed for the proof
        let mut election_numbers = Vec::new();
        let mut block_proof = Vec::new();
        for block_number in &self.blocks {
            let hops = BlockInclusionProof::get_interlink_hops(*block_number, self.election_head);
            let mut hop_blocks = Vec::new();
            for &hop in &hops {
                if !election_numbers.contains(&hop) {
                    if let Ok(Block::Macro(hop_block)) = blockchain.get_block_at(hop, false, None) {
                        hop_blocks.push(hop_block);
                    } else {
                        continue;
                    }
                }
            }
            election_numbers.extend_from_slice(&hops);
            block_proof.append(&mut hop_blocks);
        }

        Ok(ResponseBlocksProof {
            proof: BlockInclusionProof { proof: block_proof },
        })
    }
}
