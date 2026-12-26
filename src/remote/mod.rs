//! Distributed compilation across the machines of a farm.
//!
//! Portable: the transport and the peer protocol run on macOS and Linux, and what
//! differs per platform is behind `platform`.

pub mod alias;
pub mod archive;
pub mod basis;
pub mod crossing;
pub mod detach;
pub mod discovery;
pub mod estimate;
pub mod holds;
pub mod install;
pub mod job_client;
pub mod job_server;
pub mod leaf;
pub mod linkid;
pub mod metered;
pub mod named;
pub mod paths;
pub mod peers;
pub mod platform;
pub mod proto;
pub mod run;
pub mod server;
pub mod transport;
pub mod uplink;
pub mod winpaths;
pub mod xfer;
