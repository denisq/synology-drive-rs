//! Unofficial, read-only client library for the Synology Drive sync protocol (TCP 6690).
//! See `PROTOCOL.md` for the wire format and `CLI.md` for the command-line tool.

pub mod channel;
pub mod client;
pub mod errors;
pub mod fmt;
pub mod mirror;
pub mod official;
pub mod pobject;
pub mod profile;
pub mod service;
pub mod sync;
pub mod watch;
