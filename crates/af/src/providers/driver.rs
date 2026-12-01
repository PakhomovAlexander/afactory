//! Compiled adapter registration. External IDs, discovery and capability selection come from
//! this table. A Provider kind can reuse an existing native protocol.

use super::login_probe::LoginProbeFn;
use super::{ProviderSpec, antigravity, claude, codex, kimi, models};
use af_runner::provider::{
    AmbientCli, CliTransport, Discovery, ProviderCatalogView, ProviderDescriptor, ProviderDriver,
    TransportSpec,
};
use clap::builder::{PossibleValuesParser, TypedValueParser};
use std::{ffi::OsStr, path::Path, sync::atomic::AtomicBool};

#[cfg(test)]
mod fixture;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum ProviderKind {
    Pi,
    Claude,
    Codex,
    Antigravity,
    Kimi,
    #[cfg(test)]
    Fixture,
}

#[derive(Clone, Copy)]
pub(super) enum NativeProtocol {
    Pi,
    Claude,
    Codex,
    Antigravity,
    Kimi,
}

type CliCatalogProbe =
    fn(&Path, &ProviderSpec, &OsStr, &AtomicBool) -> Result<models::CatalogReport, String>;

struct NativeDriver {
    kind: ProviderKind,
    descriptor: &'static ProviderDescriptor,
    login_probe: Option<LoginProbeFn>,
    protocol: NativeProtocol,
    cli_catalog_probe: Option<CliCatalogProbe>,
}

impl ProviderDriver for NativeDriver {
    type Kind = ProviderKind;
    type LoginProbe = LoginProbeFn;

    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn descriptor(&self) -> &ProviderDescriptor {
        self.descriptor
    }

    fn login_probe(&self) -> Option<LoginProbeFn> {
        self.login_probe
    }
}

static ALL_PROVIDERS: &[&NativeDriver] = &[
    &NativeDriver {
        kind: ProviderKind::Pi,
        descriptor: &af_runner_pi::PROVIDER,
        login_probe: None,
        protocol: NativeProtocol::Pi,
        cli_catalog_probe: None,
    },
    &NativeDriver {
        kind: ProviderKind::Claude,
        descriptor: &af_runner_claude::PROVIDER,
        login_probe: Some(claude::probe_login),
        protocol: NativeProtocol::Claude,
        cli_catalog_probe: Some(models::claude_catalog),
    },
    &NativeDriver {
        kind: ProviderKind::Codex,
        descriptor: &af_runner_codex::PROVIDER,
        login_probe: Some(codex::probe_login),
        protocol: NativeProtocol::Codex,
        cli_catalog_probe: Some(models::codex_catalog),
    },
    &NativeDriver {
        kind: ProviderKind::Antigravity,
        descriptor: &af_runner_antigravity::PROVIDER,
        login_probe: Some(antigravity::probe_login),
        protocol: NativeProtocol::Antigravity,
        cli_catalog_probe: Some(models::antigravity_catalog),
    },
    &NativeDriver {
        kind: ProviderKind::Kimi,
        descriptor: &af_runner_kimi_cli::PROVIDER,
        login_probe: Some(kimi::probe_login),
        protocol: NativeProtocol::Kimi,
        cli_catalog_probe: Some(kimi::catalog),
    },
    #[cfg(test)]
    &fixture::DRIVER,
];

fn printable(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len()) && value.bytes().all(|byte| (b' '..=b'~').contains(&byte))
}

fn docs_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    value.len() <= 2048
        && !host.is_empty()
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
        && path.bytes().all(|byte| (b'!'..=b'~').contains(&byte))
}

