use std::{collections::HashMap, sync::Arc, time::Duration};

use futures::StreamExt;
use instant::Instant;
#[cfg(all(target_family = "wasm", not(feature = "tokio-websocket")))]
use libp2p::websocket_websys;
use libp2p::{
    core::{
        self,
        muxing::StreamMuxerBox,
        transport::{Boxed, MemoryTransport},
    },
    gossipsub,
    identity::Keypair,
    noise, ping,
    request_response::{
        self, InboundFailure, InboundRequestId, OutboundFailure, OutboundRequestId, ResponseChannel,
    },
    swarm::{
        dial_opts::{DialOpts, PeerCondition},
        ConnectionId, SwarmEvent,
    },
    yamux, PeerId, Swarm, SwarmBuilder, Transport,
};
#[cfg(feature = "tokio-websocket")]
use libp2p::{dns, tcp, websocket};
use log::Instrument;
use nimiq_network_interface::{
    network::{CloseReason, NetworkEvent},
    peer_info::PeerInfo,
    request::{peek_type, InboundRequestError, OutboundRequestError, RequestError},
};
use nimiq_serde::Serialize;
use nimiq_time::Interval;
use parking_lot::RwLock;
use tokio::sync::{broadcast, mpsc};

#[cfg(feature = "full")]
pub(crate) use self::dht::DhtState;
#[cfg(feature = "metrics")]
use crate::network_metrics::NetworkMetrics;
use crate::{
    behaviour,
    discovery::{self, peer_contacts::PeerContactBook},
    network_types::{GossipsubTopicInfo, NetworkAction, TaskState, ValidateMessage},
    rate_limiting::{RateLimitId, RateLimits},
    Config, NetworkError, TlsConfig,
};

#[cfg(feature = "full")]
mod autonat;
#[cfg(feature = "full")]
mod dht;

type NimiqSwarm = Swarm<behaviour::Behaviour>;

struct EventInfo<'a> {
    events_tx: &'a broadcast::Sender<NetworkEvent<PeerId>>,
    swarm: &'a mut NimiqSwarm,
    state: &'a mut TaskState,
    connected_peers: &'a RwLock<HashMap<PeerId, PeerInfo>>,
    rate_limiting: &'a mut RateLimits,
    /// The time the event was taken off the swarm, read once per event.
    now: Instant,
    #[cfg(feature = "full")]
    dht_verifier: &'a dyn crate::dht::Verifier,
    #[cfg(feature = "metrics")]
    metrics: &'a Arc<NetworkMetrics>,
}

pub(crate) fn new_swarm(
    config: Config,
    contacts: Arc<RwLock<PeerContactBook>>,
    peer_score_params: gossipsub::PeerScoreParams,
) -> Swarm<behaviour::Behaviour> {
    let keypair = config.keypair.clone();
    let transport = new_transport(
        &keypair,
        config.memory_transport,
        config.only_secure_ws_connections,
        config.tls.as_ref(),
    )
    .unwrap();

    let behaviour = behaviour::Behaviour::new(config, contacts, peer_score_params);

    // TODO add proper config
    #[cfg(not(target_family = "wasm"))]
    let swarm = SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_other_transport(|_| transport)
        .unwrap()
        .with_behaviour(|_| behaviour)
        .unwrap()
        .build();
    #[cfg(target_family = "wasm")]
    let swarm = SwarmBuilder::with_existing_identity(keypair)
        .with_wasm_bindgen()
        .with_other_transport(|_| transport)
        .unwrap()
        .with_behaviour(|_| behaviour)
        .unwrap()
        .build();
    swarm
}

