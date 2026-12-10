//! `PObject` values and their `PStream` wire encoding.
//!
//! `PObject` is the JSON-like value type that Synology Drive Client and the Drive Server exchange.
//! The wire format (verified against the v8.2.1 / build 20062 `cloud-drive-daemon` disassembly and
//! live traffic, see `PROTOCOL.md`) is a tag-length-value encoding, big-endian throughout:
//!
//! | tag    | type      | encoding                                   |
//! |--------|-----------|--------------------------------------------|
//! | `0x00` | null      | `00 00`                                    |
//! | `0x01` | integer   | `01 <n: 1|2|4|8> <n bytes BE>` (unsigned)  |
//! | `0x10` | string    | `10 <u16 BE len> <bytes>`                  |
//! | `0x30` | binary    | `30 <u64 BE len> <raw bytes>`              |
//! | `0x41` | array     | `41 <values…> 40`                          |
//! | `0x42` | map       | `42 (<string key> <value>)… 40`            |
//! | `0x43` | binary_ex | `43 <map-like body with "binary"…> 40`     |
//!
//! Map keys that start with `_` are sent without the underscore (`_action` → `action`).
//!
//! The decoder and the test vectors are adapted from the MIT-licensed `sproto` crate by
//! Miguel Piedrafita (<https://github.com/m1guelpf/sproto>), rewritten for blocking I/O.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

pub const TAG_NULL: u8 = 0x00;
pub const TAG_INT: u8 = 0x01;
pub const TAG_STRING: u8 = 0x10;
pub const TAG_BINARY: u8 = 0x30;
pub const TAG_END: u8 = 0x40;
pub const TAG_ARRAY: u8 = 0x41;
pub const TAG_MAP: u8 = 0x42;
pub const TAG_BINARY_EX: u8 = 0x43;

/// Same limit as `PStream::RecvDispatch` in the official client.
pub const MAX_DEPTH: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PObject {
    Null,
    Int(u64),
    Str(String),
    Array(Vec<PObject>),
    Map(BTreeMap<String, PObject>),
    /// File content that was streamed to a sink (or skipped); only its length is kept.
    Binary {
        len: u64,
    },
    /// `binary_ex`: file content plus the hash the sender computed while streaming it.
    BinaryEx {
        len: u64,
        hash: String,
    },
}

impl From<&str> for PObject {
    fn from(s: &str) -> Self {
        Self::Str(s.to_owned())
    }
}
impl From<String> for PObject {
    fn from(s: String) -> Self {
        Self::Str(s)
    }
}
impl From<u64> for PObject {
    fn from(v: u64) -> Self {
        Self::Int(v)
    }
}
impl From<bool> for PObject {
    /// There is no boolean on the wire: the client sends `0`/`1` integers.
    fn from(v: bool) -> Self {
        Self::Int(u64::from(v))
    }
}
impl From<Vec<PObject>> for PObject {
    fn from(v: Vec<PObject>) -> Self {
        Self::Array(v)
    }
}

/// Build a `PObject::Map`: `pmap! { "k" => 1u64, "s" => "x" }`.
#[macro_export]
macro_rules! pmap {
    ($($k:expr => $v:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut m = std::collections::BTreeMap::<String, $crate::pobject::PObject>::new();
        $( m.insert($k.to_string(), $crate::pobject::PObject::from($v)); )*
        $crate::pobject::PObject::Map(m)
    }};
}

