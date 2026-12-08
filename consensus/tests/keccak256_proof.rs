//! The network request for a Keccak256 transaction proof is answered only for a transaction that
//! is in the Keccak256 history tree at the requested macro block: a successful basic transaction
//! of the block's epoch, not after the block.

use std::sync::Arc;

use nimiq_blockchain::{
    interface::{HistoryIndexInterface, HistoryInterface},
    BlockProducer, Blockchain, BlockchainConfig,
};
use nimiq_blockchain_interface::AbstractBlockchain;
use nimiq_consensus::messages::{
    RequestKeccak256TransactionProof, ResponseKeccak256TransactionProof,
    ResponseKeccak256TransactionProofError,
};
use nimiq_database::mdbx::MdbxDatabase;
use nimiq_hash::{Blake2bHash, Keccak256Hash};
use nimiq_network_interface::request::Handle;
use nimiq_network_mock::{MockNetwork, MockPeerId};
use nimiq_primitives::{networks::NetworkId, policy::Policy};
use nimiq_test_log::test;
use nimiq_test_utils::blockchain::{produce_macro_blocks_with_txns, signing_key, voting_key};
use nimiq_transaction::{
    historic_transaction::HistoricTransactionData, ExecutedTransaction, Transaction,
};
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

/// The successful basic transactions of a block, with their hashes.
fn transactions_in(
    blockchain: &Arc<RwLock<Blockchain>>,
    block_number: u32,
) -> Vec<(Blake2bHash, Transaction)> {
    blockchain
        .read()
        .history_store
        .get_block_transactions(block_number, None)
        .into_iter()
        .filter_map(|hist_tx| {
            let hash: Blake2bHash = hist_tx.tx_hash().into();
            match hist_tx.data {
                HistoricTransactionData::Basic(ExecutedTransaction::Ok(tx)) => Some((hash, tx)),
                _ => None,
            }
        })
        .collect()
}

fn transaction_in(
    blockchain: &Arc<RwLock<Blockchain>>,
    block_number: u32,
) -> (Blake2bHash, Transaction) {
    transactions_in(blockchain, block_number)
        .into_iter()
        .next()
        .expect("precondition: the block has a successful basic transaction")
}

fn request(
    blockchain: &Arc<RwLock<Blockchain>>,
    hash: &Blake2bHash,
    block_number: u32,
) -> Result<ResponseKeccak256TransactionProof, ResponseKeccak256TransactionProofError> {
    let request = RequestKeccak256TransactionProof {
        hash: hash.clone(),
        block_number,
    };
    <RequestKeccak256TransactionProof as Handle<MockNetwork, Arc<RwLock<Blockchain>>>>::handle(
        &request,
        MockPeerId(0),
        blockchain,
    )
}

fn proves(response: &ResponseKeccak256TransactionProof, tx: &Transaction) -> bool {
    let root: Keccak256Hash = response.proof.compute_root_sorted(tx);
    root == response.root
}

#[test]
fn a_transaction_of_another_epoch_is_refused() {
    let blockchain = chain_with_transactions();

    // A transaction early in the first epoch, so its leaf index exists in the next epoch too.
    let tx_block = Policy::genesis_block_number() + 1;
    let (hash, tx) = transaction_in(&blockchain, tx_block);

    // Control: a checkpoint of the transaction's own epoch proves it.
    let own_checkpoint = Policy::macro_block_after(tx_block);
    let response = request(&blockchain, &hash, own_checkpoint)
        .expect("a proof at a checkpoint of the transaction's epoch");
    assert!(proves(&response, &tx), "the control proof does not verify");

    // The election block that closes the transaction's epoch belongs to that epoch, so it proves
    // the transaction too.
    let election = Policy::election_block_after(tx_block);
    assert_eq!(Policy::epoch_at(election), Policy::epoch_at(tx_block));
    let response =
        request(&blockchain, &hash, election).expect("a proof at the election block of its epoch");
    assert!(
        proves(&response, &tx),
        "the proof at the election block does not verify"
    );

    // The first checkpoint of the next epoch: the transaction is not in that epoch's tree, but
    // another one is at its leaf index.
    let other_checkpoint = election + Policy::blocks_per_batch();
    assert_ne!(
        Policy::epoch_at(other_checkpoint),
        Policy::epoch_at(tx_block)
    );
    assert!(blockchain.read().block_number() >= other_checkpoint);

    let response = request(&blockchain, &hash, other_checkpoint);
    assert!(
        matches!(
            response,
            Err(ResponseKeccak256TransactionProofError::TransactionNotFound)
        ),
        "a request for transaction {hash} of block {tx_block} at block {other_checkpoint} of the \
         next epoch was answered with a proof that {} the requested transaction",
        if response.as_ref().is_ok_and(|r| proves(r, &tx)) {
            "proves"
        } else {
            "does not prove"
        },
    );
}

#[test]
fn a_transaction_after_the_requested_block_is_refused() {
    let blockchain = chain_with_transactions();

    let first_checkpoint = Policy::genesis_block_number() + Policy::blocks_per_batch();
    let (hash, tx) = transaction_in(&blockchain, first_checkpoint + 1);

    // Control: the next checkpoint of the same epoch proves it.
    let next_checkpoint = first_checkpoint + Policy::blocks_per_batch();
    assert_eq!(
        Policy::epoch_at(next_checkpoint),
        Policy::epoch_at(first_checkpoint + 1)
    );
    let response =
        request(&blockchain, &hash, next_checkpoint).expect("a proof at a later checkpoint");
    assert!(proves(&response, &tx), "the control proof does not verify");

    // The checkpoint before the transaction: it is not in the tree there.
    assert!(matches!(
        request(&blockchain, &hash, first_checkpoint),
        Err(ResponseKeccak256TransactionProofError::TransactionNotFound)
    ));
}

#[test]
fn an_inherent_is_refused() {
    let blockchain = chain_with_transactions();
    let head = blockchain.read().block_number();

    // An inherent (a reward) that the history index finds by its hash, and the first macro block
    // that has it in its epoch's tree.
    let (hash, block_number) = (Policy::genesis_block_number() + 1..=head)
        .flat_map(|number| {
            blockchain
                .read()
                .history_store
                .get_block_transactions(number, None)
                .into_iter()
                .filter(|hist_tx| hist_tx.is_not_basic())
                .map(move |hist_tx| (Blake2bHash::from(hist_tx.tx_hash()), number))
                .collect::<Vec<_>>()
        })
        .find(|(hash, _)| {
            blockchain
                .read()
                .history_store
                .history_index()
                .unwrap()
                .get_leaf_index_by_tx_hash(hash, None)
                .is_some()
        })
        .expect("precondition: the chain has an indexed inherent");
    let macro_number = if Policy::is_macro_block_at(block_number) {
        block_number
    } else {
        Policy::macro_block_after(block_number)
    };

    assert!(matches!(
        request(&blockchain, &hash, macro_number),
        Err(ResponseKeccak256TransactionProofError::CouldntProveInclusion)
    ));
}

#[test]
fn a_macro_block_past_the_head_is_refused() {
    let blockchain = chain_with_transactions();
    let head = blockchain.read().block_number();
    let (hash, _) = transaction_in(&blockchain, head - 1);

    // A checkpoint past the head, in the head's epoch.
    let future = head + Policy::blocks_per_batch();
    assert_eq!(Policy::epoch_at(future), Policy::epoch_at(head));
    assert!(matches!(
        request(&blockchain, &hash, future),
        Err(ResponseKeccak256TransactionProofError::BlockNotFound(number)) if number == future
    ));
}
