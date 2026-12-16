//! 256-ary incremental content-addressed (CAS) Merkle tree for `for_batch` frontiers.
//!
//! Guarantees:
//! - Compaction-schedule independence: compacting `[0]` then `[1]` produces the exact
//!   same root digest and reachable CAS node graph as compacting `[0, 1]` together.
//! - Order-preserving 256-ary tree persisted in Etcd CAS at `/af/v2/cas/merkle/<digest>`.
//! - `O(log_256(N))` CAS reads and at most 6 new CAS nodes per `<= 64`-receipt slice,
//!   keeping every compaction commit within a single atomic Etcd Txn (`<= 128` ops).
//! - Full cryptographic reconstruction and `ManifestRef` generation from any root digest.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::approval::ManifestRef;

use super::{
    Error, MAX_COMPACTION_TXN_BYTES, MAX_SUB_RECEIPTS_BYTES, Result,
    backend::{Compare, EtcdBackend, TxnOp, TxnRequest},
    bitmap_cas_key, bitmap_chunk_cas_key,
    coordinator::{BatchReceipt, SubReceipt},
    merkle_cas_key,
    mvcc::{self, MvccBudget},
    sub_receipt_wire, sub_receipts_cas_key,
};

/// Fixed fanout for the 256-ary CAS Merkle tree.
pub const MERKLE_FANOUT: usize = 256;
pub const MERKLE_LEAF_SCHEMA: &str = "afl/merkle-leaf@2";
pub const MERKLE_NODE_SCHEMA: &str = "afl/merkle-node@2";
pub const SUB_RECEIPTS_CAS_SCHEMA: &str = "afl/sub-receipts-cas@3";
pub const BITMAP_CHUNK_INDEX_SCHEMA: &str = "afl/roaring-bitmap-chunks@2";

/// Standard portable Roaring32 serialization cookie (no run containers).
const ROARING_SERIAL_COOKIE_NO_RUNCONTAINER: u32 = 12346;
/// Cardinality threshold above which a Roaring32 16-bit container uses a 1024x64-bit bitmap.
const ROARING_ARRAY_MAX_SIZE: usize = 4096;

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Canonical content payload hashed to produce a leaf digest.
///
/// Intentionally excludes ephemeral fencing metadata (`owner_epoch`, `generation`)
/// so the Merkle frontier is deterministic across owner failovers and crash recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct CanonicalLeafPayload<'a> {
    schema: &'static str,
    batch_idx: u64,
    shard_start: u64,
    shard_end: u64,
    row_count: u64,
    receipt_digest: &'a str,
    is_dlq: bool,
    sub_receipts: &'a [SubReceipt],
}

/// Serialized CAS `sub_receipts[]` payload ready to be committed atomically inside
/// the compaction Etcd Txn at `/af/v2/cas/sub_receipts/<digest>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedSubReceipts {
    pub digest: String,
    pub key: String,
    pub bytes: Vec<u8>,
}

/// Compute content-addressed digest for a canonical `sub_receipts[]` payload:
/// `SHA256("afl/sub-receipts-cas@3" || canonical_json)`.
pub fn compute_sub_receipts_digest(canonical_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(SUB_RECEIPTS_CAS_SCHEMA.as_bytes());
    hasher.update(canonical_bytes);
    format!("sha256:{}", hex_lower(&hasher.finalize()))
}

/// Validate strict `sha256:<64 lowercase hex chars>` digest syntax.
pub fn validate_sha256_digest(value: &str, field: &'static str) -> Result<()> {
    let valid = value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if !valid {
        return Err(Error::Invalid(field));
    }
    Ok(())
}

/// Validate strict AFL `Identifier` syntax: non-empty ASCII `[A-Za-z_][A-Za-z0-9_.-]*`.
pub fn validate_identifier(value: &str, field: &'static str) -> Result<()> {
    let bytes = value.as_bytes();
    let valid = bytes
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !valid {
        return Err(Error::Invalid(field));
    }
    Ok(())
}

/// Combined ASCII byte allowance for a shard ID and its optional error code.
pub fn sub_receipt_identifier_budget(
    count: usize,
    _last_shard_idx: u64,
    _batch_rows: u64,
) -> usize {
    sub_receipt_wire::identifier_budget(count)
}

/// Validate that `sub_receipts` (when non-empty, or whenever `is_dlq == true`) cover
/// `[shard_start, shard_end)` with exact 1-to-1 coverage — no gaps, no overlaps, no
/// duplicate shard IDs — that their `row_count` values sum to `row_count`, and that
/// every quarantined shard (`is_dlq == true`) carries complete per-shard quarantine
/// metadata (`shard_id`, valid `error_code`, `receipt_digest`).
pub fn validate_sub_receipts_coverage(
    shard_start: u64,
    shard_end: u64,
    row_count: u64,
    is_dlq: bool,
    sub_receipts: &[SubReceipt],
) -> Result<()> {
    if shard_end <= shard_start {
        return Err(Error::Invalid("shard range must be non-empty"));
    }
    if sub_receipts.is_empty() {
        if is_dlq {
            return Err(Error::Invalid(
                "DLQ receipt must include per-shard sub_receipts metadata",
            ));
        }
        return Ok(());
    }
    let expected_len = usize::try_from(shard_end - shard_start)
        .map_err(|_| Error::Invalid("shard range overflow"))?;
    if sub_receipts.len() != expected_len || expected_len > super::MAX_BATCH_SIZE as usize {
        return Err(Error::Invalid(
            "sub_receipts must cover [shard_start, shard_end) without gaps or overlaps",
        ));
    }
    let identifier_budget = sub_receipt_identifier_budget(expected_len, shard_end - 1, row_count);
    let mut seen_idx = vec![false; expected_len];
    let mut seen_ids = BTreeSet::new();
    let mut any_dlq = false;
    let mut sub_row_sum = 0u64;
    for sub in sub_receipts {
        if sub
            .shard_id
            .len()
            .saturating_add(sub.error_code.as_ref().map_or(0, String::len))
            > identifier_budget
        {
            return Err(Error::Invalid(
                "combined sub_receipt identifier bytes exceed batch allowance",
            ));
        }
        validate_identifier(&sub.shard_id, "sub_receipt shard_id")?;
        validate_sha256_digest(&sub.receipt_digest, "sub_receipt receipt_digest")?;
        sub_row_sum = sub_row_sum
            .checked_add(sub.row_count)
            .ok_or(Error::Invalid("sub_receipts row_count sum overflow"))?;
        if sub.is_dlq {
            any_dlq = true;
            let code = sub.error_code.as_deref().ok_or(Error::Invalid(
                "DLQ sub_receipt must carry valid error_code",
            ))?;
            validate_identifier(code, "DLQ sub_receipt error_code")?;
        } else if let Some(code) = sub.error_code.as_deref() {
            validate_identifier(code, "sub_receipt error_code")?;
        }
        if sub.shard_idx < shard_start || sub.shard_idx >= shard_end {
            return Err(Error::Invalid(
                "sub_receipt shard_idx outside [shard_start, shard_end)",
            ));
        }
        let offset = (sub.shard_idx - shard_start) as usize;
        if seen_idx[offset] || !seen_ids.insert(sub.shard_id.as_str()) {
            return Err(Error::Invalid(
                "sub_receipts contain duplicate shard_idx or shard_id",
            ));
        }
        seen_idx[offset] = true;
    }
    if sub_row_sum != row_count {
        return Err(Error::Invalid(
            "sub_receipts row_count sum does not match batch row_count",
        ));
    }
    if is_dlq && !any_dlq {
        return Err(Error::Invalid(
            "DLQ receipt must include at least one quarantined sub_receipt",
        ));
    }
    Ok(())
}

/// Encode `sub_receipts` canonically for CAS persistence at `/af/v2/cas/sub_receipts/<digest>`.
pub fn encode_sub_receipts_cas(sub_receipts: &[SubReceipt]) -> Result<PersistedSubReceipts> {
    let bytes = encode_sub_receipts(sub_receipts)?;
    validate_sub_receipts_payload(sub_receipts)?;
    let digest = compute_sub_receipts_digest(&bytes);
    let key = sub_receipts_cas_key(&digest)?;
    Ok(PersistedSubReceipts { digest, key, bytes })
}