impl PObject {
    pub fn get(&self, key: &str) -> Option<&PObject> {
        match self {
            Self::Map(m) => m.get(key),
            _ => None,
        }
    }
    /// Follow a dotted path, e.g. `"error.code"`.
    pub fn path(&self, dotted: &str) -> Option<&PObject> {
        dotted.split('.').try_fold(self, |o, k| o.get(k))
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }
    /// Integers are unsigned on the wire; negative values arrive as 64-bit two's complement.
    pub fn as_i64(&self) -> Option<i64> {
        self.as_u64().map(|v| v as i64)
    }
    pub fn as_bool(&self) -> Option<bool> {
        self.as_u64().map(|v| v != 0)
    }
    pub fn as_array(&self) -> Option<&[PObject]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }
    pub fn as_map(&self) -> Option<&BTreeMap<String, PObject>> {
        match self {
            Self::Map(m) => Some(m),
            _ => None,
        }
    }
    pub fn insert(&mut self, key: &str, value: impl Into<PObject>) {
        if let Self::Map(m) = self {
            m.insert(key.to_owned(), value.into());
        }
    }
    pub fn remove(&mut self, key: &str) -> Option<PObject> {
        match self {
            Self::Map(m) => m.remove(key),
            _ => None,
        }
    }
    pub fn str_or<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.get(key).and_then(Self::as_str).unwrap_or(default)
    }
    pub fn u64_or(&self, key: &str, default: u64) -> u64 {
        self.get(key).and_then(Self::as_u64).unwrap_or(default)
    }

    /// Convert to JSON for `--json` output and debugging.
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::Value;
        match self {
            Self::Null => Value::Null,
            Self::Int(v) => Value::from(*v),
            Self::Str(s) => Value::from(s.as_str()),
            Self::Array(a) => Value::Array(a.iter().map(Self::to_json).collect()),
            Self::Map(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), v.to_json())).collect()),
            Self::Binary { len } => serde_json::json!({ "$binary_len": len }),
            Self::BinaryEx { len, hash } => serde_json::json!({ "$binary_len": len, "$hash": hash }),
        }
    }

    /// Convert from JSON (used by `raw` to build requests). `true`/`false` become 1/0.
    pub fn from_json(v: &serde_json::Value) -> Result<Self, String> {
        use serde_json::Value;
        Ok(match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::from(*b),
            Value::Number(n) => Self::Int(
                n.as_u64()
                    .ok_or_else(|| format!("only unsigned integers are supported: {n}"))?,
            ),
            Value::String(s) => Self::Str(s.clone()),
            Value::Array(a) => Self::Array(a.iter().map(Self::from_json).collect::<Result<_, _>>()?),
            Value::Object(o) => Self::Map(
                o.iter()
                    .map(|(k, v)| Ok((k.clone(), Self::from_json(v)?)))
                    .collect::<Result<_, String>>()?,
            ),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum CodecError {
    Io(io::Error),
    Format(String),
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Format(s) => write!(f, "malformed PObject: {s}"),
        }
    }
}
impl std::error::Error for CodecError {}
impl From<io::Error> for CodecError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn fmt_err(s: impl Into<String>) -> CodecError {
    CodecError::Format(s.into())
}

pub fn encode(obj: &PObject, out: &mut Vec<u8>) -> Result<(), CodecError> {
    match obj {
        PObject::Null => out.extend_from_slice(&[TAG_NULL, 0]),
        PObject::Int(v) => encode_int(*v, out),
        PObject::Str(s) => encode_str(s, out)?,
        PObject::Array(items) => {
            out.push(TAG_ARRAY);
            for it in items {
                encode(it, out)?;
            }
            out.push(TAG_END);
        }
        PObject::Map(m) => {
            out.push(TAG_MAP);
            for (k, v) in m {
                encode_str(k.strip_prefix('_').unwrap_or(k), out)?;
                encode(v, out)?;
            }
            out.push(TAG_END);
        }
        PObject::Binary { .. } | PObject::BinaryEx { .. } => {
            // Sending file content is an upload; this read-only client never does that.
            return Err(fmt_err("binary values cannot be sent by this client"));
        }
    }
    Ok(())
}

