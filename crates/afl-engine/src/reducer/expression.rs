use serde_json::{Value, json};

use super::{Error, Program, Reducer, Result, State, execution::Host};

impl Program {
    /// Size a pinned provider request from already authenticated bindings.
    /// There is no host, journal or workflow step here. Reject references
    /// that need a running frame, a prior result or a control-flow decision.
    pub fn fixed_provider_arguments(
        &self,
        path: &str,
        inputs: &Value,
        policy: &Value,
        env: &Value,
    ) -> Result<Value> {
        let ops = &self.ir.opcodes;
        let call = ops
            .iter()
            .find(|op| {
                op.path == path
                    && op.op == "call"
                    && op.operands["operation"] == "@std/agent@1.run@1"
            })
            .ok_or(Error::Invalid("fixed provider call"))?;
        let args = &call.operands["args"];
        let name = args["context"]["expression"]["ref"]
            .as_str()
            .ok_or(Error::Invalid("fixed provider context"))?;
        let context = ops
            .iter()
            .find(|op| op.path == name && op.op == "context")
            .ok_or(Error::Invalid("fixed provider context"))?;
        if context.operands.get("filesystem").is_some()
            || !context.operands["mounts"]["expression"]["record"]
                .as_object()
                .is_some_and(|m| m.is_empty())
        {
            return Err(Error::Invalid("dynamic provider context"));
        }
        let reducer = Reducer {
            fixed_provider_only: true,
            replay: None,
        };
        let mut state = Self::bind_ir_with_reducer(&self.ir, inputs, policy, env, &reducer)?;
        let value = reducer.context(&context.operands, &state)?;
        state.values.insert(name.to_owned(), value);
        reducer.values(args, &state)
    }
}

impl Reducer<'_> {
    pub(super) fn values(&self, members: &Value, state: &State) -> Result<Value> {
        members
            .as_object()
            .ok_or(Error::Invalid("expression record"))?
            .iter()
            .map(|(name, value)| Ok((name.clone(), self.eval(&value["expression"], state)?)))
            .collect::<Result<serde_json::Map<_, _>>>()
            .map(Value::Object)
    }

    pub(super) fn eval(&self, expression: &Value, state: &State) -> Result<Value> {
        self.eval_with_host(expression, state, None)
    }

    pub(super) fn eval_with_host(
        &self,
        expression: &Value,
        state: &State,
        host: Option<Option<&dyn Host>>,
    ) -> Result<Value> {
        let invalid = Error::Invalid("expression");
        let fields = expression
            .as_object()
            .ok_or(Error::Invalid("expression object"))?;
        let (kind, value) = fields
            .iter()
            .next()
            .ok_or(Error::Invalid("empty expression"))?;
        // An empty binding state already rejects missing references, but these
        // expressions could take a branch or synthesize a value in that state.
        if self.fixed_provider_only
            && (fields.contains_key("dispatch") || matches!(kind.as_str(), "frame_key" | "settled"))
        {
            return Err(Error::Invalid("dynamic provider context"));
        }
        // Multi-field expressions use named operands rather than a positional tuple.
        if let Some(operator) = expression["binary"].as_str() {
            let lhs = self.eval_with_host(&expression["lhs"], state, host)?;
            if (operator == "and" && !boolean(&lhs)?) || (operator == "or" && boolean(&lhs)?) {
                return Ok(lhs);
            }
            let rhs = self.eval_with_host(&expression["rhs"], state, host)?;
            return binary(operator, &lhs, &rhs);
        }
        if let Some(operator) = expression["unary"].as_str() {
            let arg = self.eval_with_host(&expression["arg"], state, host)?;
            return match operator {
                "not" => Ok(json!(!boolean(&arg)?)),
                "negate" => checked(integer(&arg)?.checked_neg()),
                _ => Err(Error::Invalid("unary operator")),
            };
        }
        if let Some(ops) = expression.get("dispatch") {
            return self.inline_dispatch(ops, state);
        }
        if fields.len() != 1 {
            return Err(invalid);
        }
        match kind.as_str() {
            "literal" => Ok(value.clone()),
            "owner_group" => {
                let group = value.as_str().ok_or(Error::Invalid("owner group"))?;
                state
                    .values
                    .get("$owners")
                    .and_then(|owners| owners.get(group))
                    .filter(|members| {
                        members
                            .as_array()
                            .is_some_and(|members| !members.is_empty())
                    })
                    .cloned()
                    .ok_or_else(|| Error::Reference(group.into()))
            }
            "ref" => {
                let path = value.as_str().ok_or(Error::Invalid("reference path"))?;
                let mut segments = path.split('.');
                let root = segments.next().ok_or(Error::Invalid("reference root"))?;
                segments
                    .fold(state.values.get(root), |value, member| {
                        value.and_then(|value| value.get(member))
                    })
                    .cloned()
                    .ok_or_else(|| Error::Reference(path.into()))
            }
            "member" | "index" | "tuple_index" => {
                let pair = array(value)?;
                let [base, index] = pair else {
                    return Err(invalid);
                };
                let base = self.eval_with_host(base, state, host)?;
                let item = match kind.as_str() {
                    "member" => base.get(index.as_str().ok_or(Error::Invalid("member name"))?),
                    "tuple_index" => base.get(position(index)?),
                    _ => base.get(position(&self.eval_with_host(index, state, host)?)?),
                };
                item.cloned()
                    .ok_or(Error::Invalid("member or index out of range"))
            }
            "list" | "tuple" => array(value)?
                .iter()
                .map(|item| self.eval_with_host(item, state, host))
                .collect::<Result<Vec<_>>>()
                .map(Value::Array),
            "record" => value
                .as_object()
                .ok_or(Error::Invalid("record expression"))?
                .iter()
                .map(|(name, value)| Ok((name.clone(), self.eval_with_host(value, state, host)?)))
                .collect::<Result<serde_json::Map<_, _>>>()
                .map(Value::Object),
            "some" => Ok(json!({"some": self.eval_with_host(value, state, host)?})),
            "frame_key" if value == &json!(true) => Ok(json!(state.frame(&state.path)?.as_str())),
            "settled" => {
                let name = value.as_str().ok_or(Error::Invalid("settled target"))?;
                if name.is_empty() {
                    return Err(Error::Invalid("settled target"));
                }
                let settled = match host {
                    Some(Some(host)) => host.settled_observation(name)?,
                    Some(None) => return Err(Error::SettlementUnavailable(name.into())),
                    None => state.obligation_frames.get(name).map_or_else(
                        || state.settled.contains(name),
                        |frame| state.settled_obligations.contains(frame),
                    ),
                };
                Ok(json!(settled))
            }
            _ => Err(invalid),
        }
    }
}