pub(crate) async fn swarm_task(
    mut swarm: NimiqSwarm,
    events_tx: broadcast::Sender<NetworkEvent<PeerId>>,
    mut action_rx: mpsc::Receiver<NetworkAction>,
    mut validate_rx: mpsc::UnboundedReceiver<ValidateMessage<PeerId>>,
    connected_peers: Arc<RwLock<HashMap<PeerId, PeerInfo>>>,
    mut update_scores: Interval,
    contacts: Arc<RwLock<PeerContactBook>>,
    #[cfg(feature = "full")] dht_verifier: impl crate::dht::Verifier,
    #[cfg(feature = "full")] dht_state: DhtState,
    #[cfg(feature = "metrics")] metrics: Arc<NetworkMetrics>,
) {
    let mut task_state = TaskState {
        #[cfg(feature = "full")]
        dht: dht_state,
        ..Default::default()
    };
    let mut rate_limiting = RateLimits::default();

    let peer_id = Swarm::local_peer_id(&swarm);
    let task_span = trace_span!("swarm task", peer_id=?peer_id);

    async move {
        loop {
            tokio::select! {
                validate_msg = validate_rx.recv() => {
                    if let Some(validate_msg) = validate_msg {
                        let topic = validate_msg.topic;
                        if !swarm
                            .behaviour_mut()
                            .gossipsub
                            .report_message_validation_result(
                                &validate_msg.pubsub_id.message_id,
                                &validate_msg.pubsub_id.propagation_source,
                                validate_msg.acceptance,
                            ) {
                            debug!(topic, "Validation took too long: message is no longer in the message cache");
                        }
                    }
                },
                event = swarm.next() => {
                    if let Some(event) = event {
                        handle_event(
                            event,
                            EventInfo::<'_> {
                                events_tx: &events_tx,
                                swarm: &mut swarm,
                                state: &mut task_state,
                                connected_peers: &connected_peers,
                                rate_limiting: &mut rate_limiting,
                                now: Instant::now(),
                                #[cfg(feature = "full")]
                                dht_verifier: &dht_verifier,
                                #[cfg( feature = "metrics")] metrics: &metrics,
                            },
                        );
                    }
                },
                action = action_rx.recv() => {
                    if let Some(action) = action {
                        perform_action(action, &mut swarm, &mut task_state);
                    }
                    else {
                        // `action_rx.next()` will return `None` if all senders (i.e. the `Network` object) are dropped.
                        break;
                    }
                },
                _ = update_scores.next() => {
                    swarm.behaviour().update_scores(Arc::clone(&contacts));
                },
            };
        }
    }
    .instrument(task_span)
    .await
}

fn new_transport(
    keypair: &Keypair,
    memory_transport: bool,
    only_secure_ws_connections: bool,
    tls: Option<&TlsConfig>,
) -> std::io::Result<Boxed<(PeerId, StreamMuxerBox)>> {
    let yamux = yamux::Config::default();

    if memory_transport {
        // Memory transport primary for testing
        // TODO: Use websocket over the memory transport

        #[cfg(feature = "tokio-websocket")]
        let mut transport = websocket::Config::new(
            crate::panic_safe_dns_transport::Transport::new(dns::tokio::Transport::system(
                tcp::tokio::Transport::new(tcp::Config::default().nodelay(true)),
            )?),
        );

        // Configure TLS if the configuration has the corresponding entry
        #[cfg(feature = "tokio-websocket")]
        if let Some(tls) = tls {
            let priv_key = websocket::tls::PrivateKey::new(tls.private_key.clone());
            let certificates: Vec<_> = tls
                .certificates
                .clone()
                .into_iter()
                .map(websocket::tls::Certificate::new)
                .collect();
            transport.set_tls_config(websocket::tls::Config::new(priv_key, certificates).unwrap());
        }

        #[cfg(not(feature = "tokio-websocket"))]
        let _ = tls; // silence unused variable warning

        #[cfg(feature = "tokio-websocket")]
        let transport = transport.or_transport(MemoryTransport::default());

        #[cfg(not(feature = "tokio-websocket"))]
        let transport = MemoryTransport::default();

        if only_secure_ws_connections {
            Ok(crate::only_secure_ws_transport::Transport::new(transport)
                .upgrade(core::upgrade::Version::V1)
                .authenticate(noise::Config::new(keypair).unwrap())
                .multiplex(yamux)
                .timeout(Duration::from_secs(20))
                .boxed())
        } else {
            Ok(transport
                .upgrade(core::upgrade::Version::V1)
                .authenticate(noise::Config::new(keypair).unwrap())
                .multiplex(yamux)
                .timeout(Duration::from_secs(20))
                .boxed())
        }
    } else {
        #[cfg(feature = "tokio-websocket")]
        let mut transport = websocket::Config::new(
            crate::panic_safe_dns_transport::Transport::new(dns::tokio::Transport::system(
                tcp::tokio::Transport::new(tcp::Config::default().nodelay(true)),
            )?),
        );

        // Configure TLS if the configuration has the corresponding entry
        #[cfg(feature = "tokio-websocket")]
        if let Some(tls) = tls {
            let priv_key = websocket::tls::PrivateKey::new(tls.private_key.clone());
            let certificates: Vec<_> = tls
                .certificates
                .clone()
                .into_iter()
                .map(websocket::tls::Certificate::new)
                .collect();
            transport.set_tls_config(websocket::tls::Config::new(priv_key, certificates).unwrap());
        }

        #[cfg(all(target_family = "wasm", not(feature = "tokio-websocket")))]
        let transport = websocket_websys::Transport::default();

        #[cfg(all(not(feature = "tokio-websocket"), not(target_family = "wasm")))]
        let transport = MemoryTransport::default();

        if only_secure_ws_connections {
            Ok(crate::only_secure_ws_transport::Transport::new(transport)
                .upgrade(core::upgrade::Version::V1)
                .authenticate(noise::Config::new(keypair).unwrap())
                .multiplex(yamux)
                .timeout(Duration::from_secs(20))
                .boxed())
        } else {
            Ok(transport
                .upgrade(core::upgrade::Version::V1)
                .authenticate(noise::Config::new(keypair).unwrap())
                .multiplex(yamux)
                .timeout(Duration::from_secs(20))
                .boxed())
        }
    }
}

