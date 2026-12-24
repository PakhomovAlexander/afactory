use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::{Object, Result, fail};

pub(crate) fn subset(expected: &Object, actual: &Object) -> bool {
    expected
        .iter()
        .all(|(key, value)| actual.get(key) == Some(value))
}

pub(crate) fn principal(value: &str) -> bool {
    value.strip_prefix("principal:").is_some_and(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"@._+-".contains(&b))
    })
}

pub(crate) use afl_ir::value::is_digest as digest;

pub(crate) fn unwrap_some(value: &Value) -> Option<&Value> {
    value
        .as_object()
        .filter(|obj| obj.len() == 1)
        .and_then(|obj| obj.get("some"))
}

/// Normalizes a value already validated in permissive mode into the runtime
/// representation (canonical `Optional` `{"some": inner}` / `null`, millisecond
/// `Timestamp` scalars, and tagged `union` arms), recursively handling nested
/// optionals, lists, tuples, records, schemas, and unions.
///
/// Deterministic ambiguity rule for `Optional<T>`: if the candidate is a
/// single-key `{"some": inner}` object whose `inner` matches `T` under
/// permissive typing, treat it as an explicit wrapper; otherwise treat the
/// candidate itself as a bare `T` (for example a record whose sole field is
/// named `some`) and wrap it in `{"some": ...}`.
pub(crate) fn normalize_permissive(value: Value, ty: &Value) -> Value {
    let spec = &ty["value"];
    match ty["kind"].as_str().unwrap_or("") {
        "scalar" if spec.as_str() == Some("Timestamp") => {
            if let Some(text) = value.as_str()
                && let Ok(dt) = chrono::DateTime::parse_from_rfc3339(text)
            {
                return json!(dt.timestamp_millis());
            }
            value
        }
        "optional" => {
            if value.is_null() {
                Value::Null
            } else if let Some(inner) = unwrap_some(&value)
                && typed(inner, spec, false)
            {
                json!({ "some": normalize_permissive(inner.clone(), spec) })
            } else {
                json!({ "some": normalize_permissive(value, spec) })
            }
        }
        "list" => match value {
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|item| normalize_permissive(item, spec))
                    .collect(),
            ),
            other => other,
        },
        "tuple" => match (value, spec.as_array()) {
            (Value::Array(items), Some(types)) if items.len() == types.len() => Value::Array(
                items
                    .into_iter()
                    .zip(types)
                    .map(|(item, t)| normalize_permissive(item, t))
                    .collect(),
            ),
            (other, _) => other,
        },
        "record" | "schema" => {
            let fields = if ty["kind"] == "schema" {
                &spec[1]
            } else {
                spec
            };
            match (value, fields.as_object()) {
                (Value::Object(mut obj), Some(field_types)) => {
                    for (key, field_ty) in field_types {
                        if let Some(field_val) = obj.remove(key) {
                            obj.insert(key.clone(), normalize_permissive(field_val, field_ty));
                        }
                    }
                    Value::Object(obj)
                }
                (other, _) => other,
            }
        }
        "union" => {
            if let Some(variants) = spec.as_array()
                && let Some((arm, inner)) = union_arm(&value, variants, false)
            {
                return afl_ir::binding::tagged(arm, normalize_permissive(inner.clone(), arm));
            }
            value
        }
        _ => value,
    }
}

