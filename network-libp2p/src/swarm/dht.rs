//! Swarm handling of the Kademlia DHT.

use std::{collections::HashMap, num::NonZeroU8, time::Duration};

use libp2p::{
    kad::{
        self, store::RecordStore, BootstrapError, BootstrapOk, GetRecordError, GetRecordOk,
        InboundRequest, Mode, ProgressStep, PutRecordError, PutRecordOk, QueryId, QueryResult,
        QueryStats, Quorum, Record,
    },
    swarm::ConnectionId,
    PeerId, Swarm,
};
use nimiq_network_interface::network::NetworkEvent;
use tokio::sync::oneshot;

use super::{EventInfo, NimiqSwarm};
use crate::{
    dht::DhtRecord,
    rate_limiting::{RateLimitConfig, RateLimitId},
    NetworkError,
};

/// DHT bootstrap state
#[derive(Default, PartialEq)]
pub(crate) enum DhtBootStrapState {
    /// DHT bootstrap has been started
    #[default]
    NotStarted,
    /// DHT bootstrap has been started
    Started,
    /// DHT bootstrap has been completed
    Completed,
}

/// DHT results obtained for a specific query ID
pub(crate) struct DhtResults {
    /// Number of records obtained
    pub(crate) count: u8,
    /// Best value obtained so far
    pub(crate) best_value: DhtRecord,
    /// Other (outdated) values obtained
    pub(crate) outdated_values: Vec<DhtRecord>,
}

/// The DHT related state of the swarm task.
#[derive(Default)]
pub(crate) struct DhtState {
    /// Senders for DHT (kad) put operations
    pub(crate) puts: HashMap<QueryId, oneshot::Sender<Result<(), NetworkError>>>,
    /// Senders for DHT (kad) get operations
    pub(crate) gets: HashMap<QueryId, oneshot::Sender<Result<Vec<u8>, NetworkError>>>,
    /// Get results for DHT (kad) get operation
    pub(crate) get_results: HashMap<QueryId, DhtResults>,
    /// DHT (kad) has been bootstrapped
    pub(crate) bootstrap_state: DhtBootStrapState,
    /// DHT (kad) is in server mode
    pub(crate) server_mode: bool,
    /// DHT quorum value
    pub(crate) quorum: u8,
}

impl DhtState {
    pub(crate) fn new(force_server_mode: bool, quorum: NonZeroU8) -> Self {
        Self {
            server_mode: force_server_mode,
            quorum: quorum.into(),
            ..Default::default()
        }
    }
}

/// Bootstraps Kademlia if we're performing our first connection.
pub(super) fn bootstrap_if_needed(swarm: &mut NimiqSwarm, state: &mut DhtState) {
    if state.bootstrap_state == DhtBootStrapState::NotStarted {
        debug!("Bootstrapping DHT");
        if swarm.behaviour_mut().dht.bootstrap().is_err() {
            error!("Bootstrapping DHT error: No known peers");
        }
        state.bootstrap_state = DhtBootStrapState::Started;
    }
}

/// Starts a DHT get query for `key`, resolving `output` once the query finishes.
pub(super) fn get_record(
    swarm: &mut NimiqSwarm,
    state: &mut DhtState,
    key: Vec<u8>,
    output: oneshot::Sender<Result<Vec<u8>, NetworkError>>,
) {
    let query_id = swarm.behaviour_mut().dht.get_record(key.into());
    state.gets.insert(query_id, output);
}

/// Starts a DHT put query for `key` and `value`, resolving `output` once the query finishes.
pub(super) fn put_record(
    swarm: &mut NimiqSwarm,
    state: &mut DhtState,
    key: Vec<u8>,
    value: Vec<u8>,
    output: oneshot::Sender<Result<(), NetworkError>>,
) {
    let local_peer_id = Swarm::local_peer_id(swarm);

    let record = Record {
        key: key.into(),
        value,
        publisher: Some(*local_peer_id),
        expires: None, // This only affects local storage. Records are replicated with configured TTL.
    };

    match swarm.behaviour_mut().dht.put_record(record, Quorum::One) {
        Ok(query_id) => {
            // Remember put operation to resolve when we receive a `QueryResult::PutRecord`
            state.puts.insert(query_id, output);
        }
        Err(e) => {
            output.send(Err(e.into())).ok();
        }
    }
}