fn handle_event(event: SwarmEvent<behaviour::BehaviourEvent>, event_info: EventInfo) {
    match event {
        SwarmEvent::ConnectionEstablished {
            connection_id,
            peer_id,
            endpoint,
            num_established,
            concurrent_dial_errors,
            established_in,
        } => {
            debug!(
                %connection_id,
                %peer_id,
                address = %endpoint.get_remote_address(),
                direction = if endpoint.is_dialer() { "outbound" } else { "inbound" },
                connections = num_established,
                ?established_in,
                "Connection established",
            );

            if let Some(dial_errors) = concurrent_dial_errors {
                for (addr, error) in dial_errors {
                    trace!(%peer_id, address = %addr, %error, "Removing addresses that caused dial failures");
                    event_info
                        .swarm
                        .behaviour_mut()
                        .remove_peer_address(peer_id, addr);
                }
            }

            // Save dialed peer addresses
            if endpoint.is_dialer() {
                let listen_addr = endpoint.get_remote_address();

                if event_info
                    .swarm
                    .behaviour()
                    .is_address_dialable(listen_addr)
                {
                    debug!(%peer_id, address = %listen_addr, "Saving peer");

                    event_info
                        .swarm
                        .behaviour_mut()
                        .add_peer_address(peer_id, listen_addr.clone());

                    #[cfg(feature = "full")]
                    dht::bootstrap_if_needed(event_info.swarm, &mut event_info.state.dht);
                }
            }
        }

        SwarmEvent::ConnectionClosed {
            connection_id,
            peer_id,
            endpoint,
            num_established,
            cause,
        } => {
            info!(%connection_id, %peer_id, ?endpoint, connections = num_established, "Connection closed with peer");

            if let Some(cause) = cause {
                info!(%cause, "Connection closed because");
            }

            // Remove Peer
            if num_established == 0 {
                event_info.connected_peers.write().remove(&peer_id);
                event_info.swarm.behaviour_mut().remove_peer(peer_id);
                // The peer's budget stays spent until it has refilled, whether it reconnects or
                // not, see `TokenBuckets`. Only the buckets that are full again are dropped, for
                // every rate limit, so the ones of peers that left do not wait for the next
                // request of their kind.
                event_info.rate_limiting.sweep(event_info.now);

                let _ = event_info.events_tx.send(NetworkEvent::PeerLeft(peer_id));
            }
        }
        SwarmEvent::IncomingConnection {
            connection_id,
            local_addr,
            send_back_addr,
        } => {
            debug!(%connection_id, address = %send_back_addr, listen_address = %local_addr, "Incoming connection");
        }

        SwarmEvent::IncomingConnectionError {
            peer_id,
            connection_id,
            local_addr,
            send_back_addr,
            error,
        } => {
            debug!(?peer_id, %connection_id, address = %send_back_addr, listen_address = %local_addr, %error, "Incoming connection error");
        }

        SwarmEvent::Dialing {
            peer_id: Some(peer_id),
            connection_id: _,
        } => {
            // This event is only triggered if the network behaviour performs the dial
            debug!(%peer_id, "Dialing peer");
        }

        SwarmEvent::NewListenAddr {
            listener_id: _,
            address,
        } => {
            debug!(%address, "New listen address");
            event_info
                .swarm
                .behaviour_mut()
                .discovery
                .add_own_addresses([address.clone()].to_vec());
            if event_info.swarm.behaviour().is_address_dialable(&address) {
                event_info.state.nat_status.add_address(address);
            }
        }

        SwarmEvent::ListenerClosed {
            listener_id: _,
            addresses,
            reason: _,
        } => {
            addresses.iter().for_each(|address| {
                event_info.state.nat_status.remove_address(address);
            });
        }

        SwarmEvent::ExternalAddrConfirmed { address } => {
            log::trace!(%address, "Address is confirmed and externally reachable");
            event_info.state.nat_status.add_confirmed_address(address);
        }

        SwarmEvent::ExternalAddrExpired { address } => {
            log::trace!(%address, "External address is expired and no longer externally reachable");
            event_info
                .state
                .nat_status
                .remove_confirmed_address(&address);
        }

        SwarmEvent::Behaviour(event) => handle_behaviour_event(event, event_info),

        _ => {}
    }
}

