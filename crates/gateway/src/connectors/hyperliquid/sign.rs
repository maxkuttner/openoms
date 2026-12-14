//! Hyperliquid's L1 action signing.
//!
//! An exchange action is msgpack-encoded with its fields in a fixed order. The nonce and
//! the vault flag are appended, and the keccak hash becomes the `connectionId` of a
//! "phantom agent". That agent is signed as EIP-712 typed data under the `Exchange`
//! domain (chain id 1337) with the API wallet's secp256k1 key.

use k256::ecdsa::SigningKey;
use sha3::{Digest, Keccak256};

/// A msgpack value whose maps keep their field order: the venue hashes the bytes.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Str(String),
    Bool(bool),
    UInt(u64),
    Map(Vec<(&'static str, Msg)>),
    Array(Vec<Msg>),
}

impl Msg {
    pub fn str(s: impl Into<String>) -> Msg {
        Msg::Str(s.into())
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Msg::Str(s) => encode_str(s, out),
            Msg::Bool(b) => out.push(if *b { 0xc3 } else { 0xc2 }),
            Msg::UInt(n) => encode_uint(*n, out),
            Msg::Map(fields) => {
                encode_len(fields.len(), 0x80, 0xde, 0xdf, out);
                for (k, v) in fields {
                    encode_str(k, out);
                    v.encode(out);
                }
            }
            Msg::Array(items) => {
                encode_len(items.len(), 0x90, 0xdc, 0xdd, out);
                for v in items {
                    v.encode(out);
                }
            }
        }
    }

    /// The same value as JSON, for the request body.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Msg::Str(s) => serde_json::Value::String(s.clone()),
            Msg::Bool(b) => serde_json::Value::Bool(*b),
            Msg::UInt(n) => serde_json::Value::from(*n),
            Msg::Map(fields) => {
                serde_json::Value::Object(fields.iter().map(|(k, v)| (k.to_string(), v.to_json())).collect())
            }
            Msg::Array(items) => serde_json::Value::Array(items.iter().map(Msg::to_json).collect()),
        }
    }
}

fn encode_str(s: &str, out: &mut Vec<u8>) {
    let n = s.len();
    if n < 32 {
        out.push(0xa0 | n as u8);
    } else if n < 0x100 {
        out.extend([0xd9, n as u8]);
    } else if n < 0x1_0000 {
        out.push(0xda);
        out.extend((n as u16).to_be_bytes());
    } else {
        out.push(0xdb);
        out.extend((n as u32).to_be_bytes());
    }
    out.extend(s.as_bytes());
}

fn encode_uint(n: u64, out: &mut Vec<u8>) {
    if n < 0x80 {
        out.push(n as u8);
    } else if n < 0x100 {
        out.extend([0xcc, n as u8]);
    } else if n < 0x1_0000 {
        out.push(0xcd);
        out.extend((n as u16).to_be_bytes());
    } else if n < 0x1_0000_0000 {
        out.push(0xce);
        out.extend((n as u32).to_be_bytes());
    } else {
        out.push(0xcf);
        out.extend(n.to_be_bytes());
    }
}

fn encode_len(n: usize, fix: u8, m16: u8, m32: u8, out: &mut Vec<u8>) {
    if n < 16 {
        out.push(fix | n as u8);
    } else if n < 0x1_0000 {
        out.push(m16);
        out.extend((n as u16).to_be_bytes());
    } else {
        out.push(m32);
        out.extend((n as u32).to_be_bytes());
    }
}

