//! Pure Provider metadata and native frame extraction. No execution or Telemetry authority.

pub mod custody;
pub mod refusal;
pub mod status;

pub use custody::{
    BillingPolicyKind, ConcurrencyPolicy, CredentialCodecKind, CredentialRef, CredentialRefError,
    CredentialScheme, CustodyLifecycleState, CustodyProviderState, CustodyStateError,
    ExecutionProfile, MAX_CREDENTIAL_SEGMENT_LEN, PayerPool,
};
pub use refusal::{
    RefusalCode, RefusalDetail, RefusalPrecedence, RefusalValidationError,
    SHARED_PROVIDER_REFUSAL_SCHEMA_V1, SharedProviderRefusalV1, compare_refusal_precedence,
    select_winning_refusal,
};
pub use status::{
    BillingObservation, DisabledUntil, EXIT_CODE_CLI_UNUSABLE, EXIT_CODE_OK,
    EXIT_CODE_PROBE_DENIED, EXIT_CODE_PROVIDER_REFUSED, EXIT_CODE_USAGE_UNAVAILABLE,
    MAX_STATUS_PROVIDERS, MAX_STATUS_UNREGISTERED, MAX_USAGE_WINDOWS, PROVIDER_STATUS_SCHEMA_V9,
    ProviderAuthStatus, ProviderCredentialKind, ProviderRegistryStatus, ProviderStatusError,
    ProviderStatusRowV9, ProviderStatusV9, ProviderUsability, ProviderUsageState,
    ProviderUsageSummary, ProviderUsageWindow,
};

use serde_json::Value;

/// The Claude effort levels `claude --help` documents for `--effort`.
pub const CLAUDE_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The Codex reasoning-effort levels af passes as `-c model_reasoning_effort="…"`.
pub const CODEX_EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];

