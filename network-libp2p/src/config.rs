use std::{num::NonZeroU8, time::Duration};

use libp2p::{gossipsub, identity::Keypair, Multiaddr};
use nimiq_hash::Blake2bHash;
use nimiq_network_interface::{network::MIN_SUPPORTED_MSG_SIZE, peer_info::Services};
use sha2::{Digest, Sha256};

use crate::discovery::{self, peer_contacts::PeerContact};

/// Maximum size of the control messages and subscriptions in a gossipsub RPC.
///
/// A single IHAVE or IWANT from old and new peers alike carries up to `max_control_messages_sent`
/// (5000) of our 32-byte message ids, about 170 KB, and the receiver drops the sender's whole
/// inbound stream on an RPC over the limit, so the 16 KiB default is far too small. It shouldn't
/// be much larger either: gossipsub compares every received IDONTWANT id with the whole send
/// queue of that peer, so a larger limit lets a single RPC keep the swarm busy for longer.
const GOSSIPSUB_MAX_CONTROL_MESSAGE_SIZE: usize = 256 * 1024;

/// TLS settings for configuring a secure WebSocket
pub struct TlsConfig {
    /// Private key (DER-encoded ASN.1 in either PKCS#8 or PKCS#1 format).
    pub private_key: Vec<u8>,
    /// Certificates (in DER-encoded X.509 format). Each of the entries of the vector is a certificate
    /// represented in a `Vec<u8>`.
    pub certificates: Vec<Vec<u8>>,
}

/// LibP2P network configuration
pub struct Config {
    pub keypair: Keypair,
    pub peer_contact: PeerContact,
    pub seeds: Vec<Multiaddr>,
    pub discovery: discovery::Config,
    #[cfg(feature = "full")]
    pub kademlia: libp2p::kad::Config,
    pub gossipsub: gossipsub::Config,
    pub memory_transport: bool,
    pub required_services: Services,
    pub tls: Option<TlsConfig>,
    pub desired_peer_count: usize,
    pub num_initial_connections: usize,

    /// Max number of peer connections.
    pub peer_count_max: usize,
    /// Max number of peer connections per IP address.
    pub peer_count_per_ip_max: usize,
    /// Max number of peer connections per subnet IP address.
    pub peer_count_per_subnet_max: usize,

    pub only_secure_ws_connections: bool,
    pub allow_loopback_addresses: bool,
    pub dht_quorum: NonZeroU8,
    pub network_buffer_size: usize,
}

impl Config {
    pub fn new(
        keypair: Keypair,
        peer_contact: PeerContact,
        seeds: Vec<Multiaddr>,
        genesis_hash: Blake2bHash,
        memory_transport: bool,
        required_services: Services,
        tls_settings: Option<TlsConfig>,
        desired_peer_count: usize,
        peer_count_max: usize,
        peer_count_per_ip_max: usize,
        peer_count_per_subnet_max: usize,
        only_secure_ws_connections: bool,
        num_initial_connections: usize,
        allow_loopback_addresses: bool,
        dht_quorum: NonZeroU8,
        network_buffer_size: usize,
    ) -> Self {
        // Hardcoding the minimum number of peers in mesh network before adding more
        // TODO: Maybe change this to a mesh limits configuration argument of this function
        let gossipsub = gossipsub::ConfigBuilder::default()
            .mesh_n_low(3)
            .validate_messages()
            .max_transmit_size(MIN_SUPPORTED_MSG_SIZE)
            .max_control_message_size(GOSSIPSUB_MAX_CONTROL_MESSAGE_SIZE)
            .validation_mode(gossipsub::ValidationMode::Permissive)
            .heartbeat_interval(Duration::from_millis(700))
            // Use the message hash as the message ID instead of the default PeerId + sequence_number
            // to avoid duplicated messages
            .message_id_fn(|message| {
                let mut s = Sha256::new();
                s.update(message.topic.as_str());
                s.update(&message.data);
                gossipsub::MessageId::from(s.finalize().to_vec())
            })
            .build()
            .expect("Invalid Gossipsub config");

        #[cfg(feature = "full")]
        let kademlia = {
            use libp2p::{kad, StreamProtocol};

            let mut kademlia = kad::Config::new(StreamProtocol::new(crate::DHT_PROTOCOL));
            kademlia.set_kbucket_inserts(kad::BucketInserts::OnConnected);
            kademlia.set_record_ttl(Some(Duration::from_secs(2 * 60 * 60))); // 2h
            kademlia.set_publication_interval(Some(Duration::from_secs(10 * 60))); // 10 min
            kademlia.set_replication_interval(Some(Duration::from_secs(60))); // 1 min
            kademlia.set_provider_record_ttl(Some(Duration::from_secs(60 * 60))); // 1h
            kademlia.set_provider_publication_interval(Some(Duration::from_secs(5 * 60))); // 5 min
            kademlia.set_query_timeout(Duration::from_secs(10));
            kademlia.set_record_filtering(kad::StoreInserts::FilterBoth);
            kademlia
        };

        Self {
            keypair,
            peer_contact,
            seeds,
            discovery: discovery::Config::new(
                genesis_hash,
                required_services,
                only_secure_ws_connections,
            ),
            #[cfg(feature = "full")]
            kademlia,
            gossipsub,
            memory_transport,
            required_services,
            tls: tls_settings,
            desired_peer_count,
            peer_count_max,
            peer_count_per_ip_max,
            peer_count_per_subnet_max,
            only_secure_ws_connections,
            num_initial_connections,
            allow_loopback_addresses,
            dht_quorum,
            network_buffer_size,
        }
    }
}
