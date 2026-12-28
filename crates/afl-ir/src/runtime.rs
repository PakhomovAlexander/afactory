//! Runtime value representations shared by the simulator and durable engine.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

use crate::{
    binding::tagged,
    value::{ArtifactRef, is_digest},
};

/// Decode unpadded base64url with zero unused bits in the final sextet.
pub fn decode_bytes(value: &str) -> Result<Vec<u8>, &'static str> {
    URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| "invalid base64url bytes")
}

pub fn principal(value: &str) -> bool {
    value.strip_prefix("principal:").is_some_and(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"@._+-".contains(&b))
    })
}

/// Check the RFC 3986 syntax used by durable URI bindings.
pub fn signing_uri(value: &str) -> bool {
    fn component(value: &str, extra: &[u8], escapes: bool) -> bool {
        let mut bytes = value.bytes();
        while let Some(byte) = bytes.next() {
            if byte == b'%' && escapes {
                if !matches!(
                    (bytes.next(), bytes.next()),
                    (Some(a), Some(b)) if a.is_ascii_hexdigit() && b.is_ascii_hexdigit()
                ) {
                    return false;
                }
            } else if !(byte.is_ascii_alphanumeric()
                || b"-._~".contains(&byte)
                || extra.contains(&byte))
            {
                return false;
            }
        }
        true
    }

    let Some((scheme, tail)) = value.split_once(':') else {
        return false;
    };
    if !scheme
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        || !scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte))
    {
        return false;
    }
    let (path, fragment) = tail.split_once('#').unwrap_or((tail, ""));
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    if !component(query, b"!$&'()*+,;=:@/?", true) || !component(fragment, b"!$&'()*+,;=:@/?", true)
    {
        return false;
    }
    let Some(with_authority) = path.strip_prefix("//") else {
        return component(path, b"!$&'()*+,;=:@/", true);
    };
    let (authority, path) = with_authority
        .split_once('/')
        .unwrap_or((with_authority, ""));
    let (user, host) = authority.split_once('@').unwrap_or(("", authority));
    if !component(user, b"!$&'()*+,;=:", true) || !component(path, b"!$&'()*+,;=:@/", true) {
        return false;
    }
    if let Some(host) = host.strip_prefix('[') {
        let Some((literal, tail)) = host.split_once(']') else {
            return false;
        };
        let address = literal.parse::<std::net::Ipv6Addr>().is_ok()
            || literal
                .strip_prefix(['v', 'V'])
                .and_then(|future| future.split_once('.'))
                .is_some_and(|(version, address)| {
                    !version.is_empty()
                        && version.bytes().all(|byte| byte.is_ascii_hexdigit())
                        && !address.is_empty()
                        && component(address, b"!$&'()*+,;=:", false)
                });
        return address
            && (tail.is_empty()
                || tail
                    .strip_prefix(':')
                    .is_some_and(|port| port.bytes().all(|byte| byte.is_ascii_digit())));
    }
    let (host, port) = host.split_once(':').unwrap_or((host, ""));
    component(host, b"!$&'()*+,;=", true) && port.bytes().all(|byte| byte.is_ascii_digit())
}

/// Check the URL input refinement as well as the durable URI syntax.
pub fn signing_url(value: &str) -> bool {
    signing_uri(value) && url::Url::parse(value).is_ok_and(|url| url.has_host())
}

pub fn unwrap_some(value: &Value) -> Option<&Value> {
    value
        .as_object()
        .filter(|obj| obj.len() == 1)
        .and_then(|obj| obj.get("some"))
}

fn artifact_of(value: &Value, media_type: &str) -> bool {
    value
        .as_str()
        .and_then(ArtifactRef::parse)
        .is_some_and(|artifact| artifact.media_type == media_type)
}

