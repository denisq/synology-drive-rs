//! Unofficial, read-only client library for the Synology Drive sync protocol (TCP 6690).
// rustls deprecates its `ring` provider (no post-quantum key exchange); the NAS speaks TLS 1.2/1.3
// with classic key exchange, and `ring` avoids the much heavier aws-lc build.
#![allow(deprecated)]
//! See `PROTOCOL.md` for the wire format and `CLI.md` for the command-line tool.

pub mod channel;
pub mod client;
pub mod errors;
pub mod fileprovider;
pub mod fmt;
pub mod mirror;
pub mod official;
pub mod paths;
pub mod platform;
pub mod pobject;
pub mod profile;
pub mod quickconnect;
pub mod recent;
pub mod service;
pub mod sharing;
pub mod sync;
pub mod watch;