fn encode_int(v: u64, out: &mut Vec<u8>) {
    out.push(TAG_INT);
    if v < 0x100 {
        out.extend_from_slice(&[1, v as u8]);
    } else if v < 0x1_0000 {
        out.push(2);
        out.extend_from_slice(&(v as u16).to_be_bytes());
    } else if v < 0x1_0000_0000 {
        out.push(4);
        out.extend_from_slice(&(v as u32).to_be_bytes());
    } else {
        out.push(8);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn encode_str(s: &str, out: &mut Vec<u8>) -> Result<(), CodecError> {
    let len = u16::try_from(s.len()).map_err(|_| fmt_err(format!("string of {} bytes is too long", s.len())))?;
    out.push(TAG_STRING);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

/// Encode `obj` to `w`; a `Binary { len }` value is sent as tag 0x30 + u64 length followed by
/// exactly `len` bytes read from `content` (used for uploads: the file is streamed, not loaded).
pub fn encode_streaming(obj: &PObject, w: &mut dyn Write, content: &mut dyn Read) -> Result<(), CodecError> {
    match obj {
        PObject::Binary { len } => {
            w.write_all(&[TAG_BINARY])?;
            w.write_all(&len.to_be_bytes())?;
            let copied = io::copy(&mut content.take(*len), w)?;
            if copied != *len {
                return Err(fmt_err(format!("file content ended after {copied} of {len} bytes")));
            }
        }
        PObject::Array(items) => {
            w.write_all(&[TAG_ARRAY])?;
            for it in items {
                encode_streaming(it, w, content)?;
            }
            w.write_all(&[TAG_END])?;
        }
        PObject::Map(m) => {
            w.write_all(&[TAG_MAP])?;
            for (k, v) in m {
                let mut key = Vec::new();
                encode_str(k.strip_prefix('_').unwrap_or(k), &mut key)?;
                w.write_all(&key)?;
                encode_streaming(v, w, content)?;
            }
            w.write_all(&[TAG_END])?;
        }
        PObject::BinaryEx { .. } => return Err(fmt_err("binary_ex cannot be sent")),
        other => {
            let mut b = Vec::new();
            encode(other, &mut b)?;
            w.write_all(&b)?;
        }
    }
    Ok(())
}

pub fn to_bytes(obj: &PObject) -> Result<Vec<u8>, CodecError> {
    let mut v = Vec::new();
    encode(obj, &mut v)?;
    Ok(v)
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

/// Where file content (tag 0x30) goes while decoding. `None` means "discard but keep reading".
pub type BinarySink<'a> = Option<&'a mut dyn Write>;

pub fn decode<R: Read>(r: &mut R, sink: BinarySink<'_>) -> Result<PObject, CodecError> {
    let mut sink = sink;
    let tag = read_u8(r)?;
    decode_tagged(r, tag, 0, &mut sink)
}

pub fn from_bytes(mut b: &[u8]) -> Result<PObject, CodecError> {
    let obj = decode(&mut b, None)?;
    if !b.is_empty() {
        return Err(fmt_err(format!("{} trailing bytes", b.len())));
    }
    Ok(obj)
}

fn decode_tagged<R: Read>(r: &mut R, tag: u8, depth: usize, sink: &mut BinarySink<'_>) -> Result<PObject, CodecError> {
    if depth > MAX_DEPTH {
        return Err(fmt_err("nesting too deep"));
    }
    Ok(match tag {
        TAG_NULL => {
            read_u8(r)?;
            PObject::Null
        }
        TAG_INT => {
            let n = read_u8(r)?;
            let v = match n {
                1 => u64::from(read_u8(r)?),
                2 => u64::from(u16::from_be_bytes(read_arr(r)?)),
                4 => u64::from(u32::from_be_bytes(read_arr(r)?)),
                8 => u64::from_be_bytes(read_arr(r)?),
                _ => return Err(fmt_err(format!("invalid integer width {n}"))),
            };
            PObject::Int(v)
        }
        TAG_STRING => PObject::Str(read_string(r)?),
        TAG_BINARY => {
            let len = u64::from_be_bytes(read_arr(r)?);
            copy_binary(r, len, sink)?;
            PObject::Binary { len }
        }
        TAG_ARRAY => {
            let mut items = Vec::new();
            loop {
                let t = read_u8(r)?;
                if t == TAG_END {
                    break;
                }
                items.push(decode_tagged(r, t, depth + 1, sink)?);
            }
            PObject::Array(items)
        }
        TAG_MAP => {
            let mut m = BTreeMap::new();
            loop {
                let t = read_u8(r)?;
                if t == TAG_END {
                    break;
                }
                if t != TAG_STRING {
                    return Err(fmt_err(format!("map key has tag {t:#04x}, expected string")));
                }
                let k = read_string(r)?;
                let vt = read_u8(r)?;
                let v = decode_tagged(r, vt, depth + 1, sink)?;
                m.insert(k, v);
            }
            PObject::Map(m)
        }
        TAG_BINARY_EX => {
            let (mut len, mut hash) = (0, String::new());
            loop {
                let t = read_u8(r)?;
                if t == TAG_END {
                    break;
                }
                if t != TAG_STRING {
                    return Err(fmt_err(format!("binary_ex key has tag {t:#04x}")));
                }
                let k = read_string(r)?;
                let vt = read_u8(r)?;
                let v = decode_tagged(r, vt, depth + 1, sink)?;
                match (k.as_str(), v) {
                    ("binary", PObject::Binary { len: l }) => len = l,
                    ("send_hash", PObject::Str(h)) => hash = h,
                    _ => {}
                }
            }
            PObject::BinaryEx { len, hash }
        }
        TAG_END => return Err(fmt_err("unexpected end marker")),
        t => return Err(fmt_err(format!("unknown tag {t:#04x}"))),
    })
}

fn copy_binary<R: Read>(r: &mut R, len: u64, sink: &mut BinarySink<'_>) -> Result<(), CodecError> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut left = len;
    while left > 0 {
        let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        r.read_exact(&mut buf[..n])?;
        if let Some(w) = sink.as_mut() {
            w.write_all(&buf[..n])?;
        }
        left -= n as u64;
    }
    Ok(())
}

fn read_u8<R: Read>(r: &mut R) -> Result<u8, CodecError> {
    Ok(read_arr::<R, 1>(r)?[0])
}

fn read_arr<R: Read, const N: usize>(r: &mut R) -> Result<[u8; N], CodecError> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

fn read_string<R: Read>(r: &mut R) -> Result<String, CodecError> {
    let len = u16::from_be_bytes(read_arr(r)?) as usize;
    let mut b = vec![0u8; len];
    r.read_exact(&mut b)?;
    // Names on the NAS are UTF-8; keep going on the rare invalid byte instead of failing the listing.
    Ok(String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(o: &PObject) -> PObject {
        from_bytes(&to_bytes(o).unwrap()).unwrap()
    }

    #[test]
    fn null_wire() {
        assert_eq!(to_bytes(&PObject::Null).unwrap(), [0, 0]);
        assert_eq!(rt(&PObject::Null), PObject::Null);
    }

    #[test]
    fn integer_minimal_width() {
        let cases: &[(u64, &[u8])] = &[
            (0, &[1, 1, 0]),
            (255, &[1, 1, 0xff]),
            (256, &[1, 2, 1, 0]),
            (0xffff, &[1, 2, 0xff, 0xff]),
            (0x1_0000, &[1, 4, 0, 1, 0, 0]),
            (0xffff_ffff, &[1, 4, 0xff, 0xff, 0xff, 0xff]),
            (0x1_0000_0000, &[1, 8, 0, 0, 0, 1, 0, 0, 0, 0]),
            (u64::MAX, &[1, 8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        ];
        for (v, wire) in cases {
            assert_eq!(&to_bytes(&PObject::Int(*v)).unwrap(), wire, "value {v}");
            assert_eq!(rt(&PObject::Int(*v)), PObject::Int(*v));
        }
    }

    #[test]
    fn decoder_accepts_non_minimal_integers() {
        // The server may send small values in wide encodings.
        assert_eq!(from_bytes(&[1, 8, 0, 0, 0, 0, 0, 0, 0, 7]).unwrap(), PObject::Int(7));
        assert_eq!(from_bytes(&[1, 4, 0, 0, 0, 7]).unwrap(), PObject::Int(7));
    }

    #[test]
    fn negative_numbers_are_twos_complement() {
        let o = from_bytes(&[1, 8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe]).unwrap();
        assert_eq!(o.as_i64(), Some(-2));
    }

    #[test]
    fn string_wire() {
        assert_eq!(to_bytes(&"hé".into()).unwrap(), [0x10, 0, 3, b'h', 0xc3, 0xa9]);
        assert_eq!(rt(&"".into()), PObject::Str(String::new()));
    }

    #[test]
    fn long_strings_are_rejected() {
        assert!(to_bytes(&PObject::Str("x".repeat(70_000))).is_err());
    }

    #[test]
    fn map_keys_lose_leading_underscore_but_values_do_not() {
        let o = crate::pmap! { "_action" => "_x" };
        let b = to_bytes(&o).unwrap();
        assert_eq!(
            b,
            [
                0x42, 0x10, 0, 6, b'a', b'c', b't', b'i', b'o', b'n', 0x10, 0, 2, b'_', b'x', 0x40
            ]
        );
    }

    #[test]
    fn nested_roundtrip() {
        let o = crate::pmap! {
            "a" => vec![PObject::Int(1), "two".into(), PObject::Null, crate::pmap!{ "x" => true }],
            "b" => crate::pmap! { "c" => 1_700_000_000_000u64 },
        };
        assert_eq!(rt(&o), o);
    }

    #[test]
    fn bool_is_integer() {
        assert_eq!(to_bytes(&PObject::from(true)).unwrap(), [1, 1, 1]);
    }

    #[test]
    fn binary_goes_to_sink_and_trailing_fields_survive() {
        let mut w = vec![TAG_MAP];
        encode_str("data", &mut w).unwrap();
        w.push(TAG_BINARY);
        w.extend_from_slice(&5u64.to_be_bytes());
        w.extend_from_slice(b"hello");
        encode_str("hash", &mut w).unwrap();
        encode_str("abc", &mut w).unwrap();
        w.push(TAG_END);
        let mut sink = Vec::new();
        let o = decode(&mut w.as_slice(), Some(&mut sink)).unwrap();
        assert_eq!(sink, b"hello");
        assert_eq!(o.get("data"), Some(&PObject::Binary { len: 5 }));
        assert_eq!(o.str_or("hash", ""), "abc");
    }

    #[test]
    fn binary_without_sink_is_skipped() {
        let mut w = vec![TAG_BINARY];
        w.extend_from_slice(&3u64.to_be_bytes());
        w.extend_from_slice(b"abc");
        assert_eq!(from_bytes(&w).unwrap(), PObject::Binary { len: 3 });
    }

    #[test]
    fn binary_ex_captures_hash_in_either_order() {
        for hash_first in [true, false] {
            let mut w = vec![TAG_BINARY_EX];
            let push_hash = |w: &mut Vec<u8>| {
                encode_str("send_hash", w).unwrap();
                encode_str("h1", w).unwrap();
            };
            if hash_first {
                push_hash(&mut w);
            }
            encode_str("binary", &mut w).unwrap();
            w.push(TAG_BINARY);
            w.extend_from_slice(&2u64.to_be_bytes());
            w.extend_from_slice(b"ok");
            if !hash_first {
                push_hash(&mut w);
            }
            w.push(TAG_END);
            assert_eq!(
                from_bytes(&w).unwrap(),
                PObject::BinaryEx {
                    len: 2,
                    hash: "h1".into()
                }
            );
        }
    }

    #[test]
    fn malformed_inputs_fail() {
        for bad in [
            &[][..],
            &[0xff],
            &[1, 3, 0, 0, 0],
            &[1, 4, 0, 1],
            &[0x10, 0, 5, b'h'],
            &[TAG_ARRAY, 1, 1, 1],
            &[TAG_MAP, TAG_INT, 1, 1, TAG_END],
            &[TAG_END],
        ] {
            assert!(from_bytes(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn trailing_bytes_are_an_error() {
        assert!(from_bytes(&[0, 0, 0]).is_err());
    }

    #[test]
    fn depth_limit() {
        let mut w = vec![TAG_ARRAY; 300];
        w.extend(vec![TAG_END; 300]);
        assert!(from_bytes(&w).is_err());
    }

    #[test]
    fn streaming_encoder_sends_file_content() {
        let obj = crate::pmap! { "file" => crate::pmap! { "data" => PObject::Binary { len: 5 }, "size" => 5u64 } };
        let mut out = Vec::new();
        encode_streaming(&obj, &mut out, &mut &b"hello world"[..]).unwrap();
        let mut sink = Vec::new();
        let back = decode(&mut out.as_slice(), Some(&mut sink)).unwrap();
        assert_eq!(sink, b"hello");
        assert_eq!(back.path("file.data"), Some(&PObject::Binary { len: 5 }));
        assert_eq!(back.path("file.size").and_then(PObject::as_u64), Some(5));
        // too little content is an error, not a short frame
        assert!(encode_streaming(&obj, &mut Vec::new(), &mut &b"hi"[..]).is_err());
    }

    #[test]
    fn binary_cannot_be_encoded() {
        assert!(to_bytes(&PObject::Binary { len: 1 }).is_err());
    }

    #[test]
    fn json_roundtrip() {
        let j = serde_json::json!({"a": [1, "x", null, true], "b": {"c": 2}});
        let o = PObject::from_json(&j).unwrap();
        assert_eq!(
            o.path("a"),
            Some(&PObject::Array(vec![
                1u64.into(),
                "x".into(),
                PObject::Null,
                1u64.into()
            ]))
        );
        assert_eq!(o.path("b.c").and_then(PObject::as_u64), Some(2));
        assert_eq!(o.to_json()["b"]["c"], 2);
    }
}
