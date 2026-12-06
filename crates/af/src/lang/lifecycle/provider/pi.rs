//! Signed AFL broker bindings for the Pi Kimi route.

use std::{io::Read, path::PathBuf};

use af_connector::{
    Error,
    protocol::{InferenceResponse, InferenceUsage, Protocol},
};
use af_runner_pi::kimi::Usage;
use afl_engine::reducer::execution::Allowance;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{LocalGit, Pricing, digest, refused};
use crate::lang::lifecycle::open_regular;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Route {
    pub(super) binding: super::Route,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    artifact_directory: Option<PathBuf>,
}

impl Route {
    pub(super) fn check_artifact_directory(&self) -> super::Result<()> {
        let Some(directory) = &self.artifact_directory else {
            return Ok(());
        };
        if !directory.is_absolute()
            || std::fs::canonicalize(directory).map_err(refused)? != *directory
            || !directory.is_dir()
        {
            return Err(refused("AFL Pi requires a canonical artifact directory"));
        }
        #[cfg(not(test))]
        crate::lang::lifecycle::host::check_root_directories(&directory.join("artifact"))?;
        Ok(())
    }

    pub(super) fn prepare_context(
        &self,
        arguments: &mut Value,
        limit: usize,
        local_git: Option<&LocalGit<'_>>,
    ) -> Result<(), Error> {
        let mut include = Vec::new();
        if let Some(role) = arguments.get("role") {
            include.push(json!(format!(
                "Reviewer role: {}",
                role.as_str().ok_or(Error::InvalidDeclaration)?
            )));
        }
        if let Some(input) = arguments.get("input") {
            include.push(json!(format!("Review input: {input}")));
        }
        let context = &mut arguments["context"];
        include.append(
            context["include"]
                .as_array_mut()
                .ok_or(Error::InvalidDeclaration)?,
        );
        let mounts = context["mounts"]
            .as_object()
            .ok_or(Error::InvalidDeclaration)?;
        let mut remaining = u64::try_from(limit).map_err(|_| Error::MountUnavailable)?;
        for (name, reference) in mounts {
            let reference = afl_ir::value::ArtifactRef::parse(
                reference.as_str().ok_or(Error::MountUnavailable)?,
            )
            .ok_or(Error::MountUnavailable)?;
            remaining = remaining
                .checked_sub(reference.size)
                .ok_or(Error::MountUnavailable)?;
            let local = match local_git {
                Some(repository) => repository.mount(name, &reference)?,
                None => None,
            };
            let bytes = match local {
                Some(bytes) => bytes,
                None => self.read_text_artifact(&reference)?,
            };
            if bytes.len() as u64 != reference.size || digest(&bytes) != reference.digest {
                return Err(Error::MountUnavailable);
            }
            let text = String::from_utf8(bytes).map_err(|_| Error::MountUnavailable)?;
            include.push(json!(format!("Context artifact {name}:\n{text}")));
        }
        context["include"] = Value::Array(include);
        Ok(())
    }
    fn read_text_artifact(
        &self,
        reference: &afl_ir::value::ArtifactRef<'_>,
    ) -> Result<Vec<u8>, Error> {
        if !reference.media_type.starts_with("text/") {
            return Err(Error::MountUnavailable);
        }
        let filename = reference
            .digest
            .strip_prefix("sha256:")
            .ok_or(Error::MountUnavailable)?;
        let directory = self
            .artifact_directory
            .as_ref()
            .ok_or(Error::MountUnavailable)?;
        let mut bytes = Vec::new();
        open_regular(&directory.join(filename))
            .map_err(|_| Error::MountUnavailable)?
            .take(reference.size + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::MountUnavailable)?;
        Ok(bytes)
    }
}

pub(in crate::lang::lifecycle) fn protocol() -> Result<Protocol, Error> {
    Protocol::rc1(
        super::digest(b"afl-pi-kimi-completions/1:hello,call,inference,result"),
        super::digest(b"afl-pi-kimi-completions/1:no-wit"),
    )
}

pub(super) fn allowance(usage: &Usage, pricing: &Pricing) -> Option<Allowance> {
    let cached = match usage.cached_input() {
        Some(tokens) => tokens,
        None if pricing.input == pricing.cached_input => 0,
        None => return None,
    };
    Some(Allowance {
        cost_microusd: pricing.charge(usage.prompt_tokens, cached, usage.completion_tokens)?,
        // Pi's Kimi token charge includes all prompt and completion tokens.
        tokens: usage.tokens()?,
    })
}

pub(super) fn broker_response(value: &Value, usage: &Usage) -> InferenceResponse {
    InferenceResponse {
        bytes: value.to_string().into_bytes(),
        usage: InferenceUsage::Observed {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounted_context_requires_the_declared_text_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let route = Route {
            binding: super::super::Route {
                backend: af_runner_pi::kimi::BACKEND.into(),
                model: af_runner_pi::kimi::MODEL.into(),
                effort: "low".into(),
                pricing: pricing(),
            },
            artifact_directory: Some(directory.path().to_owned()),
        };
        let text = "fixture patch";
        let id = digest(text.as_bytes());
        let path = directory.path().join(&id[7..]);
        let arguments = json!({
            "context": {
                "include": ["title"],
                "mounts": {"diff_patch": format!("artifact:{id}@text/x-patch:{}", text.len())}
            }
        });
        std::fs::write(&path, "changed patch").unwrap();
        assert!(
            route
                .prepare_context(&mut arguments.clone(), 4096, None)
                .is_err()
        );
        std::fs::write(&path, text).unwrap();
        assert!(
            route
                .prepare_context(&mut arguments.clone(), 4, None)
                .is_err()
        );
        let mut actual = arguments;
        route.prepare_context(&mut actual, 4096, None).unwrap();
        assert_eq!(
            actual["context"]["include"],
            json!(["title", "Context artifact diff_patch:\nfixture patch"])
        );
    }

    fn pricing() -> Pricing {
        Pricing {
            input: 2_000_000,
            cached_input: 1_000_000,
            output: 5_000_000,
        }
    }

    #[test]
    fn exact_cost_requires_observed_cache_when_the_rates_differ() {
        let mut native = json!({"prompt_tokens":36,"completion_tokens":16,"total_tokens":52});
        let unknown = serde_json::from_value(native.clone()).unwrap();
        assert!(allowance(&unknown, &pricing()).is_none());
        native["prompt_cache_hit_tokens"] = json!(4);
        let observed = serde_json::from_value(native).unwrap();
        assert_eq!(
            allowance(&observed, &pricing()),
            Some(Allowance {
                cost_microusd: 148,
                tokens: 52
            })
        );
        let reply = broker_response(&json!({"blockers":7,"summary":"Pi fixture"}), &observed);
        assert_eq!(
            reply.usage,
            InferenceUsage::Observed {
                input_tokens: 36,
                output_tokens: 16
            }
        );
        assert_eq!(reply.bytes, br#"{"blockers":7,"summary":"Pi fixture"}"#);
    }
}
