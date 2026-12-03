use std::{collections::BTreeMap, num::NonZeroU8, sync::Arc, time::Duration};

use futures::{stream::BoxStream, Stream, StreamExt};
use instant::SystemTime;
use libp2p::{
    gossipsub,
    identity::Keypair,
    kad,
    multiaddr::{multiaddr, Multiaddr},
    PeerId,
};
use nimiq_keys::{Address, KeyPair};
use nimiq_network_interface::{
    network::{CloseReason, MsgAcceptance, Network as NetworkInterface, NetworkEvent, Topic},
    peer_info::Services,
    validator_record::ValidatorRecord,
};
use nimiq_network_libp2p::{
    dht,
    discovery::{self, peer_contacts::PeerContact},
    Config, Network, NetworkError,
};
use nimiq_serde::{Deserialize, Serialize};
use nimiq_test_log::test;
use nimiq_test_utils::test_rng;
use nimiq_time::{sleep, timeout};
use nimiq_utils::{
    key_rng::SecureGenerate,
    spawn,
    tagged_signing::{TaggedKeyPair, TaggedSignable, TaggedSigned},
};
use parking_lot::RwLock;

mod helper;

fn network_config(address: Multiaddr) -> Config {
    let keypair = Keypair::generate_ed25519();

    let peer_contact = PeerContact::new(
        Some(address),
        keypair.public(),
        Services::all(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .expect("PeerContact must be creatable");

    let gossipsub = gossipsub::ConfigBuilder::default()
        .validate_messages()
        .validation_mode(gossipsub::ValidationMode::Permissive)
        .build()
        .expect("Invalid Gossipsub config");

    // Match the production DHT settings that the tests rely on: inbound records
    // go through our verifier and newest-wins check instead of being stored
    // unconditionally, and lookups gather a quorum of three answers.
    let mut kademlia = kad::Config::default();
    kademlia.set_record_filtering(kad::StoreInserts::FilterBoth);

    Config {
        keypair,
        peer_contact,
        seeds: Vec::new(),
        discovery: discovery::Config {
            genesis_hash: Default::default(),
            update_interval: Duration::from_secs(60),
            min_recv_update_interval: Duration::from_secs(30),
            update_limit: 64,
            required_services: Services::all(),
            min_send_update_interval: Duration::from_secs(30),
            house_keeping_interval: Duration::from_secs(60),
            keep_alive: false,
            only_secure_ws_connections: false,
        },
        kademlia,
        gossipsub,
        memory_transport: true,
        required_services: Services::all(),
        tls: None,
        desired_peer_count: 3,
        num_initial_connections: 1,
        peer_count_max: 4000,
        peer_count_per_ip_max: 20,
        peer_count_per_subnet_max: 20,
        only_secure_ws_connections: false,
        allow_loopback_addresses: true,
        dht_quorum: NonZeroU8::new(3).unwrap(),
        network_buffer_size: 1024,
    }
}

#[derive(Clone, Debug)]
struct TestNetwork {
    next_address: u64,
    addresses: Vec<Multiaddr>,
}

impl TestNetwork {
    pub fn new() -> Self {
        Self {
            next_address: rand::random(),
            addresses: vec![],
        }
    }

    pub async fn spawn(&mut self) -> Network {
        let address = multiaddr![Memory(self.next_address)];
        self.next_address += 1;

        let net = Network::new(network_config(address.clone()), ()).await;
        net.listen_on(vec![address.clone()]).await.unwrap();

        log::debug!(address = %address, peer_id = %net.get_local_peer_id(), "Creating node");

        if let Some(dial_address) = self.addresses.first() {
            let mut events = net.subscribe_events();

            log::debug!(address = ?dial_address, "dialing peer");
            net.dial_address(dial_address.clone()).await.unwrap();

            log::debug!("Waiting for join event");
            let event = events.next().await;
            log::trace!(?event);
        }

        self.addresses.push(address);

        net
    }
}

async fn create_connected_networks() -> (Network, Network) {
    log::debug!("creating connected test networks");
    let addr1 = multiaddr![Memory(rand::random::<u64>())];
    let addr2 = multiaddr![Memory(rand::random::<u64>())];

    let net1 = Network::new(network_config(addr1.clone()), ()).await;
    net1.listen_on(vec![addr1.clone()]).await.unwrap();

    let net2 = Network::new(network_config(addr2.clone()), ()).await;
    net2.listen_on(vec![addr2.clone()]).await.unwrap();

    log::debug!(address = %addr1, peer_id = %net1.get_local_peer_id(), "Network 1");
    log::debug!(address = %addr2, peer_id = %net2.get_local_peer_id(), "Network 2");

    let mut events1 = net1.subscribe_events();
    let mut events2 = net2.subscribe_events();

    log::debug!("Dialing peer 1 from peer 2...");
    net2.dial_address(addr1).await.unwrap();

    log::debug!("Waiting for join events");

    let event1 = helper::get_next_peer_event(&mut events1).await;
    log::trace!(event = ?event1, "Event 1");
    helper::assert_peer_joined(&event1, &net2.get_local_peer_id());

    let event2 = helper::get_next_peer_event(&mut events2).await;
    log::trace!(event = ?event2, "Event 2");
    helper::assert_peer_joined(&event2, &net1.get_local_peer_id());

    (net1, net2)
}

async fn create_double_connected_networks() -> (Network, Network) {
    log::debug!("Creating connected test networks");
    let addr1 = multiaddr![Memory(rand::random::<u64>())];
    let addr2 = multiaddr![Memory(rand::random::<u64>())];

    let net1 = Network::new(network_config(addr1.clone()), ()).await;
    net1.listen_on(vec![addr1.clone()]).await.unwrap();

    let net2 = Network::new(network_config(addr2.clone()), ()).await;
    net2.listen_on(vec![addr2.clone()]).await.unwrap();

    log::debug!(address = %addr1, peer_id = %net1.get_local_peer_id(), "Network 1");
    log::debug!(address = %addr2, peer_id = %net2.get_local_peer_id(), "Network 2");

    let mut events1 = net1.subscribe_events();
    let mut events2 = net2.subscribe_events();

    log::debug!("Dialing peer 1 from peer 2 and peer 2 from peer 1");
    assert!(futures::try_join!(net2.dial_address(addr1), net1.dial_address(addr2)).is_ok());

    log::debug!("Waiting for join events");

    let event1 = helper::get_next_peer_event(&mut events1).await;
    log::trace!(event = ?event1, "Event 1");
    helper::assert_peer_joined(&event1, &net2.get_local_peer_id());

    let event2 = helper::get_next_peer_event(&mut events2).await;
    log::trace!(event = ?event2, "Event 2");
    helper::assert_peer_joined(&event2, &net1.get_local_peer_id());

    (net1, net2)
}

struct Verifier {
    keys: Arc<RwLock<BTreeMap<Address, <KeyPair as TaggedKeyPair>::PublicKey>>>,
}
impl Verifier {
    pub fn new(
        keys: &Arc<RwLock<BTreeMap<Address, <KeyPair as TaggedKeyPair>::PublicKey>>>,
    ) -> Self {
        Self {
            keys: Arc::clone(keys),
        }
    }
}

impl dht::Verifier for Verifier {
    fn verify(&self, record: &kad::Record) -> Result<dht::DhtRecord, dht::DhtVerifierError> {
        // Peek the tag to know what kind of record this is.
        let Some(tag) = TaggedSigned::<ValidatorRecord<PeerId>, KeyPair>::peek_tag(&record.value)
        else {
            log::warn!(?record, "DHT Tag not peekable.");
            return Err(dht::DhtVerifierError::MalformedTag);
        };

        if tag != ValidatorRecord::<PeerId>::TAG {
            return Err(dht::DhtVerifierError::UnknownTag);
        }

        // Deserialize the value of the record, which is a ValidatorRecord. If it fails return an error.
        let validator_record =
            TaggedSigned::<ValidatorRecord<PeerId>, KeyPair>::deserialize_from_vec(&record.value)
                .map_err(dht::DhtVerifierError::MalformedValue)?;

        // Deserialize the key of the record which is an Address. If it fails return an error.
        let validator_address = Address::deserialize_from_vec(record.key.as_ref())
            .map_err(dht::DhtVerifierError::MalformedKey)?;

        let keys = self.keys.read();
        let public_key = keys
            .get(&validator_address)
            .ok_or(dht::DhtVerifierError::UnknownValidator(validator_address))?;

        validator_record
            .verify(public_key)
            .then(|| {
                dht::DhtRecord::Validator(
                    record.publisher.unwrap(),
                    validator_record.record,
                    record.clone(),
                )
            })
            .ok_or(dht::DhtVerifierError::InvalidSignature)
    }
}

struct RejectingVerifier;

impl dht::Verifier for RejectingVerifier {
    fn verify(&self, _record: &kad::Record) -> Result<dht::DhtRecord, dht::DhtVerifierError> {
        Err(dht::DhtVerifierError::InvalidSignature)
    }
}

/// Puts `record` into the DHT from `net`, retrying while `net` knows no peer to store it at.
///
/// A network only adds the peers it dialed itself to its DHT routing table, so a network that was
/// only dialed by the others cannot put records until it dials one of them. At the latest, that
/// happens about five seconds after connecting, when it dials a peer back for AutoNAT.
async fn dht_put_when_routable(
    net: &Network,
    key: &Address,
    record: &ValidatorRecord<PeerId>,
    keypair: &KeyPair,
) {
    let result = timeout(Duration::from_secs(30), async {
        loop {
            match net.dht_put(key, record, keypair).await {
                Err(NetworkError::DhtPutRecord(kad::PutRecordError::QuorumFailed { .. })) => {
                    sleep(Duration::from_millis(100)).await
                }
                result => break result,
            }
        }
    })
    .await;
    result
        .expect("the network found no DHT peer to put the record at")
        .unwrap();
}

async fn create_network_with_n_peers(
    n_peers: usize,
) -> (
    Vec<Network>,
    Arc<RwLock<BTreeMap<Address, <KeyPair as TaggedKeyPair>::PublicKey>>>,
) {
    let mut networks = Vec::new();
    let mut addresses = Vec::new();
    let mut events = Vec::new();

    let keys = Arc::new(RwLock::new(BTreeMap::default()));

    // Create all the networks and addresses
    for peer in 0..n_peers {
        let addr = multiaddr![Memory(rand::random::<u64>())];

        log::debug!(index = peer, "Creating network");

        addresses.push(addr.clone());

        let network = Network::new(network_config(addr.clone()), Verifier::new(&keys)).await;
        network.listen_on(vec![addr.clone()]).await.unwrap();

        log::debug!(address = %addr, peer_id = %network.get_local_peer_id(), "Network {}", peer);
        let local_peer_id = network.get_local_peer_id();

        events.push(
            network
                .subscribe_events()
                .map(move |event| (local_peer_id, event)),
        );
        networks.push(network);
    }

    // Connect them
    for peer in 1..n_peers {
        // Dial the previous peer
        log::debug!(index = peer, "Dialing peer");
        networks[peer]
            .dial_address(addresses[peer - 1].clone())
            .await
            .unwrap();
    }

    // Wait for all PeerJoined events
    let all_joined = futures::stream::select_all(events)
        .filter(|(_local_peer_id, event)| {
            std::future::ready(matches!(event, Ok(NetworkEvent::PeerJoined(..))))
        })
        .take(n_peers * (n_peers - 1))
        .for_each(|(local_peer_id, event)| async move {
            match event {
                Ok(NetworkEvent::PeerJoined(peer_id, _)) => {
                    log::info!(%local_peer_id, %peer_id, "Received peer joined event");
                }
                Ok(NetworkEvent::DhtReady) => {}
                _ => log::error!(?event, "Unexpected NetworkEvent"),
            };
        });

    if timeout(Duration::from_secs(180), all_joined).await.is_err() {
        assert!(false, "Timeout triggered while waiting for peers to join");
    };

    // Verify that each network has all the other peers connected
    for peer in 0..n_peers {
        assert_eq!(networks[peer].get_peers().len(), n_peers - 1);
        assert_eq!(
            networks[peer].network_info().await.unwrap().num_peers(),
            n_peers - 1
        );
    }

    // Now disconnect and reconnect a random peer from all peers
    for peer in 0..n_peers {
        let network1 = &networks[peer];
        let peer_id1 = network1.local_peer_id();
        let mut events1 = network1.subscribe_events();

        let mut close_peer = rand::random_range(0..n_peers);
        while peer == close_peer {
            close_peer = rand::random_range(0..n_peers);
        }
        let network2 = &networks[close_peer];
        let peer_id2 = network2.local_peer_id();
        let mut events2 = network2.subscribe_events();

        // Verify that both networks have all the other peers connected
        assert_eq!(network1.get_peers().len(), n_peers - 1);
        assert_eq!(network2.get_peers().len(), n_peers - 1);
        assert_eq!(
            network1.network_info().await.unwrap().num_peers(),
            n_peers - 1
        );
        assert_eq!(
            network2.network_info().await.unwrap().num_peers(),
            n_peers - 1
        );

        // Disconnect a random peer
        log::debug!(peer_id = %peer, remote_peer_id = %close_peer, "Disconnecting peer from remote peer");
        assert!(network1.has_peer(*peer_id2));
        network1
            .disconnect_peer(*peer_id2, CloseReason::Other)
            .await;

        // Assert the peer has left both networks
        let close_event1 = helper::get_next_peer_event(&mut events1).await;
        helper::assert_peer_left(&close_event1, peer_id2);
        drop(events1);

        let close_event2 = helper::get_next_peer_event(&mut events2).await;
        helper::assert_peer_left(&close_event2, peer_id1);
        drop(events2);

        // Now reconnect the peer
        events1 = network1.subscribe_events();
        events2 = network2.subscribe_events();
        log::debug!(peer_id = close_peer, "Reconnecting to peer");
        network1
            .dial_address(addresses[close_peer].clone())
            .await
            .unwrap();

        // Assert the peer rejoined the network
        let join_event1 = helper::get_next_peer_event(&mut events1).await;
        helper::assert_peer_joined(&join_event1, peer_id2);

        let join_event2 = helper::get_next_peer_event(&mut events2).await;
        helper::assert_peer_joined(&join_event2, peer_id1);

        // Verify all peers are connected again
        assert_eq!(network1.get_peers().len(), n_peers - 1);
        assert_eq!(network2.get_peers().len(), n_peers - 1);
        assert_eq!(
            network1.network_info().await.unwrap().num_peers(),
            n_peers - 1
        );
        assert_eq!(
            network2.network_info().await.unwrap().num_peers(),
            n_peers - 1
        );
    }

    (networks, keys)
}

#[test(tokio::test)]
async fn connections_stress_and_reconnect() {
    let peers: usize = 5;
    let (networks, _) = create_network_with_n_peers(peers).await;

    assert_eq!(peers, networks.len());
}

#[test(tokio::test)]
async fn two_networks_can_connect() {
    let (net1, net2) = create_connected_networks().await;
    assert_eq!(net1.get_peers().len(), 1);
    assert_eq!(net2.get_peers().len(), 1);

    let peer2 = net1.get_peers()[0];
    let peer1 = net2.get_peers()[0];
    assert_eq!(peer2, net2.get_local_peer_id());
    assert_eq!(peer1, net1.get_local_peer_id());
}

#[test(tokio::test(flavor = "multi_thread", worker_threads = 2))]
async fn two_networks_can_connect_double_dial() {
    let (net1, net2) = create_double_connected_networks().await;
    assert_eq!(net1.get_peers().len(), 1);
    assert_eq!(net2.get_peers().len(), 1);

    let peer2 = net1.get_peers()[0];
    let peer1 = net2.get_peers()[0];
    assert_eq!(peer2, net2.get_local_peer_id());
    assert_eq!(peer1, net1.get_local_peer_id());
}

#[test(tokio::test)]
async fn listen_on_taken_address_returns_error() {
    // A non-zero port, since `/memory/0` would give each network its own port.
    let address = multiaddr![Memory(rand::random::<u64>().max(1))];
    let net1 = Network::new(network_config(address.clone()), ()).await;
    let net2 = Network::new(network_config(address.clone()), ()).await;

    net1.listen_on(vec![address.clone()]).await.unwrap();
    let result = net2.listen_on(vec![address.clone()]).await;
    assert!(
        matches!(&result, Err(NetworkError::Listen { address: failed, .. }) if *failed == address),
        "unexpected result: {result:?}",
    );

    // The swarm task survives the failed listen.
    net2.network_info().await.unwrap();
}

#[test(tokio::test)]
async fn failed_listen_on_closes_opened_listeners() {
    let free_address = multiaddr![Memory(rand::random::<u64>().max(1))];
    let taken_address = multiaddr![Memory(rand::random::<u64>().max(1))];
    let net1 = Network::new(network_config(taken_address.clone()), ()).await;
    net1.listen_on(vec![taken_address.clone()]).await.unwrap();

    let net2 = Network::new(network_config(free_address.clone()), ()).await;
    let result = net2
        .listen_on(vec![free_address.clone(), taken_address])
        .await;
    assert!(
        matches!(result, Err(NetworkError::Listen { .. })),
        "unexpected result: {result:?}",
    );

    // The listener opened for the free address was closed, so the address is available again.
    let net3 = Network::new(network_config(free_address.clone()), ()).await;
    net3.listen_on(vec![free_address]).await.unwrap();
}

#[test(tokio::test)]
async fn connections_are_properly_closed_events() {
    let (net1, net2) = create_connected_networks().await;

    assert!(net2.has_peer(*net1.local_peer_id()));

    let mut events1 = net1.subscribe_events();
    let mut events2 = net2.subscribe_events();

    net2.disconnect_peer(*net1.local_peer_id(), CloseReason::GoingOffline)
        .await;
    log::debug!("Closed peer");

    let event1 = helper::get_next_peer_event(&mut events1).await;
    helper::assert_peer_left(&event1, net2.local_peer_id());
    log::trace!(event = ?event1, "Event 1");

    let event2 = helper::get_next_peer_event(&mut events2).await;
    helper::assert_peer_left(&event2, net1.local_peer_id());
    log::trace!(event = ?event2, "Event 2");
}

#[test(tokio::test)]
async fn connections_are_properly_closed_peers() {
    let (net1, net2) = create_connected_networks().await;

    assert!(net2.has_peer(*net1.local_peer_id()));

    let mut events2 = net2.subscribe_events();

    let net1_peer_id = *net1.local_peer_id();
    drop(net1);

    net2.disconnect_peer(net1_peer_id, CloseReason::GoingOffline)
        .await;
    log::debug!("Closed peer");

    let event2 = helper::get_next_peer_event(&mut events2).await;
    helper::assert_peer_left(&event2, &net1_peer_id);
    log::trace!(event = ?event2, "Event 2");

    assert_eq!(net2.get_peers(), &[]);
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq, PartialOrd)]
pub struct TestRecord {
    x: i32,
}

impl TaggedSignable for TestRecord {
    const TAG: u8 = 0x54;
}

#[test(tokio::test)]
#[cfg(feature = "full")]
async fn dht_put_and_get() {
    // We have a quorum of 3 for getting DHT records, so we need at least 3 peers
    let (networks, keys) = create_network_with_n_peers(3).await;
    let net1 = &networks[0];
    let net2 = &networks[1];

    // Generate a key
    let mut rng = test_rng(false);
    let keypair = KeyPair::generate(&mut rng);

    // Put it into the keys collection.
    let key: Address = (&keypair.public).into();

    let put_record = ValidatorRecord {
        peer_id: net1.get_local_peer_id(),
        validator_address: key.clone(),
        timestamp: 0x42u64,
    };

    assert!(keys.write().insert(key.clone(), keypair.public).is_none());

    // Put the record into the dht, keyed by the address.
    dht_put_when_routable(net1, &key, &put_record, &keypair).await;

    // Fetch the record. and make sure they are identical.
    let fetched_record = net2
        .dht_get::<_, ValidatorRecord<PeerId>, KeyPair>(&key)
        .await
        .unwrap();

    assert_eq!(fetched_record, Some(put_record));
}

/// A validator that restarts with a fresh network key keeps its address and
/// signing key but publishes under a new `PeerId`. Peers must resolve the
/// address to the newest signed record, and a stale record that shows up
/// afterwards must not win the address back.
#[test(tokio::test)]
#[cfg(feature = "full")]
async fn dht_newest_record_wins_across_peer_id_change() {
    // We have a quorum of 3 for getting DHT records, so we need at least 3 peers
    let (networks, keys) = create_network_with_n_peers(3).await;
    let net1 = &networks[0];
    let net2 = &networks[1];
    let net3 = &networks[2];

    // The validator's signing key and address stay the same throughout.
    let mut rng = test_rng(false);
    let keypair = KeyPair::generate(&mut rng);
    let key: Address = (&keypair.public).into();
    assert!(keys.write().insert(key.clone(), keypair.public).is_none());

    // The validator first runs on net1.
    let old_record = ValidatorRecord {
        peer_id: net1.get_local_peer_id(),
        validator_address: key.clone(),
        timestamp: 0x42u64,
    };
    dht_put_when_routable(net1, &key, &old_record, &keypair).await;

    let fetched_record = net2
        .dht_get::<_, ValidatorRecord<PeerId>, KeyPair>(&key)
        .await
        .unwrap();
    assert_eq!(fetched_record, Some(old_record));

    // It restarts with a new network key, so it is now net3, and publishes a
    // newer record for the same address signed with the same signing key.
    let new_record = ValidatorRecord {
        peer_id: net3.get_local_peer_id(),
        validator_address: key.clone(),
        timestamp: 0x43u64,
    };
    net3.dht_put(&key, &new_record, &keypair).await.unwrap();

    let fetched_record = net2
        .dht_get::<_, ValidatorRecord<PeerId>, KeyPair>(&key)
        .await
        .unwrap();
    assert_eq!(fetched_record, Some(new_record.clone()));

    // A stale record published afterwards, e.g. by a peer that still holds the
    // old copy, must not replace the newer one.
    let stale_record = ValidatorRecord {
        peer_id: net1.get_local_peer_id(),
        validator_address: key.clone(),
        timestamp: 0x41u64,
    };
    net1.dht_put(&key, &stale_record, &keypair).await.unwrap();

    let fetched_record = net2
        .dht_get::<_, ValidatorRecord<PeerId>, KeyPair>(&key)
        .await
        .unwrap();
    assert_eq!(fetched_record, Some(new_record));
}

#[test(tokio::test)]
#[cfg(feature = "full")]
async fn dht_get_with_verifier_failure_returns_error() {
    let addr1 = multiaddr![Memory(rand::random::<u64>())];
    let addr2 = multiaddr![Memory(rand::random::<u64>())];
    let keys = Arc::new(RwLock::new(BTreeMap::default()));

    let net1 = Network::new(network_config(addr1.clone()), Verifier::new(&keys)).await;
    net1.listen_on(vec![addr1.clone()]).await.unwrap();

    let net2 = Network::new(network_config(addr2.clone()), RejectingVerifier).await;
    net2.listen_on(vec![addr2.clone()]).await.unwrap();

    let mut events1 = net1.subscribe_events();
    let mut events2 = net2.subscribe_events();

    net2.dial_address(addr1).await.unwrap();

    let event1 = helper::get_next_peer_event(&mut events1).await;
    helper::assert_peer_joined(&event1, &net2.get_local_peer_id());

    let event2 = helper::get_next_peer_event(&mut events2).await;
    helper::assert_peer_joined(&event2, &net1.get_local_peer_id());

    let mut rng = test_rng(false);
    let keypair = KeyPair::generate(&mut rng);
    let key: Address = (&keypair.public).into();

    let put_record = ValidatorRecord {
        peer_id: net1.get_local_peer_id(),
        validator_address: key.clone(),
        timestamp: 0x42u64,
    };

    assert!(keys.write().insert(key.clone(), keypair.public).is_none());
    dht_put_when_routable(&net1, &key, &put_record, &keypair).await;

    let result = timeout(
        Duration::from_secs(2),
        net2.dht_get::<_, ValidatorRecord<PeerId>, KeyPair>(&key),
    )
    .await;

    assert!(result.is_ok(), "dht_get future hung");
    assert!(matches!(
        result.unwrap(),
        Err(NetworkError::DhtGetVerificationFailed)
    ));
}

#[test(tokio::test)]
async fn ban_peer() {
    let (net1, net2) = create_connected_networks().await;

    assert!(net2.has_peer(*net1.local_peer_id()));

    let mut events2 = net2.subscribe_events();

    let net1_peer_id = *net1.local_peer_id();
    let net2_peer_id = *net2.local_peer_id();

    net2.disconnect_peer(net1_peer_id, CloseReason::MaliciousPeer)
        .await;
    log::debug!("Closed peer");

    let event2 = helper::get_next_peer_event(&mut events2).await;
    helper::assert_peer_left(&event2, &net1_peer_id);
    log::trace!(event = ?event2, "Event 2");

    assert_eq!(net2.get_peers(), &[]);

    // Now try to reconnect peer 1
    net1.dial_peer(net2_peer_id).await.unwrap();

    // We shouldn't have any peer since the last connection shouldn't have succeeded.
    assert_eq!(net2.get_peers(), &[]);
}

pub struct TestTopic;

impl Topic for TestTopic {
    type Item = TestRecord;

    const BUFFER_SIZE: usize = 8;
    const NAME: &'static str = "test-libp2p";
    const VALIDATE: bool = true;
    const MAX_MESSAGES: u32 = 1000;
}

fn consume_stream<T: std::fmt::Debug>(mut stream: impl Stream<Item = T> + Unpin + Send + 'static) {
    spawn(async move { while stream.next().await.is_some() {} });
}

/// Sets up a Gossipsub mesh for topic `T`. Returns two of its peers and the first peer's
/// subscription.
async fn gossipsub_mesh<T: Topic + Sync>(
    net: &mut TestNetwork,
) -> (
    Network,
    Network,
    BoxStream<'static, (T::Item, <Network as NetworkInterface>::PubsubId)>,
) {
    let net1 = net.spawn().await;
    let net2 = net.spawn().await;

    // Our Gossipsub configuration requires a minimum of 6 peers for the mesh network
    for _ in 0..5i32 {
        let net_n = net.spawn().await;
        let stream_n = net_n.subscribe::<T>().await.unwrap();
        consume_stream(stream_n);
    }

    let messages = net1.subscribe::<T>().await.unwrap();
    consume_stream(net2.subscribe::<T>().await.unwrap());

    sleep(Duration::from_secs(10)).await;

    (net1, net2, messages)
}

#[test(tokio::test)]
async fn test_gossipsub() {
    let mut net = TestNetwork::new();
    let (net1, net2, mut messages) = gossipsub_mesh::<TestTopic>(&mut net).await;

    let test_message = TestRecord { x: 42 };

    net2.publish::<TestTopic>(test_message.clone())
        .await
        .unwrap();

    log::info!("Waiting for Gossipsub message");
    let (received_message, message_id) = messages.next().await.unwrap();
    log::info!(message = ?received_message, "Received Gossipsub message");

    assert_eq!(received_message, test_message);

    // Make sure messages are validated before they are pruned from the memcache
    net1.validate_message::<TestTopic>(message_id, MsgAcceptance::Accept);

    // Call the network_info async function after filling up a topic message buffer to verify that the
    // network drops messages without stalling it's functionality.
    for i in 0..10i32 {
        let msg = TestRecord { x: i };
        net2.publish::<TestTopic>(msg.clone()).await.unwrap();
    }
    net1.network_info().await.unwrap();
}

pub struct SizeLimitedTopic;

impl Topic for SizeLimitedTopic {
    type Item = Vec<u8>;

    const BUFFER_SIZE: usize = 8;
    const NAME: &'static str = "test-size-limited";
    const VALIDATE: bool = true;
    const MAX_MESSAGES: u32 = 1000;
    const MAX_MESSAGE_SIZE: usize = 64;
}

#[test(tokio::test)]
async fn test_gossipsub_drops_oversized_messages() {
    let mut net = TestNetwork::new();
    let (_net1, net2, mut messages) = gossipsub_mesh::<SizeLimitedTopic>(&mut net).await;

    // The first message exceeds the topic's maximum message size, the second one doesn't.
    let oversized = vec![1u8; 1000];
    let small = vec![2u8; 10];
    net2.publish::<SizeLimitedTopic>(oversized).await.unwrap();
    net2.publish::<SizeLimitedTopic>(small.clone())
        .await
        .unwrap();

    let (received_message, _) = timeout(Duration::from_secs(30), messages.next())
        .await
        .expect("No Gossipsub message received")
        .unwrap();
    assert_eq!(received_message, small);
}

/// The budget of `RateLimitedTopic`: two messages per burst, one back every
/// `GOSSIP_RATE_LIMIT_REFILL`.
const GOSSIP_RATE_LIMIT_BURST: u32 = 2;
/// The time it takes to refill the whole budget of `RateLimitedTopic`.
const GOSSIP_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(6);
/// The time it takes to get one message back.
const GOSSIP_RATE_LIMIT_REFILL: Duration =
    Duration::from_secs(GOSSIP_RATE_LIMIT_WINDOW.as_secs() / GOSSIP_RATE_LIMIT_BURST as u64);
/// Added to every wait for a refill, so that a slow runner does not publish too early.
const GOSSIP_RATE_LIMIT_MARGIN: Duration = Duration::from_millis(500);
/// Long enough for a message to arrive, or for a subscription to propagate.
const ARRIVES: Duration = Duration::from_secs(10);
/// Long enough to be sure that a message is not coming.
const DOES_NOT_ARRIVE: Duration = Duration::from_secs(2);

/// A topic with a budget small enough to exhaust in a test. Messages are accepted on arrival, the
/// test does not validate them.
pub struct RateLimitedTopic;

impl Topic for RateLimitedTopic {
    type Item = TestRecord;

    const BUFFER_SIZE: usize = 8;
    const NAME: &'static str = "test-libp2p-rate-limited";
    const VALIDATE: bool = false;
    const MAX_MESSAGES: u32 = GOSSIP_RATE_LIMIT_BURST;
    const TIME_WINDOW: Duration = GOSSIP_RATE_LIMIT_WINDOW;
}

/// Publishes `message` on `RateLimitedTopic`, waiting for the subscription of the other node to
/// reach `net` first.
async fn publish_once_subscribed(net: &Network, message: TestRecord) {
    let publish = async {
        loop {
            match net.publish::<RateLimitedTopic>(message.clone()).await {
                Err(NetworkError::GossipsubPublish(
                    gossipsub::PublishError::NoPeersSubscribedToTopic,
                )) => sleep(Duration::from_millis(100)).await,
                result => return result,
            }
        }
    };
    timeout(ARRIVES, publish)
        .await
        .expect("the subscription must propagate")
        .expect("publishing must succeed");
}

/// The next message on `messages`, or `None` if nothing arrives within `wait`.
async fn next_message<I>(
    messages: &mut (impl Stream<Item = (TestRecord, I)> + Unpin),
    wait: Duration,
) -> Option<TestRecord> {
    timeout(wait, messages.next())
        .await
        .ok()
        .flatten()
        .map(|(message, _)| message)
}

/// Messages beyond the burst are dropped and come back one per refill interval.
#[test(tokio::test)]
async fn it_can_limit_gossip_rate() {
    let mut net = TestNetwork::new();
    let net1 = net.spawn().await;
    let net2 = net.spawn().await;

    let mut messages = net1.subscribe::<RateLimitedTopic>().await.unwrap();
    consume_stream(net2.subscribe::<RateLimitedTopic>().await.unwrap());

    // The whole burst arrives.
    publish_once_subscribed(&net2, TestRecord { x: 1 }).await;
    assert_eq!(
        next_message(&mut messages, ARRIVES).await,
        Some(TestRecord { x: 1 }),
        "the first message of the burst must arrive"
    );
    net2.publish::<RateLimitedTopic>(TestRecord { x: 2 })
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut messages, ARRIVES).await,
        Some(TestRecord { x: 2 }),
        "the second message of the burst must arrive"
    );

    // The next message finds the bucket empty and is dropped. Making sure it does not arrive
    // doubles as the wait for the refill.
    net2.publish::<RateLimitedTopic>(TestRecord { x: 3 })
        .await
        .unwrap();
    assert_eq!(
        next_message(
            &mut messages,
            GOSSIP_RATE_LIMIT_REFILL + GOSSIP_RATE_LIMIT_MARGIN
        )
        .await,
        None,
        "a message beyond the burst must not arrive"
    );

    // One refill interval later exactly one message gets through again.
    net2.publish::<RateLimitedTopic>(TestRecord { x: 4 })
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut messages, ARRIVES).await,
        Some(TestRecord { x: 4 }),
        "one message must arrive once a refill interval has passed"
    );
    net2.publish::<RateLimitedTopic>(TestRecord { x: 5 })
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut messages, DOES_NOT_ARRIVE).await,
        None,
        "only one message comes back per refill interval"
    );
}
