use async_trait::async_trait;
use nimiq_account::{Account, DataStoreRead, OracleContract};
use nimiq_blockchain_proxy::{BlockchainProxy, BlockchainReadProxy};
use nimiq_keys::Address;
use nimiq_rpc_interface::{
    oracle::{OracleInterface, MAX_ORACLE_SLOTS_PER_CALL},
    types::RPCResult,
};
use nimiq_transaction::account::htlc_contract::AnyHash;

use crate::error::Error;

pub struct OracleDispatcher {
    pub blockchain: BlockchainProxy,
}

impl OracleDispatcher {
    pub fn new(blockchain: BlockchainProxy) -> Self {
        Self { blockchain }
    }

    /// Runs `read` on the oracle at `contract_address` and its data store, both read from the same
    /// state.
    fn with_oracle<T>(
        &self,
        contract_address: Address,
        read: impl FnOnce(&OracleContract, &DataStoreRead) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let blockchain_proxy = self.blockchain.read();
        let BlockchainReadProxy::Full(ref blockchain) = blockchain_proxy else {
            return Err(Error::NotSupportedForLightBlockchain);
        };
        let txn = blockchain.read_transaction();
        let account = blockchain
            .state
            .accounts
            .get(&contract_address, Some(&txn))
            .map_err(|_| Error::NoConsensus)?;
        let Account::Oracle(oracle) = account else {
            return Err(Error::InvalidAddress(contract_address));
        };
        let data_store = blockchain.state.accounts.data_store(&contract_address);
        read(&oracle, &data_store.read(&txn))
    }
}

fn empty_oracle_data_error() -> Error {
    Error::InvalidData("Oracle contract has no data".to_string())
}

fn latest_index(oracle: &OracleContract) -> Result<u64, Error> {
    oracle.latest_index.ok_or_else(empty_oracle_data_error)
}

fn earliest_index(oracle: &OracleContract) -> Result<u64, Error> {
    oracle.earliest_index().ok_or_else(empty_oracle_data_error)
}

/// The slot that `index` was written to. An index older than the window still names its slot, so
/// only an index that has not been written yet is an error.
fn slot_of_index(oracle: &OracleContract, index: u64) -> Result<u16, Error> {
    let latest = latest_index(oracle)?;
    oracle.slot_of_index(index).ok_or_else(|| {
        Error::InvalidData(format!(
            "Index {} has not been written yet, the latest index is {}",
            index, latest
        ))
    })
}

/// The current value of the slot that `index` was written to.
fn entry(
    oracle: &OracleContract,
    data_store: &DataStoreRead,
    index: u64,
) -> Result<AnyHash, Error> {
    let slot = slot_of_index(oracle, index)?;
    // The slot may not be synced yet, if the node is still syncing its accounts tree.
    oracle
        .slot(data_store, slot)
        .map_err(|_| Error::NoConsensus)
}

#[nimiq_jsonrpc_derive::service(rename_all = "camelCase")]
#[async_trait]
impl OracleInterface for OracleDispatcher {
    type Error = Error;

    async fn get_owner(&self, contract_address: Address) -> RPCResult<Address, (), Self::Error> {
        let owner = self.with_oracle(contract_address, |oracle, _| Ok(oracle.owner.clone()))?;
        Ok(owner.into())
    }

    async fn get_latest_index(&self, contract_address: Address) -> RPCResult<u64, (), Self::Error> {
        let index = self.with_oracle(contract_address, |oracle, _| latest_index(oracle))?;
        Ok(index.into())
    }

    async fn get_earliest_index(
        &self,
        contract_address: Address,
    ) -> RPCResult<u64, (), Self::Error> {
        let index = self.with_oracle(contract_address, |oracle, _| earliest_index(oracle))?;
        Ok(index.into())
    }

    async fn get_window_size(&self, contract_address: Address) -> RPCResult<u16, (), Self::Error> {
        let size = self.with_oracle(contract_address, |oracle, _| Ok(oracle.hash_count))?;
        Ok(size.into())
    }

    async fn get_latest_data(
        &self,
        contract_address: Address,
    ) -> RPCResult<AnyHash, (), Self::Error> {
        let hash = self.with_oracle(contract_address, |oracle, data_store| {
            entry(oracle, data_store, latest_index(oracle)?)
        })?;
        Ok(hash.into())
    }

