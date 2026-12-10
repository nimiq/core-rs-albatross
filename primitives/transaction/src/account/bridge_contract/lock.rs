use thiserror::Error;

/// The `recipient_data` of a lock into a bridge whose source chain is an EVM chain: what the
/// EvmBridge reads to mint the lock. 56 bytes: the destination's mint nonce (u64, big-endian), the
/// destination (20 bytes), the EVM chain id (u64, big-endian) and the EvmBridge's address (20
/// bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvmLock {
    /// The destination's mint nonce. The EvmBridge mints a lock only with the destination's next
    /// nonce, which starts at 1.
    pub nonce: u64,
    /// The EVM account the lock is minted to.
    pub destination: [u8; 20],
    /// The EVM chain the lock is bound to.
    pub chain_id: u64,
    /// The EvmBridge the lock is bound to.
    pub evm_bridge: [u8; 20],
}

impl EvmLock {
    /// The length of a lock's `recipient_data`.
    pub const SIZE: usize = 56;

    /// Parses `data`, a lock's `recipient_data`. Refuses what no EvmBridge mints, whatever its
    /// chain and address: data of another length, a nonce of 0 and the zero destination.
    pub fn parse(data: &[u8]) -> Result<Self, LockError> {
        let data: &[u8; Self::SIZE] = data
            .try_into()
            .map_err(|_| LockError::WrongLength(data.len()))?;
        let lock = EvmLock {
            nonce: u64::from_be_bytes(bytes_at(data, 0)),
            destination: bytes_at(data, 8),
            chain_id: u64::from_be_bytes(bytes_at(data, 28)),
            evm_bridge: bytes_at(data, 36),
        };

        if lock.nonce == 0 {
            return Err(LockError::ZeroNonce);
        }
        if lock.destination == [0; 20] {
            return Err(LockError::ZeroDestination);
        }
        Ok(lock)
    }

    /// The lock as `recipient_data`, whatever its fields.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut data = [0; Self::SIZE];
        data[0..8].copy_from_slice(&self.nonce.to_be_bytes());
        data[8..28].copy_from_slice(&self.destination);
        data[28..36].copy_from_slice(&self.chain_id.to_be_bytes());
        data[36..56].copy_from_slice(&self.evm_bridge);
        data
    }
}

/// The `N` bytes of `data` from offset `at`.
fn bytes_at<const N: usize>(data: &[u8; EvmLock::SIZE], at: usize) -> [u8; N] {
    std::array::from_fn(|i| data[at + i])
}

/// Why a lock cannot be minted.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum LockError {
    #[error("the lock carries {0} bytes of data, not {size}", size = EvmLock::SIZE)]
    WrongLength(usize),
    #[error("the lock's nonce is 0, but mint nonces start at 1")]
    ZeroNonce,
    #[error("the lock's destination is the zero address")]
    ZeroDestination,
    #[error("the lock names EVM chain {chain_id}, but the bridge serves chain {expected}")]
    WrongChain { chain_id: u64, expected: u32 },
    #[error(
        "the lock names EVM bridge {evm_bridge}, but the bridge's source contract is {expected}"
    )]
    WrongBridge {
        evm_bridge: String,
        expected: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock(nonce: u64, destination: [u8; 20]) -> EvmLock {
        EvmLock {
            nonce,
            destination,
            chain_id: 11_155_111,
            evm_bridge: [0xB2; 20],
        }
    }

    /// The first lock to Hardhat's second account, bound to the first contract its first account
    /// deploys on chain 31337, as the EvmBridge's tests mint it.
    #[test]
    fn a_lock_the_evm_bridge_mints_is_read_field_by_field() {
        let data = hex::decode(
            "0000000000000001\
             70997970c51812dc3a010c7d01b50e0d17dc79c8\
             0000000000007a69\
             5fbdb2315678afecb367f032d93f642f64180aa3",
        )
        .unwrap();
        let lock = EvmLock {
            nonce: 1,
            destination: hex::decode("70997970c51812dc3a010c7d01b50e0d17dc79c8")
                .unwrap()
                .try_into()
                .unwrap(),
            chain_id: 31_337,
            evm_bridge: hex::decode("5fbdb2315678afecb367f032d93f642f64180aa3")
                .unwrap()
                .try_into()
                .unwrap(),
        };

        assert_eq!(EvmLock::parse(&data), Ok(lock.clone()));
        assert_eq!(lock.to_bytes().to_vec(), data);
    }

    #[test]
    fn every_field_round_trips() {
        let lock = EvmLock {
            nonce: u64::MAX - 1,
            destination: std::array::from_fn(|i| i as u8 + 1),
            chain_id: u64::MAX,
            evm_bridge: std::array::from_fn(|i| 0xFF - i as u8),
        };
        assert_eq!(EvmLock::parse(&lock.to_bytes()), Ok(lock));
    }

    #[test]
    fn data_of_another_length_is_refused() {
        let data = lock(1, [0xD5; 20]).to_bytes();
        for length in [
            0,
            1,
            EvmLock::SIZE - 1,
            EvmLock::SIZE + 1,
            2 * EvmLock::SIZE,
        ] {
            let data: Vec<u8> = data.iter().copied().cycle().take(length).collect();
            assert_eq!(EvmLock::parse(&data), Err(LockError::WrongLength(length)));
        }
    }

    #[test]
    fn a_zero_nonce_or_destination_is_refused() {
        assert_eq!(
            EvmLock::parse(&lock(0, [0xD5; 20]).to_bytes()),
            Err(LockError::ZeroNonce)
        );
        assert_eq!(
            EvmLock::parse(&lock(1, [0; 20]).to_bytes()),
            Err(LockError::ZeroDestination)
        );
    }
}