fn handle_behaviour_event(event: behaviour::BehaviourEvent, event_info: EventInfo) {
    match event {
        #[cfg(feature = "full")]
        behaviour::BehaviourEvent::AutonatClient(event) => {
            autonat::handle_autonat_client_event(event, event_info)
        }
        #[cfg(feature = "full")]
        behaviour::BehaviourEvent::AutonatServer(event) => {
            autonat::handle_autonat_server_event(event, event_info)
        }
        behaviour::BehaviourEvent::ConnectionLimits(event) => match event {},
        behaviour::BehaviourEvent::Pool(event) => match event {},
        #[cfg(feature = "full")]
        behaviour::BehaviourEvent::Dht(event) => dht::handle_dht_event(event, event_info),
        behaviour::BehaviourEvent::Discovery(event) => handle_discovery_event(event, event_info),
        behaviour::BehaviourEvent::Gossipsub(event) => handle_gossipsub_event(event, event_info),
        behaviour::BehaviourEvent::Ping(event) => handle_ping_event(event, event_info),
        behaviour::BehaviourEvent::RequestResponse(event) => {
            handle_request_response_event(event, event_info)
        }
    }
}

fn handle_discovery_event(event: discovery::Event, event_info: EventInfo) {
    event_info.swarm.behaviour_mut().pool.maintain_peers();
    match event {
        discovery::Event::Established {
            peer_id,
            peer_address,
            peer_contact,
        } => {
            let peer_info = PeerInfo::new(peer_address.clone(), peer_contact.services);

            if event_info
                .connected_peers
                .write()
                .insert(peer_id, peer_info.clone())
                .is_some()
            {
                error!(%peer_id, "Peer joined but it already exists");
                return;
            }

            info!(%peer_id, peer_address = %peer_info.get_address(), "Peer joined");
            let _ = event_info
                .events_tx
                .send(NetworkEvent::PeerJoined(peer_id, peer_info));
        }
        discovery::Event::Update => {}
    }
}

