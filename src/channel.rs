//! One TCP connection to the Drive Server (port 6690), upgraded to TLS with `encrypt_channel`.
//!
//! Request  = 8-byte header (`25 52 18 14`, version `0x46`, command byte, `00 00`) + one `PObject`.
//! Response = one bare `PObject` (no header). Keep-alive objects (`{"type":"keep_alive"}`) are
//! skipped; multi-part replies flagged with `@proto.body-continue` are merged.

use std::io::{BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

use crate::pmap;
use crate::pobject::{self, PObject};

pub const MAGIC: [u8; 4] = [0x25, 0x52, 0x18, 0x14];
/// Protocol 7.0 (`ProtoCheck` accepts 70..=79).
pub const PROTO_VERSION: u8 = 0x46;

/// Command bytes. The daemon's `ProtocolClient` sends almost everything as `REQUEST`; the UI's
/// `CloudStation::*` helpers use dedicated bytes for a few actions. Both are accepted by the server.
pub mod scmd {
    pub const REQUEST: u8 = 0x01;
    pub const AUTH: u8 = 0x12;
    pub const SSL: u8 = 0x16;
    pub const SERVER_INFO: u8 = 0x19;
    pub const LIST: u8 = 0x1a;
}

pub fn frame(cmd: u8, obj: &PObject) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(&MAGIC);
    buf.push(PROTO_VERSION);
    buf.push(cmd);
    buf.extend_from_slice(&[0, 0]); // pkt_len: always 0, the PObject is self-delimiting
    pobject::encode(obj, &mut buf)?;
    Ok(buf)
}

#[derive(Debug)]
pub struct ServerError {
    pub code: i64,
    pub reason: String,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hint = crate::errors::describe(self.code);
        write!(f, "server error {} ({:#x})", self.code, self.code)?;
        if !self.reason.is_empty() {
            write!(f, ": {}", self.reason)?;
        }
        if let Some(h) = hint {
            write!(f, " [{h}]")?;
        }
        Ok(())
    }
}
impl std::error::Error for ServerError {}

/// How to trust the NAS certificate. DSM usually presents a self-signed certificate, so the
/// official client pins the certificate's signature (`connection_table.ssl_signature`).
#[derive(Clone, Debug)]
pub enum TlsTrust {
    /// Accept only a certificate whose signature bytes equal these (same pin as the official client).
    PinnedSignature(Vec<u8>),
    /// Accept any certificate (prints a warning). The handshake itself is still verified.
    Insecure,
}

pub struct Channel {
    io: BufReader<StreamOwned<ClientConnection, TcpStream>>,
    /// Signature of the certificate the server presented (to show or to pin later).
    pub peer_cert_signature: Vec<u8>,
    pub trace: bool,
}

impl Channel {
    pub fn connect(host: &str, port: u16, trust: TlsTrust, timeout: Duration) -> Result<Self> {
        let addr = (host, port)
            .to_socket_addrs()
            .with_context(|| format!("cannot resolve {host}"))?
            .next()
            .ok_or_else(|| anyhow!("no address for {host}"))?;
        let mut tcp =
            TcpStream::connect_timeout(&addr, timeout).with_context(|| format!("cannot connect to {addr}"))?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(timeout))?;
        tcp.set_write_timeout(Some(timeout))?;

        // 1. Ask for TLS in clear text, then 2. run the TLS handshake on the same socket.
        tcp.write_all(&frame(scmd::SSL, &pmap! { "_action" => "encrypt_channel" })?)?;
        let resp = recv_one(&mut tcp, false, &mut None)?;
        check_error(&resp).context("server refused encrypt_channel")?;

