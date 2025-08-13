use std::{iter, sync::Arc};

#[cfg(feature = "autonat")]
use libp2p::autonat::v2::{self as autonat, client::Config as AutonatConfig};
#[cfg(feature = "kad")]
use libp2p::kad::{self, store::MemoryStore};
#[cfg(any(feature = "autonat", feature = "kad"))]
use libp2p::Multiaddr;
#[cfg(feature = "kad")]
use libp2p::PeerId;
use libp2p::{
    connection_limits, gossipsub, ping, request_response, swarm::NetworkBehaviour, StreamProtocol,
};
use parking_lot::RwLock;

use crate::{
    connection_pool,
    connection_pool::behaviour::Config as PoolConfig,
    discovery::{self, peer_contacts::PeerContactBook},
    dispatch::codecs::MessageCodec,
    Config,
};

/// Maximum simultaneous libp2p connections per peer
const MAX_CONNECTIONS_PER_PEER: u32 = 5;

/// Network behaviour.
/// This is composed of several other behaviours that build a tree of behaviours using
/// the `NetworkBehaviour` macro and the order of listed behaviours matters.
/// The first behaviours are behaviours that can close connections before establishing them
/// such as connection limits and the connection pool. They must be at the top since they
/// other behaviours such as request-response do not handle well that a connection is
/// denied in a behaviour that is "after".
/// See: https://github.com/libp2p/rust-libp2p/pull/4777#discussion_r1389951783.
#[derive(NetworkBehaviour)]
pub struct Behaviour {
    pub connection_limits: connection_limits::Behaviour,
    pub pool: connection_pool::Behaviour,
    pub discovery: discovery::Behaviour,
    #[cfg(feature = "autonat")]
    pub autonat_server: autonat::server::Behaviour,
    #[cfg(feature = "autonat")]
    pub autonat_client: autonat::client::Behaviour,
    #[cfg(feature = "kad")]
    pub dht: kad::Behaviour<MemoryStore>,
    pub gossipsub: gossipsub::Behaviour,
    pub ping: ping::Behaviour,
    pub request_response: request_response::Behaviour<MessageCodec>,
}

impl Behaviour {
    pub fn new(
        config: Config,
        contacts: Arc<RwLock<PeerContactBook>>,
        peer_score_params: gossipsub::PeerScoreParams,
        #[cfg(feature = "kad")] force_dht_server_mode: bool,
    ) -> Self {
        let public_key = config.keypair.public();
        let peer_id = public_key.to_peer_id();

        // DHT behaviour
        #[cfg(feature = "kad")]
        let dht = {
            let store = MemoryStore::new(peer_id);
            let mut dht = kad::Behaviour::with_config(peer_id, store, config.kademlia);
            if force_dht_server_mode {
                dht.set_mode(Some(kad::Mode::Server));
            }
            dht
        };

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
            config.gossipsub,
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
            Arc::clone(&contacts),
            peer_id,
            config.seeds,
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

        // AutoNAT server behaviour
        #[cfg(feature = "autonat")]
        let autonat_server = autonat::server::Behaviour::new(Default::default());

        // AutoNAT client behaviour
        #[cfg(feature = "autonat")]
        let autonat_client =
            autonat::client::Behaviour::new(Default::default(), AutonatConfig::default());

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
            #[cfg(feature = "kad")]
            dht,
            discovery,
            gossipsub,
            ping,
            pool,
            request_response,
            #[cfg(feature = "autonat")]
            autonat_client,
            #[cfg(feature = "autonat")]
            autonat_server,
            connection_limits,
        }
    }

    /// Adds a peer address into the DHT
    #[cfg(feature = "kad")]
    pub fn add_peer_address(&mut self, peer_id: PeerId, address: Multiaddr) {
        self.dht.add_address(&peer_id, address);
    }

    /// Removes a peer from the DHT
    #[cfg(feature = "kad")]
    pub fn remove_peer(&mut self, peer_id: PeerId) {
        self.dht.remove_peer(&peer_id);
    }

    /// Removes a peer address from the DHT
    #[cfg(feature = "kad")]
    pub fn remove_peer_address(&mut self, peer_id: PeerId, address: Multiaddr) {
        self.dht.remove_address(&peer_id, &address);
    }

    /// Returns whether an address in `Multiaddr` format is a dialable websocket address
    #[cfg(any(feature = "autonat", feature = "kad"))]
    pub fn is_address_dialable(&self, address: &Multiaddr) -> bool {
        self.discovery.is_address_dialable(address)
    }

    /// Updates the scores of all peers in the peer contact book.
    /// Updates are performed with the score values of Gossipsub
    pub fn update_scores(&self, contacts: Arc<RwLock<PeerContactBook>>) {
        contacts.read().update_scores(&self.gossipsub);
    }
}
