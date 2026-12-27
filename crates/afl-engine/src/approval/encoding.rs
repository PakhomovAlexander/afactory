use super::{Error, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

/// Values supplied by the typed reducer. Raw JSON numbers and record keys
/// beginning with '$' are excluded from the bindable domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bindable {
    Bool(bool),
    Text(String),
    Int(i64),
    Duration(i64),
    Timestamp(i64),
    Bytes(Vec<u8>),
    Principal(String),
    Identifier(String),
    Digest(String),
    Uri(String),
    ArtifactRef(String),
    ManifestRef(ManifestRef),
    List(Vec<Self>),
    Record(BTreeMap<String, Self>),
    Optional(Option<Box<Self>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestRef {
    pub digest: String,
    pub shard_count: i64,
    pub rows: i64,
    pub roaring_bitmap_digest: String,
}

impl Bindable {
    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        canonical(&self.encode()?)
    }

    fn encode(&self) -> Result<Value> {
        Ok(match self {
            Self::Bool(value) => json!(value),
            Self::Text(value) => json!(value),
            Self::Int(value) => json!(Int(*value)),
            Self::Duration(value) => json!({"$dur_ms": value.to_string()}),
            Self::Timestamp(value) => json!({"$ts_ms": value.to_string()}),
            Self::Bytes(value) => json!({"$b64u": URL_SAFE_NO_PAD.encode(value)}),
            Self::Principal(value) => {
                let value = value.to_ascii_lowercase();
                principal(&value)?;
                json!({"$principal": value})
            }
            Self::Identifier(value) => {
                identifier(value)?;
                json!({"$ident": value})
            }
            Self::Digest(value) => {
                bindable_digest(value)?;
                json!({"$digest": value})
            }
            Self::Uri(value) => {
                let uri =
                    fluent_uri::Uri::parse(value.as_str()).map_err(|_| Error::Invalid("URI"))?;
                json!({"$uri": uri.normalize().as_str()})
            }
            Self::ArtifactRef(value) => {
                artifact_ref(value)?;
                json!({"$artifact_ref": value})
            }
            Self::ManifestRef(value) => {
                if value.shard_count < 0 || value.rows < 0 {
                    return Err(Error::Invalid("manifest bounds"));
                }
                json!({"$manifest_ref": {
                    "digest": Self::Digest(value.digest.clone()).encode()?,
                    "shard_count": Int(value.shard_count),
                    "rows": Int(value.rows),
                    "roaring_bitmap_digest": Self::Digest(value.roaring_bitmap_digest.clone()).encode()?
                }})
            }
            Self::List(values) => {
                Value::Array(values.iter().map(Self::encode).collect::<Result<_>>()?)
            }
            Self::Record(values) => Value::Object(encode_record(values)?),
            Self::Optional(Some(value)) => value.encode()?,
            Self::Optional(None) => Value::Null,
        })
    }
}

pub(super) fn encode_record(values: &BTreeMap<String, Bindable>) -> Result<Map<String, Value>> {
    values
        .iter()
        .map(|(key, value)| {
            if key.is_empty() || key.starts_with('$') {
                return Err(Error::Invalid("bindable record key"));
            }
            Ok((key.clone(), value.encode()?))
        })
        .collect()
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) struct Int(pub i64);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntWire {
    #[serde(rename = "$i64")]
    decimal: String,
}

impl Serialize for Int {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        IntWire {
            decimal: self.0.to_string(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Int {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let IntWire { decimal } = IntWire::deserialize(deserializer)?;
        let value: i64 = decimal.parse().map_err(serde::de::Error::custom)?;
        if value.to_string() != decimal {
            return Err(serde::de::Error::custom("noncanonical i64"));
        }
        Ok(Self(value))
    }
}

pub(crate) fn canonical(value: &impl Serialize) -> Result<Vec<u8>> {
    Ok(af_contracts::canonical_json::canonicalize(
        &serde_json::to_value(value)?,
    )?)
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        af_contracts::hex::encode(&Sha256::digest(bytes))
    )
}

pub(super) fn digest(value: &str) -> Result<()> {
    if af_contracts::is_digest(value) {
        Ok(())
    } else {
        Err(Error::Invalid("SHA-256 digest"))
    }
}

fn bindable_digest(value: &str) -> Result<()> {
    if afl_ir::value::is_digest(value) {
        Ok(())
    } else {
        Err(Error::Invalid("Digest"))
    }
}

fn artifact_ref(value: &str) -> Result<()> {
    afl_ir::value::ArtifactRef::parse(value)
        .map(|_| ())
        .ok_or(Error::Invalid("ArtifactRef"))
}

pub(super) fn identifier(value: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    {
        return Err(Error::Invalid("identifier"));
    }
    Ok(())
}

pub(super) fn principal(value: &str) -> Result<()> {
    if !afl_ir::runtime::principal(value) {
        return Err(Error::Invalid("canonical principal"));
    }
    Ok(())
}

pub(super) fn nonce() -> Result<String> {
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|_| Error::Entropy)?;
    Ok(format!("n_{}", URL_SAFE_NO_PAD.encode(random)))
}

/// Validate an already encoded value, including reserved wrappers from an
/// offline input. Unrecognized wrappers and raw JSON numbers are refused.
pub(super) fn check_encoded(value: &Value) -> Result<()> {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(()),
        Value::Number(_) => Err(Error::Invalid("raw number in bindable arguments")),
        Value::Array(values) => values.iter().try_for_each(check_encoded),
        Value::Object(fields) => {
            if let Some((tag, payload)) = fields.iter().find(|(key, _)| key.starts_with('$')) {
                if fields.len() != 1 {
                    return Err(Error::Invalid("typed wrapper has extra fields"));
                }
                if tag == "$manifest_ref" {
                    return check_manifest(payload);
                }
                let text = payload
                    .as_str()
                    .ok_or(Error::Invalid("typed wrapper payload"))?;
                match tag.as_str() {
                    "$i64" | "$dur_ms" | "$ts_ms" => {
                        let decimal: i64 = text.parse().map_err(|_| Error::Invalid("typed i64"))?;
                        if decimal.to_string() != text {
                            return Err(Error::Invalid("typed i64 spelling"));
                        }
                    }
                    "$b64u" => {
                        URL_SAFE_NO_PAD
                            .decode(text)
                            .map_err(|_| Error::Invalid("base64url"))?;
                    }
                    "$principal" => principal(text)?,
                    "$ident" => identifier(text)?,
                    "$digest" => bindable_digest(text)?,
                    "$artifact_ref" => artifact_ref(text)?,
                    "$uri" => {
                        let uri =
                            fluent_uri::Uri::parse(text).map_err(|_| Error::Invalid("URI"))?;
                        if uri.normalize().as_str() != text {
                            return Err(Error::Invalid("URI spelling"));
                        }
                    }
                    _ => return Err(Error::Invalid("unsupported bindable type")),
                }
                return Ok(());
            }
            if fields.contains_key("") {
                return Err(Error::Invalid("bindable record key"));
            }
            fields.values().try_for_each(check_encoded)
        }
    }
}