        let seen = Arc::new(Mutex::new(Vec::new()));
        let verifier = Arc::new(PinVerifier {
            trust,
            seen: seen.clone(),
            provider: provider(),
        });
        let config = ClientConfig::builder_with_provider(Arc::new(provider()))
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        let name = ServerName::try_from(host.to_owned()).unwrap_or_else(|_| ServerName::IpAddress(addr.ip().into()));
        let conn = ClientConnection::new(Arc::new(config), name)?;
        let mut stream = StreamOwned::new(conn, tcp);
        while stream.conn.is_handshaking() {
            stream
                .conn
                .complete_io(&mut stream.sock)
                .context("TLS handshake failed")?;
        }
        let sig = seen.lock().map(|s| s.clone()).unwrap_or_default();
        Ok(Self {
            io: BufReader::new(stream),
            peer_cert_signature: sig,
            trace: false,
        })
    }

    pub fn set_read_timeout(&mut self, t: Duration) -> Result<()> {
        self.io.get_ref().sock.set_read_timeout(Some(t))?;
        Ok(())
    }

    /// Send one request and return the (merged) response, turning `{"error":…}` into an `Err`.
    pub fn request(&mut self, cmd: u8, obj: &PObject) -> Result<PObject> {
        let resp = self.request_raw(cmd, obj)?;
        check_error(&resp)?;
        Ok(resp)
    }

    /// Like `request` but returns error responses as data.
    pub fn request_raw(&mut self, cmd: u8, obj: &PObject) -> Result<PObject> {
        self.request_sink(cmd, obj, None)
    }

    /// Send a request whose reply may carry file content (tag 0x30/0x43): the bytes are streamed
    /// into `sink` while the rest of the reply is decoded. Error replies are returned as data.
    pub fn request_sink(&mut self, cmd: u8, obj: &PObject, mut sink: Option<&mut dyn Write>) -> Result<PObject> {
        if self.trace {
            eprintln!(">> cmd={cmd:#04x} {}", redact(obj).to_json());
        }
        let bytes = frame(cmd, obj)?;
        let w = self.io.get_mut();
        w.write_all(&bytes)?;
        w.flush()?;
        let resp = recv_merged(&mut self.io, self.trace, &mut sink)?;
        if self.trace {
            eprintln!("<< {}", redact(&resp).to_json());
        }
        Ok(resp)
    }
}

impl Channel {
    /// Two-frame request used for uploads: the header `PObject` (with `@proto.body-continue = 1`),
    /// then a body `PObject` (`@proto.type = "body"`) whose `Binary` values are streamed from
    /// `content`. Mirrors `ProtocolClient::SendRequestToChannel` in the official daemon.
    pub fn request_with_body(
        &mut self,
        cmd: u8,
        header: &PObject,
        body: &PObject,
        content: &mut dyn Read,
    ) -> Result<PObject> {
        let mut header = header.clone();
        if let Some(PObject::Map(p)) = match &mut header {
            PObject::Map(m) => m.get_mut("@proto"),
            _ => None,
        } {
            p.insert("body-continue".into(), PObject::from(true));
        }
        let mut body = body.clone();
        body.insert("@proto", crate::pmap! { "type" => "body", "body-continue" => false });
        if self.trace {
            eprintln!(">> cmd={cmd:#04x} {}", redact(&header).to_json());
            eprintln!(">> body {}", body.to_json());
        }
        let bytes = frame(cmd, &header)?;
        {
            let w = self.io.get_mut();
            w.write_all(&bytes)?;
            let mut bw = std::io::BufWriter::with_capacity(256 * 1024, &mut *w);
            pobject::encode_streaming(&body, &mut bw, content)?;
            bw.flush()?;
        }
        self.io.get_mut().flush()?;
        let resp = recv_merged(&mut self.io, self.trace, &mut None)?;
        if self.trace {
            eprintln!("<< {}", redact(&resp).to_json());
        }
        Ok(resp)
    }
}

fn recv_one<R: Read>(r: &mut R, trace: bool, sink: &mut Option<&mut dyn Write>) -> Result<PObject> {
    loop {
        // File content goes to `sink` when given, otherwise it is read and discarded.
        let obj = match sink {
            Some(w) => pobject::decode(r, Some(&mut **w))?,
            None => pobject::decode(r, None)?,
        };
        if obj.get("type").and_then(PObject::as_str) == Some("keep_alive") {
            if trace {
                eprintln!("<< keep_alive");
            }
            continue;
        }
        return Ok(obj);
    }
}

