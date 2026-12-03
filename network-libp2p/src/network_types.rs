use std::collections::HashMap;

use bytes::Bytes;
#[cfg(feature = "metrics")]
use instant::Instant;
use libp2p::{
    gossipsub,
    request_response::{InboundRequestId, OutboundRequestId, ResponseChannel},
    swarm::NetworkInfo,
    Multiaddr, PeerId,
};
use nimiq_network_interface::{
    network::{CloseReason, MsgAcceptance, PubsubId, Topic},
    peer_info::Services,
    request::{RequestError, RequestType},
};
use tokio::sync::{mpsc, oneshot};

#[cfg(feature = "full")]
use crate::swarm::DhtState;
use crate::{
    autonat::NatState,
    dispatch::codecs::{IncomingRequest, OutgoingResponse},
    rate_limiting::RateLimitConfig,
    NetworkError,
};

#[derive(Debug)]
pub(crate) enum NetworkAction {
    Dial {
        peer_id: PeerId,
        output: oneshot::Sender<Result<(), NetworkError>>,
    },
    DialAddress {
        address: Multiaddr,
        output: oneshot::Sender<Result<(), NetworkError>>,
    },
    // Without the `full` feature there is no DHT, so the key isn't used.
    #[cfg_attr(not(feature = "full"), allow(dead_code))]
    DhtGet {
        key: Vec<u8>,
        output: oneshot::Sender<Result<Vec<u8>, NetworkError>>,
    },
    // Without the `full` feature there is no DHT, so the key and value aren't used.
    #[cfg_attr(not(feature = "full"), allow(dead_code))]
    DhtPut {
        key: Vec<u8>,
        value: Vec<u8>,
        output: oneshot::Sender<Result<(), NetworkError>>,
    },
    Subscribe {
        topic_name: String,
        buffer_size: usize,
        validate: bool,
        output: oneshot::Sender<
            Result<
                mpsc::Receiver<(gossipsub::Message, gossipsub::MessageId, PeerId)>,
                NetworkError,
            >,
        >,
        rate_limit_config: RateLimitConfig,
        max_message_size: usize,
    },
    Unsubscribe {
        topic_name: String,
        output: oneshot::Sender<Result<(), NetworkError>>,
    },
    Publish {
        topic_name: String,
        data: Vec<u8>,
        output: oneshot::Sender<Result<(), NetworkError>>,
    },
    NetworkInfo {
        output: oneshot::Sender<NetworkInfo>,
    },
    ReceiveRequests {
        type_id: RequestType,
        output: mpsc::Sender<(Bytes, InboundRequestId, PeerId)>,
        rate_limit_config: RateLimitConfig,
    },
    SendRequest {
        peer_id: PeerId,
        request: IncomingRequest,
        response_channel: oneshot::Sender<Result<Bytes, RequestError>>,
        output: oneshot::Sender<OutboundRequestId>,
    },
    SendResponse {
        request_id: InboundRequestId,
        response: OutgoingResponse,
        output: oneshot::Sender<Result<(), NetworkError>>,
    },
    ListenOn {
        listen_addresses: Vec<Multiaddr>,
        output: oneshot::Sender<Result<(), NetworkError>>,
    },
    ConnectPeersByServices {
        services: Services,
        num_peers: usize,
        output: oneshot::Sender<Vec<PeerId>>,
    },
    StartConnecting,
    DisconnectPeer {
        peer_id: PeerId,
        reason: CloseReason,
    },
}

pub(crate) struct ValidateMessage<P: Clone> {
    pub(crate) pubsub_id: GossipsubId<P>,
    pub(crate) acceptance: gossipsub::MessageAcceptance,
    pub(crate) topic: &'static str,
}

impl<P: Clone> ValidateMessage<P> {
    pub fn new<T>(pubsub_id: GossipsubId<P>, acceptance: MsgAcceptance) -> Self
    where
        T: Topic + Sync,
    {
        Self {
            pubsub_id,
            acceptance: match acceptance {
                MsgAcceptance::Accept => gossipsub::MessageAcceptance::Accept,
                MsgAcceptance::Ignore => gossipsub::MessageAcceptance::Ignore,
                MsgAcceptance::Reject => gossipsub::MessageAcceptance::Reject,
            },
            topic: <T as Topic>::NAME,
        }
    }
}

pub(crate) struct GossipsubTopicInfo {
    pub(crate) output: mpsc::Sender<(gossipsub::Message, gossipsub::MessageId, PeerId)>,
    pub(crate) validate: bool,
    pub(crate) rate_limit_config: RateLimitConfig,
    pub(crate) max_message_size: usize,
}

#[derive(Default)]
pub(crate) struct TaskState {
    /// The DHT related state
    #[cfg(feature = "full")]
    pub(crate) dht: DhtState,
    /// Senders per Gossibsub topic
    pub(crate) gossip_topics: HashMap<gossipsub::TopicHash, GossipsubTopicInfo>,
    /// The NAT status of the local peer
    pub(crate) nat_status: NatState,
    /// Senders per `OutboundRequestId` for request-response
    pub(crate) requests: HashMap<OutboundRequestId, oneshot::Sender<Result<Bytes, RequestError>>>,
    /// Time spent per `OutboundRequestId` for request-response
    #[cfg(feature = "metrics")]
    pub(crate) requests_initiated: HashMap<OutboundRequestId, Instant>,
    /// Senders for receiving responses per `InboundRequestId` for request-response
    pub(crate) response_channels:
        HashMap<InboundRequestId, ResponseChannel<Option<OutgoingResponse>>>,
    /// Senders and respective rate limiting constants for replying to requests per `RequestType` for request-response
    pub(crate) receive_requests: HashMap<
        RequestType,
        (
            mpsc::Sender<(Bytes, InboundRequestId, PeerId)>,
            RateLimitConfig,
        ),
    >,
}

#[derive(Clone, Debug)]
pub struct GossipsubId<P: Clone> {
    pub(crate) message_id: gossipsub::MessageId,
    pub(crate) propagation_source: P,
}

impl PubsubId<PeerId> for GossipsubId<PeerId> {
    fn propagation_source(&self) -> PeerId {
        self.propagation_source
    }
}
