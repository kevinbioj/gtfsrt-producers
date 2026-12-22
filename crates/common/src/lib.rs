//! What the GTFS-RT producers have in common.

pub mod feed;
#[cfg(feature = "gtfs")]
pub mod gtfs;
pub mod gtfs_rt;
pub mod http;
pub mod live;
#[cfg(feature = "gtfs")]
pub mod location;
pub mod rate_limit;
pub mod runtime;
pub mod server;
#[cfg(feature = "siri-soap")]
pub mod siri_soap;