fn handle_gossipsub_event(event: gossipsub::Event, event_info: EventInfo) {
    match event {
        gossipsub::Event::Message {
            propagation_source,
            message_id,
            message,
        } => {
            #[cfg(feature = "metrics")]
            event_info
                .metrics
                .note_received_pubsub_message(&message.topic);

            let topic = message.topic.clone();

            let Some(topic_info) = event_info.state.gossip_topics.get_mut(&topic) else {
                warn!(topic = %message.topic, "unknown topic hash");
                return;
            };

            if event_info.rate_limiting.exceeds_rate_limit(
                propagation_source,
                RateLimitId::Gossipsub(topic.clone()),
                &topic_info.rate_limit_config,
                event_info.now,
            ) {
                debug!(
                    %topic,
                    peer_id = %propagation_source,
                    max_requests = %topic_info.rate_limit_config.max_requests(),
                    time_window = ?topic_info.rate_limit_config.time_window(),
                    "Dropping gossipsub message - rate limit exceeded",
                );
                return;
            }

            if message.data.len() > topic_info.max_message_size {
                debug!(
                    %topic,
                    peer_id = %propagation_source,
                    message_size = message.data.len(),
                    max_message_size = topic_info.max_message_size,
                    "Rejecting gossipsub message - message too large",
                );
                event_info
                    .swarm
                    .behaviour_mut()
                    .gossipsub
                    .report_message_validation_result(
                        &message_id,
                        &propagation_source,
                        gossipsub::MessageAcceptance::Reject,
                    );
                return;
            }

            if !topic_info.validate
                && !event_info
                    .swarm
                    .behaviour_mut()
                    .gossipsub
                    .report_message_validation_result(
                        &message_id,
                        &propagation_source,
                        gossipsub::MessageAcceptance::Accept,
                    )
            {
                warn!(%topic, "validation failed even though message was immediately accepted");
            }

            if let Err(error) =
                topic_info
                    .output
                    .try_send((message, message_id, propagation_source))
            {
                error!(%topic, %error, "Failed to dispatch gossipsub message")
            }
        }
        gossipsub::Event::SlowPeer {
            peer_id,
            failed_messages,
        } => {
            warn!(%peer_id, ?failed_messages, "slow peer");
        }
        gossipsub::Event::Subscribed { peer_id, topic } => {
            trace!(%peer_id, %topic, "peer subscribed to topic");
        }
        gossipsub::Event::Unsubscribed { peer_id, topic } => {
            trace!(%peer_id, %topic, "peer unsubscribed");
        }
        gossipsub::Event::GossipsubNotSupported { peer_id } => {
            debug!(%peer_id, "gossipsub not supported");
        }
    }
}

fn handle_ping_event(event: ping::Event, event_info: EventInfo) {
    match event.result {
        Err(error) => {
            debug!(%error, peer_id = %event.peer, "Ping failed with peer");
            event_info
                .swarm
                .behaviour_mut()
                .pool
                .close_connection(event.peer, CloseReason::RemoteClosed);
        }
        Ok(duration) => {
            trace!(?duration, peer_id = %event.peer, "Ping completed");
        }
    };
}

fn handle_request_response_event(
    event: request_response::Event<Option<Vec<u8>>, Option<Vec<u8>>>,
    event_info: EventInfo,
) {
    match event {
        request_response::Event::Message {
            peer: peer_id,
            connection_id,
            message,
        } => match message {
            request_response::Message::Request {
                request_id,
                request,
                channel,
            } => handle_request_response_request(
                peer_id,
                connection_id,
                request_id,
                request,
                channel,
                event_info,
            ),
            request_response::Message::Response {
                request_id,
                response,
            } => handle_request_response_response(
                peer_id,
                connection_id,
                request_id,
                response,
                event_info,
            ),
        },
        request_response::Event::OutboundFailure {
            peer: peer_id,
            connection_id,
            request_id,
            error,
        } => handle_request_response_outbound_failure(
            peer_id,
            connection_id,
            request_id,
            error,
            event_info,
        ),
        request_response::Event::InboundFailure {
            peer: peer_id,
            connection_id,
            request_id,
            error,
        } => handle_request_response_inbound_failure(
            peer_id,
            connection_id,
            request_id,
            error,
            event_info,
        ),
        request_response::Event::ResponseSent { .. } => {}
    }
}