/// The Antigravity effort levels `agy --help` documents for `--effort`.
pub const ANTIGRAVITY_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The effort levels the Pi SDK supports.
pub const PI_EFFORTS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The aliases Claude Code's documentation resolves, and the exact ID each resolves to today.
pub const CLAUDE_ALIASES: [(&str, &str); 4] = [
    ("fable", "claude-fable-5-1"),
    ("opus", "claude-opus-5-5"),
    ("sonnet", "claude-sonnet-5-5"),
    ("haiku", "claude-haiku-5-5"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    Cli,
    Sdk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelValidationPolicy {
    VersionedCliId,
    ExactCliCatalog,
    ExactSdkCatalog,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub requires_strict_schema_preflight: bool,
    pub model_validation_policy: ModelValidationPolicy,
    pub transport_kind: TransportKind,
}

/// An exact Provider kind spelling. Compilation and dispatch also require catalog membership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderKindId<'a>(&'a str);

impl<'a> ProviderKindId<'a> {
    pub fn parse(value: &'a str) -> Option<Self> {
        let bytes = value.as_bytes();
        ((2..=32).contains(&bytes.len())
            && bytes[0].is_ascii_lowercase()
            && bytes[1..]
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-'))
        .then_some(Self(value))
    }
}

pub fn valid_kind_id(value: &str) -> bool {
    ProviderKindId::parse(value).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthorityPolicy {
    Principal,
    DigestOrUnavailable,
    PiSdk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderAuthorityDescriptor {
    pub id: &'static str,
    pub display_name: &'static str,
    pub aliases: &'static [(&'static str, &'static str)],
    pub policy: AuthorityPolicy,
    pub capabilities: ProviderCapabilities,
    pub efforts: &'static [&'static str],
}

#[derive(Clone, Debug, Default)]
pub struct ProviderCatalogView {
    kinds: std::collections::BTreeMap<&'static str, ProviderAuthorityDescriptor>,
}

impl ProviderCatalogView {
    pub fn new(
        descriptors: impl IntoIterator<Item = ProviderAuthorityDescriptor>,
    ) -> Result<Self, String> {
        let mut view = Self::default();
        for descriptor in descriptors {
            if !valid_kind_id(descriptor.id)
                || descriptor.efforts.is_empty()
                || matches!(descriptor.policy, AuthorityPolicy::PiSdk)
                    != (descriptor.capabilities.transport_kind == TransportKind::Sdk)
                || view.kinds.len() >= 32
                || view.kinds.insert(descriptor.id, descriptor).is_some()
            {
                return Err(format!(
                    "Invalid or duplicate compiled Provider descriptor: {}",
                    descriptor.id
                ));
            }
        }
        Ok(view)
    }

    pub fn resolve(&self, value: &str) -> Result<&ProviderAuthorityDescriptor, String> {
        if !valid_kind_id(value) {
            return Err(format!("invalid provider kind `{value}`"));
        }
        self.kinds
            .get(value)
            .ok_or_else(|| format!("unsupported provider kind `{value}`"))
    }
}

pub const CLAUDE_AUTHORITY: ProviderAuthorityDescriptor = ProviderAuthorityDescriptor {
    id: "claude",
    display_name: "Claude Code",
    aliases: &CLAUDE_ALIASES,
    policy: AuthorityPolicy::Principal,
    capabilities: ProviderCapabilities {
        requires_strict_schema_preflight: false,
        model_validation_policy: ModelValidationPolicy::VersionedCliId,
        transport_kind: TransportKind::Cli,
    },
    efforts: &CLAUDE_EFFORTS,
};

pub const CODEX_AUTHORITY: ProviderAuthorityDescriptor = ProviderAuthorityDescriptor {
    id: "codex",
    display_name: "Codex",
    aliases: &[],
    policy: AuthorityPolicy::Principal,
    capabilities: ProviderCapabilities {
        requires_strict_schema_preflight: true,
        model_validation_policy: ModelValidationPolicy::VersionedCliId,
        transport_kind: TransportKind::Cli,
    },
    efforts: &CODEX_EFFORTS,
};

pub const ANTIGRAVITY_AUTHORITY: ProviderAuthorityDescriptor = ProviderAuthorityDescriptor {
    id: "antigravity",
    display_name: "Antigravity",
    aliases: &[],
    policy: AuthorityPolicy::DigestOrUnavailable,
    capabilities: ProviderCapabilities {
        requires_strict_schema_preflight: true,
        model_validation_policy: ModelValidationPolicy::VersionedCliId,
        transport_kind: TransportKind::Cli,
    },
    efforts: &ANTIGRAVITY_EFFORTS,
};

pub const PI_AUTHORITY: ProviderAuthorityDescriptor = ProviderAuthorityDescriptor {
    id: "pi",
    display_name: "Pi SDK",
    aliases: &[],
    policy: AuthorityPolicy::PiSdk,
    capabilities: ProviderCapabilities {
        requires_strict_schema_preflight: false,
        model_validation_policy: ModelValidationPolicy::ExactSdkCatalog,
        transport_kind: TransportKind::Sdk,
    },
    efforts: PI_EFFORTS,
};

impl ProviderAuthorityDescriptor {
    pub const fn name(self) -> &'static str {
        self.id
    }

    pub const fn efforts(self) -> &'static [&'static str] {
        self.efforts
    }

    pub const fn documented_aliases(self) -> &'static [(&'static str, &'static str)] {
        self.aliases
    }

    pub const fn capabilities(self) -> ProviderCapabilities {
        self.capabilities
    }
}

/// One complete native NDJSON frame with its discriminator and original field values.
/// Consumers independently decide what the fields mean and whether they can be retained.
#[derive(Debug)]
pub struct DecodedStreamEvent {
    frame: Value,
    discriminator: &'static str,
    body_key: Option<&'static str>,
}

impl DecodedStreamEvent {
    pub fn decode(line: &[u8], discriminator: &'static str) -> Option<Self> {
        if !line.trim_ascii_start().starts_with(b"{") {
            return None;
        }
        let frame: Value = serde_json::from_slice(line).ok()?;
        frame.get(discriminator)?.as_str()?;
        Some(Self {
            frame,
            discriminator,
            body_key: None,
        })
    }

    /// Some protocols put the event's fields in an object beside the discriminator.
    pub fn with_body(mut self, key: &'static str) -> Self {
        self.body_key = Some(key);
        self
    }

    pub fn kind(&self) -> &str {
        self.frame[self.discriminator]
            .as_str()
            .expect("validated discriminator")
    }

    pub fn frame(&self) -> &Value {
        &self.frame
    }

    pub fn body(&self) -> &Value {
        match self.body_key {
            Some(key) => self.frame.get(key).unwrap_or(&Value::Null),
            None => &self.frame,
        }
    }
}

/// Decode a single native frame without I/O, retaining its complete JSON values.
/// The caller owns line framing and supplies the bytes it actually received.
pub trait HarnessStreamParser: std::fmt::Debug + Send + Sync {
    fn parse(&self, line: &[u8]) -> Option<DecodedStreamEvent>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_kind_wire_grammar_is_exact_ascii_and_independent_of_membership() {
        for valid in ["pi", "next-cli9", "abcdefghijklmnopqrstuvwxyz-12345"] {
            assert!(valid_kind_id(valid), "{valid}");
            assert!(ProviderCatalogView::default().resolve(valid).is_err());
        }
        for invalid in ["a", "codex ", "claude\n", "ågy", "9cli", "a_b", "Codex"] {
            assert!(!valid_kind_id(invalid), "{invalid}");
        }
    }

    #[test]
    fn extraction_keeps_unknown_native_fields_and_requires_a_complete_frame() {
        let line = br#" {"event":"result","result":{"usage":{"total_tokens":18446744073709551615},"unknown":true}} "#;
        let event = DecodedStreamEvent::decode(line, "event")
            .unwrap()
            .with_body("result");
        assert_eq!(event.kind(), "result");
        assert_eq!(
            event.frame(),
            &serde_json::from_slice::<Value>(line).unwrap()
        );
        assert_eq!(
            event.body()["usage"]["total_tokens"].as_u64(),
            Some(u64::MAX)
        );
        for invalid in [
            b"{\"event\":".as_slice(),
            br#"{"event":123}"#,
            b"\x0c{\"event\":\"result\"}",
            b"native output",
        ] {
            assert!(DecodedStreamEvent::decode(invalid, "event").is_none());
        }
    }
}
