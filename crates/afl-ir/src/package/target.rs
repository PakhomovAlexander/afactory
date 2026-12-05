use serde::{Deserialize, Serialize};

use super::{Result, digest_hex, package_error};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Os {
    Linux,
    Macos,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Wasi {
    Wasi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum WasmTarget {
    #[serde(rename = "wasm32-wasip2")]
    Wasm32Wasip2,
}

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
=======
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Target {
    Python {
        os: Os,
        arch: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        libc: Option<String>,
        python_abi: String,
        python_runtime_cas_sha256: String,
        stdlib_cas_sha256: String,
        wheel_tags: Vec<String>,
        wheel_cas_digests: Vec<String>,
        native_deps_cas: Vec<String>,
        uv_lock_sha256: String,
    },
    Rust {
        os: Os,
        arch: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        libc: Option<String>,
        bin_cas_sha256: String,
        native_deps_cas: Vec<String>,
    },
    Wasm {
        os: Wasi,
        target: WasmTarget,
        wit_world_digest: String,
        wasm_cas_sha256: String,
    },
}

type TargetKey = (u8, Option<Os>, String, Option<String>, String);

impl Target {
    pub(super) fn key(&self) -> Result<TargetKey> {
        let platform = match self {
            Self::Python {
                os,
                arch,
                libc,
                python_abi,
                ..
            } if !python_abi.is_empty() => (
                0,
                Some(*os),
                arch.as_str(),
                libc.as_deref(),
                python_abi.as_str(),
            ),
            Self::Python { .. } => return Err(package_error("missing Python ABI")),
            Self::Rust { os, arch, libc, .. } => (1, Some(*os), arch.as_str(), libc.as_deref(), ""),
            Self::Wasm {
                wit_world_digest, ..
            } => {
                digest_hex(wit_world_digest)?;
                return Ok((2, None, "wasm32".into(), None, String::new()));
            }
        };
        if platform.2.is_empty()
            || (platform.1 == Some(Os::Linux) && platform.3.is_none_or(str::is_empty))
            || platform.3 == Some("")
        {
            return Err(package_error("invalid extension architecture or libc"));
        }
        Ok((
            platform.0,
            platform.1,
            platform.2.into(),
            platform.3.map(str::to_owned),
            platform.4.into(),
        ))
    }

    pub(super) fn cas_digests(&self) -> Vec<&str> {
        match self {
            Self::Python {
                python_runtime_cas_sha256,
                stdlib_cas_sha256,
                wheel_cas_digests,
                native_deps_cas,
                uv_lock_sha256,
                ..
            } => [
                python_runtime_cas_sha256.as_str(),
                stdlib_cas_sha256,
                uv_lock_sha256,
            ]
            .into_iter()
            .chain(
                wheel_cas_digests
                    .iter()
                    .chain(native_deps_cas)
                    .map(String::as_str),
            )
            .collect(),
            Self::Rust {
                bin_cas_sha256,
                native_deps_cas,
                ..
            } => std::iter::once(bin_cas_sha256.as_str())
                .chain(native_deps_cas.iter().map(String::as_str))
                .collect(),
            Self::Wasm {
                wasm_cas_sha256, ..
            } => vec![wasm_cas_sha256],
        }
    }
}
