//! Typed decision values and their RFC 8785 JSON serialization.

use std::collections::BTreeSet;

use serde_json::{Value, json};

/// The public version-three decision preimage. The caller resolves run and
/// authority state and supplies the canonical, typed consumer arguments.
pub struct SignedDecision<'a> {
    pub pin_digest: &'a str,
    pub run_id: &'a str,
    pub frame_key: &'a str,
    pub decide_step_id: &'a str,
    pub nonce: &'a str,
    pub expires_at_ms: i64,
    pub authority: DecisionAuthority<'a>,
    pub authorized_choices: &'a Value,
    pub choice: &'a str,
    pub prompt_digest: &'a str,
    pub op_id: &'a str,
    pub args_jcs: &'a str,
}

pub struct DecisionAuthority<'a> {
    pub group: &'a str,
    pub quorum: i64,
    pub require_groups: &'a Value,
    pub all_of_groups: &'a Value,
    pub exclude: &'a BTreeSet<String>,
    pub allow_self_approval: bool,
}

impl SignedDecision<'_> {
    pub fn canonical_v3(&self) -> Result<String, &'static str> {
        let authority = &self.authority;
        let excluded = canonical(&json!(authority.exclude))?;
        canonical(&json!({
            "schema": "afl/signed-decision@3",
            "pin_digest": self.pin_digest,
            "run_id": self.run_id,
            "frame_key": self.frame_key,
            "decide_step_id": self.decide_step_id,
            "nonce": self.nonce,
            "expires_at_ms": {"$i64": self.expires_at_ms.to_string()},
            "authority": {
                "quorum": {"group": authority.group, "k": {"$i64": authority.quorum.to_string()}},
                "require_groups": authority.require_groups,
                "all_of_groups": authority.all_of_groups,
                "exclude_principals_digest": crate::source_digest(&excluded),
                "allow_self_approval": authority.allow_self_approval,
            },
            "authorized_choices": self.authorized_choices,
            "choice": self.choice,
            "prompt_digest": self.prompt_digest,
            "consumer_binding": {"op_id": self.op_id, "args_jcs": self.args_jcs},
        }))
    }
}

/// Preserve the chosen runtime alternative before encoding the typed wire value.
pub fn tagged(ty: &Value, value: Value) -> Value {
    json!({"type": ty, "value": value})
}

/// Encode one evaluated value with the signed-decision@3 type wrappers.
pub fn encode_v3(ty: &Value, value: &Value) -> Result<Value, &'static str> {
    let spec = &ty["value"];
    match ty["kind"].as_str() {
        Some("union") => {
            let arm = &value["type"];
            if !spec.as_array().is_some_and(|arms| arms.contains(arm)) {
                return Err("missing or invalid decision union alternative");
            }
            encode_v3(arm, value.get("value").ok_or("missing union value")?)
        }
        Some("empty") if value.is_null() => Ok(Value::Null),
        Some("optional") if value.is_null() => Ok(Value::Null),
        Some("optional") => encode_v3(spec, crate::runtime::unwrap_some(value).unwrap_or(value)),
        Some("list" | "tuple") => {
            let items = value.as_array().ok_or("expected decision sequence")?;
            if ty["kind"] == "tuple"
                && spec
                    .as_array()
                    .is_none_or(|types| types.len() != items.len())
            {
                return Err("wrong decision tuple length");
            }
            items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    encode_v3(
                        if ty["kind"] == "tuple" {
                            &spec[index]
                        } else {
                            spec
                        },
                        item,
                    )
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        Some("record" | "schema") => {
            let fields = if ty["kind"] == "schema" {
                &spec[1]
            } else {
                spec
            };
            value
                .as_object()
                .ok_or("expected decision record")?
                .iter()
                .map(|(key, item)| Ok((key.clone(), encode_v3(&fields[key], item)?)))
                .collect::<Result<_, _>>()
                .map(Value::Object)
        }
        Some("scalar") => encode_scalar(spec.as_str().ok_or("invalid decision type")?, value),
        _ => Err("unsupported decision type"),
    }
}

