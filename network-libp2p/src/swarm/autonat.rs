//! Swarm handling of AutoNAT.

use libp2p::autonat;

use super::EventInfo;
use crate::autonat::NatStatus;

pub(super) fn handle_autonat_client_event(
    event: autonat::v2::client::Event,
    event_info: EventInfo,
) {
    log::trace!(?event, "AutoNAT outbound probe");
    match event.result {
        Ok(_) => event_info
            .state
            .nat_status
            .set_address_nat(event.tested_addr, NatStatus::Public),
        Err(_) => event_info
            .state
            .nat_status
            .set_address_nat(event.tested_addr, NatStatus::Private),
    }
}

pub(super) fn handle_autonat_server_event(
    event: autonat::v2::server::Event,
    _event_info: EventInfo,
) {
    log::trace!(?event, "AutoNAT inbound probe");
}