fn handle_request_response_request(
    peer_id: PeerId,
    connection_id: ConnectionId,
    request_id: InboundRequestId,
    request: Option<Vec<u8>>,
    channel: ResponseChannel<Option<Vec<u8>>>,
    event_info: EventInfo,
) {
    // We might get empty requests (None) because of our codec implementation
    let Some(request) = request else {
        return;
    };

    // Peek the request type, if it fails return as the request cannot be determined.
    let Ok(type_id) = peek_type(&request) else {
        debug!(%request_id, %peer_id, %connection_id, "Could not parse request type");
        return;
    };

    // Filter off sender if not alive.
    let sender_data = event_info
        .state
        .receive_requests
        .get(&type_id)
        .filter(|(sender, ..)| !sender.is_closed());

    // If we have a receiver, pass the request. Otherwise send a default empty response
    if let Some((sender, rate_limit_config)) = sender_data {
        if event_info.rate_limiting.exceeds_rate_limit(
            peer_id,
            RateLimitId::Request(type_id),
            rate_limit_config,
            event_info.now,
        ) {
            debug!(
                %type_id,
                %request_id,
                %peer_id,
                %connection_id,
                max_requests = %rate_limit_config.max_requests(),
                time_window = ?rate_limit_config.time_window(),
                "Denied request - exceeded max requests rate",
            );

            let response: Result<(), InboundRequestError> =
                Err(InboundRequestError::ExceedsRateLimit);
            if event_info
                .swarm
                .behaviour_mut()
                .request_response
                .send_response(channel, Some(response.serialize_to_vec()))
                .is_err()
            {
                error!(%type_id, %request_id, %peer_id, %connection_id, "Could not send rate limit error response");
            }
        } else {
            if type_id.requires_response() {
                event_info
                    .state
                    .response_channels
                    .insert(request_id, channel);
            } else {
                // Respond on behalf of the actual receiver because the actual receiver isn't interested in responding.
                let response: Result<(), InboundRequestError> = Ok(());
                if event_info
                    .swarm
                    .behaviour_mut()
                    .request_response
                    .send_response(channel, Some(response.serialize_to_vec()))
                    .is_err()
                {
                    error!(%type_id, %request_id, %peer_id, %connection_id, "Could not send auto response");
                }
            }
            if let Err(e) = sender.try_send((request.into(), request_id, peer_id)) {
                error!(%type_id, %request_id, %peer_id, %connection_id, error = %e, "Failed to dispatch request to handler");
            }
        }
    } else {
        trace!(%type_id, %request_id, %peer_id, %connection_id, "No request handler registered, replying with a 'NoReceiver' error");
        let err: Result<(), InboundRequestError> = Err(InboundRequestError::NoReceiver);
        if event_info
            .swarm
            .behaviour_mut()
            .request_response
            .send_response(channel, Some(err.serialize_to_vec()))
            .is_err()
        {
            error!(%type_id, %request_id, %peer_id, %connection_id, "Could not send default response");
        };

        // We remove it in case the channel was already closed.
        event_info.state.receive_requests.remove(&type_id);
    }
}

fn handle_request_response_response(
    _peer_id: PeerId,
    _connection_id: ConnectionId,
    request_id: OutboundRequestId,
    response: Option<Vec<u8>>,
    event_info: EventInfo,
) {
    // Taken before the early return below, so the entry cannot leak.
    #[cfg(feature = "metrics")]
    let initiated = event_info.state.requests_initiated.remove(&request_id);

    let Some(channel) = event_info.state.requests.remove(&request_id) else {
        debug!(%request_id, "No request found for response");
        return;
    };

    // We might get empty responses (None) because of the implementation of our codecs.
    let response = response
        .ok_or(RequestError::OutboundRequest(OutboundRequestError::Timeout))
        .map(|data| data.into());

    // The initiator of the request might no longer exist, so we
    // silently ignore any errors when delivering the response.
    channel.send(response).ok();

    #[cfg(feature = "metrics")]
    if let Some(instant) = initiated {
        event_info.metrics.note_response_time(instant.elapsed());
    }
}

fn handle_request_response_outbound_failure(
    peer_id: PeerId,
    connection_id: ConnectionId,
    request_id: OutboundRequestId,
    error: OutboundFailure,
    event_info: EventInfo,
) {
    error!(%request_id, %peer_id, %connection_id, %error, "Failed to send request to peer");

    // A failed request has no response time, but its start time must still be dropped.
    #[cfg(feature = "metrics")]
    event_info.state.requests_initiated.remove(&request_id);

    let Some(channel) = event_info.state.requests.remove(&request_id) else {
        debug!(%request_id, %connection_id, %peer_id, "No request found for outbound failure");
        return;
    };

    // The request initiator might no longer exist, so silently ignore
    // any errors while delivering the response.
    channel.send(Err(to_response_error(error))).ok();
}