fn encode_scalar(ty: &str, value: &Value) -> Result<Value, &'static str> {
    let wrapper = match ty {
        "Bool" if value.is_boolean() => return Ok(value.clone()),
        "Text"
        | "@af/git@1.RepoSlug"
        | "@af/git@1.Branch"
        | "@std/types@1.Email"
        | "@std/types@1.Slug"
        | "@std/types@1.DateIso"
            if value.is_string() =>
        {
            return Ok(value.clone());
        }
        "Int" | "Size" | "Duration" | "Timestamp" => {
            let integer = value
                .as_i64()
                .filter(|integer| ty != "Size" || *integer >= 0)
                .ok_or("expected signed 64-bit decision value")?
                .to_string();
            let key = match ty {
                "Int" | "Size" => "$i64",
                "Duration" => "$dur_ms",
                _ => "$ts_ms",
            };
            return Ok(json!({key: integer}));
        }
        "Bytes" => {
            let bytes = value.as_str().ok_or("expected decision byte string")?;
            crate::runtime::decode_bytes(bytes).map_err(|_| "invalid base64url decision bytes")?;
            "$b64u"
        }
        "Principal" => "$principal",
        "Identifier" => "$ident",
        "Digest" => "$digest",
        "@af/git@1.Sha" => {
            let spelling = value.as_str().ok_or("expected decision string")?;
            let canonical = crate::canonical_git_sha(spelling).ok_or("invalid decision git SHA")?;
            return Ok(json!({"$digest": canonical}));
        }
        "Uri" | "@std/types@1.Url" => {
            return Ok(
                json!({"$uri": normalize_uri(value.as_str().ok_or("expected decision URI")?)?}),
            );
        }
        "ArtifactRef" | "@af/git@1.RepoTree" | "@std/fs@1.DirRef" => "$artifact_ref",
        "ManifestRef" => {
            let fields = value.as_object().ok_or("expected manifest reference")?;
            if fields.len() != 4 {
                return Err("invalid manifest reference");
            }
            let digest = |key: &str| encode_scalar("Digest", &value[key]);
            let count = |key: &str| encode_scalar("Int", &value[key]);
            return Ok(json!({"$manifest_ref": {
                "digest": digest("digest")?,
                "shard_count": count("shard_count")?,
                "rows": count("rows")?,
                "roaring_bitmap_digest": digest("roaring_bitmap_digest")?,
            }}));
        }
        _ => return Err("unsupported decision scalar"),
    };
    let spelling = value.as_str().ok_or("expected decision string")?;
    Ok(json!({wrapper: spelling}))
}

fn normalize_uri(uri: &str) -> Result<String, &'static str> {
    const INVALID: &str = "invalid decision URI";
    let mut normalized = String::with_capacity(uri.len());
    let mut cursor = 0;
    while let Some(byte) = uri.as_bytes().get(cursor).copied() {
        if byte == b'%' {
            let hex = uri.get(cursor + 1..cursor + 3).ok_or(INVALID)?;
            let decoded = u8::from_str_radix(hex, 16).map_err(|_| INVALID)?;
            if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(INVALID);
            }
            if decoded.is_ascii_alphanumeric() || b"-._~".contains(&decoded) {
                normalized.push(char::from(decoded));
            } else {
                normalized.push('%');
                normalized.extend(hex.chars().map(|digit| digit.to_ascii_uppercase()));
            }
            cursor += 3;
        } else {
            if !byte.is_ascii_alphanumeric() && !b"-._~:/?#[]@!$&'()*+,;=".contains(&byte) {
                return Err(INVALID);
            }
            normalized.push(char::from(byte));
            cursor += 1;
        }
    }
    url::Url::parse(&normalized)
        .map(Into::into)
        .map_err(|_| INVALID)
}