    async fn get_entry(
        &self,
        contract_address: Address,
        index: u64,
    ) -> RPCResult<AnyHash, (), Self::Error> {
        let hash = self.with_oracle(contract_address, |oracle, data_store| {
            entry(oracle, data_store, index)
        })?;
        Ok(hash.into())
    }

    async fn get_slots(
        &self,
        contract_address: Address,
        start: u16,
        count: u16,
    ) -> RPCResult<Vec<AnyHash>, (), Self::Error> {
        let hashes = self.with_oracle(contract_address, |oracle, data_store| {
            let slots = slot_range(oracle, start, count)?;
            // The slots may not be synced yet, if the node is still syncing its accounts tree.
            slots
                .map(|slot| oracle.slot(data_store, slot))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| Error::NoConsensus)
        })?;
        Ok(hashes.into())
    }
}

/// The slots `start..start + count`, if they exist and are few enough for one call.
fn slot_range(
    oracle: &OracleContract,
    start: u16,
    count: u16,
) -> Result<std::ops::Range<u16>, Error> {
    if count > MAX_ORACLE_SLOTS_PER_CALL {
        return Err(Error::InvalidArgument(format!(
            "count: at most {MAX_ORACLE_SLOTS_PER_CALL} slots per call"
        )));
    }
    match start.checked_add(count) {
        Some(end) if end <= oracle.hash_count => Ok(start..end),
        _ => Err(Error::InvalidArgument(format!(
            "slots {start}..{start}+{count} exceed the window size {}",
            oracle.hash_count
        ))),
    }
}

#[cfg(test)]
mod tests {
    use nimiq_account::OracleContract;
    use nimiq_keys::Address;
    use nimiq_primitives::coin::Coin;
    use nimiq_transaction::account::htlc_contract::HashType;

    use super::{earliest_index, latest_index, slot_of_index, slot_range};
    use crate::error::Error;

    fn oracle(latest_index: Option<u64>) -> OracleContract {
        OracleContract {
            owner: Address([0u8; 20]),
            balance: Coin::ZERO,
            hash_count: 4,
            hash_algorithm: HashType::Blake2b,
            latest_index,
        }
    }

    #[test]
    fn empty_oracle_indices_return_error() {
        let oracle = oracle(None);

        assert!(matches!(
            latest_index(&oracle),
            Err(Error::InvalidData(message)) if message == "Oracle contract has no data"
        ));
        assert!(matches!(
            earliest_index(&oracle),
            Err(Error::InvalidData(message)) if message == "Oracle contract has no data"
        ));
        assert!(matches!(
            slot_of_index(&oracle, 0),
            Err(Error::InvalidData(message)) if message == "Oracle contract has no data"
        ));
    }

    #[test]
    fn an_index_older_than_the_window_still_names_its_slot() {
        // Four slots after indices 0..=5: slots 0 and 1 were written again at 4 and 5.
        let oracle = oracle(Some(5));
        assert_eq!(earliest_index(&oracle).ok(), Some(2));

        for index in 0..=5 {
            assert_eq!(
                slot_of_index(&oracle, index).ok(),
                Some(index as u16 % 4),
                "index {index}"
            );
        }
        assert!(matches!(
            slot_of_index(&oracle, 6),
            Err(Error::InvalidData(message)) if message.contains("has not been written yet")
        ));
    }

    #[test]
    fn slot_ranges_stay_inside_the_window_and_the_call_limit() {
        let oracle = oracle(None);
        assert_eq!(slot_range(&oracle, 0, 4).ok(), Some(0..4));
        assert_eq!(slot_range(&oracle, 3, 1).ok(), Some(3..4));
        assert_eq!(slot_range(&oracle, 4, 0).ok(), Some(4..4));
        for (start, count) in [(0, 5), (4, 1), (u16::MAX, 2)] {
            assert!(matches!(
                slot_range(&oracle, start, count),
                Err(Error::InvalidArgument(_))
            ));
        }
        let wide = OracleContract {
            hash_count: u16::MAX,
            ..oracle
        };
        assert!(slot_range(&wide, 0, super::MAX_ORACLE_SLOTS_PER_CALL).is_ok());
        assert!(matches!(
            slot_range(&wide, 0, super::MAX_ORACLE_SLOTS_PER_CALL + 1),
            Err(Error::InvalidArgument(_))
        ));
    }
}
