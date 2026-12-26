pub mod config;
pub mod discovery;
pub mod engine;
pub mod http;
pub mod library;
pub mod links;
pub mod metainfo;
mod mount;
mod server;
pub mod store;

pub use server::CrabServer;

/// Fixed resource limits and a smaller HTTP interface for OpenWrt.
pub const ROUTER_LITE: bool = cfg!(feature = "router-lite");

pub const VERSION: &str = concat!("CrabServer ", env!("CARGO_PKG_VERSION"));
pub const API_VERSION: &str = "CrabServer/1";