/// Validates and decodes an external workflow or policy input into the internal runtime
/// representation, matching `afl-engine::reducer::decode_input`: external `Optional<T>`
/// inputs supply a bare `T` (wrapped into `{"some": inner}`) or `null`.
pub(crate) fn decode_input(value: &Value, ty: &Value) -> Result<Value> {
    let spec = &ty["value"];
    match ty["kind"].as_str().unwrap_or("") {
        "scalar" | "empty" => typed(value, ty, true)
            .then(|| value.clone())
            .ok_or_else(|| fail("E0803", "invalid input value")),
        "list" => value
            .as_array()
            .ok_or_else(|| fail("E0803", "invalid input list"))?
            .iter()
            .map(|item| decode_input(item, spec))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        "optional" => {
            if value.is_null() {
                Ok(Value::Null)
            } else {
                Ok(json!({ "some": decode_input(value, spec)? }))
            }
        }
        "tuple" => {
            let types = spec.as_array().expect("compiled tuple");
            let items = value
                .as_array()
                .filter(|items| items.len() == types.len())
                .ok_or_else(|| fail("E0803", "invalid input tuple"))?;
            types
                .iter()
                .zip(items)
                .map(|(t, v)| decode_input(v, t))
                .collect::<Result<Vec<_>>>()
                .map(Value::Array)
        }
        "record" | "schema" => {
            let fields = if ty["kind"] == "schema" {
                &spec[1]
            } else {
                spec
            };
            let fields = fields.as_object().expect("compiled record");
            let obj = value
                .as_object()
                .filter(|obj| {
                    obj.len() == fields.len() && fields.keys().all(|k| obj.contains_key(k))
                })
                .ok_or_else(|| fail("E0803", "invalid input record"))?;
            fields
                .iter()
                .map(|(k, t)| Ok((k.clone(), decode_input(&obj[k], t)?)))
                .collect::<Result<serde_json::Map<_, _>>>()
                .map(Value::Object)
        }
        "union" => {
            let variants = spec.as_array().expect("compiled union");
            if let Some(tag) = value.get("type")
                && let Some(inner) = value.get("value")
                && value.as_object().is_some_and(|obj| obj.len() == 2)
            {
                if let Some(arm) = variants.iter().find(|arm| *arm == tag) {
                    return Ok(json!({ "type": arm, "value": decode_input(inner, arm)? }));
                }
                if tag.get("kind").is_some() {
                    return Err(fail("E0803", "invalid input union tag"));
                }
            }
            let mut matching = variants
                .iter()
                .filter_map(|arm| decode_input(value, arm).ok().map(|decoded| (arm, decoded)));
            let first = matching
                .next()
                .ok_or_else(|| fail("E0803", "invalid input union value"))?;
            if first.0["kind"] == "scalar" && first.0["value"] == "Text" {
                return Ok(first.1);
            }
            let Some(second) = matching.next() else {
                return Ok(first.1);
            };
            std::iter::once(second)
                .chain(matching)
                .find(|(arm, _)| arm["kind"] == "scalar" && arm["value"] == "Text")
                .map(|(_, decoded)| decoded)
                .ok_or_else(|| fail("E0803", "ambiguous input union value"))
        }
        _ => Err(fail("E0803", "unsupported input type")),
    }
}

pub(crate) fn typed(value: &Value, ty: &Value, strict: bool) -> bool {
    let spec = &ty["value"];
    match ty["kind"].as_str().unwrap_or("") {
        "scalar" => match spec.as_str().unwrap_or("") {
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
            "Digest" | "@af/git@1.Sha" => value.as_str().is_some_and(digest),
            "ArtifactRef" => value
                .as_str()
                .and_then(afl_ir::value::ArtifactRef::parse)
                .is_some(),
            "@af/git@1.RepoTree" => value
                .as_str()
                .and_then(afl_ir::value::ArtifactRef::parse)
                .is_some_and(|r| r.media_type == "application/vnd.afl.local-tree+json"),
            "@std/fs@1.DirRef" => value
                .as_str()
                .and_then(afl_ir::value::ArtifactRef::parse)
                .is_some_and(|r| r.media_type == "application/vnd.afl.fs-dir+json"),
            "Uri" | "@std/types@1.Url" => {
                value.as_str().is_some_and(|s| url::Url::parse(s).is_ok())
            }
            "@af/git@1.RepoSlug" => value.as_str().is_some_and(|s| {
                s.split_once('/')
                    .is_some_and(|(owner, repo)| ident_component(owner) && ident_component(repo))
            }),
            "@af/git@1.Branch" => value.as_str().is_some_and(|s| {
                !s.is_empty() && !s.contains("..") && s.split('/').all(ident_component)
            }),
            "Provider" | "@std/types@1.Email" | "@std/types@1.Slug" | "@std/types@1.DateIso" => {
                value.is_string()
            }
            _ => false,
        },
        "list" => value
            .as_array()
            .is_some_and(|items| items.iter().all(|item| typed(item, spec, strict))),
        "optional" => {
            value.is_null()
                || unwrap_some(value).is_some_and(|inner| typed(inner, spec, strict))
                || (!strict && typed(value, spec, strict))
        }
        "tuple" => spec
            .as_array()
            .zip(value.as_array())
            .is_some_and(|(types, values)| {
                types.len() == values.len()
                    && types.iter().zip(values).all(|(t, v)| typed(v, t, strict))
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
                            .all(|(k, v)| fields.get(k).is_some_and(|t| typed(v, t, strict)))
                })
        }
        "union" => union_arm(value, spec.as_array().expect("compiled union"), strict).is_some(),
        "empty" => value.is_null(),
        _ => false,
    }
}