/// Per-peer rate limit for inbound DHT `PutRecord` requests.
///
/// The window matches the Kademlia replication interval configured in
/// [`Config::new`] (60s). The limit is deliberately generous: the DHT holds at
/// most a few hundred validator records (`Policy::SLOTS`), so legitimate
/// replication and caching pushes from a single peer stay well below it, while
/// a malicious peer is capped to roughly one verification per second.
const DHT_PUT_RATE_LIMIT: RateLimitConfig = RateLimitConfig::new(64, Duration::from_secs(60));

fn store_dht_record<K>(
    dht_get_results: &mut HashMap<K, DhtResults>,
    id: K,
    dht_record: DhtRecord,
) -> u8
where
    K: Eq + std::hash::Hash,
{
    let results = dht_get_results.entry(id).or_insert_with(|| DhtResults {
        count: 0,
        best_value: dht_record.clone(),
        outdated_values: vec![],
    });

    results.count += 1;

    if dht_record > results.best_value {
        results.outdated_values.push(results.best_value.clone());
        results.best_value = dht_record;
    } else if dht_record < results.best_value {
        results.outdated_values.push(dht_record);
    }

    results.count
}

pub(super) fn handle_dht_event(event: kad::Event, event_info: EventInfo) {
    match event {
        kad::Event::OutboundQueryProgressed {
            id,
            result: QueryResult::GetRecord(result),
            stats,
            step,
        } => handle_dht_get(id, result, stats, step, event_info),

        kad::Event::OutboundQueryProgressed {
            id,
            result: QueryResult::PutRecord(result),
            stats,
            step,
        } => handle_dht_put_record(id, result, stats, step, event_info),

        kad::Event::OutboundQueryProgressed {
            id,
            result: QueryResult::Bootstrap(result),
            stats,
            step,
        } => handle_dht_bootstrap(id, result, stats, step, event_info),

        kad::Event::InboundRequest {
            request:
                InboundRequest::PutRecord {
                    source,
                    connection,
                    record: Some(record),
                },
        } => handle_dht_inbound_put(source, connection, record, event_info),

        kad::Event::ModeChanged { new_mode } => handle_dht_mode_change(new_mode, event_info),

        _ => {}
    }
}

fn abort_dht_get(
    id: QueryId,
    step: ProgressStep,
    error: NetworkError,
    reason: &'static str,
    event_info: &mut EventInfo,
) {
    if let Some(mut query) = event_info.swarm.behaviour_mut().dht.query_mut(&id) {
        query.finish();
    }

    event_info.state.dht.get_results.remove(&id);

    if let Some(output) = event_info.state.dht.gets.remove(&id) {
        if output.send(Err(error)).is_err() {
            error!(query_id = ?id, ?step, "could not send aborted get record query result to channel");
        }
    } else {
        warn!(query_id = ?id, ?step, %reason, "GetRecord query abort for unknown query ID");
    }
}