pub(super) fn encode_sub_receipts(sub_receipts: &[SubReceipt]) -> Result<Vec<u8>> {
    let bytes = sub_receipt_wire::to_bytes(sub_receipts)
        .map_err(|_| Error::Invalid("sub_receipts serialization"))?;
    if bytes.len() > MAX_SUB_RECEIPTS_BYTES {
        return Err(Error::SubReceiptsTooLarge {
            actual: bytes.len(),
            max: MAX_SUB_RECEIPTS_BYTES,
        });
    }
    Ok(bytes)
}

/// Load and cryptographically verify a persisted `sub_receipts[]` payload from CAS.
pub fn load_sub_receipts<B: EtcdBackend>(backend: &B, digest: &str) -> Result<Vec<SubReceipt>> {
    let key = sub_receipts_cas_key(digest)?;
    let entry = backend.get(&key)?.ok_or_else(|| Error::NotFound {
        resource: "sub_receipts CAS entry",
        key: key.clone(),
    })?;
    let actual = compute_sub_receipts_digest(&entry.value);
    if actual != digest {
        return Err(Error::CorruptState {
            key,
            detail: format!("sub_receipts CAS digest mismatch: expected {digest}, got {actual}"),
        });
    }
    let invalid = |detail| Error::CorruptState {
        key: key.clone(),
        detail,
    };
    if entry.value.len() > MAX_SUB_RECEIPTS_BYTES {
        return Err(invalid(
            "sub_receipts CAS must be smaller than 48 KiB".into(),
        ));
    }
    let subs = sub_receipt_wire::from_bytes(&entry.value)
        .map_err(|e| invalid(format!("invalid sub_receipts JSON: {e}")))?;
    validate_sub_receipts_payload(&subs).map_err(|e| invalid(e.to_string()))?;
    if encode_sub_receipts(&subs).map_err(|error| invalid(error.to_string()))? != entry.value {
        return Err(invalid("noncanonical sub_receipts CAS encoding".into()));
    }
    Ok(subs)
}

// A CAS value carries no batch totals. Derive them from the payload before
// applying the same constraints as the out-of-slot batch receipt.
fn validate_sub_receipts_payload(subs: &[SubReceipt]) -> Result<()> {
    let Some(first) = subs.first() else {
        return Ok(());
    };
    if subs.len() > super::MAX_BATCH_SIZE as usize {
        return Err(Error::Invalid(
            "sub_receipts CAS exceeds maximum batch size",
        ));
    }
    let (mut start, mut last, mut rows) = (first.shard_idx, first.shard_idx, 0u64);
    let mut dlq = false;
    for sub in subs {
        start = start.min(sub.shard_idx);
        last = last.max(sub.shard_idx);
        rows = rows
            .checked_add(sub.row_count)
            .ok_or(Error::Invalid("sub_receipts row count overflow"))?;
        dlq |= sub.is_dlq;
    }
    let end = last
        .checked_add(1)
        .ok_or(Error::Invalid("sub_receipts shard range overflow"))?;
    validate_sub_receipts_coverage(start, end, rows, dlq, subs)
}

/// Canonical leaf entry stored inside a level-0 256-ary [`MerkleNode::LeafPage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MerkleLeafEntry {
    pub batch_idx: u64,
    pub shard_start: u64,
    pub shard_end: u64,
    pub row_count: u64,
    pub admitted_rows: u64,
    pub dlq_rows: u64,
    pub receipt_digest: String,
    pub is_dlq: bool,
    pub dlq_shards: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_receipts_digest: Option<String>,
    pub leaf_digest: String,
}

impl MerkleLeafEntry {
    /// Build a canonical, fence-independent leaf entry (and optional CAS `sub_receipts`
    /// payload) from a [`BatchReceipt`].
    pub fn from_receipt(receipt: &BatchReceipt) -> Result<(Self, Option<PersistedSubReceipts>)> {
        validate_sha256_digest(&receipt.receipt_digest, "receipt_digest")?;
        validate_sub_receipts_coverage(
            receipt.shard_start,
            receipt.shard_end,
            receipt.row_count,
            receipt.is_dlq,
            &receipt.sub_receipts,
        )?;

        let payload = CanonicalLeafPayload {
            schema: MERKLE_LEAF_SCHEMA,
            batch_idx: receipt.batch_idx,
            shard_start: receipt.shard_start,
            shard_end: receipt.shard_end,
            row_count: receipt.row_count,
            receipt_digest: &receipt.receipt_digest,
            is_dlq: receipt.is_dlq,
            sub_receipts: &receipt.sub_receipts,
        };
        let canonical_bytes = serde_json::to_vec(&payload)
            .map_err(|_| Error::Invalid("merkle leaf serialization"))?;
        let mut hasher = Sha256::new();
        hasher.update(MERKLE_LEAF_SCHEMA.as_bytes());
        hasher.update(&canonical_bytes);
        let leaf_digest = format!("sha256:{}", hex_lower(&hasher.finalize()));

        let (dlq_shards, admitted_rows, dlq_rows, persisted_subs) =
            if receipt.sub_receipts.is_empty() {
                if receipt.is_dlq {
                    (
                        receipt.shard_end.saturating_sub(receipt.shard_start),
                        0,
                        receipt.row_count,
                        None,
                    )
                } else {
                    (0, receipt.row_count, 0, None)
                }
            } else {
                let mut dlq_shards = 0u64;
                let mut admitted = 0u64;
                let mut dlq = 0u64;
                for sub in &receipt.sub_receipts {
                    if sub.is_dlq {
                        dlq_shards = dlq_shards.saturating_add(1);
                        dlq = dlq.saturating_add(sub.row_count);
                    } else {
                        admitted = admitted.saturating_add(sub.row_count);
                    }
                }
                let cas = encode_sub_receipts_cas(&receipt.sub_receipts)?;
                (dlq_shards, admitted, dlq, Some(cas))
            };

        let sub_receipts_digest = persisted_subs.as_ref().map(|p| p.digest.clone());

        Ok((
            Self {
                batch_idx: receipt.batch_idx,
                shard_start: receipt.shard_start,
                shard_end: receipt.shard_end,
                row_count: receipt.row_count,
                admitted_rows,
                dlq_rows,
                receipt_digest: receipt.receipt_digest.clone(),
                is_dlq: receipt.is_dlq,
                dlq_shards,
                sub_receipts_digest,
                leaf_digest,
            },
            persisted_subs,
        ))
    }
}

/// Canonical 256-ary CAS Merkle node persisted at `/af/v2/cas/merkle/<digest>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MerkleNode {
    /// Canonical empty root node for a zero-shard `for_batch` frontier.
    Empty { schema: String },
    /// Level-0 leaf page containing `1..=256` contiguous [`MerkleLeafEntry`] items.
    LeafPage {
        schema: String,
        start_idx: u64,
        leaves: Vec<MerkleLeafEntry>,
    },
    /// Internal node at `level >= 1` referencing `1..=256` child node digests.
    Internal {
        schema: String,
        level: u8,
        start_idx: u64,
        count: u64,
        children: Vec<String>,
    },
}

impl MerkleNode {
    pub fn level(&self) -> u8 {
        match self {
            Self::Empty { .. } | Self::LeafPage { .. } => 0,
            Self::Internal { level, .. } => *level,
        }
    }

    pub fn start_idx(&self) -> u64 {
        match self {
            Self::Empty { .. } => 0,
            Self::LeafPage { start_idx, .. } | Self::Internal { start_idx, .. } => *start_idx,
        }
    }

    pub fn count(&self) -> u64 {
        match self {
            Self::Empty { .. } => 0,
            Self::LeafPage { leaves, .. } => leaves.len() as u64,
            Self::Internal { count, .. } => *count,
        }
    }

    /// Encode this node canonically and compute its CAS digest
    /// `SHA256("afl/merkle-node@2" || canonical_json)`.
    pub fn encode_and_digest(&self) -> Result<(String, Vec<u8>)> {
        let bytes =
            serde_json::to_vec(self).map_err(|_| Error::Invalid("merkle node serialization"))?;
        let digest = compute_node_digest(&bytes);
        Ok((digest, bytes))
    }
}