fn keccak(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Keccak256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// The hash the phantom agent carries: msgpack(action) ++ nonce ++ vault flag
/// (no vault) ++ the optional expiry.
pub fn action_hash(action: &Msg, nonce: u64, expires_after: Option<u64>) -> [u8; 32] {
    let mut bytes = Vec::new();
    action.encode(&mut bytes);
    bytes.extend(nonce.to_be_bytes());
    bytes.push(0);
    if let Some(e) = expires_after {
        bytes.push(0);
        bytes.extend(e.to_be_bytes());
    }
    keccak(&[&bytes])
}

/// The EIP-712 digest of the phantom agent `{source, connectionId}`.
fn agent_digest(connection_id: [u8; 32], mainnet: bool) -> [u8; 32] {
    let domain_type = keccak(&[b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)"]);
    let mut chain = [0u8; 32];
    chain[24..].copy_from_slice(&1337u64.to_be_bytes());
    let domain = keccak(&[&domain_type, &keccak(&[b"Exchange"]), &keccak(&[b"1"]), &chain, &[0u8; 32]]);
    let agent_type = keccak(&[b"Agent(string source,bytes32 connectionId)"]);
    let source: &[u8] = if mainnet { b"a" } else { b"b" };
    let agent = keccak(&[&agent_type, &keccak(&[source]), &connection_id]);
    keccak(&[&[0x19, 0x01], &domain, &agent])
}

/// `{r, s, v}` as the venue's request body takes them.
#[derive(Debug, Clone, PartialEq)]
pub struct Signature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

impl Signature {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({"r": self.r, "s": self.s, "v": self.v})
    }
}

/// A secp256k1 key from 32 hex bytes, with or without `0x`.
pub fn parse_key(hex_key: &str) -> Result<SigningKey, String> {
    let bytes = hex(hex_key.trim().trim_start_matches("0x")).ok_or("the private key is not hex")?;
    SigningKey::from_slice(&bytes).map_err(|_| "the private key is not a valid secp256k1 key".to_string())
}

/// The 0x address of a key: the last 20 bytes of keccak(uncompressed public key).
pub fn address(key: &SigningKey) -> String {
    let point = key.verifying_key().to_encoded_point(false);
    let h = keccak(&[&point.as_bytes()[1..]]);
    format!("0x{}", to_hex(&h[12..]))
}

pub fn sign_action(key: &SigningKey, action: &Msg, nonce: u64, expires_after: Option<u64>, mainnet: bool) -> Signature {
    let digest = agent_digest(action_hash(action, nonce, expires_after), mainnet);
    let (sig, recid) = key.sign_prehash_recoverable(&digest).expect("a 32-byte digest always signs");
    let bytes = sig.to_bytes();
    Signature {
        r: int_hex(&bytes[..32]),
        s: int_hex(&bytes[32..]),
        v: 27 + recid.to_byte(),
    }
}

/// A big-endian integer as 0x hex without leading zeros, as the venue SDK sends r and s.
fn int_hex(bytes: &[u8]) -> String {
    let h = to_hex(bytes);
    let h = h.trim_start_matches('0');
    format!("0x{}", if h.is_empty() { "0" } else { h })
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// A number as the venue's wire takes it: at most 8 decimals, no trailing zeros.
pub fn float_to_wire(x: f64) -> String {
    let s = format!("{x:.8}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTORS: &str = include_str!("testdata/signing_vectors.json");
    /// A throwaway key (the venue SDK's own examples use it); never funded.
    const KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";

    /// The JSON action as a `Msg`, field order as written in the vector file.
    fn msg(v: &serde_json::Value, order: &[&'static str]) -> Msg {
        match v {
            serde_json::Value::String(s) => Msg::Str(s.clone()),
            serde_json::Value::Bool(b) => Msg::Bool(*b),
            serde_json::Value::Number(n) => Msg::UInt(n.as_u64().unwrap()),
            serde_json::Value::Array(a) => Msg::Array(a.iter().map(|x| msg(x, order)).collect()),
            serde_json::Value::Object(o) => {
                let mut keys: Vec<&'static str> = order.iter().copied().filter(|k| o.contains_key(*k)).collect();
                assert_eq!(keys.len(), o.len(), "a key of {o:?} is missing from the order list");
                keys.dedup();
                Msg::Map(keys.into_iter().map(|k| (k, msg(&o[k], order))).collect())
            }
            serde_json::Value::Null => unreachable!(),
        }
    }

    /// Every key of the vectors, in the order the venue SDK writes them.
    const ORDER: &[&str] = &[
        "type", "orders", "cancels", "a", "b", "p", "s", "r", "t", "limit", "tif", "trigger", "isMarket", "triggerPx",
        "tpsl", "c", "o", "asset", "cloid", "grouping",
    ];

    #[test]
    fn signatures_match_the_venue_sdk() {
        let v: serde_json::Value = serde_json::from_str(VECTORS).unwrap();
        let key = parse_key(KEY).unwrap();
        assert_eq!(address(&key), v["address"].as_str().unwrap());
        for case in v["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let action = msg(&case["action"], ORDER);
            let mut packed = Vec::new();
            action.encode(&mut packed);
            assert_eq!(to_hex(&packed), case["msgpack"].as_str().unwrap(), "{name}: msgpack");
            let nonce = case["nonce"].as_u64().unwrap();
            assert_eq!(to_hex(&action_hash(&action, nonce, None)), case["hash"].as_str().unwrap(), "{name}: hash");
            let sig = sign_action(&key, &action, nonce, None, case["mainnet"].as_bool().unwrap());
            assert_eq!(sig.r, case["r"].as_str().unwrap(), "{name}: r");
            assert_eq!(sig.s, case["s"].as_str().unwrap(), "{name}: s");
            assert_eq!(sig.v as u64, case["v"].as_u64().unwrap(), "{name}: v");
        }
    }

    #[test]
    fn wire_numbers_match_the_venue_sdk() {
        let v: serde_json::Value = serde_json::from_str(VECTORS).unwrap();
        for (input, want) in v["wire"].as_object().unwrap() {
            assert_eq!(float_to_wire(input.parse().unwrap()), want.as_str().unwrap(), "{input}");
        }
    }
}
