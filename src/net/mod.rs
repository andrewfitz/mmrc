//! Connections between the machines of a farm: identities, TLS 1.3 with the identity proven
//! inside the channel, and the bridge that carries an authenticated connection into a daemon's
//! Unix socket.

pub mod bridge;
pub mod direct;
pub mod identity;
pub mod iface;
pub mod machine;
pub mod netid;
pub mod netif;
pub mod pake;
pub mod tls;
pub mod vpn;