/// Verify that every promoted output field of `@std/agent@1.triage_untrusted@1`
/// is byte-identical in canonical RFC 8785 JCS to its endorsed input argument.
pub fn verify_triage_promotion(
    promoted_fields: &Value,
    arg_types: &Value,
    result_type: &Value,
    args: &serde_json::Map<String, Value>,
    output: &serde_json::Map<String, Value>,
) -> Result<(), &'static str> {
    let promoted = promoted_fields
        .as_object()
        .ok_or("missing triage_untrusted promoted_fields metadata")?;
    let out_types = result_type["value"]
        .as_object()
        .ok_or("invalid triage_untrusted result_type")?;
    for (out_field, in_arg_value) in promoted {
        let in_arg = in_arg_value
            .as_str()
            .ok_or("invalid triage_untrusted promoted field mapping")?;
        let in_ty = arg_types
            .get(in_arg)
            .and_then(|entry| entry.get("ty"))
            .ok_or("missing triage_untrusted input type")?;
        let out_ty = out_types
            .get(out_field)
            .ok_or("missing triage_untrusted output type")?;
        let in_val = args
            .get(in_arg)
            .ok_or("missing endorsed triage_untrusted input argument")?;
        let out_val = output
            .get(out_field)
            .ok_or("missing promoted triage_untrusted output field")?;
        let in_jcs = canonical(&encode_v3(in_ty, in_val)?)?;
        let out_jcs = canonical(&encode_v3(out_ty, out_val)?)?;
        if in_jcs != out_jcs {
            return Err("triage_untrusted promoted field differs from endorsed canonical JCS");
        }
    }
    Ok(())
}

/// Serialize JSON with UTF-16 key order and ECMAScript number notation.
/// Large JSON numbers retain their JSON type and use the JCS binary64 domain.
pub fn canonical(value: &Value) -> Result<String, &'static str> {
    fn write(value: &Value, output: &mut String) -> Result<(), &'static str> {
        match value {
            Value::Object(fields) => {
                let mut fields: Vec<_> = fields.iter().collect();
                fields.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
                output.push('{');
                for (index, (name, value)) in fields.into_iter().enumerate() {
                    if index != 0 {
                        output.push(',');
                    }
                    output.push_str(&json!(name).to_string());
                    output.push(':');
                    write(value, output)?;
                }
                output.push('}');
            }
            Value::Array(items) => {
                output.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        output.push(',');
                    }
                    write(item, output)?;
                }
                output.push(']');
            }
            Value::Number(number) => {
                let number = number
                    .as_f64()
                    .filter(|n| n.is_finite())
                    .ok_or("invalid JCS number")?;
                write_number(number, output);
            }
            _ => output.push_str(&value.to_string()),
        }
        Ok(())
    }

    let mut result = String::new();
    write(value, &mut result)?;
    Ok(result)
}

