//! Validate the native bootstrap ticket used by the static-Iroh Matrix fixture.

use std::net::SocketAddr;

use anyhow::{Context, ensure};
use eidetica::sync::DatabaseTicket;
use iroh_tickets::{Ticket, endpoint::EndpointTicket};

fn main() -> anyhow::Result<()> {
    let [ticket, expected]: [String; 2] =
        std::env::args()
            .skip(1)
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| anyhow::anyhow!("usage: iroh_ticket_probe TICKET EXPECTED_SOCKET"))?;
    let expected: SocketAddr = expected.parse().context("invalid expected socket")?;
    let ticket: DatabaseTicket = ticket.parse().context("invalid database ticket")?;
    let hints = ticket.addresses();
    ensure!(
        !hints.iter().any(|hint| hint.transport_type == "http"),
        "unexpected HTTP hint in static-Iroh ticket"
    );
    let [hint] = hints else {
        anyhow::bail!("expected exactly one static-Iroh hint");
    };
    ensure!(hint.transport_type == "iroh", "expected an Iroh hint");
    let endpoint = EndpointTicket::decode_string(&hint.address)?;
    let address = endpoint.endpoint_addr();
    ensure!(
        address.addrs.len() == 1 && address.ip_addrs().copied().eq([expected]),
        "expected only direct UDP at {expected}, got {:?}",
        address.addrs
    );
    println!("static-Iroh ticket: direct UDP at {expected}, no relay or HTTP hint");
    Ok(())
}