fn marker_basename(value: &str) -> bool {
    let tail = value.strip_prefix('.').unwrap_or(value);
    let mut bytes = tail.bytes();
    (1..=126).contains(&tail.len())
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

pub(crate) fn catalog() -> Result<&'static ProviderCatalogView, String> {
    static CATALOG: std::sync::OnceLock<Result<ProviderCatalogView, String>> =
        std::sync::OnceLock::new();
    CATALOG
        .get_or_init(|| {
            let mut kinds = std::collections::BTreeSet::new();
            for driver in ALL_PROVIDERS {
                let descriptor = driver.descriptor();
                let ambient = match &descriptor.discovery {
                    Discovery::AmbientCli(ambient) => Some(ambient),
                    Discovery::ExplicitConfigOnly { .. } => None,
                };
                if !kinds.insert(driver.kind())
                    || descriptor.id != descriptor.authority.id
                    || !printable(descriptor.catalog_source, 128)
                    || matches!(descriptor.transport, TransportSpec::Cli(_))
                        != driver.cli_catalog_probe.is_some()
                    || matches!(descriptor.transport, TransportSpec::Sdk(_))
                        != matches!(driver.protocol, NativeProtocol::Pi)
                    || matches!(descriptor.transport, TransportSpec::Sdk(_))
                        != (descriptor.authority.capabilities.transport_kind
                            == af_runner::provider::TransportKind::Sdk)
                    || ambient.is_some_and(|ambient| {
                        !matches!(descriptor.transport, TransportSpec::Cli(_))
                            || !descriptor
                                .install_commands
                                .iter()
                                .all(|command| printable(command, 512))
                            || !docs_url(descriptor.install_docs)
                            || !ambient
                                .markers
                                .iter()
                                .copied()
                                .chain(ambient.default_home_marker)
                                .all(marker_basename)
                    })
                {
                    return Err(format!(
                        "Invalid compiled Provider descriptor: {}",
                        descriptor.id
                    ));
                }
            }
            ProviderCatalogView::new(
                ALL_PROVIDERS
                    .iter()
                    .map(|driver| driver.descriptor().authority),
            )
        })
        .as_ref()
        .map_err(Clone::clone)
}

impl ProviderKind {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        catalog()?.resolve(value)?;
        ALL_PROVIDERS
            .iter()
            .find(|driver| driver.descriptor().id == value)
            .map(|driver| driver.kind())
            .ok_or_else(|| format!("unsupported provider kind `{value}`"))
    }

    pub(crate) fn name(self) -> &'static str {
        self.descriptor().id
    }

    pub(super) fn descriptor(self) -> &'static ProviderDescriptor {
        self.driver().descriptor()
    }

    pub(super) fn login_probe(self) -> Option<LoginProbeFn> {
        self.driver().login_probe()
    }

    pub(super) fn protocol(self) -> NativeProtocol {
        self.driver().protocol
    }

    pub(super) fn cli_catalog_probe(self) -> Option<CliCatalogProbe> {
        self.driver().cli_catalog_probe
    }

    fn driver(self) -> &'static NativeDriver {
        ALL_PROVIDERS
            .iter()
            .copied()
            .find(|driver| driver.kind() == self)
            .expect("every native kind has a registered driver")
    }

    pub(super) fn ambient(self) -> Option<&'static AmbientCli> {
        match &self.descriptor().discovery {
            Discovery::AmbientCli(discovery) => Some(discovery),
            Discovery::ExplicitConfigOnly { .. } => None,
        }
    }

    pub(super) fn cli(self) -> Option<&'static CliTransport> {
        match &self.descriptor().transport {
            TransportSpec::Cli(cli) => Some(cli),
            TransportSpec::Sdk(_) => None,
        }
    }

    pub(super) fn is_sdk(self) -> bool {
        matches!(self.descriptor().transport, TransportSpec::Sdk(_))
    }
}

pub(crate) fn kind_parser() -> impl TypedValueParser<Value = ProviderKind> {
    PossibleValuesParser::new(ALL_PROVIDERS.iter().map(|driver| driver.descriptor().id))
        .try_map(|id| ProviderKind::parse(&id))
}

#[cfg(test)]
pub(crate) fn registered_kind_names() -> impl Iterator<Item = &'static str> {
    ALL_PROVIDERS.iter().map(|driver| driver.descriptor().id)
}

pub(super) fn ambient_kinds() -> impl Iterator<Item = ProviderKind> {
    ALL_PROVIDERS
        .iter()
        .filter(|driver| matches!(driver.descriptor().discovery, Discovery::AmbientCli(_)))
        .map(|driver| driver.kind())
}

pub(super) fn reserved_ambient_kind(id: &str) -> Option<ProviderKind> {
    ambient_kinds().find(|kind| {
        kind.ambient()
            .is_some_and(|ambient| ambient.reserved_id == id)
    })
}

#[cfg(test)]
#[path = "driver/conformance.rs"]
mod conformance;