pub fn compute_node_digest(canonical_node_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(MERKLE_NODE_SCHEMA.as_bytes());
    hasher.update(canonical_node_bytes);
    format!("sha256:{}", hex_lower(&hasher.finalize()))
}

/// Serialized CAS node ready to be committed atomically inside an Etcd Txn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedMerkleNode {
    pub digest: String,
    pub key: String,
    pub bytes: Vec<u8>,
}

/// Build the canonical empty 256-ary CAS Merkle root node for a zero-shard `for_batch`.
pub fn empty_merkle_root() -> Result<PersistedMerkleNode> {
    let node = MerkleNode::Empty {
        schema: MERKLE_NODE_SCHEMA.to_string(),
    };
    let (digest, bytes) = node.encode_and_digest()?;
    let key = merkle_cas_key(&digest)?;
    Ok(PersistedMerkleNode { digest, key, bytes })
}

fn load_verified_node<B: EtcdBackend>(backend: &B, digest: &str) -> Result<MerkleNode> {
    let key = merkle_cas_key(digest)?;
    let entry = backend.get(&key)?.ok_or_else(|| Error::NotFound {
        resource: "merkle CAS node",
        key: key.clone(),
    })?;
    let actual_digest = compute_node_digest(&entry.value);
    if actual_digest != digest {
        return Err(Error::CorruptState {
            key,
            detail: format!("merkle CAS digest mismatch: expected {digest}, got {actual_digest}"),
        });
    }
    let node: MerkleNode =
        serde_json::from_slice(&entry.value).map_err(|e| Error::CorruptState {
            key: key.clone(),
            detail: format!("invalid merkle node JSON: {e}"),
        })?;
    match &node {
        MerkleNode::Empty { schema } => {
            if schema != MERKLE_NODE_SCHEMA {
                return Err(Error::CorruptState {
                    key,
                    detail: format!("unexpected merkle node schema {schema:?}"),
                });
            }
        }
        MerkleNode::LeafPage { schema, leaves, .. } => {
            if schema != MERKLE_NODE_SCHEMA {
                return Err(Error::CorruptState {
                    key,
                    detail: format!("unexpected merkle node schema {schema:?}"),
                });
            }
            if leaves.is_empty() || leaves.len() > MERKLE_FANOUT {
                return Err(Error::CorruptState {
                    key,
                    detail: format!("invalid leaf page length {}", leaves.len()),
                });
            }
        }
        MerkleNode::Internal {
            schema,
            level,
            children,
            count,
            ..
        } => {
            if schema != MERKLE_NODE_SCHEMA {
                return Err(Error::CorruptState {
                    key,
                    detail: format!("unexpected merkle node schema {schema:?}"),
                });
            }
            if *level == 0 || children.is_empty() || children.len() > MERKLE_FANOUT || *count == 0 {
                return Err(Error::CorruptState {
                    key,
                    detail: format!(
                        "invalid internal node: level={level}, children={}, count={count}",
                        children.len()
                    ),
                });
            }
        }
    }
    Ok(node)
}

fn persist_node(node: &MerkleNode, out: &mut Vec<PersistedMerkleNode>) -> Result<String> {
    let (digest, bytes) = node.encode_and_digest()?;
    let key = merkle_cas_key(&digest)?;
    out.push(PersistedMerkleNode {
        digest: digest.clone(),
        key,
        bytes,
    });
    Ok(digest)
}

/// Capacity (in leaves) of a subtree at `level` (`256^(level + 1)`).
fn subtree_capacity(level: u8) -> u64 {
    (MERKLE_FANOUT as u64).saturating_pow(u32::from(level) + 1)
}

