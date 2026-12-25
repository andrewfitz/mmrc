//! The farm's exchanges other than peer sessions, served on the farm port after the TLS
//! handshake and the identity proof: joins, PIN proofs, upgrades, questions.

use crate::daemon::listen::Arrival;
use crate::daemon::state::State;
use crate::net::identity::PublicKey;
use crate::net::tls::{Intent, ServerStream};
use std::net::SocketAddr;

/// Serve `intent` for the client proven as `key`, from `from`, arrived as `arrival` says.
pub fn serve(
    state: &State,
    stream: ServerStream,
    key: PublicKey,
    intent: Intent,
    from: SocketAddr,
    arrival: Arrival,
) {
    match intent {
        Intent::Join => crate::farm::join::serve_code(state, stream, key, from),
        Intent::Token => crate::farm::join::serve_token(state, stream, key, from),
        Intent::Ask => crate::farm::nearby::serve_ask(state, stream, key, from),
        Intent::Pin => crate::farm::pin::serve(state, stream, key, from),
        Intent::PrivateJoin => crate::farm::nearby::serve_private_join(state, stream, key, from),
        Intent::Upgrade => crate::farm::upgrade_exchange::serve(state, stream, key, from, arrival),
        Intent::Peer => tracing::debug!("farm connection from {from}: a peer session here"),
    }
}
