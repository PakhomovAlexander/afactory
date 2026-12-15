//! Canonical JSON for embedded and content-addressed sub-receipts.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

use super::{MAX_BATCH_SIZE, MAX_SUB_RECEIPTS_BYTES, coordinator::SubReceipt, merkle};

// 1 relative index byte, 8 row count bytes and 32 SHA-256 bytes are encoded
// as 55 base64url characters. Each entry also needs two delimiters, quotes,
// and its array separator. The outer framing reserves a full 20-digit base.
const METADATA_BYTES: usize = 41;
const ENTRY_OVERHEAD: usize = 55 + 5;
const ARRAY_OVERHEAD: usize = 24;

pub(super) fn identifier_budget(count: usize) -> usize {
    ((MAX_SUB_RECEIPTS_BYTES - ARRAY_OVERHEAD) / count.max(1)).saturating_sub(ENTRY_OVERHEAD)
}

#[derive(Serialize)]
struct Borrowed<'a>(#[serde(serialize_with = "serialize")] &'a [SubReceipt]);

#[derive(Deserialize)]
struct Owned(#[serde(deserialize_with = "deserialize")] Vec<SubReceipt>);

pub(super) fn to_bytes(receipts: &[SubReceipt]) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&Borrowed(receipts))
}

pub(super) fn from_bytes(bytes: &[u8]) -> serde_json::Result<Vec<SubReceipt>> {
    serde_json::from_slice::<Owned>(bytes).map(|owned| owned.0)
}

pub(super) fn serialize<S: Serializer>(
    receipts: &[SubReceipt],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let base = receipts
        .iter()
        .map(|receipt| receipt.shard_idx)
        .min()
        .unwrap_or(0);
    let entries = receipts
        .iter()
        .map(|receipt| {
            let offset = u8::try_from(receipt.shard_idx - base).map_err(ser::Error::custom)?;
            merkle::validate_sha256_digest(&receipt.receipt_digest, "sub_receipt receipt_digest")
                .map_err(ser::Error::custom)?;
            merkle::validate_identifier(&receipt.shard_id, "sub_receipt shard_id")
                .map_err(ser::Error::custom)?;
            if let Some(code) = &receipt.error_code {
                merkle::validate_identifier(code, "sub_receipt error_code")
                    .map_err(ser::Error::custom)?;
            }

            let mut metadata = [0; METADATA_BYTES];
            metadata[0] = offset;
            metadata[1..9].copy_from_slice(&receipt.row_count.to_be_bytes());
            for (byte, hex) in metadata[9..]
                .iter_mut()
                .zip(receipt.receipt_digest.as_bytes()[7..].chunks_exact(2))
            {
                let nibble = |digit: u8| match digit {
                    b'0'..=b'9' => digit - b'0',
                    _ => digit - b'a' + 10,
                };
                *byte = (nibble(hex[0]) << 4) | nibble(hex[1]);
            }
            let marker = if receipt.is_dlq { '!' } else { ':' };
            Ok(format!(
                "{}{marker}{}:{}",
                URL_SAFE_NO_PAD.encode(metadata),
                receipt.shard_id,
                receipt.error_code.as_deref().unwrap_or_default(),
            ))
        })
        .collect::<Result<Vec<_>, S::Error>>()?;
    (base, entries).serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<SubReceipt>, D::Error> {
    let (base, entries): (u64, Vec<String>) = Deserialize::deserialize(deserializer)?;
    if entries.len() > MAX_BATCH_SIZE as usize {
        return Err(de::Error::custom("sub_receipts length exceeds 256"));
    }
    let identifier_budget = identifier_budget(entries.len());
    let mut receipts = Vec::with_capacity(entries.len());
    for entry in entries {
        let (encoded, identifiers) = entry
            .split_once([':', '!'])
            .ok_or_else(|| de::Error::custom("missing sub-receipt metadata delimiter"))?;
        let metadata = URL_SAFE_NO_PAD.decode(encoded).map_err(de::Error::custom)?;
        let metadata: [u8; METADATA_BYTES] = metadata
            .try_into()
            .map_err(|_| de::Error::custom("invalid sub-receipt metadata length"))?;
        let (shard_id, error_code) = identifiers
            .split_once(':')
            .ok_or_else(|| de::Error::custom("missing sub-receipt error code delimiter"))?;
        if shard_id.len() + error_code.len() > identifier_budget {
            return Err(de::Error::custom(
                "combined sub_receipt identifier bytes exceed batch allowance",
            ));
        }
        let shard_idx = base
            .checked_add(u64::from(metadata[0]))
            .ok_or_else(|| de::Error::custom("sub-receipt shard index overflow"))?;
        receipts.push(SubReceipt {
            shard_idx,
            shard_id: shard_id.to_owned(),
            row_count: u64::from_be_bytes(metadata[1..9].try_into().expect("fixed row count")),
            receipt_digest: format!("sha256:{}", af_contracts::hex::encode(&metadata[9..])),
            is_dlq: entry.as_bytes()[encoded.len()] == b'!',
            error_code: (!error_code.is_empty()).then(|| error_code.to_owned()),
        });
    }
    if receipts
        .iter()
        .map(|receipt| receipt.shard_idx)
        .min()
        .unwrap_or(0)
        != base
    {
        return Err(de::Error::custom("noncanonical sub-receipt base"));
    }
    Ok(receipts)
}
