use std::collections::BTreeMap;

use afl_ir::runtime::union_arm;
pub(crate) use afl_ir::runtime::{principal, typed, unwrap_some, within};
pub(crate) use afl_ir::value::is_digest as digest;
use serde_json::{Value, json};

use crate::{Object, Result, fail};

pub(crate) fn subset(expected: &Object, actual: &Object) -> bool {
    expected
        .iter()
        .all(|(key, value)| actual.get(key) == Some(value))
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

fn is_base64url(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && match text.len() % 4 {
            0 => true,
            // The unused bits in the last sextet must be zero.
            2 => text.ends_with(['A', 'Q', 'g', 'w']),
            3 => text
                .as_bytes()
                .last()
                .is_some_and(|byte| b"AEIMQUYcgkosw048".contains(byte)),
            _ => false,
        }
}

pub(crate) fn decode_input(value: &Value, ty: &Value) -> Result<Value> {
    afl_ir::runtime::decode_input(value, ty, validate_input_scalar)
        .map_err(|reason| fail("E0803", reason))
}

pub(crate) fn validate_input_scalar(
    value: &Value,
    ty: &Value,
) -> std::result::Result<(), &'static str> {
    let valid = match ty["value"].as_str() {
        Some("Identifier" | "Provider") => value.as_str().is_some_and(afl_ir::valid_identifier),
        Some("Bytes") => value.as_str().is_some_and(is_base64url),
        Some("Uri") => value.as_str().is_some_and(afl_ir::runtime::signing_uri),
        Some("@std/types@1.Url") => value.as_str().is_some_and(afl_ir::runtime::signing_url),
        _ => typed(value, ty, true),
    };
    valid.then_some(()).ok_or("invalid input value")
}

pub(crate) fn normalize(value: Value, ty: &Value, from: &Value) -> Result<Value> {
    afl_ir::runtime::normalize(value, ty, from).map_err(|reason| fail("E0803", reason))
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
        // Durable frame keys name an iteration by its epoch only, without the item.
        let segments: Vec<_> = frame
            .split('/')
            .map(|segment| segment.split('#').next().unwrap_or(segment))
            .collect();
        return Ok(json!(format!("fk1:{}", segments.join("/"))));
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
        let subject = subject.get("choice").unwrap_or(subject);
        return afl_ir::runtime::literal_matches(literal, subject, subject_type)
            .map_err(|reason| fail("E0803", reason));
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