fn position(value: &Value) -> Result<usize> {
    value
        .as_u64()
        .and_then(|n| n.try_into().ok())
        .ok_or(Error::Invalid("nonnegative index"))
}

pub(super) fn boolean(value: &Value) -> Result<bool> {
    value.as_bool().ok_or(Error::Invalid("boolean value"))
}

pub(super) fn array(value: &Value) -> Result<&[Value]> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or(Error::Invalid("list value"))
}

fn integer(value: &Value) -> Result<i64> {
    value.as_i64().ok_or(Error::Invalid("integer value"))
}

fn checked(result: Option<i64>) -> Result<Value> {
    result
        .map(Value::from)
        .ok_or(Error::Invalid("arithmetic overflow or division by zero"))
}

fn binary(operator: &str, lhs: &Value, rhs: &Value) -> Result<Value> {
    Ok(match operator {
        "and" | "or" => json!(boolean(rhs)?),
        "eq" => json!(lhs == rhs),
        "ne" => json!(lhs != rhs),
        "receipt_is" => json!(&lhs["choice"] == rhs),
        "lt" => json!(integer(lhs)? < integer(rhs)?),
        "le" => json!(integer(lhs)? <= integer(rhs)?),
        "gt" => json!(integer(lhs)? > integer(rhs)?),
        "ge" => json!(integer(lhs)? >= integer(rhs)?),
        "add" => return checked(integer(lhs)?.checked_add(integer(rhs)?)),
        "sub" => return checked(integer(lhs)?.checked_sub(integer(rhs)?)),
        "mul" => return checked(integer(lhs)?.checked_mul(integer(rhs)?)),
        "div" => return checked(integer(lhs)?.checked_div(integer(rhs)?)),
        "rem" => return checked(integer(lhs)?.checked_rem(integer(rhs)?)),
        "concat" => {
            fn text(value: &Value) -> String {
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned)
            }
            json!(text(lhs) + &text(rhs))
        }
        "within_member" => json!(array(rhs)?.contains(lhs)),
        "within_subset" => {
            let allowed = array(rhs)?;
            json!(array(lhs)?.iter().all(|value| allowed.contains(value)))
        }
        _ => return Err(Error::Invalid("unsupported binary operator")),
    })
}

#[test]
fn fixed_provider_arguments_resolve_bindings_and_distinguish_data_from_operations() {
    let source = r#"afl 1
workflow example {
  inputs { prompt: Text }
  limits { max_wall: 65m, max_active_wall: 4m, max_cost_usd: 1 }
  agent worker {
    provider: env.fixture
    timeout: 1m
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context ctx { include: [in.prompt], max_tokens: 100, on_overflow: fail }
  step response = agent.run(agent: worker, context: ctx)
  outputs { value: response.blockers }
}
"#;
    let mut program = Program {
        ir: afl_ir::compile("preflight.afl", source).unwrap().ir,
        closure_digest: String::new(),
    };
    let resolve = |program: &Program| {
        program.fixed_provider_arguments(
            "response",
            &json!({"prompt":"hello"}),
            &json!({}),
            &json!({"fixture":"fixture"}),
        )
    };
    assert_eq!(
        resolve(&program).unwrap()["context"]["include"],
        json!(["hello"])
    );
    let ctx = program
        .ir
        .opcodes
        .iter()
        .position(|op| op.op == "context")
        .unwrap();
    let expression = |program: &mut Program, value: Value| {
        program.ir.opcodes[ctx].operands["include"][0]["expression"] = value;
    };
    expression(
        &mut program,
        json!({"record":{
            "dispatch":{"literal":"x"}, "frame_key":{"literal":true}, "settled":{"ref":"in.prompt"}
        }}),
    );
    assert_eq!(
        resolve(&program).unwrap()["context"]["include"],
        json!([{"dispatch":"x", "frame_key":true, "settled":"hello"}])
    );
    for op in [
        json!({"dispatch":[]}),
        json!({"frame_key":true}),
        json!({"settled":"target"}),
    ] {
        expression(&mut program, json!({"record":{"note":op}}));
        assert!(matches!(
            resolve(&program),
            Err(Error::Invalid("dynamic provider context"))
        ));
    }
    expression(&mut program, json!({"ref":"previous.value"}));
    assert!(matches!(resolve(&program), Err(Error::Reference(_))));
}
