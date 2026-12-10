//! A lock into a bridge whose source chain is an EVM chain, on a real chain.
//!
//! Only the bridge's source contract mints a lock, and only a release, which needs a burn of what
//! was minted, moves NIM out of a bridge. A lock that the source contract cannot mint therefore
//! fails: its sender pays the fee and keeps the value, and the bridge takes nothing into custody.

use nimiq_block::Block;
use nimiq_test_log::test;
use nimiq_test_utils::bridge::{
    chain_config, evm_chain_config, funds_address, lock_tx_with_data, mintable_evm_lock,
    unmintable_evm_locks, BridgeChain, BRIDGE_DEPOSIT,
};
use nimiq_transaction::{ExecutedTransaction, Transaction};

const HASH_COUNT: u16 = 4;
const LOCK_AMOUNT: u64 = 1_000;
const FEE: u64 = 7;
const DESTINATION: [u8; 20] = [0xD5; 20];

fn lock(chain: &BridgeChain, data: Vec<u8>) -> Transaction {
    lock_tx_with_data(
        &chain.bridge,
        LOCK_AMOUNT,
        FEE,
        data,
        chain.validity_start_height,
    )
}

fn body(block: &Block) -> Vec<ExecutedTransaction> {
    block
        .unwrap_micro_ref()
        .body
        .as_ref()
        .unwrap()
        .transactions
        .clone()
}

#[test]
fn a_lock_the_source_contract_mints_is_taken_into_custody() {
    let chain = BridgeChain::with_chain_config(HASH_COUNT, evm_chain_config());
    let sender = chain.luna(&funds_address());

    let lock = lock(&chain, mintable_evm_lock(DESTINATION));
    let block = chain.push_block(vec![lock.clone()]);

    assert_eq!(body(&block), vec![ExecutedTransaction::Ok(lock)]);
    assert_eq!(chain.luna(&chain.bridge), BRIDGE_DEPOSIT + LOCK_AMOUNT);
    assert_eq!(chain.luna(&funds_address()), sender - LOCK_AMOUNT - FEE);
}

#[test]
fn a_lock_no_evm_bridge_mints_fails_and_its_sender_keeps_the_value() {
    let chain = BridgeChain::with_chain_config(HASH_COUNT, evm_chain_config());

    for (case, data, _) in unmintable_evm_locks(DESTINATION) {
        let sender = chain.luna(&funds_address());
        let lock = lock(&chain, data);

        let block = chain.push_block(vec![lock.clone()]);

        assert_eq!(body(&block), vec![ExecutedTransaction::Err(lock)], "{case}");
        assert_eq!(chain.luna(&chain.bridge), BRIDGE_DEPOSIT, "{case}");
        assert_eq!(chain.luna(&funds_address()), sender - FEE, "{case}");
    }
}

#[test]
fn a_bridge_of_another_address_format_reads_no_lock() {
    let chain = BridgeChain::with_chain_config(HASH_COUNT, chain_config());

    let lock = lock(&chain, vec![]);
    let block = chain.push_block(vec![lock.clone()]);

    assert_eq!(body(&block), vec![ExecutedTransaction::Ok(lock)]);
    assert_eq!(chain.luna(&chain.bridge), BRIDGE_DEPOSIT + LOCK_AMOUNT);
}
