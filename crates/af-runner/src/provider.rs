//! Compiled Provider capabilities. These describe installed adapters and carry no registration
//! state or authority to access a machine-local authentication context.

use crate::cli::CliInvocation;

pub trait ProviderDriver: Sync {
    type Kind;
    type LoginProbe;

    fn kind(&self) -> Self::Kind;
    fn descriptor(&self) -> &ProviderDescriptor;
    /// A token-free CLI authentication check, when the driver supports one.
    fn login_probe(&self) -> Option<Self::LoginProbe>;
}

pub use af_provider_api::{
    ANTIGRAVITY_AUTHORITY, AuthorityPolicy, CLAUDE_AUTHORITY, CODEX_AUTHORITY,
    ModelValidationPolicy, PI_AUTHORITY, ProviderAuthorityDescriptor, ProviderCapabilities,
    ProviderCatalogView, TransportKind,
};

pub struct ProviderDescriptor {
    pub authority: ProviderAuthorityDescriptor,
    pub catalog_source: &'static str,
    pub id: &'static str,
    pub display_name: &'static str,
    pub transport: TransportSpec,
    pub discovery: Discovery,
    pub terminal_login: TerminalLogin,
    pub private_handoff: PrivateHandoff,
    pub install_commands: [&'static str; 2],
    pub install_docs: &'static str,
}

pub enum TransportSpec {
    Cli(CliTransport),
    Sdk(SdkTransport),
}

pub struct CliTransport {
    pub invocation: &'static CliInvocation,
}

pub struct SdkTransport {
    pub host_program: &'static str,
    pub upgrade: &'static str,
}

pub enum Discovery {
    AmbientCli(AmbientCli),
    ExplicitConfigOnly { guidance: &'static str },
}

pub struct AmbientCli {
    pub reserved_id: &'static str,
    pub selector: Option<&'static str>,
    pub default_home_dir: &'static str,
    pub markers: &'static [&'static str],
    /// Some CLIs keep the default context's marker beside its directory.
    pub default_home_marker: Option<&'static str>,
}

pub enum TerminalLogin {
    Unsupported {
        guidance: &'static str,
    },
    Cli {
        args: &'static [&'static str],
        /// Arguments forced by setup in addition to the command shown to operators.
        setup_args: &'static [&'static str],
        context: TerminalContext,
    },
}

pub enum TerminalContext {
    Selector(&'static str),
    DirectoryArg {
        flag: &'static str,
        trailing_args: &'static [&'static str],
    },
}

/// The private host coordinator owns grants, delivery, deadlines and native process lifetime.
/// Each supported flow has its own challenge and response protocol.
#[derive(Clone, Copy)]
pub enum PrivateHandoff {
    Unsupported,
    CodexDevice,
    ClaudeBrowser,
}

impl PrivateHandoff {
    pub fn args(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Unsupported => None,
            Self::CodexDevice => Some(&["login", "--device-auth"]),
            Self::ClaudeBrowser => Some(&["auth", "login", "--claudeai"]),
        }
    }
}
