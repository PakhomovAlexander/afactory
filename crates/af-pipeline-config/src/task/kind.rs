//! Shareable names for installed Task profiles. A package cannot install executable domain
//! handlers or replace the engine's acceptance rules by supplying an arbitrary schema.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKindProfile {
    Implementation,
    ReviewedImplementation,
    RepairAllowedImplementation,
    Review,
    Document,
    /// A Document written against one exact source Snapshot, accepted by an independent
    /// verifier and never delivered: built-in kind `report`.
    Report,
    OptimizationAnalysis,
    OptimizationCandidate,
    /// Package-defined data with deterministic structural acceptance only.
    Structured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskKindManifest {
    pub schema: String,
    pub name: String,
    pub version: String,
    pub kind: String,
    pub profile: TaskKindProfile,
}

impl TaskKindManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != "af.task-kind/3"
            || (self.profile == TaskKindProfile::Structured
                && matches!(
                    self.kind.as_str(),
                    "implement" | "review" | "document" | "report" | "optimize" | "verification"
                ))
            || !af_contracts::task::is_package_name(&self.name)
            || !af_contracts::task::is_package_name(&self.kind)
            || self.version.trim().is_empty()
        {
            return Err("Task-kind package needs an exact identity and installed profile".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use af_contracts::{include_current_schema, schema_versions::TASK_PRIMITIVES_RESOURCE_ID};

    #[test]
    fn one_current_kind_format_preserves_every_installed_profile_and_refuses_retired_labels() {
        let common: serde_json::Value =
            serde_json::from_str(include_current_schema!("task-primitives")).unwrap();
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../schemas/task-kind-v3.json")).unwrap();
        let registry = jsonschema::Registry::new()
            .add(
                TASK_PRIMITIVES_RESOURCE_ID,
                jsonschema::Resource::from_contents(common),
            )
            .unwrap()
            .prepare()
            .unwrap();
        let validator = jsonschema::options()
            .with_registry(&registry)
            .build(&schema)
            .unwrap();
        for profile in [
            TaskKindProfile::Implementation,
            TaskKindProfile::ReviewedImplementation,
            TaskKindProfile::RepairAllowedImplementation,
            TaskKindProfile::Review,
            TaskKindProfile::Document,
            TaskKindProfile::Report,
            TaskKindProfile::OptimizationAnalysis,
            TaskKindProfile::OptimizationCandidate,
            TaskKindProfile::Structured,
        ] {
            let manifest = TaskKindManifest {
                schema: "af.task-kind/3".into(),
                name: "fixture/business-kind".into(),
                version: "1.0.0".into(),
                kind: "business".into(),
                profile,
            };
            manifest.validate().unwrap();
            assert!(validator.is_valid(&serde_json::to_value(&manifest).unwrap()));
            let replay: TaskKindManifest =
                toml::from_str(&toml::to_string(&manifest).unwrap()).unwrap();
            assert_eq!(manifest, replay);
            for schema in ["af.task-kind/1", "af.task-kind/2", "af.task-kind/99"] {
                let mut retired = manifest.clone();
                retired.schema = schema.into();
                assert!(retired.validate().is_err());
                assert!(!validator.is_valid(&serde_json::to_value(&retired).unwrap()));
            }
        }
    }

    #[test]
    fn structured_kinds_cannot_claim_a_builtin_business_kind() {
        for kind in [
            "implement",
            "review",
            "document",
            "report",
            "optimize",
            "verification",
        ] {
            let mut manifest = TaskKindManifest {
                schema: "af.task-kind/3".into(),
                name: "fixture/business-kind".into(),
                version: "1.0.0".into(),
                kind: kind.into(),
                profile: TaskKindProfile::Structured,
            };
            assert!(manifest.validate().is_err());
            manifest.profile = TaskKindProfile::Implementation;
            manifest.validate().unwrap();
        }
    }
}
