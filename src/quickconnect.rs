//! QuickConnect: turn a QuickConnect ID (e.g. `mynas`) into addresses to try for the Drive
//! service, the way the official client's `conn-finder` does (stages SmartDNS / DDNS).
//!
//! The directory is `https://global.quickconnect.to/Serv.php`, command `get_server_info`, service
//! id `cloudstation` (Drive's sync port). Its reply lists the NAS's LAN interfaces, its external
//! IP and DDNS name, the Drive port (`service.port`, 6690) and the router's forwarded port
//! (`service.ext_port`, e.g. via UPnP), plus SmartDNS host names. Relay servers
//! (`relay_ip`/`relay_port`, for a NAS with no forwarded port) need a tunnel request to
//! `env.control_host` and are not implemented yet.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub host: String,
    pub port: u16,
    /// "lan", "lan-dns", "wan", "ddns", "wan-dns"
    pub kind: &'static str,
}

/// A QuickConnect ID is a bare name: letters, digits and dashes, no dots or colons.
pub fn looks_like_id(s: &str) -> bool {
    let s = s.strip_prefix("qc:").unwrap_or(s);
    !s.is_empty()
        && s.len() <= 63
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !s.chars().all(|c| c.is_ascii_digit())
        && s != "localhost"
}

/// Query the QuickConnect directory for `id`.
pub fn lookup(id: &str) -> Result<Value> {
    let id = id.strip_prefix("qc:").unwrap_or(id);
    let _ = rustls::crypto::ring::default_provider().install_default();
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::Rustls)
                .root_certs(ureq::tls::RootCerts::WebPki)
                .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .build(),
        )
        .build()
        .new_agent();
    let body = json!([{
        "version": 1, "command": "get_server_info", "stop_when_error": "false",
        "stop_when_success": "false", "id": "cloudstation", "serverID": id, "is_gofile": false,
    }]);
    let mut resp = agent
        .post("https://global.quickconnect.to/Serv.php")
        .send_json(&body)
        .context("QuickConnect directory not reachable")?;
    let v: Value = resp.body_mut().read_json().context("unexpected QuickConnect reply")?;
    let first = v.get(0).cloned().unwrap_or(v);
    match first.get("errno").and_then(Value::as_i64) {
        Some(0) => Ok(first),
        Some(4) => bail!("QuickConnect ID {id:?} is unknown or its NAS is offline (errno 4)"),
        e => bail!("QuickConnect lookup for {id:?} failed (errno {e:?})"),
    }
}

/// Addresses to try, best first: LAN, then the router's forwarded port on the WAN side.
pub fn candidates(info: &Value) -> Vec<Candidate> {
    let s = |v: &Value| v.as_str().map(str::to_owned);
    let port = info.pointer("/service/port").and_then(Value::as_u64).unwrap_or(6690) as u16;
    let ext = info.pointer("/service/ext_port").and_then(Value::as_u64).unwrap_or(0) as u16;
    let mut out = Vec::new();
    let mut push = |host: Option<String>, port: u16, kind: &'static str| {
        if let Some(host) = host.filter(|h| !h.is_empty() && h != "NULL" && h != "0.0.0.0")
            && port != 0
            && !out.iter().any(|c: &Candidate| c.host == host && c.port == port)
        {
            out.push(Candidate { host, port, kind });
        }
    };
    for i in info
        .pointer("/server/interface")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        push(i.get("ip").and_then(s), port, "lan");
    }
    for h in info
        .pointer("/smartdns/lan")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        push(s(h), port, "lan-dns");
    }
    let wan = info.pointer("/server/external/ip").and_then(s);
    let ddns = info.pointer("/server/ddns").and_then(s);
    let wan_dns = info.pointer("/smartdns/external").and_then(s);
    for p in [ext, port] {
        push(wan.clone(), p, "wan");
        push(ddns.clone(), p, "ddns");
        push(wan_dns.clone(), p, "wan-dns");
    }
    out
}

/// True when the directory offers a relay for this service (not supported yet).
pub fn relay_only(info: &Value) -> bool {
    info.pointer("/service/relay_ip").is_some()
        && info.pointer("/service/ext_port").and_then(Value::as_u64).unwrap_or(0) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        // Shape of a real `cloudstation` reply, with documentation addresses.
        json!({
            "errno": 0,
            "server": {
                "ddns": "mynas.example.net",
                "external": { "ip": "203.0.113.7", "ipv6": "::" },
                "interface": [ { "ip": "192.0.2.15", "name": "eth0" } ],
            },
            "service": { "port": 6690, "ext_port": 50443 },
            "smartdns": {
                "lan": ["192-0-2-15.MYNAS.direct.quickconnect.to"],
                "external": "syn4-abc-203-0-113-7.mynas.direct.quickconnect.to",
            },
        })
    }

    #[test]
    fn ids() {
        for ok in ["mynas", "qc:mynas", "my-nas-2"] {
            assert!(looks_like_id(ok), "{ok}");
        }
        for no in [
            "192.0.2.15",
            "nas.local",
            "localhost",
            "",
            "12345",
            "a:b",
            "host.example.com",
        ] {
            assert!(!looks_like_id(no), "{no}");
        }
    }

    #[test]
    fn candidate_order_lan_first_then_forwarded_port() {
        let c = candidates(&sample());
        let got: Vec<String> = c.iter().map(|c| format!("{}:{}:{}", c.kind, c.host, c.port)).collect();
        assert_eq!(
            got,
            [
                "lan:192.0.2.15:6690",
                "lan-dns:192-0-2-15.MYNAS.direct.quickconnect.to:6690",
                "wan:203.0.113.7:50443",
                "ddns:mynas.example.net:50443",
                "wan-dns:syn4-abc-203-0-113-7.mynas.direct.quickconnect.to:50443",
                "wan:203.0.113.7:6690",
                "ddns:mynas.example.net:6690",
                "wan-dns:syn4-abc-203-0-113-7.mynas.direct.quickconnect.to:6690",
            ]
        );
    }

    #[test]
    fn no_forwarded_port_means_relay_only() {
        let mut v = sample();
        v["service"] = json!({ "port": 6690, "ext_port": 0, "relay_ip": "198.51.100.1", "relay_port": 36743 });
        assert!(relay_only(&v));
        assert!(!relay_only(&sample()));
    }
}
