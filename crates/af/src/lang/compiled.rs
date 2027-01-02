//! Portable compiler transport. The source map's labels are diagnostic metadata.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use afl_ir::{
    Compilation, Ir, SourceMap,
    package::{self, Closure, LoadError, LoadedSource},
};
use serde::{
    Deserialize, Serialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};

pub(super) const MAX_BYTES: usize = 128 * 1024 * 1024;

pub(super) const SCHEMA: &str = "afl/compilation@8";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input<'a> {
    pub schema: Cow<'a, str>,
    pub ir: Ir,
    pub source_map: SourceMap,
    pub source: Cow<'a, str>,
    #[serde(deserialize_with = "closed_closure")]
    pub closure: Cow<'a, Closure>,
    pub package_files: Cow<'a, BTreeMap<String, String>>,
    pub closure_digest: Cow<'a, str>,
}

impl Input<'_> {
    pub(super) fn parse(bytes: &str) -> Result<Self, serde_json::Error> {
        // JSON objects inside operands and source maps must have an unambiguous
        // interpretation before any digest or re-lowering comparison.
        serde_json::from_str::<UniqueMembers>(bytes)?;
        serde_json::from_str(bytes)
    }

    pub(super) fn check_lowering(&self, compiled: &Compilation) -> Result<(), &'static str> {
        if self.ir != compiled.ir {
            return Err("IR does not match verified identity lowering of the embedded source");
        }
        if self.source_map != compiled.source_map {
            return Err("IR source map does not match the verified source spans");
        }
        Ok(())
    }
}

pub(super) enum TransportError {
    Invalid(String),
    Package(LoadError),
}

pub(super) fn load_transport(bytes: &str) -> Result<(Input<'_>, LoadedSource), TransportError> {
    use TransportError::Invalid;

    let mut artifact =
        Input::parse(bytes).map_err(|error| Invalid(format!("invalid compiled input: {error}")))?;
    if artifact.schema != SCHEMA {
        return Err(Invalid(format!("expected {SCHEMA}")));
    }
    artifact.ir.check_identity().map_err(Invalid)?;
    if artifact.source_map.schema != "afl/sourcemap@1"
        || artifact.source_map.ir_digest != artifact.ir.ir_digest
    {
        return Err(Invalid("IR source map does not identify this IR".into()));
    }
    if artifact.source_map.source_digest != afl_ir::source_digest(&artifact.source) {
        return Err(Invalid(
            "embedded AFL source does not match the source map digest".into(),
        ));
    }
    let loaded = package::load_embedded(
        std::mem::take(&mut artifact.source).into_owned(),
        &artifact.closure_digest,
        &artifact.closure,
        std::mem::take(&mut artifact.package_files).into_owned(),
    )
    .map_err(TransportError::Package)?;
    Ok((artifact, loaded))
}

fn closed_closure<'a, 'de, D: de::Deserializer<'de>>(
    deserializer: D,
) -> Result<Cow<'a, Closure>, D::Error> {
    let document = serde_json::Value::deserialize(deserializer)?;
    let closure = Closure::deserialize(&document).map_err(de::Error::custom)?;
    if serde_json::to_value(&closure).expect("closure serializes") != document {
        return Err(de::Error::custom(
            "embedded package closure is not in its closed form",
        ));
    }
    Ok(Cow::Owned(closure))
}

struct UniqueMembers;

impl<'de> Deserialize<'de> for UniqueMembers {
    fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for UniqueMembers {
    type Value = Self;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON with unique object members")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut keys = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if keys.contains(&key) {
                return Err(de::Error::custom(format!("duplicate JSON member `{key}`")));
            }
            keys.insert(key);
            map.next_value::<Self>()?;
        }
        Ok(self)
    }
}