fn union_arm<'a>(
    value: &'a Value,
    variants: &'a [Value],
    strict: bool,
) -> Option<(&'a Value, &'a Value)> {
    if let Some(tag) = value.get("type")
        && let Some(inner) = value.get("value")
        && value.as_object()?.len() == 2
    {
        if let Some(ty) = variants.iter().find(|ty| *ty == tag) {
            return typed(inner, ty, strict).then_some((ty, inner));
        }
        if tag.get("kind").is_some() {
            return None;
        }
    }
    // Historical fixtures could use bare values. Text is the default
    // for a bare string that also spells a more specific scalar.
    let mut matching = variants.iter().filter(|ty| typed(value, ty, strict));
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

pub(crate) fn normalize(value: Value, ty: &Value, from: &Value) -> Result<Value> {
    let spec = &ty["value"];
    let source = &from["value"];
    match ty["kind"].as_str() {
        Some("scalar") if spec.as_str() == Some("Timestamp") => {
            if let Some(text) = value.as_str() {
                let dt = chrono::DateTime::parse_from_rfc3339(text)
                    .map_err(|_| fail("E0803", "invalid RFC3339 timestamp"))?;
                return Ok(json!(dt.timestamp_millis()));
            }
            Ok(value)
        }
        Some("union") => {
            let variants = spec.as_array().expect("compiled union");
            let declared = variants.iter().find(|arm| *arm == from).or_else(|| {
                // The compiler admits the package URL domain wherever a Uri is expected.
                (from["kind"] == "scalar" && from["value"] == "@std/types@1.Url")
                    .then(|| {
                        variants
                            .iter()
                            .find(|arm| arm["kind"] == "scalar" && arm["value"] == "Uri")
                    })
                    .flatten()
            });
            let (arm, value) = if let Some(arm) = declared {
                (arm, &value)
            } else {
                union_arm(&value, variants, false)
                    .ok_or_else(|| fail("E0803", "missing or invalid union alternative"))?
            };
            Ok(afl_ir::binding::tagged(
                arm,
                normalize(value.clone(), arm, from)?,
            ))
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
                .collect::<Result<Vec<_>>>()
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
                    Ok((key.clone(), normalize(value, &spec[&key], &source[&key])?))
                })
                .collect::<Result<serde_json::Map<_, _>>>()
                .map(Value::Object)
        }
        _ => Ok(value),
    }
}

