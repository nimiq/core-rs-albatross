//! The network behaviour of the swarm.
//!
//! There are two variants of it, chosen at compile time:
//! - The full behaviour (feature `full`) additionally contains the AutoNAT client and server and
//!   the Kademlia DHT. It is needed by nodes that publish or look up validator records.
//! - The light behaviour leaves those out, so that light clients like the web-client neither
//!   need nor bundle them.
//!
//! Both variants have the same fields for the behaviours they share, so the swarm can use them
//! the same way.

use std::{iter, sync::Arc};

use libp2p::{connection_limits, gossipsub, ping, request_response, Multiaddr, StreamProtocol};
use parking_lot::RwLock;

#[cfg(feature = "full")]
pub(crate) use self::full::{Behaviour, BehaviourEvent};
#[cfg(not(feature = "full"))]
pub(crate) use self::light::{Behaviour, BehaviourEvent};
use crate::{
    connection_pool,
    connection_pool::behaviour::Config as PoolConfig,
    discovery::{self, peer_contacts::PeerContactBook},
    dispatch::codecs::MessageCodec,
    Config,
};

#[cfg(feature = "full")]
mod full;
#[cfg(not(feature = "full"))]
mod light;

/// Maximum simultaneous libp2p connections per peer
const MAX_CONNECTIONS_PER_PEER: u32 = 5;

/// The behaviours that both the full and the light behaviour consist of.
struct CommonBehaviours {
    connection_limits: connection_limits::Behaviour,
    pool: connection_pool::Behaviour,
    discovery: discovery::Behaviour,
    gossipsub: gossipsub::Behaviour,
    ping: ping::Behaviour,
    request_response: request_response::Behaviour<MessageCodec>,
}

impl CommonBehaviours {
    fn new(
        config: &Config,
        contacts: Arc<RwLock<PeerContactBook>>,
        peer_score_params: gossipsub::PeerScoreParams,
    ) -> Self {
        let peer_id = config.keypair.public().to_peer_id();

        // Discovery behaviour
        let discovery = discovery::Behaviour::new(
            config.discovery.clone(),
            config.keypair.clone(),
            Arc::clone(&contacts),
        );

        // Gossipsub behaviour
        let thresholds = gossipsub::PeerScoreThresholds::default();
        let mut gossipsub = gossipsub::Behaviour::new(
            gossipsub::MessageAuthenticity::Author(peer_id),
            config.gossipsub.clone(),
        )
        .expect("Wrong configuration");
        gossipsub
            .with_peer_score(peer_score_params, thresholds)
            .expect("Valid score params and thresholds");

        // Ping behaviour:
        // - Send a ping every 15 seconds and timeout at 20 seconds.
        // - The ping behaviour will close the connection if a ping timeouts.
        let ping = ping::Behaviour::new(ping::Config::new());

        // Connection pool config
        let pool_config = PoolConfig {
            desired_peer_count: config.desired_peer_count,
            peer_count_max: config.peer_count_max,
            peer_count_per_ip_max: config.peer_count_per_ip_max,
            peer_count_per_subnet_max: config.peer_count_per_subnet_max,
            num_initial_connections: config.num_initial_connections,
            ..Default::default()
        };

        // Connection pool behaviour
        let pool = connection_pool::Behaviour::new(
            contacts,
            peer_id,
            config.seeds.clone(),
            config.discovery.required_services,
            pool_config,
        );

        // Request Response behaviour
        let protocol = StreamProtocol::new("/nimiq/reqres/0.0.1");
        let req_res_config = request_response::Config::default().with_max_concurrent_streams(1000);
        let request_response = request_response::Behaviour::new(
            iter::once((protocol, request_response::ProtocolSupport::Full)),
            req_res_config,
        );

        // Connection limits behaviour
        let limits = connection_limits::ConnectionLimits::default()
            // The connection pool also limits pending connections per subnet,
            // so a single host cannot hold all of these.
            .with_max_pending_incoming(Some(64))
            .with_max_pending_outgoing(Some(16))
            .with_max_established_incoming(Some(4800))
            .with_max_established_outgoing(Some(4800))
            .with_max_established_per_peer(Some(MAX_CONNECTIONS_PER_PEER));
        let connection_limits = connection_limits::Behaviour::new(limits);

        Self {
            connection_limits,
            pool,
            discovery,
            gossipsub,
            ping,
            request_response,
        }
    }
}

impl Behaviour {
    /// Returns whether an address in `Multiaddr` format is a dialable websocket address
    pub fn is_address_dialable(&self, address: &Multiaddr) -> bool {
        self.discovery.is_address_dialable(address)
    }

    /// Updates the scores of all peers in the peer contact book.
    /// Updates are performed with the score values of Gossipsub
    pub fn update_scores(&self, contacts: Arc<RwLock<PeerContactBook>>) {
        contacts.read().update_scores(&self.gossipsub);
    }
}