fn write_number(number: f64, output: &mut String) {
    if number == 0.0 {
        output.push('0');
        return;
    }
    if number.is_sign_negative() {
        output.push('-');
    }
    // serde_json supplies the shortest correctly rounded binary64 digits.
    // JCS uses ECMAScript's choice of fixed-point or exponential notation.
    let shortest = serde_json::Number::from_f64(number.abs())
        .expect("finite JCS number")
        .to_string();
    let Some((mantissa, exponent)) = shortest.split_once('e') else {
        output.push_str(shortest.strip_suffix(".0").unwrap_or(&shortest));
        return;
    };
    let exponent: i32 = exponent.parse().expect("decimal exponent");
    if !(-6..21).contains(&exponent) {
        use std::fmt::Write as _;
        write!(output, "{mantissa}e{exponent:+}").expect("write to String");
        return;
    }
    let digits = mantissa.replace('.', "");
    let point = exponent + 1;
    if point <= 0 {
        output.push_str("0.");
        output.extend(std::iter::repeat_n('0', (-point) as usize));
        output.push_str(&digits);
    } else {
        let point = point as usize;
        if point < digits.len() {
            output.push_str(&digits[..point]);
            output.push('.');
            output.push_str(&digits[point..]);
        } else {
            output.push_str(&digits);
            output.extend(std::iter::repeat_n('0', point - digits.len()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_decision_v3_matches_frozen_spec_vector() {
        // Independently encoded from the Normative Signed Object in §4.2,
        // with ASCII keys, typed string integers and canonical consumer JSON.
        let actual = SignedDecision {
            pin_digest: &format!("sha256:{}", "a".repeat(64)),
            run_id: "run_fixture",
            frame_key: "fk1:review@0/approve_pr",
            decide_step_id: "approve_pr",
            nonce: "n_fixture",
            expires_at_ms: 1_796_472_000_000,
            authority: DecisionAuthority {
                group: "maintainers",
                quorum: 1,
                require_groups: &json!(["ci_owners"]),
                all_of_groups: &json!([]),
                exclude: &BTreeSet::from(["principal:requester".into()]),
                allow_self_approval: false,
            },
            authorized_choices: &json!(["open_pr"]),
            choice: "open_pr",
            prompt_digest: &format!("sha256:{}", "b".repeat(64)),
            op_id: "@af/git@1.open_pr@1",
            args_jcs: r#"{"pr":{"$i64":"9007199254740993"},"target":{"$ident":"patch"}}"#,
        }
        .canonical_v3()
        .unwrap();
        assert_eq!(
            actual,
            include_str!("../tests/fixtures/signed-decision-v3.jcs.json").trim_end()
        );
    }

    #[test]
    fn signed_decision_v3_matches_independent_runtime_preimage() {
        // The native approval runtime produced the expected bytes in
        // fixtures/afl-approval/decision-preimage.jcs at b4de0d3e8a65868ea2805e3c5c34796a010e007f.
        let actual = SignedDecision {
            pin_digest: "sha256:64f46a7526a186d2346552453ae478ca51244674f5b21ba150bd483b39f7c812",
            run_id: "run_example",
            frame_key: "fk1:approve",
            decide_step_id: "approve",
            nonce: "n_example",
            expires_at_ms: 1_796_472_000_000,
            authority: DecisionAuthority {
                group: "maintainers",
                quorum: 1,
                require_groups: &json!(["ci_owners"]),
                all_of_groups: &json!([]),
                exclude: &BTreeSet::new(),
                allow_self_approval: false,
            },
            authorized_choices: &json!(["open_pr"]),
            choice: "open_pr",
            prompt_digest: "sha256:cf07194ee232eb531e15f690000d19846dea69cf05504782658afcfacb9228a2",
            op_id: "@test/example@1.apply@1",
            args_jcs: concat!(
                r#"{"business_args":{"amount":{"$i64":"9223372036854775807"},"reviewer":"#,
                r#"{"$principal":"principal:owner@example.test"}},"consumer_frame":"fk1:open","git":"#,
                r#"null,"repository":"PakhomovAlexander/afactory","workflow":"reference"}"#,
            ),
        }
        .canonical_v3()
        .unwrap();
        assert_eq!(actual.len(), 961);
        assert_eq!(
            actual,
            include_str!("../tests/fixtures/signed-decision-v3-qualification.jcs.json")
        );
    }

    #[test]
    fn canonical_json_preserves_number_type_and_uses_jcs_ordering_and_notation() {
        let args = json!({"\u{e000}": 9_007_199_254_740_992_i64, "\u{10000}": 1, "q": "\n\"",
            "numbers": [-0.0, 1e-7, 1e-6, 1e20, 1e21]});
        assert_eq!(
            canonical(&args).unwrap(),
            "{\"numbers\":[0,1e-7,0.000001,100000000000000000000,1e+21],\"q\":\"\\n\\\"\",\"\u{10000}\":1,\"\u{e000}\":9007199254740992}"
        );
    }

    #[test]
    fn jcs_uses_even_ties_and_preserves_large_numbers() {
        assert_eq!(
            canonical(&json!([
                f64::from_bits(0xc2e7_03c1_5756_ea84),
                f64::from_bits(1),
                f64::MAX,
                9_007_199_254_740_993_i64,
            ]))
            .unwrap(),
            "[-202439168538452.12,5e-324,1.7976931348623157e+308,9007199254740992]"
        );
    }

    #[test]
    fn version_three_keeps_scalar_wrappers_disjoint() {
        for (ty, value, expected) in [
            ("Duration", json!(0), json!({"$dur_ms":"0"})),
            ("Timestamp", json!(-1), json!({"$ts_ms":"-1"})),
            ("Bytes", json!("_-4"), json!({"$b64u":"_-4"})),
            (
                "Principal",
                json!("principal:alice"),
                json!({"$principal":"principal:alice"}),
            ),
            (
                "Identifier",
                json!("identifier"),
                json!({"$ident":"identifier"}),
            ),
            (
                "Digest",
                json!("sha1:0123456789abcdef0123456789abcdef01234567"),
                json!({"$digest":"sha1:0123456789abcdef0123456789abcdef01234567"}),
            ),
            (
                "@af/git@1.Sha",
                json!("sha1:0123456789abcdef0123456789abcdef01234567"),
                json!({"$digest":"sha1:0123456789abcdef0123456789abcdef01234567"}),
            ),
            (
                "ArtifactRef",
                json!("artifact:sha1:0123456789abcdef0123456789abcdef01234567@text/plain:1"),
                json!({"$artifact_ref":"artifact:sha1:0123456789abcdef0123456789abcdef01234567@text/plain:1"}),
            ),
            (
                "Uri",
                json!("https://EXAMPLE.test/a/../%7E?path=%2f"),
                json!({"$uri":"https://example.test/~?path=%2F"}),
            ),
        ] {
            let ty = json!({"kind":"scalar","value":ty});
            let text = json!({"kind":"scalar","value":"Text"});
            let union = json!({"kind":"union","value":[ty,text]});
            assert_eq!(
                encode_v3(&union, &tagged(&ty, value.clone())).unwrap(),
                expected
            );
            if value.is_string() {
                assert_eq!(
                    encode_v3(&union, &tagged(&text, value.clone())).unwrap(),
                    value
                );
            }
        }
    }

    #[test]
    fn version_three_wraps_a_nonunion_git_sha_as_a_digest() {
        let ty = json!({"kind": "scalar", "value": "@af/git@1.Sha"});
        let value = json!("sha1:0123456789abcdef0123456789abcdef01234567");
        let wire = encode_v3(&ty, &value).unwrap();
        assert_eq!(
            canonical(&wire).unwrap(),
            r#"{"$digest":"sha1:0123456789abcdef0123456789abcdef01234567"}"#
        );
        // Raw 40-char lowercase Git OIDs normalize into the canonical $digest wrapper.
        let raw_wire = encode_v3(&ty, &json!("0123456789abcdef0123456789abcdef01234567")).unwrap();
        assert_eq!(wire, raw_wire);
    }

    #[test]
    fn git_sha_and_text_union_alternatives_never_collide_in_binding_or_triage_promotion() {
        let sha_ty = json!({"kind": "scalar", "value": "@af/git@1.Sha"});
        let text_ty = json!({"kind": "scalar", "value": "Text"});
        let sha_or_text = json!({"kind": "union", "value": [sha_ty, text_ty]});
        let list_sha_or_text = json!({"kind": "list", "value": sha_or_text});
        let list_union = json!({
            "kind": "union",
            "value": [
                {"kind": "list", "value": sha_ty},
                {"kind": "list", "value": text_ty},
            ]
        });
        let rec_union = json!({
            "kind": "union",
            "value": [
                {"kind": "record", "value": {"commit": sha_ty}},
                {"kind": "record", "value": {"commit": text_ty}},
            ]
        });

        let sha = json!("sha1:0123456789abcdef0123456789abcdef01234567");
        let expected_digest = json!({"$digest": "sha1:0123456789abcdef0123456789abcdef01234567"});

        // 1. Direct union: git.Sha | Text
        let as_sha = encode_v3(&sha_or_text, &tagged(&sha_ty, sha.clone())).unwrap();
        let as_text = encode_v3(&sha_or_text, &tagged(&text_ty, sha.clone())).unwrap();
        assert_eq!(as_sha, expected_digest);
        assert_eq!(as_text, sha);
        assert_ne!(as_sha, as_text);

        // 2. List of union & union of lists
        let list_as_sha =
            encode_v3(&list_sha_or_text, &json!([tagged(&sha_ty, sha.clone())])).unwrap();
        let list_as_text =
            encode_v3(&list_sha_or_text, &json!([tagged(&text_ty, sha.clone())])).unwrap();
        assert_eq!(list_as_sha, json!([expected_digest]));
        assert_eq!(list_as_text, json!([sha]));
        assert_ne!(list_as_sha, list_as_text);

        let union_list_sha = encode_v3(
            &list_union,
            &tagged(&json!({"kind": "list", "value": sha_ty}), json!([sha])),
        )
        .unwrap();
        let union_list_text = encode_v3(
            &list_union,
            &tagged(&json!({"kind": "list", "value": text_ty}), json!([sha])),
        )
        .unwrap();
        assert_eq!(union_list_sha, json!([expected_digest]));
        assert_eq!(union_list_text, json!([sha]));
        assert_ne!(union_list_sha, union_list_text);

        // 3. Union of records
        let union_rec_sha = encode_v3(
            &rec_union,
            &tagged(
                &json!({"kind": "record", "value": {"commit": sha_ty}}),
                json!({"commit": sha}),
            ),
        )
        .unwrap();
        let union_rec_text = encode_v3(
            &rec_union,
            &tagged(
                &json!({"kind": "record", "value": {"commit": text_ty}}),
                json!({"commit": sha}),
            ),
        )
        .unwrap();
        assert_eq!(union_rec_sha, json!({"commit": expected_digest}));
        assert_eq!(union_rec_text, json!({"commit": sha}));
        assert_ne!(union_rec_sha, union_rec_text);

        // 4. verify_triage_promotion rejects SHA <-> Text substitution in both directions
        //    (top-level, inside lists, and inside records) while accepting matching types.
        for (ty, sha_val, text_val) in [
            (
                sha_or_text.clone(),
                tagged(&sha_ty, sha.clone()),
                tagged(&text_ty, sha.clone()),
            ),
            (
                list_union.clone(),
                tagged(&json!({"kind": "list", "value": sha_ty}), json!([sha])),
                tagged(&json!({"kind": "list", "value": text_ty}), json!([sha])),
            ),
            (
                rec_union.clone(),
                tagged(
                    &json!({"kind": "record", "value": {"commit": sha_ty}}),
                    json!({"commit": sha}),
                ),
                tagged(
                    &json!({"kind": "record", "value": {"commit": text_ty}}),
                    json!({"commit": sha}),
                ),
            ),
        ] {
            let promoted_fields = json!({"commit": "commit"});
            let arg_types = json!({"commit": {"ty": ty}});
            let result_type = json!({"kind": "record", "value": {"commit": ty}});

            let mut sha_map = serde_json::Map::new();
            sha_map.insert("commit".into(), sha_val);
            let mut text_map = serde_json::Map::new();
            text_map.insert("commit".into(), text_val);

            // Matching selected types succeed.
            assert!(
                verify_triage_promotion(
                    &promoted_fields,
                    &arg_types,
                    &result_type,
                    &sha_map,
                    &sha_map,
                )
                .is_ok()
            );
            assert!(
                verify_triage_promotion(
                    &promoted_fields,
                    &arg_types,
                    &result_type,
                    &text_map,
                    &text_map,
                )
                .is_ok()
            );
            // Substituting Text for endorsed git.Sha (or git.Sha for Text) MUST fail closed.
            assert_eq!(
                verify_triage_promotion(
                    &promoted_fields,
                    &arg_types,
                    &result_type,
                    &sha_map,
                    &text_map,
                ),
                Err("triage_untrusted promoted field differs from endorsed canonical JCS")
            );
            assert_eq!(
                verify_triage_promotion(
                    &promoted_fields,
                    &arg_types,
                    &result_type,
                    &text_map,
                    &sha_map,
                ),
                Err("triage_untrusted promoted field differs from endorsed canonical JCS")
            );
        }
    }

    #[test]
    fn version_three_encodes_size_as_a_nonnegative_integer() {
        let size = json!({"kind": "scalar", "value": "Size"});
        assert_eq!(encode_v3(&size, &json!(0)), Ok(json!({"$i64": "0"})));
        assert!(encode_v3(&size, &json!(-1)).is_err());
        assert!(encode_v3(&size, &json!(1.5)).is_err());
    }

    #[test]
    fn version_three_encodes_the_payload_of_a_present_optional() {
        let optional = json!({
            "kind": "optional", "value": {"kind": "scalar", "value": "Int"}
        });
        assert_eq!(
            encode_v3(&optional, &json!({"some": 7})),
            Ok(json!({"$i64": "7"}))
        );
        assert_eq!(encode_v3(&optional, &Value::Null), Ok(Value::Null));
    }

    #[test]
    fn version_three_wraps_every_int_recursively() {
        let source = "afl 1\nworkflow vector {\n inputs { sample: List<Int> }\n outputs { result: in.sample }\n}\n";
        let compilation = crate::compile("vector.afl", source).unwrap();
        let wire = encode_v3(
            &compilation.ir.inputs[0]["type"],
            &json!([0, 9_007_199_254_740_992_i64, i64::MIN, i64::MAX]),
        )
        .unwrap();
        assert_eq!(
            canonical(&wire).unwrap(),
            r#"[{"$i64":"0"},{"$i64":"9007199254740992"},{"$i64":"-9223372036854775808"},{"$i64":"9223372036854775807"}]"#
        );
    }
}