fn ident_component(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(crate) fn uri_within(value: &str, prefix: &str) -> bool {
    fn clean(s: &str) -> bool {
        let s = s.to_ascii_lowercase();
        !["%2e", "%2f", "%5c", "\\"]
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

pub(crate) fn within(value: &Value, allowed: &Value, kind: &str) -> bool {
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

pub(crate) fn lookup(scope: &Object, path: &str) -> Result<Value> {
    if let Some(provider) = path.strip_prefix("env.") {
        return Ok(json!(provider));
    }
    let mut parts = path.split('.');
    let value = parts.next().and_then(|name| scope.get(name));
    parts
        .fold(value, |value, key| value.and_then(|v| v.get(key)))
        .cloned()
        .ok_or_else(|| fail("E0803", format!("missing value {path}")))
}

pub(crate) fn eval(expr: &Value, scope: &Object, frame: &str) -> Result<Value> {
    if let Some(coercion) = expr.get("coerce") {
        return normalize(
            eval(&coercion["expression"], scope, frame)?,
            &coercion["type"],
            &coercion["from"],
        );
    }
    if let Some(value) = expr.get("literal") {
        return Ok(value.clone());
    }
    if let Some(path) = expr["ref"].as_str() {
        return lookup(scope, path);
    }
    if let Some(group) = expr["owner_group"].as_str() {
        return lookup(scope, &format!("$owners.{group}"));
    }
    if let Some(name) = expr["settled"].as_str() {
        return scope
            .get("$settled")
            .and_then(|observations| observations.get(name))
            .cloned()
            .ok_or_else(|| fail("E0803", format!("missing settlement observation {name}")));
    }
    if let Some(value) = expr.get("some") {
        return Ok(json!({ "some": eval(value, scope, frame)? }));
    }
    if expr["frame_key"] == true {
        return Ok(json!(format!("fk1:{frame}")));
    }
    if let Some(fields) = expr["record"].as_object() {
        return fields
            .iter()
            .map(|(k, v)| Ok((k.clone(), eval(v, scope, frame)?)))
            .collect::<Result<Object>>()
            .map(|fields| json!(fields));
    }
    if let Some(items) = expr["list"].as_array().or_else(|| expr["tuple"].as_array()) {
        return items
            .iter()
            .map(|v| eval(v, scope, frame))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array);
    }
    if let Some(op) = expr["binary"].as_str() {
        let left = eval(&expr["lhs"], scope, frame)?;
        if (op == "and" && left == false) || (op == "or" && left == true) {
            return Ok(left);
        }
        return binary(op, &left, &eval(&expr["rhs"], scope, frame)?);
    }
    if let Some(op) = expr["unary"].as_str() {
        let arg = eval(&expr["arg"], scope, frame)?;
        return match op {
            "not" => arg.as_bool().map(|b| json!(!b)),
            "negate" => arg.as_i64().and_then(i64::checked_neg).map(|n| json!(n)),
            _ => None,
        }
        .ok_or_else(|| fail("E0803", "invalid unary expression"));
    }
    for key in ["member", "index", "tuple_index"] {
        if let Some(parts) = expr[key].as_array() {
            let base = eval(&parts[0], scope, frame)?;
            let index = if key == "index" {
                eval(&parts[1], scope, frame)?
            } else {
                parts[1].clone()
            };
            return index
                .as_str()
                .and_then(|k| base.get(k))
                .or_else(|| {
                    index
                        .as_u64()
                        .and_then(|i| usize::try_from(i).ok())
                        .and_then(|i| base.get(i))
                })
                .cloned()
                .ok_or_else(|| fail("E0803", "member or index missing"));
        }
    }
    if let Some(ops) = expr["dispatch"].as_array() {
        return pure_dispatch(ops, scope, frame);
    }
    Err(fail("E0803", format!("unsupported IR expression {expr}")))
}

fn binary(op: &str, lhs: &Value, rhs: &Value) -> Result<Value> {
    match op {
        "and" | "or" => return Ok(rhs.clone()),
        "eq" => return Ok(json!(lhs == rhs)),
        "ne" => return Ok(json!(lhs != rhs)),
        "receipt_is" => return Ok(json!(lhs.get("choice") == Some(rhs))),
        "concat" => {
            let text = |value: &Value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string())
            };
            return Ok(json!(text(lhs) + &text(rhs)));
        }
        "within_subset" | "within_member" | "within_uri_prefix" => {
            return Ok(json!(within(lhs, rhs, op)));
        }
        _ => {}
    }
    let result = lhs.as_i64().zip(rhs.as_i64()).and_then(|(a, b)| match op {
        "add" => a.checked_add(b).map(|n| json!(n)),
        "sub" => a.checked_sub(b).map(|n| json!(n)),
        "mul" => a.checked_mul(b).map(|n| json!(n)),
        "div" => a.checked_div(b).map(|n| json!(n)),
        "rem" => a.checked_rem(b).map(|n| json!(n)),
        "lt" => Some(json!(a < b)),
        "le" => Some(json!(a <= b)),
        "gt" => Some(json!(a > b)),
        "ge" => Some(json!(a >= b)),
        _ => None,
    });
    result.ok_or_else(|| fail("E0803", format!("invalid binary expression {op}")))
}

pub(crate) fn arm_matches(
    guard: &Value,
    subject: &Value,
    subject_type: &Value,
    scope: &Object,
    frame: &str,
) -> Result<bool> {
    if let Some(when) = guard.get("when") {
        return Ok(eval(&when["expression"], scope, frame)? == true);
    }
    if let Some(literal) = guard.get("literal") {
        let literal = if let Some(ty) = literal.get("type") {
            normalize(literal["value"].clone(), subject_type, ty)?
        } else {
            literal.clone()
        };
        return Ok(subject.get("choice").unwrap_or(subject) == &literal);
    }
    if let Some(guards) = guard["alternatives"].as_array() {
        for guard in guards {
            if arm_matches(guard, subject, subject_type, scope, frame)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    Ok(guard["fallback"] == true
        || guard["wildcard"] == true
        || guard["bind"].is_string()
        || (guard["some"].is_string() && !subject.is_null()))
}

pub(crate) fn arm_scope(guard: &Value, subject: &Value, path: &str, scope: &Object) -> Object {
    let mut scope = scope.clone();
    if let Some(name) = guard["some"].as_str() {
        let bound = unwrap_some(subject).unwrap_or(subject);
        scope.insert(format!("{path}/{name}"), bound.clone());
    } else if let Some(name) = guard["bind"].as_str() {
        scope.insert(format!("{path}/{name}"), subject.clone());
    }
    scope
}

fn pure_dispatch(ops: &[Value], scope: &Object, frame: &str) -> Result<Value> {
    let invalid = || fail("E0803", "invalid pure value dispatch");
    let root = ops.first().ok_or_else(invalid)?;
    let path = root["path"].as_str().ok_or_else(invalid)?;
    if path.contains('/') || !matches!(root["op"].as_str(), Some("branch" | "match")) {
        return Err(invalid());
    }
    let operands = &root["operands"];
    let arms = operands["arms"].as_array().ok_or_else(invalid)?;
    let mut blocks = BTreeMap::<_, Vec<_>>::new();
    for op in &ops[1..] {
        let (parent, _) = op["path"]
            .as_str()
            .and_then(|path| path.rsplit_once('/'))
            .ok_or_else(invalid)?;
        blocks.entry(parent).or_default().push(op);
    }
    // Validate every arm, even when the subject would select a different one.
    let mut bodies = Vec::with_capacity(arms.len());
    for arm in arms {
        let body = arm["body"].as_str().ok_or_else(invalid)?;
        if body.rsplit_once('/').map(|(parent, _)| parent) != Some(path) {
            return Err(invalid());
        }
        let statements = blocks.remove(body).ok_or_else(invalid)?;
        let (emit, lets) = statements.split_last().ok_or_else(invalid)?;
        if emit["op"] != "emit" || lets.iter().any(|op| op["op"] != "let") {
            return Err(invalid());
        }
        bodies.push((body, statements));
    }
    if !blocks.is_empty() {
        return Err(invalid());
    }
    let expression = &operands["subject"];
    let subject = eval(&expression["expression"], scope, frame)?;
    for (arm, (body, statements)) in arms.iter().zip(bodies) {
        let guard = &arm["guard"];
        if arm_matches(guard, &subject, &expression["ty"], scope, frame)? {
            let mut nested = arm_scope(guard, &subject, body, scope);
            for op in statements {
                let value = eval(&op["operands"]["expression"], &nested, frame)?;
                if op["op"] == "emit" {
                    return Ok(value);
                }
                nested.insert(op["path"].as_str().ok_or_else(invalid)?.into(), value);
            }
        }
    }
    Err(fail("E0803", "pure block produced no value"))
}