fn body_continue(o: &PObject) -> bool {
    o.path("@proto.body-continue")
        .and_then(PObject::as_bool)
        .unwrap_or(false)
}

fn recv_merged<R: Read>(r: &mut R, trace: bool, sink: &mut Option<&mut dyn Write>) -> Result<PObject> {
    let mut obj = recv_one(r, trace, sink)?;
    let mut more = body_continue(&obj);
    while more {
        let part = recv_one(r, trace, sink)?;
        more = body_continue(&part);
        merge_continuation(&mut obj, part);
    }
    Ok(obj)
}

/// Continuation frames carry more elements for the array fields of the first frame.
pub fn merge_continuation(base: &mut PObject, part: PObject) {
    let (PObject::Map(b), PObject::Map(p)) = (base, part) else {
        return;
    };
    for (k, v) in p {
        if k == "@proto" {
            continue;
        }
        match (b.get_mut(&k), v) {
            (Some(PObject::Array(dst)), PObject::Array(src)) => dst.extend(src),
            (None, v) => {
                b.insert(k, v);
            }
            _ => {}
        }
    }
}

pub fn check_error(resp: &PObject) -> Result<()> {
    match resp.get("error") {
        None | Some(PObject::Null) => Ok(()),
        Some(e) => {
            let code = e.get("code").and_then(PObject::as_i64).unwrap_or(-1);
            if code == 0 && e.get("reason").is_none() {
                return Ok(());
            }
            Err(ServerError {
                code,
                reason: e.str_or("reason", "").to_owned(),
            }
            .into())
        }
    }
}