/// Incrementally append contiguous `new_leaves` starting at `expected_start_idx`
/// to the 256-ary CAS Merkle tree rooted at `prev_root` (or `None` when
/// `expected_start_idx == 0`).
///
/// Returns `(new_root_digest, new_nodes_to_persist)` without mutating `backend`;
/// the caller commits `new_nodes_to_persist` atomically inside its Etcd Txn.
pub fn append_leaves<B: EtcdBackend>(
    backend: &B,
    prev_root: Option<&str>,
    expected_start_idx: u64,
    new_leaves: Vec<MerkleLeafEntry>,
) -> Result<(String, Vec<PersistedMerkleNode>)> {
    if new_leaves.is_empty() {
        return Err(Error::Invalid("cannot append empty merkle leaf slice"));
    }
    for (offset, leaf) in new_leaves.iter().enumerate() {
        let expected_idx = expected_start_idx.saturating_add(offset as u64);
        if leaf.batch_idx != expected_idx {
            return Err(Error::Invalid(
                "merkle leaves must be contiguous starting at last_compacted_cursor",
            ));
        }
    }

    let mut to_persist = Vec::new();

    if expected_start_idx == 0 {
        // Fresh tree: build level-0 leaf pages of up to 256 leaves, then fold upwards.
        let mut level_nodes: Vec<(String, u64, u64)> = Vec::new();
        for chunk in new_leaves.chunks(MERKLE_FANOUT) {
            let start_idx = chunk[0].batch_idx;
            let count = chunk.len() as u64;
            let page = MerkleNode::LeafPage {
                schema: MERKLE_NODE_SCHEMA.to_string(),
                start_idx,
                leaves: chunk.to_vec(),
            };
            let digest = persist_node(&page, &mut to_persist)?;
            level_nodes.push((digest, start_idx, count));
        }
        let mut level: u8 = 1;
        while level_nodes.len() > 1 {
            let mut next_level = Vec::new();
            for chunk in level_nodes.chunks(MERKLE_FANOUT) {
                let start_idx = chunk[0].1;
                let count = chunk.iter().map(|(_, _, c)| *c).sum();
                let children = chunk.iter().map(|(d, _, _)| d.clone()).collect();
                let node = MerkleNode::Internal {
                    schema: MERKLE_NODE_SCHEMA.to_string(),
                    level,
                    start_idx,
                    count,
                    children,
                };
                let digest = persist_node(&node, &mut to_persist)?;
                next_level.push((digest, start_idx, count));
            }
            level_nodes = next_level;
            level = level.saturating_add(1);
        }
        return Ok((level_nodes[0].0.clone(), to_persist));
    }

    // Existing tree: walk the rightmost spine from `prev_root` down to the rightmost LeafPage.
    let root_digest = prev_root.ok_or(Error::Invalid(
        "missing previous merkle frontier digest for non-zero cursor",
    ))?;

    // Spine stores internal ancestors from top (root) down to level 1.
    let mut spine: Vec<MerkleNode> = Vec::new();
    let mut cursor_digest = root_digest.to_string();
    let rightmost_leaf_page = loop {
        let node = load_verified_node(backend, &cursor_digest)?;
        match node {
            MerkleNode::Empty { .. } => {
                return Err(Error::CorruptState {
                    key: merkle_cas_key(&cursor_digest)?,
                    detail: format!(
                        "merkle frontier is empty, expected {expected_start_idx} leaves"
                    ),
                });
            }
            MerkleNode::LeafPage { .. } => break node,
            MerkleNode::Internal { ref children, .. } => {
                let last_child = children
                    .last()
                    .ok_or_else(|| Error::CorruptState {
                        key: merkle_cas_key(&cursor_digest).unwrap_or_default(),
                        detail: "internal merkle node has no children".to_string(),
                    })?
                    .clone();
                spine.push(node);
                cursor_digest = last_child;
            }
        }
    };

    // Verify the existing tree ends exactly at `expected_start_idx`.
    let (leaf_start_idx, mut existing_leaves) = match rightmost_leaf_page {
        MerkleNode::LeafPage {
            start_idx, leaves, ..
        } => (start_idx, leaves),
        MerkleNode::Empty { .. } | MerkleNode::Internal { .. } => unreachable!(),
    };
    let existing_end = leaf_start_idx.saturating_add(existing_leaves.len() as u64);
    if existing_end != expected_start_idx {
        return Err(Error::CorruptState {
            key: merkle_cas_key(root_digest)?,
            detail: format!(
                "merkle frontier ends at {existing_end}, expected {expected_start_idx}"
            ),
        });
    }

    // Append new leaves into the rightmost leaf page (up to 256) and spill any remainder
    // into new leaf page(s).
    let mut remaining = new_leaves.into_iter().peekable();
    let mut updated_or_new_children: Vec<(String, u64, u64, bool)> = Vec::new();
    // Tuple: (digest, start_idx, count, replaces_last_child)

    let space_in_last = MERKLE_FANOUT.saturating_sub(existing_leaves.len());
    if space_in_last > 0 {
        for _ in 0..space_in_last {
            if let Some(leaf) = remaining.next() {
                existing_leaves.push(leaf);
            } else {
                break;
            }
        }
        let updated_page = MerkleNode::LeafPage {
            schema: MERKLE_NODE_SCHEMA.to_string(),
            start_idx: leaf_start_idx,
            leaves: existing_leaves,
        };
        let count = updated_page.count();
        let digest = persist_node(&updated_page, &mut to_persist)?;
        updated_or_new_children.push((digest, leaf_start_idx, count, true));
    }

    let spill: Vec<MerkleLeafEntry> = remaining.collect();
    for chunk in spill.chunks(MERKLE_FANOUT) {
        let start_idx = chunk[0].batch_idx;
        let count = chunk.len() as u64;
        let page = MerkleNode::LeafPage {
            schema: MERKLE_NODE_SCHEMA.to_string(),
            start_idx,
            leaves: chunk.to_vec(),
        };
        let digest = persist_node(&page, &mut to_persist)?;
        updated_or_new_children.push((digest, start_idx, count, false));
    }

    // Walk back up the right spine, updating or splitting internal nodes.
    let mut current_level: u8 = 0;
    let mut pending = updated_or_new_children;

    while let Some(parent) = spine.pop() {
        current_level = parent.level();
        let (parent_start_idx, parent_old_count, mut children) = match parent {
            MerkleNode::Internal {
                start_idx,
                count,
                children,
                ..
            } => (start_idx, count, children),
            MerkleNode::Empty { .. } | MerkleNode::LeafPage { .. } => unreachable!(),
        };

        let child_cap = subtree_capacity(current_level - 1);
        let full_prefix_count = (children.len().saturating_sub(1) as u64).saturating_mul(child_cap);
        let mut parent_count = parent_old_count;

        let mut next_pending: Vec<(String, u64, u64, bool)> = Vec::new();
        let mut iter = pending.into_iter().peekable();

        // First item may replace the parent's rightmost child.
        if let Some((digest, _start, new_child_count, _replaces_last)) =
            iter.next_if(|(_, _, _, r)| *r)
        {
            if let Some(last) = children.last_mut() {
                *last = digest;
            }
            parent_count = full_prefix_count.saturating_add(new_child_count);
        }

        // Fill remaining slots in this parent up to MERKLE_FANOUT.
        while children.len() < MERKLE_FANOUT {
            if let Some((digest, _start, c_count, _)) = iter.next() {
                children.push(digest);
                parent_count = parent_count.saturating_add(c_count);
            } else {
                break;
            }
        }

        let updated_parent = MerkleNode::Internal {
            schema: MERKLE_NODE_SCHEMA.to_string(),
            level: current_level,
            start_idx: parent_start_idx,
            count: parent_count,
            children,
        };
        let digest = persist_node(&updated_parent, &mut to_persist)?;
        next_pending.push((digest, parent_start_idx, parent_count, true));

        // Any spilled children form new sibling internal nodes at `current_level`.
        let spill_children: Vec<_> = iter.collect();
        for chunk in spill_children.chunks(MERKLE_FANOUT) {
            let start_idx = chunk[0].1;
            let count = chunk.iter().map(|(_, _, c, _)| *c).sum();
            let sib_children = chunk.iter().map(|(d, _, _, _)| d.clone()).collect();
            let sibling = MerkleNode::Internal {
                schema: MERKLE_NODE_SCHEMA.to_string(),
                level: current_level,
                start_idx,
                count,
                children: sib_children,
            };
            let sib_digest = persist_node(&sibling, &mut to_persist)?;
            next_pending.push((sib_digest, start_idx, count, false));
        }

        pending = next_pending;
    }

    // If we had no parent (old root was a LeafPage) or the old root split into > 1 node,
    // grow the tree height until a single root remains.
    // Note: if `pending` has only newly spilled nodes (replaces_last == false), we must
    // include the unchanged old root as the leftmost child of the new root!
    if pending.len() == 1 && pending[0].3 {
        return Ok((pending[0].0.clone(), to_persist));
    }

    let mut top_nodes: Vec<(String, u64, u64)> = Vec::new();
    if !pending[0].3 {
        // The old root was full and untouched; it becomes the first child of the new root.
        let old_root = load_verified_node(backend, root_digest)?;
        top_nodes.push((
            root_digest.to_string(),
            old_root.start_idx(),
            old_root.count(),
        ));
    }
    for (digest, start_idx, count, _) in pending {
        top_nodes.push((digest, start_idx, count));
    }

    let mut next_level_num = current_level.saturating_add(1);
    while top_nodes.len() > 1 {
        let mut parents = Vec::new();
        for chunk in top_nodes.chunks(MERKLE_FANOUT) {
            let start_idx = chunk[0].1;
            let count = chunk.iter().map(|(_, _, c)| *c).sum();
            let children = chunk.iter().map(|(d, _, _)| d.clone()).collect();
            let node = MerkleNode::Internal {
                schema: MERKLE_NODE_SCHEMA.to_string(),
                level: next_level_num,
                start_idx,
                count,
                children,
            };
            let digest = persist_node(&node, &mut to_persist)?;
            parents.push((digest, start_idx, count));
        }
        top_nodes = parents;
        next_level_num = next_level_num.saturating_add(1);
    }

    Ok((top_nodes[0].0.clone(), to_persist))
}

/// Incremental depth-first traversal statistics returned by [`visit_leaves`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MerkleStreamStats {
    /// Total leaves visited in exact `batch_idx` order.
    pub leaves_visited: u64,
    /// Peak internal-node DFS stack depth (`O(tree_height)`).
    pub peak_stack_depth: usize,
    /// Peak number of leaves buffered from any single `LeafPage` (`<= MERKLE_FANOUT`).
    pub peak_leaf_buffer: usize,
}

struct InternalFrame {
    digest: String,
    child_level: u8,
    expected_count: u64,
    start_leaf_pos: u64,
    children: std::vec::IntoIter<String>,
}

