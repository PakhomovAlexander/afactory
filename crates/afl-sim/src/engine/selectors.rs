use std::collections::BTreeMap;

use crate::{Case, Mock, Result, fail};

use super::Plan;

#[derive(Clone)]
pub(super) struct Occurrence {
    epoch: usize,
    item: Option<String>,
}

impl Occurrence {
    pub(super) fn new(epoch: usize, item: Option<&serde_json::Value>) -> Self {
        let item = item
            .and_then(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("id").and_then(serde_json::Value::as_str))
            })
            .filter(|value| ident(value))
            .map(str::to_owned);
        Self { epoch, item }
    }
}

pub(super) fn path(ir_path: &str, iterations: &BTreeMap<String, Occurrence>) -> String {
    render(ir_path, false, |prefix| {
        iterations.get(prefix).map(|occurrence| {
            let mut segment = format!("@{}", occurrence.epoch);
            if let Some(item) = &occurrence.item {
                segment.push('#');
                segment.push_str(item);
            }
            segment
        })
    })
}

pub(super) fn frame(ir_path: &str, iterations: &BTreeMap<String, Occurrence>) -> String {
    render(ir_path, true, |prefix| {
        iterations
            .get(prefix)
            .map(|occurrence| format!("@{}", occurrence.epoch))
    })
}

fn render(
    ir_path: &str,
    preserve_arms: bool,
    mut epoch: impl FnMut(&str) -> Option<String>,
) -> String {
    let mut prefix = String::new();
    let mut rendered = Vec::new();
    for segment in ir_path.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        // Internal branch arms and cleanup declarations are not public StepPath segments.
        let visible = if segment == "$budget_pause" {
            "budget_pause"
        } else {
            segment
        };
        // The internal on_event handler belongs to its monitor epoch.
        if (preserve_arms && segment.starts_with("$arm"))
            || (!visible.starts_with('$') && visible != "on_event")
        {
            rendered.push(format!("{visible}{}", epoch(&prefix).unwrap_or_default()));
        }
    }
    rendered.join("/")
}

fn ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn parts(segment: &str) -> (&str, Option<&str>, Option<&str>) {
    if let Some((name, poll)) = segment.split_once("#poll@") {
        return (name, Some(poll), Some("#poll"));
    }
    let (head, item) = segment
        .split_once('#')
        .map_or((segment, None), |(p, k)| (p, Some(k)));
    let (name, epoch) = head
        .split_once('@')
        .map_or((head, None), |(n, e)| (n, Some(e)));
    (name, epoch, item)
}

fn valid(selector: &str) -> bool {
    selector.split('/').all(|segment| {
        let (name, epoch, item) = parts(segment);
        ident(name)
            && item.is_none_or(|item| item == "#poll" || ident(item))
            && epoch
                .is_none_or(|e| e == "*" || e.parse::<usize>().is_ok_and(|n| n.to_string() == e))
    })
}

fn matches_path(selector: &str, frame: &str, pattern: bool) -> bool {
    let mut selector = selector.split('/');
    let mut frame = frame.split('/');
    loop {
        match (selector.next(), frame.next()) {
            (Some(a), Some(b)) => {
                let (an, ae, ai) = parts(a);
                let (bn, be, bi) = parts(b);
                let epochs_match = ae == be
                    || (ae.is_some()
                        && be.is_some()
                        && (ae == Some("*") || pattern && be == Some("*")))
                    || (ae.is_none() && ai.is_some() && bi.is_some());
                let items_match =
                    ai == bi || bi != Some("#poll") && (ai.is_none() || pattern && bi == Some("*"));
                if an != bn || !epochs_match || !items_match {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

// An item-specific mock takes precedence over a mock shared by all items.
fn specificity(selector: &str) -> (usize, std::cmp::Reverse<usize>) {
    (
        selector.matches('#').count(),
        std::cmp::Reverse(selector.matches("@*").count()),
    )
}

pub(super) fn template(plan: &Plan<'_>, op: &afl_ir::Opcode) -> String {
    render(&op.path, false, |p| {
        if p == op.path {
            if op.op == "monitor" && op.operands["mode"] == "on_diff" {
                return Some("#poll@*".into());
            }
            return (p.rsplit('/').next() == Some("$budget_pause") || op.op == "monitor")
                .then(|| "@*".into());
        }
        match plan.ops.get(p)?.op.as_str() {
            "for_each" => Some("@*#*".into()),
            "revise" | "for" | "monitor" => Some("@*".into()),
            _ => None,
        }
    })
}

pub(super) fn validate(plan: &Plan<'_>, case: &Case) -> Result<()> {
    let templates: Vec<_> = plan
        .ops
        .values()
        .filter(|op| matches!(op.op.as_str(), "call" | "decide" | "monitor"))
        .flat_map(|op| {
            let path = template(plan, op);
            let retries = (op.op == "monitor" && op.operands["watch"]["timing"]["retries"] != 0)
                .then(|| format!("{path}/attempt@*"));
            std::iter::once(path).chain(retries)
        })
        .collect();
    let mut seen: Vec<&str> = Vec::new();
    for selector in case.mocks.keys() {
        if !valid(selector)
            || !templates.iter().any(|path| {
                matches_path(selector, path, true)
                    && (selector.matches('#').count() <= path.matches('#').count())
            })
        {
            return Err(fail(
                "E0802",
                format!("invalid or unknown mock path {selector}"),
            ));
        }
        if seen.iter().any(|other| {
            specificity(other) == specificity(selector)
                && (matches_path(other, selector, true) || matches_path(selector, other, true))
        }) {
            return Err(fail("E0802", format!("ambiguous mock path {selector}")));
        }
        seen.push(selector);
    }
    Ok(())
}

pub(super) fn select<'a>(
    mocks: &'a BTreeMap<String, Mock>,
    frame: &str,
) -> Result<Option<(&'a str, &'a Mock)>> {
    if let Some((key, value)) = mocks.get_key_value(frame) {
        return Ok(Some((key, value)));
    }
    let mut chosen = None;
    let mut best = None;
    for (selector, mock) in mocks {
        if matches_path(selector, frame, false) {
            let rank = specificity(selector);
            if Some(rank) == best {
                return Err(fail("E0802", format!("ambiguous mock for {frame}")));
            }
            if best.is_none_or(|best| rank > best) {
                best = Some(rank);
                chosen = Some((selector.as_str(), mock));
            }
        }
    }
    Ok(chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_key_refines_an_epoch_selector() {
        let frame = "items@3#patch/run";
        assert!(matches_path("items#patch/run", frame, false));
        assert!(matches_path("items@*/run", frame, false));
        assert!(!matches_path("items@2#patch/run", frame, false));
        assert!(!matches_path("items#other/run", frame, false));
        assert!(specificity("items#patch/run") > specificity("items@*/run"));
        assert!(specificity("items@3/run") > specificity("items@*/run"));
    }

    #[test]
    fn potential_overlap_is_checked_at_every_segment() {
        assert!(matches_path(
            "outer@2/inner@*/call",
            "outer@*/inner@1/call",
            true
        ));
        assert!(!matches_path(
            "outer@2/inner@*/call",
            "outer@1/inner@1/call",
            true
        ));
        assert!(!valid("outer@02/inner#some/call"));
        assert!(!valid("outer@2/../call"));
    }
}