/// Hide secrets in trace output.
pub fn redact(o: &PObject) -> PObject {
    match o {
        PObject::Map(m) => PObject::Map(
            m.iter()
                .map(|(k, v)| {
                    let secret = matches!(k.as_str(), "session" | "password" | "otp" | "renew_session" | "token");
                    let v = if secret && matches!(v, PObject::Str(s) if !s.is_empty()) {
                        PObject::Str("<redacted>".into())
                    } else {
                        redact(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        PObject::Array(a) => PObject::Array(a.iter().map(redact).collect()),
        x => x.clone(),
    }
}

// ---------------------------------------------------------------------------------------------
// TLS trust
// ---------------------------------------------------------------------------------------------

fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[derive(Debug)]
struct PinVerifier {
    trust: TlsTrust,
    seen: Arc<Mutex<Vec<u8>>>,
    provider: rustls::crypto::CryptoProvider,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let sig = cert_signature(end_entity).map_err(|e| rustls::Error::General(format!("bad certificate: {e}")))?;
        if let Ok(mut s) = self.seen.lock() {
            s.clone_from(&sig);
        }
        match &self.trust {
            TlsTrust::Insecure => Ok(ServerCertVerified::assertion()),
            TlsTrust::PinnedSignature(pin) if *pin == sig => Ok(ServerCertVerified::assertion()),
            TlsTrust::PinnedSignature(_) => Err(rustls::Error::General(
                "the NAS certificate does not match the pinned one (did the certificate change?)".into(),
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Extract `signatureValue` from an X.509 certificate (minimal DER walk:
/// `SEQUENCE { tbsCertificate SEQUENCE, signatureAlgorithm SEQUENCE, signatureValue BIT STRING }`).
pub fn cert_signature(der: &[u8]) -> Result<Vec<u8>> {
    let (tag, body, _) = der_tlv(der)?;
    if tag != 0x30 {
        bail!("certificate is not a SEQUENCE");
    }
    let (_, _, rest) = der_tlv(body)?; // tbsCertificate
    let (_, _, rest) = der_tlv(rest)?; // signatureAlgorithm
    let (tag, bits, _) = der_tlv(rest)?;
    if tag != 0x03 || bits.is_empty() {
        bail!("missing signature BIT STRING");
    }
    Ok(bits[1..].to_vec()) // skip the "unused bits" byte
}

fn der_tlv(b: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    if b.len() < 2 {
        bail!("truncated DER");
    }
    let tag = b[0];
    let (len, hdr) = if b[1] < 0x80 {
        (b[1] as usize, 2)
    } else {
        let n = (b[1] & 0x7f) as usize;
        if n == 0 || n > 4 || b.len() < 2 + n {
            bail!("bad DER length");
        }
        (b[2..2 + n].iter().fold(0usize, |a, &x| (a << 8) | x as usize), 2 + n)
    };
    if b.len() < hdr + len {
        bail!("truncated DER value");
    }
    Ok((tag, &b[hdr..hdr + len], &b[hdr + len..]))
}

/// `3b:7c:…` (as stored by the official client) → bytes.
pub fn parse_colon_hex(s: &str) -> Option<Vec<u8>> {
    s.trim().split(':').map(|h| u8::from_str_radix(h, 16).ok()).collect()
}

pub fn to_colon_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout() {
        let f = frame(0x12, &pmap! {}).unwrap();
        assert_eq!(&f[..8], &[0x25, 0x52, 0x18, 0x14, 0x46, 0x12, 0, 0]);
        assert_eq!(&f[8..], &[0x42, 0x40]);
    }

    #[test]
    fn keep_alive_skipped_and_continuations_merged() {
        let mut wire = Vec::new();
        pobject::encode(&pmap! { "type" => "keep_alive" }, &mut wire).unwrap();
        let first = pmap! {
            "@proto" => pmap! { "body-continue" => true },
            "items" => vec![PObject::Int(1)],
            "total" => 3u64,
        };
        pobject::encode(&first, &mut wire).unwrap();
        pobject::encode(
            &pmap! { "@proto" => pmap!{ "body-continue" => true }, "items" => vec![PObject::Int(2)] },
            &mut wire,
        )
        .unwrap();
        pobject::encode(
            &pmap! { "@proto" => pmap!{ "body-continue" => false }, "items" => vec![PObject::Int(3)] },
            &mut wire,
        )
        .unwrap();
        let got = recv_merged(&mut wire.as_slice(), false, &mut None).unwrap();
        assert_eq!(
            got.get("items"),
            Some(&PObject::Array(vec![1u64.into(), 2u64.into(), 3u64.into()]))
        );
        assert_eq!(got.u64_or("total", 0), 3);
    }

    #[test]
    fn error_detection() {
        assert!(check_error(&pmap! { "x" => 1u64 }).is_ok());
        assert!(check_error(&pmap! { "error" => PObject::Null }).is_ok());
        let e = check_error(&pmap! { "error" => pmap!{ "code" => 0x4001u64, "reason" => "bad" } }).unwrap_err();
        let se = e.downcast_ref::<ServerError>().unwrap();
        assert_eq!(se.code, 0x4001);
    }

    #[test]
    fn redaction() {
        let r = redact(&pmap! { "session" => "abc", "a" => pmap!{ "password" => "p" }, "path" => "/x" });
        assert_eq!(r.str_or("session", ""), "<redacted>");
        assert_eq!(r.path("a.password").and_then(PObject::as_str), Some("<redacted>"));
        assert_eq!(r.str_or("path", ""), "/x");
    }

    #[test]
    fn colon_hex() {
        assert_eq!(parse_colon_hex("3b:7c:00"), Some(vec![0x3b, 0x7c, 0]));
        assert_eq!(parse_colon_hex("zz"), None);
        assert_eq!(to_colon_hex(&[1, 0xab]), "01:ab");
    }

    #[test]
    fn der_signature_extraction() {
        // SEQUENCE { SEQUENCE{}, SEQUENCE{}, BIT STRING 00 aa bb }
        let der = [0x30, 0x09, 0x30, 0x00, 0x30, 0x00, 0x03, 0x03, 0x00, 0xaa, 0xbb];
        assert_eq!(cert_signature(&der).unwrap(), vec![0xaa, 0xbb]);
        // long-form length
        let mut long = vec![0x30, 0x81, 0x09];
        long.extend_from_slice(&der[2..]);
        assert_eq!(cert_signature(&long).unwrap(), vec![0xaa, 0xbb]);
        assert!(cert_signature(&[0x31, 0x00]).is_err());
    }
}