fn handle_dht_get(
    id: QueryId,
    result: Result<GetRecordOk, GetRecordError>,
    _stats: QueryStats,
    step: ProgressStep,
    mut event_info: EventInfo,
) {
    if !event_info.state.dht.gets.contains_key(&id)
        && !event_info.state.dht.get_results.contains_key(&id)
    {
        debug!(query_id = ?id, ?step, "Ignoring stale GetRecord query progress");
        return;
    }

    match result {
        Ok(GetRecordOk::FoundRecord(record)) => {
            // Verify incoming record
            let dht_record = match event_info.dht_verifier.verify(&record.record) {
                Ok(record) => record,
                Err(error) => {
                    warn!(?error, "DHT record verification failed");
                    abort_dht_get(
                        id,
                        step,
                        NetworkError::DhtGetVerificationFailed,
                        "DHT get record verification failed",
                        &mut event_info,
                    );
                    return;
                }
            };

            let count = store_dht_record(&mut event_info.state.dht.get_results, id, dht_record);
            // Check if we already have a quorum
            if count == event_info.state.dht.quorum {
                if let Some(mut query) = event_info.swarm.behaviour_mut().dht.query_mut(&id) {
                    query.finish();
                } else {
                    warn!(
                        query_id = ?id,
                        ?step,
                        "Quorum reached but DHT query already removed from Kademlia pool"
                    );
                }
            }
        }
        Ok(GetRecordOk::FinishedWithNoAdditionalRecord { cache_candidates }) => {
            // Remove the query, send the best result to the application layer
            // and push the best result to the cache candidates

            let Some(results) = event_info.state.dht.get_results.remove(&id) else {
                warn!(
                    query_id = ?id,
                    "DHT query finished without any verified record"
                );

                if let Some(output) = event_info.state.dht.gets.remove(&id) {
                    if output.send(Err(NetworkError::DhtNoValidRecord)).is_err() {
                        error!(query_id = ?id, error = "receiver hung up", "could not send get record query result to channel");
                    }
                } else {
                    warn!(query_id = ?id, ?step, "GetRecord query result for unknown query ID");
                }
                return;
            };

            let signed_best_record = results.best_value.clone().get_signed_record();
            // Send the best result to the application layer
            if let Some(output) = event_info.state.dht.gets.remove(&id) {
                if output.send(Ok(signed_best_record.clone().value)).is_err() {
                    error!(query_id = ?id, error = "receiver hung up", "could not send get record query result to channel");
                }
            } else {
                warn!(query_id = ?id, ?step, "GetRecord query result for unknown query ID");
            }

            if !results.outdated_values.is_empty() {
                // Now push the best value to the outdated peers
                let outdated_peers = results
                    .outdated_values
                    .iter()
                    .map(|dht_record| dht_record.get_peer_id());
                event_info.swarm.behaviour_mut().dht.put_record_to(
                    signed_best_record.clone(),
                    outdated_peers,
                    Quorum::One,
                );
            }

            // Push the best result to the cache candidates
            if !cache_candidates.is_empty() {
                let peers = cache_candidates.iter().map(|(_, &peer_id)| peer_id);
                event_info.swarm.behaviour_mut().dht.put_record_to(
                    signed_best_record,
                    peers,
                    Quorum::One,
                );
            }
        }
        Err(error) => {
            if let Some(output) = event_info.state.dht.gets.remove(&id) {
                if output.send(Err(error.clone().into())).is_err() {
                    error!(query_id = ?id, query_error=?error, error = "receiver hung up", "could not send get record query result error to channel");
                }
            } else {
                warn!(query_id = ?id, ?step, query_error=?error, "GetRecord query result error for unknown query ID");
            }
            event_info.state.dht.get_results.remove(&id);
        }
    }
}

fn handle_dht_put_record(
    id: QueryId,
    result: Result<PutRecordOk, PutRecordError>,
    _stats: QueryStats,
    _step: ProgressStep,
    event_info: EventInfo,
) {
    // dht_put resolved
    if let Some(output) = event_info.state.dht.puts.remove(&id) {
        if output.send(result.map(|_| ()).map_err(Into::into)).is_err() {
            error!(query_id = ?id, error = "receiver hung up", "could not send put record query result to channel");
        }
    } else {
        warn!(query_id = ?id, "PutRecord query result for unknown query ID");
    }
}