pub fn typed(value: &Value, ty: &Value, strict: bool) -> bool {
    typed_with(
        value,
        ty,
        strict,
        &|value, ty| match ty["value"].as_str().unwrap_or("") {
            "Bool" => value.is_boolean(),
            "Int" | "Duration" => value.as_i64().is_some(),
            "Timestamp" => {
                value.as_i64().is_some()
                    || value
                        .as_str()
                        .is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
            }
            "Bytes" => value.as_str().is_some(),
            "Size" => value.as_i64().is_some_and(|bytes| bytes >= 0),
            "Text" | "Identifier" => value.is_string(),
            "Principal" => value.as_str().is_some_and(principal),
            "Digest" | "@af/git@1.Sha" => value.as_str().is_some_and(is_digest),
            "ArtifactRef" => value.as_str().and_then(ArtifactRef::parse).is_some(),
            "@af/git@1.RepoTree" => artifact_of(value, "application/vnd.afl.local-tree+json"),
            "@std/fs@1.DirRef" => artifact_of(value, "application/vnd.afl.fs-dir+json"),
            "Uri" | "@std/types@1.Url" => {
                value.as_str().is_some_and(|s| url::Url::parse(s).is_ok())
            }
            "Provider" => value.is_string(),
            domain => value
                .as_str()
                .is_some_and(|text| crate::valid_refined_string(domain, text)),
        },
    )
}

/// Checks an evaluated input in runtime form using the input decoder's scalar rules.
pub fn valid_evaluated_input(
    value: &Value,
    ty: &Value,
    validate_scalar: fn(&Value, &Value) -> Result<(), &'static str>,
) -> bool {
    typed_with(value, ty, true, &|value, ty| {
        validate_scalar(value, ty).is_ok()
    })
}

fn typed_with(
    value: &Value,
    ty: &Value,
    strict: bool,
    validate_scalar: &impl Fn(&Value, &Value) -> bool,
) -> bool {
    let spec = &ty["value"];
    let typed = |value: &Value, ty: &Value| typed_with(value, ty, strict, validate_scalar);
    match ty["kind"].as_str().unwrap_or("") {
        "scalar" => validate_scalar(value, ty),
        "list" => value
            .as_array()
            .is_some_and(|items| items.iter().all(|item| typed(item, spec))),
        "optional" => {
            value.is_null()
                || unwrap_some(value).is_some_and(|inner| typed(inner, spec))
                || (!strict && typed(value, spec))
        }
        "tuple" => spec
            .as_array()
            .zip(value.as_array())
            .is_some_and(|(types, values)| {
                types.len() == values.len() && types.iter().zip(values).all(|(t, v)| typed(v, t))
            }),
        "record" | "schema" => {
            let fields = if ty["kind"] == "schema" {
                &spec[1]
            } else {
                spec
            };
            fields
                .as_object()
                .zip(value.as_object())
                .is_some_and(|(fields, values)| {
                    (!strict || fields.keys().all(|key| values.contains_key(key)))
                        && values
                            .iter()
                            .all(|(k, v)| fields.get(k).is_some_and(|t| typed(v, t)))
                })
        }
        "union" => spec
            .as_array()
            .is_some_and(|variants| union_arm_with(value, variants, typed).is_some()),
        "empty" => value.is_null(),
        _ => false,
    }
}

pub fn union_arm<'a>(
    value: &'a Value,
    variants: &'a [Value],
    strict: bool,
) -> Option<(&'a Value, &'a Value)> {
    union_arm_with(value, variants, |value, ty| typed(value, ty, strict))
}

fn union_arm_with<'a>(
    value: &'a Value,
    variants: &'a [Value],
    typed: impl Fn(&Value, &Value) -> bool,
) -> Option<(&'a Value, &'a Value)> {
    if let Some(tag) = value.get("type")
        && let Some(inner) = value.get("value")
        && value.as_object()?.len() == 2
    {
        if let Some(ty) = variants.iter().find(|ty| *ty == tag) {
            return typed(inner, ty).then_some((ty, inner));
        }
        if tag.get("kind").is_some() {
            return None;
        }
    }
    // Historical fixtures could use bare values. Text is the default
    // for a bare string that also spells a more specific scalar.
    let mut matching = variants.iter().filter(|ty| typed(value, ty));
    let first = matching.next()?;
    if first["kind"] == "scalar" && first["value"] == "Text" {
        return Some((first, value));
    }
    let Some(second) = matching.next() else {
        return Some((first, value));
    };
    std::iter::once(second)
        .chain(matching)
        .find(|ty| ty["kind"] == "scalar" && ty["value"] == "Text")
        .map(|ty| (ty, value))
}

