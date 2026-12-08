//! The RPC methods `getKeccak256TransactionProof` and `getKeccak256HistoryRoot` answer only for an
//! existing macro block, and a proof only for a transaction in the Keccak256 history tree there.

use std::sync::Arc;

use nimiq_blockchain::{interface::HistoryInterface, BlockProducer, Blockchain, BlockchainConfig};
use nimiq_blockchain_interface::AbstractBlockchain;
use nimiq_database::mdbx::MdbxDatabase;
use nimiq_hash::Blake2bHash;
use nimiq_primitives::{networks::NetworkId, policy::Policy};
use nimiq_rpc_interface::blockchain::BlockchainInterface;
use nimiq_rpc_server::{dispatchers::BlockchainDispatcher, Error};
use nimiq_test_log::test;
use nimiq_test_utils::blockchain::{produce_macro_blocks_with_txns, signing_key, voting_key};
use nimiq_transaction::historic_transaction::HistoricTransactionData;
use nimiq_utils::time::OffsetTime;
use parking_lot::RwLock;

/// A node with the history index and Keccak256 proofs, through the first election block and the
/// first checkpoint block after it, with transactions in every micro block.
fn chain_with_transactions() -> Arc<RwLock<Blockchain>> {
    let blockchain = Arc::new(RwLock::new(
        Blockchain::new(
            MdbxDatabase::new_volatile(Default::default()).unwrap(),
            BlockchainConfig {
                index_history: true,
                keccak256_proofs: true,
                ..Default::default()
            },
            NetworkId::UnitAlbatross,
            Arc::new(OffsetTime::new()),
        )
        .unwrap(),
    ));
    let producer = BlockProducer::new(signing_key(), voting_key());
    produce_macro_blocks_with_txns(
        &producer,
        &blockchain,
        Policy::batches_per_epoch() as usize + 1,
        2,
        7,
    );
    blockchain
}

/// The hash of a basic transaction in the given block.
fn transaction_in(blockchain: &Arc<RwLock<Blockchain>>, block_number: u32) -> Blake2bHash {
    blockchain
        .read()
        .history_store
        .get_block_transactions(block_number, None)
        .into_iter()
        .find(|tx| matches!(tx.data, HistoricTransactionData::Basic(_)))
        .expect("precondition: the block has a transaction")
        .tx_hash()
        .into()
}

#[test(tokio::test)]
async fn a_proof_is_served_only_for_a_transaction_in_the_tree_at_the_block() {
    let blockchain = chain_with_transactions();
    let dispatcher = BlockchainDispatcher::new(blockchain.clone().into());

    let first_block = Policy::genesis_block_number() + 1;
    let tx_hash = transaction_in(&blockchain, first_block);
    let own_checkpoint = Policy::macro_block_after(first_block);

    // Control: a checkpoint of the transaction's own epoch, after it.
    dispatcher
        .get_keccak256_transaction_proof(own_checkpoint, tx_hash.clone())
        .await
        .expect("a proof at a checkpoint of the transaction's epoch");

    // A checkpoint of the next epoch.
    let next_epoch_checkpoint =
        Policy::election_block_after(first_block) + Policy::blocks_per_batch();
    assert!(matches!(
        dispatcher
            .get_keccak256_transaction_proof(next_epoch_checkpoint, tx_hash)
            .await,
        Err(Error::InvalidKeccak256Parameters(_))
    ));

    // A transaction after the requested checkpoint.
    let later_hash = transaction_in(&blockchain, own_checkpoint + 1);
    assert!(matches!(
        dispatcher
            .get_keccak256_transaction_proof(own_checkpoint, later_hash)
            .await,
        Err(Error::InvalidKeccak256Parameters(_))
    ));
}

#[test(tokio::test)]
async fn nothing_is_served_for_a_macro_block_past_the_head() {
    let blockchain = chain_with_transactions();
    let dispatcher = BlockchainDispatcher::new(blockchain.clone().into());
    let head = blockchain.read().block_number();
    let head_hash = transaction_in(&blockchain, head - 1);

    // Control: the head itself is a macro block, with a root and a proof.
    assert!(Policy::is_macro_block_at(head));
    dispatcher
        .get_keccak256_history_root(head)
        .await
        .expect("a root at the head");
    dispatcher
        .get_keccak256_transaction_proof(head, head_hash.clone())
        .await
        .expect("a proof at the head");

    // A checkpoint past the head, in the head's epoch.
    let future = head + Policy::blocks_per_batch();
    assert_eq!(Policy::epoch_at(future), Policy::epoch_at(head));
    let root = dispatcher.get_keccak256_history_root(future).await;
    assert!(
        matches!(root, Err(Error::BlockNotFound(number)) if number == future),
        "a root for macro block {future} past the head {head} was answered with {}",
        if root.is_ok() {
            "a root"
        } else {
            "another error"
        },
    );
    let proof = dispatcher
        .get_keccak256_transaction_proof(future, head_hash)
        .await;
    assert!(
        matches!(proof, Err(Error::BlockNotFound(number)) if number == future),
        "a proof for macro block {future} past the head {head} was answered with {}",
        if proof.is_ok() {
            "a proof"
        } else {
            "another error"
        },
    );
}