fn handle_dht_bootstrap(
    _id: QueryId,
    result: Result<BootstrapOk, BootstrapError>,
    _stats: QueryStats,
    _step: ProgressStep,
    event_info: EventInfo,
) {
    match result {
        Ok(result) => {
            if result.num_remaining != 0 {
                return;
            }
            debug!(?result, "DHT bootstrap successful");
            event_info.state.dht.bootstrap_state = DhtBootStrapState::Completed;
            if event_info.state.dht.server_mode {
                let _ = event_info.events_tx.send(NetworkEvent::DhtReady);
            }
        }
        Err(e) => error!(error = %e, "DHT bootstrap error"),
    }
}

fn handle_dht_inbound_put(
    source: PeerId,
    _connection: ConnectionId,
    record: Record,
    event_info: EventInfo,
) {
    // Rate limit inbound puts per peer before doing any verification work, so a
    // single peer cannot starve the swarm task with record verifications.
    if event_info.rate_limiting.exceeds_rate_limit(
        source,
        RateLimitId::DhtPutRecord,
        &DHT_PUT_RATE_LIMIT,
        event_info.now,
    ) {
        debug!(
            %source,
            max_requests = %DHT_PUT_RATE_LIMIT.max_requests(),
            time_window = ?DHT_PUT_RATE_LIMIT.time_window(),
            "Dropping DHT PutRecord - rate limit exceeded",
        );
        return;
    }

    // Verify incoming record
    let dht_record = match event_info.dht_verifier.verify(&record) {
        Ok(record) => record,
        Err(error) => {
            warn!(?error, "DHT record verification failed");
            return;
        }
    };

    // Now verify that we should overwrite it because it's better than the one we have
    let mut overwrite = true;
    let store = event_info.swarm.behaviour_mut().dht.store_mut();
    if let Some(current_record) = store.get(&record.key)
        && let Ok(current_dht_record) = DhtRecord::try_from(&current_record.into_owned())
        && current_dht_record > dht_record
    {
        overwrite = false;
    }
    if overwrite && store.put(record).is_err() {
        error!("Could not store record in DHT record store");
    }
}

fn handle_dht_mode_change(new_mode: Mode, event_info: EventInfo) {
    debug!(%new_mode, "DHT mode changed");
    if new_mode == Mode::Server {
        event_info.state.dht.server_mode = true;
        if event_info.state.dht.bootstrap_state == DhtBootStrapState::Completed {
            let _ = event_info.events_tx.send(NetworkEvent::DhtReady);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use libp2p::kad::{Record, RecordKey};
    use nimiq_keys::Address;
    use nimiq_network_interface::validator_record::ValidatorRecord;

    use super::{store_dht_record, DhtResults};
    use crate::dht::DhtRecord;

    fn test_dht_record(timestamp: u64, key_suffix: u8) -> DhtRecord {
        let peer_id = libp2p::PeerId::random();
        let validator_record = ValidatorRecord::new(peer_id, Address::default(), timestamp);
        let record = Record {
            key: RecordKey::new(&[key_suffix]),
            value: vec![key_suffix],
            publisher: Some(peer_id),
            expires: None,
        };

        DhtRecord::Validator(peer_id, validator_record, record)
    }

    #[test]
    fn stores_first_verified_record_even_if_query_already_progressed() {
        let mut results = HashMap::<u8, DhtResults>::new();
        let record = test_dht_record(10, 1);

        let count = store_dht_record(&mut results, 7, record.clone());

        assert_eq!(count, 1);

        let stored = results.get(&7).expect("record should initialize results");
        assert_eq!(stored.count, 1);
        assert!(stored.best_value == record);
        assert!(stored.outdated_values.is_empty());
    }

    #[test]
    fn keeps_newest_record_and_tracks_outdated_ones() {
        let mut results = HashMap::<u8, DhtResults>::new();
        let older = test_dht_record(10, 1);
        let newer = test_dht_record(20, 2);

        store_dht_record(&mut results, 3, older.clone());
        let count = store_dht_record(&mut results, 3, newer.clone());

        assert_eq!(count, 2);

        let stored = results.get(&3).expect("query results should exist");
        assert_eq!(stored.count, 2);
        assert!(stored.best_value == newer);
        assert!(stored.outdated_values == vec![older]);
    }
}