fn accepts(ty: &Value, provided: &Value) -> bool {
    let parse = |ty: &Value| serde_json::from_value::<crate::Type>(ty.clone()).ok();
    parse(ty)
        .zip(parse(provided))
        .is_some_and(|(ty, provided)| ty.accepts(&provided))
}

fn coercion_arm<'a>(variants: &'a [Value], from: &Value) -> Result<&'a Value, &'static str> {
    if let Some(arm) = variants.iter().find(|arm| *arm == from) {
        return Ok(arm);
    }
    let error = "missing or invalid union alternative";
    let mut matching = variants.iter().filter(|arm| accepts(arm, from));
    let arm = matching.next().ok_or(error)?;
    if matching.next().is_some() {
        return Err(error);
    }
    Ok(arm)
}

/// Read the explicitly selected member of a runtime union.
pub fn tagged_member<'a>(value: &'a Value, variants: &[Value]) -> Option<(&'a Value, &'a Value)> {
    let fields = value.as_object().filter(|fields| fields.len() == 2)?;
    let tag = fields.get("type")?;
    let inner = fields.get("value")?;
    (variants.contains(tag) && (!inner.is_null() || tag["kind"] == "optional"))
        .then_some((tag, inner))
}

fn is_none_literal(value: &Value, ty: &Value) -> bool {
    value.is_null() && ty["kind"] == "optional" && ty["value"]["kind"] == "empty"
}

pub fn literal_matches(
    literal: &Value,
    subject: &Value,
    subject_type: &Value,
) -> Result<bool, &'static str> {
    if let Some(ty) = literal.get("type")
        && ty["kind"].is_string()
        && let Some(value) = literal.get("value")
        && literal.as_object().is_some_and(|fields| fields.len() == 2)
    {
        if subject_type["kind"] == "union" && is_none_literal(value, ty) {
            return Ok(subject_type["value"]
                .as_array()
                .and_then(|arms| tagged_member(subject, arms))
                .is_some_and(|(tag, inner)| tag["kind"] == "optional" && inner.is_null()));
        }
        return Ok(normalize(value.clone(), subject_type, ty)? == *subject);
    }
    Ok(literal == subject)
}

