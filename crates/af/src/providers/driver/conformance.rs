//! Reviewed capability expectations for every linked driver, including the test-only driver.

use super::*;
use af_runner::provider::{AuthorityPolicy, PrivateHandoff, TerminalLogin, TransportKind};

#[test]
fn compiled_drivers_match_reviewed_capabilities() {
    let catalog = catalog().unwrap();
    assert_eq!(ALL_PROVIDERS.len(), 6);
    for driver in ALL_PROVIDERS {
        let kind = driver.kind();
        let descriptor = driver.descriptor();
        let (transport, strict, authority, terminal, handoff) = match kind {
            ProviderKind::Pi => (
                TransportKind::Sdk,
                false,
                AuthorityPolicy::PiSdk,
                false,
                None,
            ),
            ProviderKind::Claude => (
                TransportKind::Cli,
                false,
                AuthorityPolicy::Principal,
                true,
                Some(&["auth", "login", "--claudeai"][..]),
            ),
            ProviderKind::Codex => (
                TransportKind::Cli,
                true,
                AuthorityPolicy::Principal,
                true,
                Some(&["login", "--device-auth"][..]),
            ),
            ProviderKind::Kimi => (
                TransportKind::Cli,
                false,
                AuthorityPolicy::DigestOrUnavailable,
                true,
                None,
            ),
            ProviderKind::Antigravity => (
                TransportKind::Cli,
                true,
                AuthorityPolicy::DigestOrUnavailable,
                true,
                None,
            ),
            ProviderKind::Fixture => (
                TransportKind::Cli,
                true,
                AuthorityPolicy::Principal,
                false,
                None,
            ),
        };
        let admitted = catalog.resolve(descriptor.id).unwrap();
        assert_eq!(ProviderKind::parse(descriptor.id), Ok(kind));
        assert_eq!(
            admitted.capabilities.transport_kind, transport,
            "{}",
            descriptor.id
        );
        assert_eq!(
            admitted.capabilities.requires_strict_schema_preflight, strict,
            "{}",
            descriptor.id
        );
        assert_eq!(admitted.policy, authority, "{}", descriptor.id);
        let cli = transport == TransportKind::Cli;
        assert_eq!(kind.cli().is_some(), cli);
        assert_eq!(kind.cli_catalog_probe().is_some(), cli);
        assert_eq!(kind.login_probe().is_some(), cli);
        assert_eq!(ambient_kinds().any(|candidate| candidate == kind), cli);
        if let Some(ambient) = kind.ambient() {
            assert!(!ambient.markers.is_empty());
            assert_eq!(reserved_ambient_kind(ambient.reserved_id), Some(kind));
        }
        assert_eq!(
            matches!(descriptor.terminal_login, TerminalLogin::Cli { .. }),
            terminal
        );
        assert_eq!(descriptor.private_handoff.args(), handoff);
        assert_eq!(
            matches!(descriptor.private_handoff, PrivateHandoff::Unsupported),
            handoff.is_none()
        );
    }
    assert!(catalog.resolve("unlinked-provider").is_err());
    assert!(reserved_ambient_kind("pi-ambient").is_none());
}