/// Incrementally traverse and cryptographically verify all leaves in exact `batch_idx` order
/// from a persisted 256-ary CAS Merkle root digest using an explicit `O(tree_height)` stack,
/// streaming one leaf at a time to `visitor` without buffering the full leaf list in memory.
pub fn visit_leaves<B, F>(
    backend: &B,
    root_digest: &str,
    mut visitor: F,
) -> Result<MerkleStreamStats>
where
    B: EtcdBackend,
    F: FnMut(MerkleLeafEntry) -> Result<()>,
{
    let root_key = merkle_cas_key(root_digest)?;
    let mut stack: Vec<InternalFrame> = Vec::new();
    let mut pending: Option<(String, Option<u8>)> = Some((root_digest.to_string(), None));
    let mut next_batch_idx: u64 = 0;
    let mut peak_stack_depth: usize = 0;
    let mut peak_leaf_buffer: usize = 0;

    loop {
        if let Some((digest, expected_level)) = pending.take() {
            let node = load_verified_node(backend, &digest)?;
            if let Some(exp) = expected_level
                && node.level() != exp
            {
                return Err(Error::CorruptState {
                    key: merkle_cas_key(&digest)?,
                    detail: format!("expected merkle level {exp}, found {}", node.level()),
                });
            }
            if node.start_idx() != next_batch_idx {
                return Err(Error::CorruptState {
                    key: merkle_cas_key(&digest)?,
                    detail: format!(
                        "merkle node start_idx {} != expected {next_batch_idx}",
                        node.start_idx()
                    ),
                });
            }
            match node {
                MerkleNode::Empty { .. } => {
                    if expected_level.is_some() {
                        return Err(Error::CorruptState {
                            key: merkle_cas_key(&digest)?,
                            detail:
                                "empty merkle node cannot appear as a child of an internal node"
                                    .to_string(),
                        });
                    }
                }
                MerkleNode::LeafPage { leaves, .. } => {
                    peak_leaf_buffer = peak_leaf_buffer.max(leaves.len());
                    for leaf in leaves {
                        if leaf.batch_idx != next_batch_idx {
                            return Err(Error::CorruptState {
                                key: root_key,
                                detail: format!(
                                    "reconstructed leaf at position {next_batch_idx} has batch_idx {}",
                                    leaf.batch_idx
                                ),
                            });
                        }
                        next_batch_idx = next_batch_idx
                            .checked_add(1)
                            .ok_or(Error::Invalid("merkle leaf count overflow"))?;
                        visitor(leaf)?;
                    }
                }
                MerkleNode::Internal {
                    level,
                    count,
                    children,
                    ..
                } => {
                    stack.push(InternalFrame {
                        digest,
                        child_level: level - 1,
                        expected_count: count,
                        start_leaf_pos: next_batch_idx,
                        children: children.into_iter(),
                    });
                    peak_stack_depth = peak_stack_depth.max(stack.len());
                }
            }
        } else if let Some(frame) = stack.last_mut() {
            if let Some(child_digest) = frame.children.next() {
                pending = Some((child_digest, Some(frame.child_level)));
            } else {
                let frame = stack.pop().expect("stack frame verified present");
                let total = next_batch_idx - frame.start_leaf_pos;
                if total != frame.expected_count {
                    return Err(Error::CorruptState {
                        key: merkle_cas_key(&frame.digest)?,
                        detail: format!(
                            "internal node count {} != reconstructed {total}",
                            frame.expected_count
                        ),
                    });
                }
            }
        } else {
            break;
        }
    }

    Ok(MerkleStreamStats {
        leaves_visited: next_batch_idx,
        peak_stack_depth,
        peak_leaf_buffer,
    })
}

/// Reconstruct and cryptographically verify all leaves in exact `batch_idx` order
/// from a persisted 256-ary CAS Merkle root digest.
pub fn reconstruct_leaves<B: EtcdBackend>(
    backend: &B,
    root_digest: &str,
) -> Result<Vec<MerkleLeafEntry>> {
    let mut leaves = Vec::new();
    visit_leaves(backend, root_digest, |leaf| {
        leaves.push(leaf);
        Ok(())
    })?;
    Ok(leaves)
}

#[derive(Debug, Clone)]
enum RoaringContainer {
    /// Sorted unique low 16-bit values (strictly `<= ROARING_ARRAY_MAX_SIZE`).
    Array(Vec<u16>),
    /// Dense 65536-bit bitmap (`1024 * u64 = 8192` bytes) and exact cardinality.
    Bitmap { words: Box<[u64; 1024]>, len: usize },
}

impl RoaringContainer {
    fn len(&self) -> usize {
        match self {
            Self::Array(vals) => vals.len(),
            Self::Bitmap { len, .. } => *len,
        }
    }

    fn serialized_len(&self) -> usize {
        match self {
            Self::Array(vals) => vals.len() * 2,
            Self::Bitmap { .. } => 8192,
        }
    }
}

/// Streaming portable Roaring32 bitmap builder (`SERIAL_COOKIE_NO_RUNCONTAINER = 12346`).
///
/// Accepts `u32` shard indices incrementally in compressed array/bitmap containers
/// without materializing an intermediate `Vec<u32>` of all indices.
#[derive(Debug, Clone, Default)]
pub struct RoaringBitmap {
    containers: BTreeMap<u16, RoaringContainer>,
    cardinality: u64,
}

impl RoaringBitmap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a single `u32` value. Returns `true` if the value was newly inserted.
    pub fn insert(&mut self, value: u32) -> bool {
        let hi = (value >> 16) as u16;
        let lo = (value & 0xffff) as u16;
        match self.containers.get_mut(&hi) {
            None => {
                self.containers
                    .insert(hi, RoaringContainer::Array(vec![lo]));
                self.cardinality += 1;
                true
            }
            Some(container) => match container {
                RoaringContainer::Array(vals) => {
                    if vals.last().is_none_or(|&last| lo > last) {
                        vals.push(lo);
                    } else {
                        match vals.binary_search(&lo) {
                            Ok(_) => return false,
                            Err(pos) => vals.insert(pos, lo),
                        }
                    }
                    self.cardinality += 1;
                    if vals.len() > ROARING_ARRAY_MAX_SIZE {
                        let mut words = Box::new([0u64; 1024]);
                        for &v in vals.iter() {
                            let word = usize::from(v) / 64;
                            let bit = usize::from(v) % 64;
                            words[word] |= 1u64 << bit;
                        }
                        let len = vals.len();
                        *container = RoaringContainer::Bitmap { words, len };
                    }
                    true
                }
                RoaringContainer::Bitmap { words, len } => {
                    let word = usize::from(lo) / 64;
                    let bit = usize::from(lo) % 64;
                    let mask = 1u64 << bit;
                    if words[word] & mask != 0 {
                        return false;
                    }
                    words[word] |= mask;
                    *len += 1;
                    self.cardinality += 1;
                    true
                }
            },
        }
    }

    /// Number of unique `u32` values stored in the bitmap.
    pub fn len(&self) -> u64 {
        self.cardinality
    }

    /// Returns `true` when no values are stored in the bitmap.
    pub fn is_empty(&self) -> bool {
        self.cardinality == 0
    }

    /// Encode into the standard portable Roaring32 binary format
    /// (`SERIAL_COOKIE_NO_RUNCONTAINER = 12346`).
    pub fn encode(&self) -> Vec<u8> {
        let size = self.containers.len();
        let header_bytes = 8 + size * 4 + size * 4;
        let payload_bytes: usize = self
            .containers
            .values()
            .map(RoaringContainer::serialized_len)
            .sum();

        let mut out = Vec::with_capacity(header_bytes + payload_bytes);
        out.extend_from_slice(&ROARING_SERIAL_COOKIE_NO_RUNCONTAINER.to_le_bytes());
        out.extend_from_slice(&(size as u32).to_le_bytes());

        // Descriptive header: (key: u16, cardinality - 1: u16)
        for (&hi, container) in &self.containers {
            let card_minus_one = (container.len() - 1) as u16;
            out.extend_from_slice(&hi.to_le_bytes());
            out.extend_from_slice(&card_minus_one.to_le_bytes());
        }

        // Offset header: u32 byte offset of each container from start of stream
        let mut offset = header_bytes as u32;
        for container in self.containers.values() {
            out.extend_from_slice(&offset.to_le_bytes());
            offset = offset.saturating_add(container.serialized_len() as u32);
        }

        // Container payloads
        for container in self.containers.values() {
            match container {
                RoaringContainer::Array(vals) => {
                    for &lo in vals {
                        out.extend_from_slice(&lo.to_le_bytes());
                    }
                }
                RoaringContainer::Bitmap { words, .. } => {
                    for w in words.iter() {
                        out.extend_from_slice(&w.to_le_bytes());
                    }
                }
            }
        }

        out
    }
}

/// Encode a set of `u32` indices into the standard portable Roaring32 binary format
/// (`SERIAL_COOKIE_NO_RUNCONTAINER = 12346`).
pub fn encode_roaring32(values: &[u32]) -> Vec<u8> {
    let mut bitmap = RoaringBitmap::new();
    for &v in values {
        bitmap.insert(v);
    }
    bitmap.encode()
}

