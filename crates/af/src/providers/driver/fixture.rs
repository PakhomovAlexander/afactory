//! A fifth compiled kind backed by a local protocol fixture. It reuses the real CLI adapter,
//! including its strict reply projection, without linking this descriptor into the shipped CLI.

use super::*;
use af_runner::cli::CliInvocation;
use af_runner::provider::{CODEX_AUTHORITY, PrivateHandoff, TerminalLogin};

const KIND: &str = "fixture-cli";
const SOURCE: &str = "fixture model/list";
const MARKER: &str = ".fixture-account";
const INSTALL: &str = "install fixture-cli";
const DOCS: &str = "https://example.invalid/fixture-cli";

pub(super) static DRIVER: NativeDriver = NativeDriver {
    kind: ProviderKind::Fixture,
    descriptor: &ProviderDescriptor {
        authority: af_runner::provider::ProviderAuthorityDescriptor {
            id: KIND,
            display_name: "Fixture CLI",
            ..CODEX_AUTHORITY
        },
        catalog_source: SOURCE,
        id: KIND,
        display_name: "Fixture CLI",
        transport: TransportSpec::Cli(CliTransport {
            invocation: &CliInvocation {
                program: KIND,
                upgrade: INSTALL,
                ..af_runner_codex::CODEX_INVOCATION
            },
        }),
        discovery: Discovery::AmbientCli(AmbientCli {
            reserved_id: "fixture-cli-ambient",
            selector: Some("FIXTURE_CLI_HOME"),
            default_home_dir: ".fixture-cli",
            markers: &[MARKER],
            default_home_marker: None,
        }),
        terminal_login: TerminalLogin::Unsupported {
            guidance: "The fixture has no terminal login.",
        },
        private_handoff: PrivateHandoff::Unsupported,
        install_commands: [INSTALL, INSTALL],
        install_docs: DOCS,
    },
    login_probe: Some(codex::probe_login),
    protocol: NativeProtocol::Codex,
    cli_catalog_probe: Some(catalog_probe),
};

fn catalog_probe(
    program: &Path,
    spec: &ProviderSpec,
    path: &OsStr,
    cancelled: &AtomicBool,
) -> Result<models::CatalogReport, String> {
    let mut report = models::codex_catalog(program, spec, path, cancelled)?;
    report.source = SOURCE;
    Ok(report)
}

mod cli;