fn check_manifest(value: &Value) -> Result<()> {
    let fields = value
        .as_object()
        .filter(|fields| fields.len() == 4)
        .ok_or(Error::Invalid("manifest reference"))?;
    for field in ["digest", "roaring_bitmap_digest"] {
        let value = fields.get(field).ok_or(Error::Invalid("manifest digest"))?;
        bindable_digest(
            value["$digest"]
                .as_str()
                .ok_or(Error::Invalid("manifest digest"))?,
        )?;
        check_encoded(value)?;
    }
    for field in ["shard_count", "rows"] {
        let value = fields.get(field).ok_or(Error::Invalid("manifest bounds"))?;
        let bound: Int = serde_json::from_value(value.clone())?;
        if bound.0 < 0 {
            return Err(Error::Invalid("manifest bounds"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn principal_signing_requires_canonical_spelling() {
        let encoded = json!({"$principal": "principal:alice"});
        check_encoded(&encoded).unwrap();
        assert_eq!(
            Bindable::Principal("principal:alice".into())
                .signing_bytes()
                .unwrap(),
            canonical(&encoded).unwrap()
        );
        for value in ["principal:ALICE", "PRINCIPAL:alice"] {
            // The encoder writes the canonical spelling; stored bytes must already have it.
            assert_eq!(
                Bindable::Principal(value.into()).signing_bytes().unwrap(),
                canonical(&encoded).unwrap()
            );
            assert!(check_encoded(&json!({"$principal": value})).is_err());
        }
    }

    #[test]
    fn canonical_artifact_reference_and_digest_are_disjoint() {
        let digest = format!("sha256:{}", "f".repeat(64));
        let reference = format!("artifact:{digest}@text/markdown:4200");
        for (binding, encoded) in [
            (Bindable::Digest(digest.clone()), json!({"$digest": digest})),
            (
                Bindable::ArtifactRef(reference.clone()),
                json!({"$artifact_ref": reference}),
            ),
        ] {
            assert_eq!(
                binding.signing_bytes().unwrap(),
                canonical(&encoded).unwrap()
            );
            check_encoded(&encoded).unwrap();
        }
        for invalid in [
            digest,
            reference.replace(":4200", ":04200"),
            reference.replace(":4200", ":+4200"),
            reference.replace("text/markdown", "Text/Markdown"),
            reference.replace("text/markdown", "text"),
            reference.replace("sha256", "SHA256"),
        ] {
            assert!(
                Bindable::ArtifactRef(invalid.clone())
                    .signing_bytes()
                    .is_err()
            );
            assert!(check_encoded(&json!({"$artifact_ref": invalid})).is_err());
        }
        assert!(Bindable::Digest(reference.clone()).signing_bytes().is_err());
        assert!(check_encoded(&json!({"$digest": reference})).is_err());
    }
}
