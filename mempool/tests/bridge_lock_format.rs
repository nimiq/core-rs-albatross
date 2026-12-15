//! The mempool refuses a lock that its bridge refuses: it would only fail on chain and cost its
//! sender the fee.

use std::sync::Arc;

use nimiq_mempool::{config::MempoolConfig, mempool::Mempool, verify::VerifyErr};
use nimiq_test_log::test;
use nimiq_test_utils::bridge::{
    chain_config, evm_chain_config, lock_tx_with_data, mintable_evm_lock, unmintable_evm_locks,
    BridgeChain,
};
use nimiq_transaction::Transaction;

const HASH_COUNT: u16 = 4;
const DESTINATION: [u8; 20] = [0xD5; 20];

fn mempool(chain: &BridgeChain) -> Mempool {
    Mempool::new(Arc::clone(&chain.node.blockchain), MempoolConfig::default())
}

fn lock(chain: &BridgeChain, data: Vec<u8>) -> Transaction {
    lock_tx_with_data(&chain.bridge, 1_000, 1, data, chain.validity_start_height)
}

#[test(tokio::test)]
async fn a_lock_the_source_contract_mints_is_admitted() {
    let chain = BridgeChain::with_chain_config(HASH_COUNT, evm_chain_config());
    let mempool = mempool(&chain);

    let lock = lock(&chain, mintable_evm_lock(DESTINATION));

    assert_eq!(mempool.add_transaction(lock.clone(), None).await, Ok(()));
    assert_eq!(mempool.get_transactions(), vec![lock]);
}

#[test(tokio::test)]
async fn a_lock_no_evm_bridge_mints_is_refused_with_the_reason() {
    let chain = BridgeChain::with_chain_config(HASH_COUNT, evm_chain_config());
    let mempool = mempool(&chain);

    for (case, data, reason) in unmintable_evm_locks(DESTINATION) {
        assert_eq!(
            mempool.add_transaction(lock(&chain, data), None).await,
            Err(VerifyErr::InvalidLock(reason)),
            "{case}"
        );
    }
    assert!(mempool.get_transactions().is_empty());
}

/// A block rolled back in a reorg hands its transactions back to the mempool without the checks of
/// a new transaction: it takes back the lock that succeeded in it, but none that failed.
#[test(tokio::test)]
async fn a_rolled_back_block_gives_back_only_its_mintable_lock() {
    let chain = BridgeChain::with_chain_config(HASH_COUNT, evm_chain_config());
    let mempool = mempool(&chain);

    let mintable = lock(&chain, mintable_evm_lock(DESTINATION));
    let unmintable = unmintable_evm_locks(DESTINATION)
        .into_iter()
        .map(|(_, data, _)| lock(&chain, data));
    let block = chain.produce_block([mintable.clone()].into_iter().chain(unmintable).collect());
    assert_eq!(block.transactions().unwrap().len(), 9);

    mempool.update(&[], &[(block.hash(), block)]);

    assert_eq!(mempool.get_transactions(), vec![mintable]);
}

#[test(tokio::test)]
async fn a_bridge_of_another_address_format_reads_no_lock() {
    let chain = BridgeChain::with_chain_config(HASH_COUNT, chain_config());
    let mempool = mempool(&chain);

    assert_eq!(
        mempool.add_transaction(lock(&chain, vec![]), None).await,
        Ok(())
    );
}