/// Decode a standard portable Roaring32 binary stream (`SERIAL_COOKIE_NO_RUNCONTAINER = 12346`)
/// back into a sorted list of `u32` values.
pub fn decode_roaring32(bytes: &[u8]) -> Result<Vec<u32>> {
    if bytes.len() < 8 {
        return Err(Error::Invalid("roaring32 buffer too short"));
    }
    let cookie = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if cookie != ROARING_SERIAL_COOKIE_NO_RUNCONTAINER {
        return Err(Error::Invalid("unsupported roaring32 cookie"));
    }
    let size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let desc_start = 8usize;
    let desc_bytes = size
        .checked_mul(4)
        .ok_or(Error::Invalid("roaring32 header overflow"))?;
    let offsets_start = desc_start
        .checked_add(desc_bytes)
        .ok_or(Error::Invalid("roaring32 header overflow"))?;
    let data_start = offsets_start
        .checked_add(desc_bytes)
        .ok_or(Error::Invalid("roaring32 header overflow"))?;
    if bytes.len() < data_start {
        return Err(Error::Invalid("roaring32 truncated header"));
    }

    let mut descriptors = Vec::with_capacity(size);
    for i in 0..size {
        let pos = desc_start + i * 4;
        let hi = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
        let card = usize::from(u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]])) + 1;
        descriptors.push((hi, card));
    }

    let mut offsets = Vec::with_capacity(size);
    for i in 0..size {
        let pos = offsets_start + i * 4;
        let off = u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        offsets.push(off);
    }

    let mut out = Vec::new();
    for (i, &(hi, card)) in descriptors.iter().enumerate() {
        let start = offsets[i];
        let hi_bits = u32::from(hi) << 16;
        if card <= ROARING_ARRAY_MAX_SIZE {
            let end = start
                .checked_add(card * 2)
                .ok_or(Error::Invalid("roaring32 array offset overflow"))?;
            if end > bytes.len() {
                return Err(Error::Invalid("roaring32 truncated array container"));
            }
            for j in 0..card {
                let p = start + j * 2;
                let lo = u16::from_le_bytes([bytes[p], bytes[p + 1]]);
                out.push(hi_bits | u32::from(lo));
            }
        } else {
            let end = start
                .checked_add(8192)
                .ok_or(Error::Invalid("roaring32 bitmap offset overflow"))?;
            if end > bytes.len() {
                return Err(Error::Invalid("roaring32 truncated bitmap container"));
            }
            let mut decoded_in_container = 0usize;
            for word_idx in 0..1024usize {
                let p = start + word_idx * 8;
                let mut w = u64::from_le_bytes([
                    bytes[p],
                    bytes[p + 1],
                    bytes[p + 2],
                    bytes[p + 3],
                    bytes[p + 4],
                    bytes[p + 5],
                    bytes[p + 6],
                    bytes[p + 7],
                ]);
                while w != 0 {
                    let tz = w.trailing_zeros() as usize;
                    let lo = (word_idx * 64 + tz) as u16;
                    out.push(hi_bits | u32::from(lo));
                    decoded_in_container += 1;
                    w &= w - 1;
                }
            }
            if decoded_in_container != card {
                return Err(Error::Invalid("roaring32 bitmap cardinality mismatch"));
            }
        }
    }

    Ok(out)
}

/// Compute SHA-256 digest of persisted Roaring32 bitmap bytes: `sha256:<hex>`.
pub fn compute_bitmap_digest(bitmap_bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bitmap_bytes);
    format!("sha256:{}", hex_lower(&hasher.finalize()))
}

/// Compact CAS chunk index persisted at `/af/v2/cas/bitmap/<digest>` when a Roaring32
/// bitmap is too large to fit inside a single bounded HTTP/JSON Etcd transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BitmapChunkIndex {
    schema: String,
    bitmap_digest: String,
    total_bytes: usize,
    chunks: Vec<String>,
}

fn reconstruct_chunked_bitmap_bytes<B: EtcdBackend>(
    backend: &B,
    bitmap_key: &str,
    expected_digest: &str,
    index: &BitmapChunkIndex,
) -> Result<Vec<u8>> {
    if index.schema != BITMAP_CHUNK_INDEX_SCHEMA
        || index.bitmap_digest != expected_digest
        || index.chunks.is_empty()
    {
        return Err(Error::CorruptState {
            key: bitmap_key.to_string(),
            detail: format!(
                "invalid roaring bitmap chunk index for {expected_digest}: schema={} chunks={}",
                index.schema,
                index.chunks.len()
            ),
        });
    }

    let mut raw = Vec::with_capacity(index.total_bytes);
    for chunk_digest in &index.chunks {
        validate_sha256_digest(chunk_digest, "bitmap_chunk_digest").map_err(|_| {
            Error::CorruptState {
                key: bitmap_key.to_string(),
                detail: format!("invalid chunk digest {chunk_digest:?} in bitmap chunk index"),
            }
        })?;
        let chunk_key = bitmap_chunk_cas_key(chunk_digest)?;
        let chunk_entry = backend.get(&chunk_key)?.ok_or_else(|| Error::NotFound {
            resource: "roaring bitmap CAS chunk",
            key: chunk_key.clone(),
        })?;
        let actual_chunk_digest = compute_bitmap_digest(&chunk_entry.value);
        if actual_chunk_digest != *chunk_digest {
            return Err(Error::CorruptState {
                key: chunk_key,
                detail: format!(
                    "roaring bitmap CAS chunk digest mismatch: expected {chunk_digest}, got {actual_chunk_digest}"
                ),
            });
        }
        if raw.len().saturating_add(chunk_entry.value.len()) > index.total_bytes {
            return Err(Error::CorruptState {
                key: bitmap_key.to_string(),
                detail: format!(
                    "roaring bitmap chunk total exceeds declared total_bytes {}",
                    index.total_bytes
                ),
            });
        }
        raw.extend_from_slice(&chunk_entry.value);
    }

    if raw.len() != index.total_bytes {
        return Err(Error::CorruptState {
            key: bitmap_key.to_string(),
            detail: format!(
                "roaring bitmap chunk total {} does not match declared total_bytes {}",
                raw.len(),
                index.total_bytes
            ),
        });
    }
    let actual_digest = compute_bitmap_digest(&raw);
    if actual_digest != expected_digest {
        return Err(Error::CorruptState {
            key: bitmap_key.to_string(),
            detail: format!(
                "reconstructed roaring bitmap digest mismatch: expected {expected_digest}, got {actual_digest}"
            ),
        });
    }
    Ok(raw)
}

fn verify_existing_bitmap_cas_entry<B: EtcdBackend>(
    backend: &B,
    bitmap_key: &str,
    expected_digest: &str,
    expected_bytes: &[u8],
    existing_value: &[u8],
) -> Result<()> {
    if existing_value == expected_bytes {
        return Ok(());
    }
    if let Ok(index) = serde_json::from_slice::<BitmapChunkIndex>(existing_value)
        && let Ok(reconstructed) =
            reconstruct_chunked_bitmap_bytes(backend, bitmap_key, expected_digest, &index)
        && reconstructed == expected_bytes
    {
        return Ok(());
    }
    Err(Error::CorruptCasEntry {
        key: bitmap_key.to_string(),
        detail: format!(
            "existing roaring bitmap CAS bytes do not match canonical bytes for {expected_digest}"
        ),
    })
}

/// Load, SHA-256 verify, and decode a persisted Roaring32 bitmap from CAS at
/// `/af/v2/cas/bitmap/<digest>` (supporting both inline bitmaps and bounded chunked bitmaps).
pub fn load_roaring_bitmap<B: EtcdBackend>(backend: &B, digest: &str) -> Result<Vec<u32>> {
    let key = bitmap_cas_key(digest)?;
    let entry = backend.get(&key)?.ok_or_else(|| Error::NotFound {
        resource: "roaring bitmap CAS entry",
        key: key.clone(),
    })?;
    let actual = compute_bitmap_digest(&entry.value);
    if actual == digest {
        return decode_roaring32(&entry.value);
    }
    if let Ok(index) = serde_json::from_slice::<BitmapChunkIndex>(&entry.value) {
        let raw = reconstruct_chunked_bitmap_bytes(backend, &key, digest, &index)?;
        return decode_roaring32(&raw);
    }
    Err(Error::CorruptState {
        key,
        detail: format!("roaring bitmap CAS digest mismatch: expected {digest}, got {actual}"),
    })
}

