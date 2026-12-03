use libp2p::{kad::Record, PeerId};
use nimiq_keys::{Address, KeyPair};
use nimiq_network_interface::{
    network::Network as NetworkInterface, validator_record::ValidatorRecord,
};
use nimiq_serde::{Deserialize, DeserializeError};
use nimiq_utils::tagged_signing::{TaggedSignable, TaggedSigned};
use thiserror::Error;

use crate::{Network, NetworkError};

/// Enum over all of the possible DHT records values
#[derive(Clone, PartialEq)]
pub enum DhtRecord {
    /// Validator record with its publisher Peer ID,
    /// the decoded validator record and the original serialized record.
    Validator(PeerId, ValidatorRecord<PeerId>, Record),
}

impl DhtRecord {
    pub(crate) fn get_signed_record(self) -> Record {
        match self {
            Self::Validator(_, _, signed_record) => signed_record,
        }
    }

    pub(crate) fn get_peer_id(&self) -> PeerId {
        match self {
            Self::Validator(peer_id, _, _) => *peer_id,
        }
    }

    pub(crate) fn get_timestamp(&self) -> u64 {
        match self {
            Self::Validator(_, record, _) => record.timestamp,
        }
    }
}

impl PartialOrd for DhtRecord {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        self.get_timestamp().partial_cmp(&other.get_timestamp())
    }
}

/// DHT record decoding errors
#[derive(Debug, Error)]
pub enum DhtRecordError {
    /// Tag is unknown
    #[error("Unknown record tag")]
    UnknownTag,
    /// Deserialization error
    #[error("Deserialization error: {0}")]
    DeserializeError(#[from] DeserializeError),
}

impl TryFrom<&Record> for DhtRecord {
    type Error = DhtRecordError;
    fn try_from(record: &Record) -> Result<Self, Self::Error> {
        if let Some(tag) = TaggedSigned::<ValidatorRecord<PeerId>, KeyPair>::peek_tag(&record.value)
        {
            match tag {
                ValidatorRecord::<PeerId>::TAG => {
                    let validator_record =
                        TaggedSigned::<ValidatorRecord<PeerId>, KeyPair>::deserialize_from_vec(
                            &record.value,
                        )?;
                    {
                        Ok(DhtRecord::Validator(
                            record.publisher.unwrap(),
                            validator_record.record,
                            record.clone(),
                        ))
                    }
                }
                _ => Err(DhtRecordError::UnknownTag),
            }
        } else {
            Err(DhtRecordError::UnknownTag)
        }
    }
}

#[derive(Debug)]
pub enum DhtVerifierError {
    MalformedTag,
    UnknownTag,
    MalformedKey(DeserializeError),
    MalformedValue(DeserializeError),
    UnknownValidator(Address),
    AddressMismatch(Address, Address),
    PublisherMissing,
    PublisherMismatch(
        <Network as NetworkInterface>::PeerId,
        <Network as NetworkInterface>::PeerId,
    ),
    StateIncomplete,
    InvalidSignature,
    InvalidTimestamp,
}

pub trait Verifier: Send + Sync {
    fn verify(&self, record: &Record) -> Result<DhtRecord, DhtVerifierError>;
}

/// Dummy implementation for testcases
impl Verifier for () {
    fn verify(&self, record: &Record) -> Result<DhtRecord, DhtVerifierError> {
        let peer_id = PeerId::random();
        Ok(DhtRecord::Validator(
            peer_id,
            ValidatorRecord::<PeerId>::new(peer_id, Address::default(), 0u64),
            record.clone(),
        ))
    }
}

impl From<libp2p::kad::store::Error> for NetworkError {
    fn from(e: libp2p::kad::store::Error) -> Self {
        Self::DhtStore(e)
    }
}

impl From<libp2p::kad::GetRecordError> for NetworkError {
    fn from(e: libp2p::kad::GetRecordError) -> Self {
        Self::DhtGetRecord(e)
    }
}

impl From<libp2p::kad::PutRecordError> for NetworkError {
    fn from(e: libp2p::kad::PutRecordError) -> Self {
        Self::DhtPutRecord(e)
    }
}
