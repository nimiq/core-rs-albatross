use std::sync::Arc;

use libp2p::{
    connection_limits, gossipsub, ping, request_response, swarm::NetworkBehaviour, Multiaddr,
    PeerId,
};
use parking_lot::RwLock;

use super::CommonBehaviours;
use crate::{
    connection_pool, discovery, discovery::peer_contacts::PeerContactBook,
    dispatch::codecs::MessageCodec, Config,
};

/// Light network behaviour, without AutoNAT and the Kademlia DHT.
/// The order of the listed behaviours matters, see the full behaviour for details.
#[derive(NetworkBehaviour)]
pub struct Behaviour {
    pub connection_limits: connection_limits::Behaviour,
    pub pool: connection_pool::Behaviour,
    pub discovery: discovery::Behaviour,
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

        Self {
            connection_limits,
            pool,
            discovery,
            gossipsub,
            ping,
            request_response,
        }
    }

    /// Does nothing, as there is no DHT to add the peer address to.
    pub fn add_peer_address(&mut self, _peer_id: PeerId, _address: Multiaddr) {}

    /// Does nothing, as there is no DHT to remove the peer from.
    pub fn remove_peer(&mut self, _peer_id: PeerId) {}

    /// Does nothing, as there is no DHT to remove the peer address from.
    pub fn remove_peer_address(&mut self, _peer_id: PeerId, _address: Multiaddr) {}
}