/// Persist a canonical Roaring32 bitmap to CAS at `/af/v2/cas/bitmap/<digest>`,
/// automatically splitting large bitmaps across bounded CAS chunks under
/// `/af/v2/cas/bitmap_chunk/<chunk_digest>` so that every Etcd HTTP/JSON `Txn`
/// strictly fits within `max_txn_request_bytes.min(MAX_COMPACTION_TXN_BYTES)`.
pub fn persist_roaring_bitmap<B: EtcdBackend>(
    backend: &mut B,
    shard_indices: &[u32],
    budget: &MvccBudget,
    max_txn_request_bytes: usize,
) -> Result<String> {
    let bitmap_bytes = encode_roaring32(shard_indices);
    persist_roaring_bitmap_bytes(backend, &bitmap_bytes, budget, max_txn_request_bytes)
}

fn persist_roaring_bitmap_bytes<B: EtcdBackend>(
    backend: &mut B,
    bitmap_bytes: &[u8],
    budget: &MvccBudget,
    max_txn_request_bytes: usize,
) -> Result<String> {
    if max_txn_request_bytes == 0 {
        return Err(Error::Invalid("max_txn_request_bytes must be > 0"));
    }
    let effective_max_txn_bytes = max_txn_request_bytes.min(MAX_COMPACTION_TXN_BYTES);

    let roaring_bitmap_digest = compute_bitmap_digest(bitmap_bytes);
    let bitmap_key = bitmap_cas_key(&roaring_bitmap_digest)?;

    if let Some(existing) = backend.get(&bitmap_key)? {
        verify_existing_bitmap_cas_entry(
            backend,
            &bitmap_key,
            &roaring_bitmap_digest,
            bitmap_bytes,
            &existing.value,
        )?;
        return Ok(roaring_bitmap_digest);
    }

    let inline_req = TxnRequest {
        compares: vec![Compare::CreateRevisionEqual {
            key: bitmap_key.clone(),
            create_revision: 0,
        }],
        success: vec![TxnOp::Put {
            key: bitmap_key.clone(),
            value: bitmap_bytes.to_vec(),
            lease_id: None,
        }],
        failure: vec![],
    };
    let inline_wire_bytes = inline_req
        .to_http_json_bytes()?
        .len()
        .saturating_add(mvcc::guarded_txn_wire_overhead_bytes());

    if inline_wire_bytes <= effective_max_txn_bytes {
        match mvcc::execute_guarded_txn_bounded(
            backend,
            budget,
            inline_req,
            Some(effective_max_txn_bytes),
        ) {
            Ok(resp) => {
                if !resp.succeeded {
                    let existing = backend.get(&bitmap_key)?.ok_or(Error::CasConflict {
                        resource: "roaring bitmap CAS entry",
                    })?;
                    verify_existing_bitmap_cas_entry(
                        backend,
                        &bitmap_key,
                        &roaring_bitmap_digest,
                        bitmap_bytes,
                        &existing.value,
                    )?;
                }
                return Ok(roaring_bitmap_digest);
            }
            Err(Error::TxnRequestTooLarge { .. }) => {
                // Try bounded chunking if a backend applies a tighter wire limit.
            }
            Err(err) => return Err(err),
        }
    }

    // Large bitmap: persist in bounded CAS chunks + compact chunk-index object.
    let sample_chunk_key = bitmap_chunk_cas_key(&roaring_bitmap_digest)?;
    let empty_chunk_req = TxnRequest {
        compares: vec![Compare::CreateRevisionEqual {
            key: sample_chunk_key.clone(),
            create_revision: 0,
        }],
        success: vec![TxnOp::Put {
            key: sample_chunk_key,
            value: Vec::new(),
            lease_id: None,
        }],
        failure: vec![],
    };
    let fixed_chunk_overhead = empty_chunk_req
        .to_http_json_bytes()?
        .len()
        .saturating_add(mvcc::guarded_txn_wire_overhead_bytes());
    let available_b64_bytes = effective_max_txn_bytes.saturating_sub(fixed_chunk_overhead);
    let max_chunk_raw_bytes = (available_b64_bytes / 4) * 3;
    if max_chunk_raw_bytes == 0 {
        return Err(Error::TxnRequestTooLarge {
            actual: inline_wire_bytes,
            max: effective_max_txn_bytes,
        });
    }

    let mut chunk_digests = Vec::with_capacity(bitmap_bytes.len().div_ceil(max_chunk_raw_bytes));
    for chunk_slice in bitmap_bytes.chunks(max_chunk_raw_bytes) {
        let chunk_digest = compute_bitmap_digest(chunk_slice);
        let chunk_key = bitmap_chunk_cas_key(&chunk_digest)?;
        if let Some(existing) = backend.get(&chunk_key)? {
            if existing.value != chunk_slice {
                return Err(Error::CorruptCasEntry {
                    key: chunk_key,
                    detail: format!(
                        "existing roaring bitmap CAS chunk bytes do not match canonical bytes for {chunk_digest}"
                    ),
                });
            }
        } else {
            let chunk_req = TxnRequest {
                compares: vec![Compare::CreateRevisionEqual {
                    key: chunk_key.clone(),
                    create_revision: 0,
                }],
                success: vec![TxnOp::Put {
                    key: chunk_key.clone(),
                    value: chunk_slice.to_vec(),
                    lease_id: None,
                }],
                failure: vec![],
            };
            let resp = mvcc::execute_guarded_txn_bounded(
                backend,
                budget,
                chunk_req,
                Some(effective_max_txn_bytes),
            )?;
            if !resp.succeeded {
                let existing = backend.get(&chunk_key)?.ok_or(Error::CasConflict {
                    resource: "roaring bitmap CAS chunk",
                })?;
                if existing.value != chunk_slice {
                    return Err(Error::CorruptCasEntry {
                        key: chunk_key,
                        detail: format!(
                            "existing roaring bitmap CAS chunk bytes do not match canonical bytes for {chunk_digest}"
                        ),
                    });
                }
            }
        }
        chunk_digests.push(chunk_digest);
    }

    let index = BitmapChunkIndex {
        schema: BITMAP_CHUNK_INDEX_SCHEMA.to_string(),
        bitmap_digest: roaring_bitmap_digest.clone(),
        total_bytes: bitmap_bytes.len(),
        chunks: chunk_digests,
    };
    let index_bytes = serde_json::to_vec(&index).map_err(|e| Error::CorruptState {
        key: bitmap_key.clone(),
        detail: e.to_string(),
    })?;
    let index_req = TxnRequest {
        compares: vec![Compare::CreateRevisionEqual {
            key: bitmap_key.clone(),
            create_revision: 0,
        }],
        success: vec![TxnOp::Put {
            key: bitmap_key.clone(),
            value: index_bytes,
            lease_id: None,
        }],
        failure: vec![],
    };
    let resp = mvcc::execute_guarded_txn_bounded(
        backend,
        budget,
        index_req,
        Some(effective_max_txn_bytes),
    )?;
    if !resp.succeeded {
        let existing = backend.get(&bitmap_key)?.ok_or(Error::CasConflict {
            resource: "roaring bitmap CAS entry",
        })?;
        verify_existing_bitmap_cas_entry(
            backend,
            &bitmap_key,
            &roaring_bitmap_digest,
            bitmap_bytes,
            &existing.value,
        )?;
    }

    Ok(roaring_bitmap_digest)
}

/// Reconstruct and verify a CAS Merkle frontier tree, build and persist the canonical
/// Roaring32 bitmap of admitted non-DLQ shard indices at `/af/v2/cas/bitmap/<digest>`,
/// and produce a canonical [`ManifestRef`] whose `shard_count` strictly equals the count
/// of admitted non-DLQ shards in that bitmap and whose `rows` equals the summed `row_count`.
pub fn build_manifest_ref<B: EtcdBackend>(
    backend: &mut B,
    root_digest: &str,
    budget: &MvccBudget,
) -> Result<ManifestRef> {
    build_manifest_ref_with_limit(backend, root_digest, budget, MAX_COMPACTION_TXN_BYTES)
}