pub fn normalize(value: Value, ty: &Value, from: &Value) -> Result<Value, &'static str> {
    let spec = &ty["value"];
    let source = &from["value"];
    if from["kind"] == "union" && ty["kind"] != "union" {
        if ty["kind"] == "optional" && accepts(spec, from) {
            return Ok(json!({ "some": normalize(value, spec, from)? }));
        }
        let (arm, inner) = source
            .as_array()
            .and_then(|arms| tagged_member(&value, arms))
            .filter(|(arm, _)| accepts(ty, arm))
            .ok_or("missing or invalid union alternative")?;
        return normalize(inner.clone(), ty, arm);
    }
    match ty["kind"].as_str() {
        Some("scalar") if spec.as_str() == Some("Timestamp") => {
            if let Some(text) = value.as_str() {
                let dt = chrono::DateTime::parse_from_rfc3339(text)
                    .map_err(|_| "invalid RFC3339 timestamp")?;
                return Ok(json!(dt.timestamp_millis()));
            }
            Ok(value)
        }
        Some("union") => {
            let variants = spec.as_array().ok_or("compiled union")?;
            let error = "missing or invalid union alternative";
            let (arm, inner, source_type) = if from.is_null() {
                let (arm, inner) = union_arm(&value, variants, false).ok_or(error)?;
                (arm, inner, from)
            } else if from["kind"] == "union" {
                let (tag, inner) = source
                    .as_array()
                    .and_then(|arms| tagged_member(&value, arms))
                    .ok_or(error)?;
                (coercion_arm(variants, tag)?, inner, tag)
            } else if is_none_literal(&value, from) {
                let mut optional = variants.iter().filter(|arm| arm["kind"] == "optional");
                let arm = optional.next().ok_or(error)?;
                if optional.next().is_some() {
                    return Err(error);
                }
                (arm, &value, from)
            } else {
                (coercion_arm(variants, from)?, &value, from)
            };
            let inner = normalize(inner.clone(), arm, source_type)?;
            // The producers validate scalar spellings. Check their presence and the member shape.
            if (inner.is_null() && arm["kind"] != "optional")
                || !typed_with(&inner, arm, true, &|value, _| !value.is_null())
            {
                return Err(error);
            }
            Ok(tagged(arm, inner))
        }
        Some("optional") if !value.is_null() => {
            if let Some(inner) = unwrap_some(&value) {
                Ok(json!({ "some": normalize(inner.clone(), spec, source)? }))
            } else {
                normalize(value, spec, source)
            }
        }
        Some("list" | "tuple") => {
            let Value::Array(items) = value else {
                return Ok(value);
            };
            items
                .into_iter()
                .enumerate()
                .map(|(i, value)| {
                    if ty["kind"] == "tuple" {
                        normalize(value, &spec[i], &source[i])
                    } else {
                        normalize(value, spec, source)
                    }
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        Some("record" | "schema") => {
            let Value::Object(fields) = value else {
                return Ok(value);
            };
            let spec = if ty["kind"] == "schema" {
                &spec[1]
            } else {
                spec
            };
            let source = if from["kind"] == "schema" {
                &source[1]
            } else {
                source
            };
            fields
                .into_iter()
                .map(|(key, value)| {
                    let value = normalize(value, &spec[&key], &source[&key])?;
                    Ok((key, value))
                })
                .collect::<Result<serde_json::Map<_, _>, _>>()
                .map(Value::Object)
        }
        _ => Ok(value),
    }
}

pub fn uri_within(value: &str, prefix: &str) -> bool {
    fn clean(s: &str) -> bool {
        let has_authority = s
            .split_once(':')
            .and_then(|(_, tail)| tail.strip_prefix("//"))
            .and_then(|tail| tail.split(['/', '?', '#']).next())
            .is_some_and(|authority| !authority.trim().is_empty());
        let s = s.to_ascii_lowercase();
        has_authority
            && !["%2e", "%2f", "%5c", "\\"]
                .iter()
                .any(|bad| s.contains(bad))
            && !s
                .split(['/', '?', '#'])
                .any(|segment| matches!(segment, "." | ".."))
    }
    if !clean(value) || !clean(prefix) {
        return false;
    }
    let Ok(value) = url::Url::parse(value) else {
        return false;
    };
    let Ok(prefix) = url::Url::parse(prefix) else {
        return false;
    };
    value.scheme() == prefix.scheme()
        && value.host().is_some()
        && value.host() == prefix.host()
        && value.port_or_known_default() == prefix.port_or_known_default()
        && prefix.query().is_none()
        && prefix.fragment().is_none()
        && prefix.path().ends_with('/')
        && value.path().starts_with(prefix.path())
}

pub fn within(value: &Value, allowed: &Value, kind: &str) -> bool {
    allowed.as_array().is_some_and(|list| match kind {
        "within_subset" => value
            .as_array()
            .is_some_and(|items| items.iter().all(|item| list.contains(item))),
        "within_uri_prefix" => value.as_str().is_some_and(|s| {
            list.iter()
                .filter_map(Value::as_str)
                .any(|p| uri_within(s, p))
        }),
        _ => list.contains(value),
    })
}

/// Decode a workflow input using the caller's scalar validation rules.
/// An optional input supplies its inner value directly or supplies `null`.
pub fn decode_input(
    value: &Value,
    ty: &Value,
    validate_scalar: fn(&Value, &Value) -> Result<(), &'static str>,
) -> Result<Value, &'static str> {
    let spec = &ty["value"];
    match ty["kind"].as_str().unwrap_or("") {
        "scalar" => {
            validate_scalar(value, ty)?;
            Ok(value.clone())
        }
        "empty" if value.is_null() => Ok(Value::Null),
        "empty" => Err("invalid input value"),
        "list" => value
            .as_array()
            .ok_or("invalid input list")?
            .iter()
            .map(|item| decode_input(item, spec, validate_scalar))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        "optional" if value.is_null() => Ok(Value::Null),
        "optional" => Ok(json!({ "some": decode_input(value, spec, validate_scalar)? })),
        "tuple" => {
            let types = spec.as_array().ok_or("compiled tuple")?;
            let items = value
                .as_array()
                .filter(|items| items.len() == types.len())
                .ok_or("invalid input tuple")?;
            types
                .iter()
                .zip(items)
                .map(|(t, v)| decode_input(v, t, validate_scalar))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        "record" | "schema" => {
            let fields = if ty["kind"] == "schema" {
                &spec[1]
            } else {
                spec
            };
            let fields = fields.as_object().ok_or("compiled record")?;
            let obj = value
                .as_object()
                .filter(|obj| {
                    obj.len() == fields.len() && fields.keys().all(|k| obj.contains_key(k))
                })
                .ok_or("invalid input record")?;
            fields
                .iter()
                .map(|(k, t)| Ok((k.clone(), decode_input(&obj[k], t, validate_scalar)?)))
                .collect::<Result<serde_json::Map<_, _>, _>>()
                .map(Value::Object)
        }
        "union" => {
            let variants = spec.as_array().ok_or("compiled union")?;
            if let Some(tag) = value.get("type")
                && let Some(inner) = value.get("value")
                && value.as_object().is_some_and(|obj| obj.len() == 2)
            {
                if let Some(arm) = variants.iter().find(|arm| *arm == tag) {
                    return Ok(tagged(arm, decode_input(inner, arm, validate_scalar)?));
                }
                if tag.get("kind").is_some() {
                    return Err("invalid input union tag");
                }
            }
            let mut matching = variants.iter().filter_map(|arm| {
                decode_input(value, arm, validate_scalar)
                    .ok()
                    .map(|decoded| (arm, decoded))
            });
            let (arm, decoded) = matching.next().ok_or("invalid input union value")?;
            if arm["kind"] == "scalar" && arm["value"] == "Text" {
                return Ok(tagged(arm, decoded));
            }
            let Some(second) = matching.next() else {
                return Ok(tagged(arm, decoded));
            };
            std::iter::once(second)
                .chain(matching)
                .find(|(arm, _)| arm["kind"] == "scalar" && arm["value"] == "Text")
                .map(|(arm, decoded)| tagged(arm, decoded))
                .ok_or("ambiguous input union value")
        }
        _ => Err("unsupported input type"),
    }
}

#[cfg(test)]
#[test]
fn bytes_require_canonical_base64url() {
    assert!(decode_bytes("").unwrap().is_empty());
    assert_eq!(decode_bytes("_w").unwrap(), [255]);
    assert_eq!(decode_bytes("AQI").unwrap(), [1, 2]);
    for invalid in ["A", "AR", "AQJ", "AQI=", "/w", "AQI\n"] {
        assert!(decode_bytes(invalid).is_err(), "{invalid:?}");
    }
}

#[cfg(test)]
#[test]
fn union_coercion_rejects_nested_null_outside_an_optional() {
    let principal = json!({"kind": "scalar", "value": "Principal"});
    let required = json!({"kind": "list", "value": principal});
    let optional = json!({
        "kind": "list", "value": {"kind": "optional", "value": principal}
    });
    let union =
        |arm: &Value| json!({"kind": "union", "value": [arm, {"kind": "scalar", "value": "Bool"}]});
    let missing = json!([null]);
    assert_eq!(
        normalize(missing.clone(), &union(&required), &required),
        Err("missing or invalid union alternative")
    );
    assert_eq!(
        normalize(missing.clone(), &union(&optional), &optional),
        Ok(tagged(&optional, missing))
    );
}

#[cfg(test)]
#[test]
fn optional_coercion_preserves_a_union_value() {
    let scalar = |name| json!({"kind": "scalar", "value": name});
    let optional = |item| json!({"kind": "optional", "value": item});
    for (member, other, payload) in [
        (optional(scalar("Int")), scalar("Bool"), Value::Null),
        (
            optional(scalar("Identifier")),
            scalar("Text"),
            json!({"some": "alice"}),
        ),
    ] {
        let from = json!({"kind": "union", "value": [member, other]});
        let value = tagged(&member, payload);
        let to = optional(from.clone());
        assert_eq!(
            normalize(value.clone(), &to, &from),
            Ok(json!({"some": value}))
        );
    }

    let member = optional(scalar("Identifier"));
    let to = optional(scalar("Text"));
    let from = json!({"kind": "union", "value": [member, to]});
    let payload = json!({"some": "alice"});
    assert_eq!(
        normalize(tagged(&member, payload.clone()), &to, &from),
        Ok(payload)
    );
}