fn handle_request_response_inbound_failure(
    peer_id: PeerId,
    connection_id: ConnectionId,
    request_id: InboundRequestId,
    error: InboundFailure,
    event_info: EventInfo,
) {
    error!(%request_id, %peer_id, %connection_id, %error, "Inbound request failed");
    event_info.state.response_channels.remove(&request_id);
}

fn perform_action(action: NetworkAction, swarm: &mut NimiqSwarm, state: &mut TaskState) {
    match action {
        NetworkAction::Dial { peer_id, output } => {
            let dial_opts = DialOpts::peer_id(peer_id)
                .condition(PeerCondition::Disconnected)
                .build();
            let result = swarm.dial(dial_opts).map_err(Into::into);

            // The initiator might no longer exist, so we silently ignore any errors here.
            output.send(result).ok();
        }
        NetworkAction::DialAddress { address, output } => {
            let dial_opts = DialOpts::unknown_peer_id().address(address).build();
            let result = swarm.dial(dial_opts).map_err(Into::into);
            output.send(result).ok();
        }
        #[cfg(feature = "full")]
        NetworkAction::DhtGet { key, output } => {
            dht::get_record(swarm, &mut state.dht, key, output)
        }
        #[cfg(feature = "full")]
        NetworkAction::DhtPut { key, value, output } => {
            dht::put_record(swarm, &mut state.dht, key, value, output)
        }
        #[cfg(not(feature = "full"))]
        NetworkAction::DhtGet { output, .. } => {
            output.send(Err(NetworkError::DhtDisabled)).ok();
        }
        #[cfg(not(feature = "full"))]
        NetworkAction::DhtPut { output, .. } => {
            output.send(Err(NetworkError::DhtDisabled)).ok();
        }
        NetworkAction::Subscribe {
            topic_name,
            buffer_size,
            validate,
            output,
            rate_limit_config,
            max_message_size,
        } => {
            let topic = gossipsub::IdentTopic::new(topic_name.clone());

            match swarm.behaviour_mut().gossipsub.subscribe(&topic) {
                // New subscription. Insert the sender into our subscription table.
                Ok(true) => {
                    let (tx, rx) = mpsc::channel(buffer_size);

                    state.gossip_topics.insert(
                        topic.hash(),
                        GossipsubTopicInfo {
                            output: tx,
                            validate,
                            rate_limit_config,
                            max_message_size,
                        },
                    );

                    let result = swarm
                        .behaviour_mut()
                        .gossipsub
                        .set_topic_params(topic, gossipsub::TopicScoreParams::default());
                    match result {
                        Ok(_) => output.send(Ok(rx)).ok(),
                        Err(e) => {
                            let error = NetworkError::TopicScoreParams {
                                topic_name: topic_name.clone(),
                                error: e,
                            };
                            output.send(Err(error)).ok()
                        }
                    };
                }

                // Apparently we're already subscribed.
                Ok(false) => {
                    let error = NetworkError::AlreadySubscribed {
                        topic_name: topic_name.clone(),
                    };
                    output.send(Err(error)).ok();
                }

                // Subscribe failed. Send back error.
                Err(e) => {
                    output.send(Err(e.into())).ok();
                }
            }
        }
        NetworkAction::Unsubscribe { topic_name, output } => {
            let topic = gossipsub::IdentTopic::new(topic_name.clone());

            if !state.gossip_topics.contains_key(&topic.hash()) {
                // If the topic wasn't in the topics list, we're not subscribed to it.
                let error = NetworkError::AlreadyUnsubscribed {
                    topic_name: topic_name.clone(),
                };
                output.send(Err(error)).ok();
                return;
            }

            let success = swarm.behaviour_mut().gossipsub.unsubscribe(&topic);
            drop(state.gossip_topics.remove(&topic.hash()).unwrap().output);
            // The initiator might no longer exist, so we silently ignore any errors here.
            let _ = output.send(if success {
                Ok(())
            } else {
                Err(NetworkError::AlreadyUnsubscribed {
                    topic_name: topic_name.clone(),
                })
            });
        }
        NetworkAction::Publish {
            topic_name,
            data,
            output,
        } => {
            let topic = gossipsub::IdentTopic::new(topic_name.clone());

            let result = swarm
                .behaviour_mut()
                .gossipsub
                .publish(topic, data)
                .map(|_| ())
                .or_else(|e| match e {
                    gossipsub::PublishError::Duplicate => Ok(()),
                    _ => Err(e),
                })
                .map_err(Into::into);

            // The initiator might no longer exist, so we silently ignore any errors here.
            output.send(result).ok();
        }
        NetworkAction::NetworkInfo { output } => {
            // The initiator might no longer exist, so we silently ignore any errors here.
            output.send(Swarm::network_info(swarm)).ok();
        }
        NetworkAction::ReceiveRequests {
            type_id,
            output,
            rate_limit_config,
        } => {
            state
                .receive_requests
                .insert(type_id, (output, rate_limit_config));
        }
        NetworkAction::SendRequest {
            peer_id,
            request,
            response_channel,
            output,
        } => {
            let request_id = swarm
                .behaviour_mut()
                .request_response
                .send_request(&peer_id, Some(request));

            state.requests.insert(request_id, response_channel);
            #[cfg(feature = "metrics")]
            state.requests_initiated.insert(request_id, Instant::now());

            // The request initiator might no longer exist, so we silently ignore any errors here.
            output.send(request_id).ok();
        }
        NetworkAction::SendResponse {
            request_id,
            response,
            output,
        } => {
            let Some(response_channel) = state.response_channels.remove(&request_id) else {
                error!(%request_id, "Tried to respond to a non existing request");
                // The request initiator might no longer exist, so we silently ignore any errors here.
                output.send(Err(NetworkError::UnknownRequestId)).ok();
                return;
            };

            let result = swarm
                .behaviour_mut()
                .request_response
                .send_response(response_channel, Some(response))
                .map_err(NetworkError::ResponseChannelClosed);

            // The request initiator might no longer exist, so we silently ignore any errors here.
            output.send(result).ok();
        }
        NetworkAction::ListenOn {
            listen_addresses,
            output,
        } => {
            let mut listener_ids = vec![];
            let result = listen_addresses.into_iter().try_for_each(|address| {
                let listener_id = Swarm::listen_on(swarm, address.clone())
                    .map_err(|error| NetworkError::Listen { address, error })?;
                listener_ids.push(listener_id);
                Ok(())
            });
            if result.is_err() {
                // Close the listeners opened before the failing address.
                for listener_id in listener_ids {
                    swarm.remove_listener(listener_id);
                }
            }
            output.send(result).ok();
        }
        NetworkAction::StartConnecting => {
            swarm.behaviour_mut().pool.start_connecting();
        }
        NetworkAction::ConnectPeersByServices {
            services,
            num_peers,
            output,
        } => {
            let peers_candidates = swarm
                .behaviour_mut()
                .pool
                .choose_peers_to_dial_by_services(services, num_peers);
            let mut successful_peers = vec![];

            for peer_id in peers_candidates {
                let dial_opts = DialOpts::peer_id(peer_id)
                    .condition(PeerCondition::Disconnected)
                    .build();
                if swarm.dial(dial_opts).is_ok() {
                    successful_peers.push(peer_id);
                }
            }

            output.send(successful_peers).ok();
        }
        NetworkAction::DisconnectPeer { peer_id, reason } => {
            swarm.behaviour_mut().pool.close_connection(peer_id, reason)
        }
    }
}

fn to_response_error(error: OutboundFailure) -> RequestError {
    match error {
        OutboundFailure::ConnectionClosed => {
            RequestError::OutboundRequest(OutboundRequestError::ConnectionClosed)
        }
        OutboundFailure::DialFailure => {
            RequestError::OutboundRequest(OutboundRequestError::DialFailure)
        }
        OutboundFailure::Timeout => RequestError::OutboundRequest(OutboundRequestError::Timeout),
        OutboundFailure::UnsupportedProtocols => {
            RequestError::OutboundRequest(OutboundRequestError::UnsupportedProtocols)
        }
        OutboundFailure::Io(error) => {
            RequestError::OutboundRequest(OutboundRequestError::Other(error.to_string()))
        }
    }
}