/// Same as [`build_manifest_ref`], enforcing `max_txn_request_bytes` (capped at
/// [`MAX_COMPACTION_TXN_BYTES`]) on every bitmap CAS persistence transaction.
pub fn build_manifest_ref_with_limit<B: EtcdBackend>(
    backend: &mut B,
    root_digest: &str,
    budget: &MvccBudget,
    max_txn_request_bytes: usize,
) -> Result<ManifestRef> {
    let root_key = merkle_cas_key(root_digest)?;
    let mut total_rows: u64 = 0;
    let mut admitted_bitmap = RoaringBitmap::new();

    visit_leaves(backend, root_digest, |leaf| {
        if let Some(ref sub_digest) = leaf.sub_receipts_digest {
            let subs = load_sub_receipts(backend, sub_digest)?;
            validate_sub_receipts_coverage(
                leaf.shard_start,
                leaf.shard_end,
                leaf.row_count,
                leaf.is_dlq,
                &subs,
            )?;
            let mut sub_admitted_rows = 0u64;
            let mut sub_dlq_rows = 0u64;
            for sub in subs {
                if sub.is_dlq {
                    sub_dlq_rows = sub_dlq_rows
                        .checked_add(sub.row_count)
                        .ok_or(Error::Invalid("manifest rows overflow"))?;
                } else {
                    sub_admitted_rows = sub_admitted_rows
                        .checked_add(sub.row_count)
                        .ok_or(Error::Invalid("manifest rows overflow"))?;
                    let idx = u32::try_from(sub.shard_idx)
                        .map_err(|_| Error::Invalid("roaring32 shard_idx exceeds u32::MAX"))?;
                    admitted_bitmap.insert(idx);
                }
            }
            if sub_admitted_rows != leaf.admitted_rows || sub_dlq_rows != leaf.dlq_rows {
                return Err(Error::CorruptState {
                    key: root_key.clone(),
                    detail: format!(
                        "leaf row split mismatch for batch {}: leaf=({},{}) vs sub_receipts=({},{})",
                        leaf.batch_idx,
                        leaf.admitted_rows,
                        leaf.dlq_rows,
                        sub_admitted_rows,
                        sub_dlq_rows
                    ),
                });
            }
        } else if leaf.is_dlq {
            return Err(Error::CorruptState {
                key: root_key.clone(),
                detail: format!(
                    "DLQ leaf for batch {} is missing per-shard sub_receipts metadata",
                    leaf.batch_idx
                ),
            });
        } else {
            if leaf.admitted_rows != leaf.row_count || leaf.dlq_rows != 0 {
                return Err(Error::CorruptState {
                    key: root_key.clone(),
                    detail: format!(
                        "non-DLQ leaf for batch {} has inconsistent row split ({}, {}) vs row_count {}",
                        leaf.batch_idx, leaf.admitted_rows, leaf.dlq_rows, leaf.row_count
                    ),
                });
            }
            for shard_idx in leaf.shard_start..leaf.shard_end {
                let idx = u32::try_from(shard_idx)
                    .map_err(|_| Error::Invalid("roaring32 shard_idx exceeds u32::MAX"))?;
                admitted_bitmap.insert(idx);
            }
        }
        total_rows = total_rows
            .checked_add(leaf.admitted_rows)
            .ok_or(Error::Invalid("manifest rows overflow"))?;
        Ok(())
    })?;

    let bitmap_bytes = admitted_bitmap.encode();
    let roaring_bitmap_digest =
        persist_roaring_bitmap_bytes(backend, &bitmap_bytes, budget, max_txn_request_bytes)?;

    let shard_count = i64::try_from(admitted_bitmap.len())
        .map_err(|_| Error::Invalid("manifest shard_count overflow"))?;
    let rows = i64::try_from(total_rows).map_err(|_| Error::Invalid("manifest rows overflow"))?;

    Ok(ManifestRef {
        digest: root_digest.to_string(),
        shard_count,
        rows,
        roaring_bitmap_digest,
    })
}

/// Reconstruct and verify a CAS Merkle frontier tree, build and persist the canonical
/// Roaring32 bitmap of quarantined DLQ shard indices at `/af/v2/cas/bitmap/<digest>`,
/// and produce the quarantine [`ManifestRef`] whose `shard_count` strictly equals the
/// count of quarantined DLQ shards in that bitmap.
pub fn build_dlq_manifest_ref<B: EtcdBackend>(
    backend: &mut B,
    root_digest: &str,
    budget: &MvccBudget,
) -> Result<ManifestRef> {
    build_dlq_manifest_ref_with_limit(backend, root_digest, budget, MAX_COMPACTION_TXN_BYTES)
}

/// Same as [`build_dlq_manifest_ref`], enforcing `max_txn_request_bytes` (capped at
/// [`MAX_COMPACTION_TXN_BYTES`]) on every bitmap CAS persistence transaction.
pub fn build_dlq_manifest_ref_with_limit<B: EtcdBackend>(
    backend: &mut B,
    root_digest: &str,
    budget: &MvccBudget,
    max_txn_request_bytes: usize,
) -> Result<ManifestRef> {
    let root_key = merkle_cas_key(root_digest)?;
    let mut dlq_rows: u64 = 0;
    let mut quarantined_bitmap = RoaringBitmap::new();

    visit_leaves(backend, root_digest, |leaf| {
        if let Some(ref sub_digest) = leaf.sub_receipts_digest {
            let subs = load_sub_receipts(backend, sub_digest)?;
            validate_sub_receipts_coverage(
                leaf.shard_start,
                leaf.shard_end,
                leaf.row_count,
                leaf.is_dlq,
                &subs,
            )?;
            let mut sub_admitted_rows = 0u64;
            let mut sub_dlq_rows = 0u64;
            for sub in subs {
                if sub.is_dlq {
                    sub_dlq_rows = sub_dlq_rows
                        .checked_add(sub.row_count)
                        .ok_or(Error::Invalid("manifest rows overflow"))?;
                    let idx = u32::try_from(sub.shard_idx)
                        .map_err(|_| Error::Invalid("roaring32 shard_idx exceeds u32::MAX"))?;
                    quarantined_bitmap.insert(idx);
                } else {
                    sub_admitted_rows = sub_admitted_rows
                        .checked_add(sub.row_count)
                        .ok_or(Error::Invalid("manifest rows overflow"))?;
                }
            }
            if sub_admitted_rows != leaf.admitted_rows || sub_dlq_rows != leaf.dlq_rows {
                return Err(Error::CorruptState {
                    key: root_key.clone(),
                    detail: format!(
                        "leaf row split mismatch for batch {}: leaf=({},{}) vs sub_receipts=({},{})",
                        leaf.batch_idx,
                        leaf.admitted_rows,
                        leaf.dlq_rows,
                        sub_admitted_rows,
                        sub_dlq_rows
                    ),
                });
            }
        } else if leaf.is_dlq {
            return Err(Error::CorruptState {
                key: root_key.clone(),
                detail: format!(
                    "DLQ leaf for batch {} is missing per-shard sub_receipts metadata",
                    leaf.batch_idx
                ),
            });
        } else if leaf.admitted_rows != leaf.row_count || leaf.dlq_rows != 0 {
            return Err(Error::CorruptState {
                key: root_key.clone(),
                detail: format!(
                    "non-DLQ leaf for batch {} has inconsistent row split ({}, {}) vs row_count {}",
                    leaf.batch_idx, leaf.admitted_rows, leaf.dlq_rows, leaf.row_count
                ),
            });
        }
        dlq_rows = dlq_rows
            .checked_add(leaf.dlq_rows)
            .ok_or(Error::Invalid("manifest rows overflow"))?;
        Ok(())
    })?;

    let bitmap_bytes = quarantined_bitmap.encode();
    let roaring_bitmap_digest =
        persist_roaring_bitmap_bytes(backend, &bitmap_bytes, budget, max_txn_request_bytes)?;

    let shard_count = i64::try_from(quarantined_bitmap.len())
        .map_err(|_| Error::Invalid("manifest shard_count overflow"))?;
    let rows = i64::try_from(dlq_rows).map_err(|_| Error::Invalid("manifest rows overflow"))?;

    Ok(ManifestRef {
        digest: root_digest.to_string(),
        shard_count,
        rows,
        roaring_bitmap_digest,
    })
}
