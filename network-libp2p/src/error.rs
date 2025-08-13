use thiserror::Error;

use crate::{discovery::peer_contacts::PeerContactError, dispatch::codecs::MessageCodec};

#[derive(Debug, Error)]
pub enum NetworkError {
    #[error("Dial error: {0}")]
    Dial(#[from] libp2p::swarm::DialError),

    #[error("Failed to listen on {address}")]
    Listen {
        address: libp2p::Multiaddr,
        #[source]
        error: libp2p::core::transport::TransportError<std::io::Error>,
    },

    #[error("Failed to send action to swarm task")]
    Send,

    #[error("Network action was cancelled")]
    Cancelled,

    #[error("We could not find any peer that satisfies the desired services")]
    PeersNotFound,

    #[error("Serialization error: {0}")]
    Serialization(#[from] nimiq_serde::DeserializeError),

    #[cfg(feature = "kad")]
    #[error("DHT store error: {0:?}")]
    DhtStore(libp2p::kad::store::Error),

    #[cfg(feature = "kad")]
    #[error("DHT GetRecord error: {0:?}")]
    DhtGetRecord(libp2p::kad::GetRecordError),

    #[error("DHT query finished without a verified record")]
    DhtNoValidRecord,

    #[error("DHT get query entered an inconsistent state")]
    DhtGetInconsistentState,

    #[error("DHT get record verification failed")]
    DhtGetVerificationFailed,

    #[error("DHT get query timed out")]
    DhtGetTimeout,

    #[error("DHT is not available, the network was built without the `kad` feature")]
    DhtDisabled,

    #[cfg(feature = "kad")]
    #[error("DHT PutRecord error: {0:?}")]
    DhtPutRecord(libp2p::kad::PutRecordError),

    #[error("Gossipsub Publish error: {0:?}")]
    GossipsubPublish(libp2p::gossipsub::PublishError),

    #[error("Gossipsub Subscription error: {0:?}")]
    GossipsubSubscription(libp2p::gossipsub::SubscriptionError),

    #[error("Already subscribed to topic: {topic_name}")]
    AlreadySubscribed { topic_name: String },

    #[error("Already unsubscribed to topic: {topic_name}")]
    AlreadyUnsubscribed { topic_name: String },

    #[error("Unknown Request ID")]
    UnknownRequestId,

    #[error("Couldn't set topic score parameters")]
    TopicScoreParams {
        topic_name: String,
        error: &'static str,
    },
    #[error("Response channel closed: {0:?}")]
    ResponseChannelClosed(<MessageCodec as libp2p::request_response::Codec>::Response),

    #[error("Peer contact error: {0}")]
    PeerContactError(#[from] PeerContactError),
}

impl<T> From<tokio::sync::mpsc::error::SendError<T>> for NetworkError {
    fn from(_: tokio::sync::mpsc::error::SendError<T>) -> Self {
        NetworkError::Send
    }
}

impl From<tokio::sync::oneshot::error::RecvError> for NetworkError {
    fn from(_: tokio::sync::oneshot::error::RecvError) -> Self {
        NetworkError::Cancelled
    }
}

#[cfg(feature = "kad")]
impl From<libp2p::kad::store::Error> for NetworkError {
    fn from(e: libp2p::kad::store::Error) -> Self {
        Self::DhtStore(e)
    }
}

#[cfg(feature = "kad")]
impl From<libp2p::kad::GetRecordError> for NetworkError {
    fn from(e: libp2p::kad::GetRecordError) -> Self {
        Self::DhtGetRecord(e)
    }
}

#[cfg(feature = "kad")]
impl From<libp2p::kad::PutRecordError> for NetworkError {
    fn from(e: libp2p::kad::PutRecordError) -> Self {
        Self::DhtPutRecord(e)
    }
}

impl From<libp2p::gossipsub::PublishError> for NetworkError {
    fn from(e: libp2p::gossipsub::PublishError) -> Self {
        Self::GossipsubPublish(e)
    }
}

impl From<libp2p::gossipsub::SubscriptionError> for NetworkError {
    fn from(e: libp2p::gossipsub::SubscriptionError) -> Self {
        Self::GossipsubSubscription(e)
    }
}
