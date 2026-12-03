use std::sync::Arc;

use libp2p::{
    autonat::v2::{self as autonat, client::Config as AutonatConfig},
    connection_limits, gossipsub,
    kad::{self, store::MemoryStore},
    ping, request_response,
    swarm::NetworkBehaviour,
    Multiaddr, PeerId,
};
use parking_lot::RwLock;

use super::CommonBehaviours;
use crate::{
    connection_pool, discovery, discovery::peer_contacts::PeerContactBook,
    dispatch::codecs::MessageCodec, Config,
};

/// Full network behaviour, including AutoNAT and the Kademlia DHT.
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
    pub autonat_server: autonat::server::Behaviour,
    pub autonat_client: autonat::client::Behaviour,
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
    ) -> Self {
        let CommonBehaviours {
            connection_limits,
            pool,
            discovery,
            gossipsub,
            ping,
            request_response,
        } = CommonBehaviours::new(&config, contacts, peer_score_params);

        // DHT behaviour
        let peer_id = config.keypair.public().to_peer_id();
        let store = MemoryStore::new(peer_id);
        let mut dht = kad::Behaviour::with_config(peer_id, store, config.kademlia);
        // Only force the server mode if we are doing a memory transport.
        // Otherwise expect the regular flow: DHT will get in server mode once a confirmed address is obtained using Autonat.
        // In memory transport we don't have a mechanism that sets the DHT in server mode such as confirming an address
        // with Autonat. This is because Autonat v1 only works with IP addresses.
        if config.memory_transport {
            dht.set_mode(Some(kad::Mode::Server));
        }

        // AutoNAT server behaviour
        let autonat_server = autonat::server::Behaviour::new(Default::default());

        // AutoNAT client behaviour
        let autonat_client =
            autonat::client::Behaviour::new(Default::default(), AutonatConfig::default());

        Self {
            connection_limits,
            pool,
            discovery,
            autonat_server,
            autonat_client,
            dht,
            gossipsub,
            ping,
            request_response,
        }
    }

    /// Adds a peer address into the DHT
    pub fn add_peer_address(&mut self, peer_id: PeerId, address: Multiaddr) {
        self.dht.add_address(&peer_id, address);
    }

    /// Removes a peer from the DHT
    pub fn remove_peer(&mut self, peer_id: PeerId) {
        self.dht.remove_peer(&peer_id);
    }

    /// Removes a peer address from the DHT
    pub fn remove_peer_address(&mut self, peer_id: PeerId, address: Multiaddr) {
        self.dht.remove_address(&peer_id, &address);
    }
}
