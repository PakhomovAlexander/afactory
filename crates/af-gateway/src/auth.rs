//! Cryptographic ingress signing, constant-time verification, and `H_redelivery` hashing.

use crate::error::{GatewayError, Result};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

/// Header carrying the signed ingress UTC timestamp in milliseconds.
pub const HEADER_TIMESTAMP_MS: &str = "x-af-timestamp-ms";
/// Header carrying the HMAC-SHA256 signature (`sha256=<64-lowercase-hex>`).
pub const HEADER_SIGNATURE: &str = "x-af-signature";
/// Optional header carrying the caller-supplied delivery/idempotency identifier.
pub const HEADER_DELIVERY_ID: &str = "x-af-delivery-id";
/// Canonical default `Content-Type` used when the header is absent or empty.
pub const DEFAULT_CONTENT_TYPE: &str = "application/octet-stream";

const REDELIVERY_DOMAIN: &[u8] = b"af-gateway/redelivery@1\0";
const MAX_TOKEN_LEN: usize = 128;
const MAX_DELIVERY_ID_LEN: usize = 128;

/// Route kind for ingress requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressKind {
    Webhook,
    Upload,
}

impl IngressKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::Upload => "upload",
        }
    }
}

/// Validate a `host_wait_token` against the strict ASCII identifier allowlist.
pub fn validate_wait_token(token: &str) -> Result<()> {
    if token.is_empty()
        || token.len() > MAX_TOKEN_LEN
        || token == "."
        || token == ".."
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(GatewayError::InvalidWaitToken);
    }
    Ok(())
}

/// Validate an optional caller-supplied delivery identifier.
pub fn validate_delivery_id(delivery_id: &str) -> Result<()> {
    if delivery_id.is_empty()
        || delivery_id.len() > MAX_DELIVERY_ID_LEN
        || !delivery_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        return Err(GatewayError::InvalidDeliveryId);
    }
    Ok(())
}

/// Compute lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_lower_hex(&digest)
}

/// Canonicalize an optional HTTP `Content-Type` header value.
///
/// Trims whitespace, lowercases the media type and parameters, normalizes `; ` separators,
/// and falls back to [`DEFAULT_CONTENT_TYPE`] (`application/octet-stream`) when absent or empty.
pub fn canonicalize_content_type(raw: Option<&str>) -> String {
    let Some(value) = raw else {
        return DEFAULT_CONTENT_TYPE.to_string();
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return DEFAULT_CONTENT_TYPE.to_string();
    }
    let mut parts = trimmed.split(';').filter_map(|segment| {
        let seg = segment.trim();
        if seg.is_empty() {
            return None;
        }
        if let Some((k, v)) = seg.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_ascii_lowercase();
            if key.is_empty() {
                None
            } else {
                Some(format!("{key}={val}"))
            }
        } else {
            Some(seg.to_ascii_lowercase())
        }
    });
    let Some(first) = parts.next() else {
        return DEFAULT_CONTENT_TYPE.to_string();
    };
    let mut out = first;
    for param in parts {
        out.push_str("; ");
        out.push_str(&param);
    }
    out
}

/// Compute the deterministic `H_redelivery` digest for durable idempotent deduplication.
///
/// Keyed by `(route_kind, host_wait_token, delivery_key, canonical_content_type, body_sha256_hex)`
/// under domain `af-gateway/redelivery@1`. Note that the transport timestamp is intentionally
/// excluded so retries of the exact same delivery signed at a later instant inside `W` map to
/// the same `H_redelivery` and replay the original response without duplicating side effects.
pub fn compute_h_redelivery(
    kind: IngressKind,
    host_wait_token: &str,
    delivery_id: Option<&str>,
    content_type: &str,
    body_sha256_hex: &str,
) -> String {
    let canonical_ct = canonicalize_content_type(Some(content_type));
    let mut hasher = Sha256::new();
    hasher.update(REDELIVERY_DOMAIN);
    hasher.update(kind.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(host_wait_token.as_bytes());
    hasher.update([0]);
    if let Some(id) = delivery_id {
        hasher.update(b"id:");
        hasher.update(id.as_bytes());
    } else {
        hasher.update(b"body:");
        hasher.update(body_sha256_hex.as_bytes());
    }
    hasher.update([0]);
    hasher.update(canonical_ct.as_bytes());
    hasher.update([0]);
    hasher.update(body_sha256_hex.as_bytes());
    encode_lower_hex(&hasher.finalize())
}

/// Compute the canonical HMAC-SHA256 signature header value (`sha256=<hex>`).
pub fn sign_request(
    secret: &str,
    method: &str,
    path: &str,
    timestamp_ms: u64,
    delivery_id: Option<&str>,
    content_type: Option<&str>,
    body: &[u8],
) -> String {
    let body_hash = sha256_hex(body);
    sign_request_with_body_hash(
        secret,
        method,
        path,
        timestamp_ms,
        delivery_id,
        content_type,
        &body_hash,
    )
}

/// Compute the canonical HMAC-SHA256 signature header value from a precomputed body SHA-256 hex.
pub fn sign_request_with_body_hash(
    secret: &str,
    method: &str,
    path: &str,
    timestamp_ms: u64,
    delivery_id: Option<&str>,
    content_type: Option<&str>,
    body_sha256_hex: &str,
) -> String {
    let canonical_ct = canonicalize_content_type(content_type);
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(method.as_bytes());
    mac.update(b"\n");
    mac.update(path.as_bytes());
    mac.update(b"\n");
    mac.update(timestamp_ms.to_string().as_bytes());
    mac.update(b"\n");
    mac.update(delivery_id.unwrap_or("").as_bytes());
    mac.update(b"\n");
    mac.update(canonical_ct.as_bytes());
    mac.update(b"\n");
    mac.update(body_sha256_hex.as_bytes());
    let tag = mac.finalize().into_bytes();
    format!("sha256={}", encode_lower_hex(&tag))
}

/// Constant-time verification of `X-AF-Signature`.
#[allow(clippy::too_many_arguments)]
pub fn verify_signature(
    secret: &str,
    method: &str,
    path: &str,
    timestamp_ms: u64,
    delivery_id: Option<&str>,
    content_type: Option<&str>,
    body_sha256_hex: &str,
    provided_header: &str,
) -> Result<()> {
    let Some(provided_hex) = provided_header.strip_prefix("sha256=") else {
        return Err(GatewayError::Unauthorized(
            "signature must use sha256=<hex> format".to_string(),
        ));
    };
    let Some(provided_bytes) = decode_lower_hex_32(provided_hex) else {
        return Err(GatewayError::Unauthorized(
            "signature must be 64 lowercase hex characters".to_string(),
        ));
    };
    let expected = sign_request_with_body_hash(
        secret,
        method,
        path,
        timestamp_ms,
        delivery_id,
        content_type,
        body_sha256_hex,
    );
    let expected_hex = expected
        .strip_prefix("sha256=")
        .expect("sign_request_with_body_hash always prefixes sha256=");
    let expected_bytes =
        decode_lower_hex_32(expected_hex).expect("HMAC-SHA256 always yields 32 bytes");
    if bool::from(provided_bytes.ct_eq(&expected_bytes)) {
        Ok(())
    } else {
        Err(GatewayError::Unauthorized("signature mismatch".to_string()))
    }
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn decode_lower_hex_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for (idx, chunk) in bytes.chunks_exact(2).enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[idx] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}
