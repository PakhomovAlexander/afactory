//! Extended zero-token preflight checks for `af lang doctor`.
//!
//! Validates admitted/enrolled provider binaries, private auth homes, Codex companion helper
//! (`codex-code-mode-host`), auth-path env skew, opt-in bounded auth probes (`--check-auth`),
//! and optional workflow admission bounds dry-runs (`--workflow`).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use af_process::{ExitPolicy, run_supervised_captured_bounded_until};
use afl_engine::pool::{
    ANTIGRAVITY_BACKEND, CLAUDE_SUBSCRIPTION_BACKEND, CODEX_SUBSCRIPTION_BACKEND,
};
use afl_ir::package::{self, LockMode};
use serde_json::Value;

use super::{
    DoctorArgs, DoctorCheck, execution, host,
    provider::{self, antigravity, codex_subscription, implementer},
    provider_profiles::{self, ProviderProfile},
};
use crate::lang::config;

const AUTH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const AUTH_PROBE_MAX_BYTES: usize = 16 * 1024;
const DEFAULT_MAX_REQUEST_BYTES: usize = 524_288;

struct ProviderTarget<'a> {
    check_prefix: String,
    backend: &'a str,
    executable: &'a Path,
    executable_digest: &'a str,
    home: &'a Path,
    code_mode_host_digest: Option<&'a str>,
    require_root: bool,
}

struct ResolvedWorkflowRoute {
    backend: String,
    label: &'static str,
    executable: PathBuf,
    code_mode_host_digest: Option<String>,
    max_attempts: usize,
    max_attempt_ms: u64,
    max_request_bytes: Option<usize>,
    is_implementer: bool,
    require_root: bool,
}

pub(super) fn run_extended_checks(
    args: &DoctorArgs,
    host: Option<&host::Host>,
    euid: u32,
    checks: &mut Vec<DoctorCheck>,
    has_error: &mut bool,
    has_warn: &mut bool,
) {
    let user_profiles = match provider_profiles::load_user_profiles() {
        Ok(profiles) => profiles,
        Err(err) => {
            *has_error = true;
            checks.push(DoctorCheck {
                name: "provider_profiles.user".into(),
                status: "error",
                detail: err.message,
                hint: Some(
                    "verify ~/.config/af/providers.d ownership, permissions (0700 dir / 0600 files), and TOML syntax"
                        .into(),
                ),
            });
            Vec::new()
        }
    };

    if let Some(host) = host {
        if let Some(exec) = &host.execution {
            for (alias, cfg) in exec.codex_subscriptions() {
                check_provider_target(
                    &ProviderTarget {
                        check_prefix: format!("provider.host.codex_subscriptions.{alias}"),
                        backend: CODEX_SUBSCRIPTION_BACKEND,
                        executable: &cfg.executable,
                        executable_digest: &cfg.executable_digest,
                        home: &cfg.codex_home,
                        code_mode_host_digest: cfg.code_mode_host_digest.as_deref(),
                        require_root: true,
                    },
                    euid,
                    args.check_auth,
                    checks,
                    has_error,
                    has_warn,
                );
            }
            for (alias, cfg) in exec.antigravity_routes() {
                check_provider_target(
                    &ProviderTarget {
                        check_prefix: format!("provider.host.antigravity.{alias}"),
                        backend: ANTIGRAVITY_BACKEND,
                        executable: &cfg.executable,
                        executable_digest: &cfg.executable_digest,
                        home: &cfg.antigravity_home,
                        code_mode_host_digest: None,
                        require_root: true,
                    },
                    euid,
                    args.check_auth,
                    checks,
                    has_error,
                    has_warn,
                );
            }
            for (alias, cfg) in exec.claude_subscriptions() {
                check_provider_target(
                    &ProviderTarget {
                        check_prefix: format!("provider.host.claude_subscriptions.{alias}"),
                        backend: CLAUDE_SUBSCRIPTION_BACKEND,
                        executable: &cfg.executable,
                        executable_digest: &cfg.executable_digest,
                        home: &cfg.claude_config_dir,
                        code_mode_host_digest: None,
                        require_root: true,
                    },
                    euid,
                    args.check_auth,
                    checks,
                    has_error,
                    has_warn,
                );
            }
        }

        for profile in &host.system_profiles {
            check_provider_profile(profile, euid, args.check_auth, checks, has_error, has_warn);
        }
    }

    for profile in &user_profiles {
        check_provider_profile(profile, euid, args.check_auth, checks, has_error, has_warn);
    }

    if let Some(workflow_path) = &args.workflow {
        check_workflow_dry_run(
            workflow_path,
            args.env.as_deref(),
            host,
            &user_profiles,
            checks,
            has_error,
            has_warn,
        );
    }
}

fn check_provider_profile(
    profile: &ProviderProfile,
    euid: u32,
    check_auth: bool,
    checks: &mut Vec<DoctorCheck>,
    has_error: &mut bool,
    has_warn: &mut bool,
) {
    let scope = if profile.user_local {
        "local"
    } else {
        "system"
    };
    check_provider_target(
        &ProviderTarget {
            check_prefix: format!("provider.profile.{scope}.{}", profile.name),
            backend: &profile.backend,
            executable: &profile.executable,
            executable_digest: &profile.executable_digest,
            home: &profile.home,
            code_mode_host_digest: profile.code_mode_host_digest.as_deref(),
            require_root: !profile.user_local,
        },
        euid,
        check_auth,
        checks,
        has_error,
        has_warn,
    );
}

fn check_provider_target(
    target: &ProviderTarget<'_>,
    euid: u32,
    check_auth: bool,
    checks: &mut Vec<DoctorCheck>,
    has_error: &mut bool,
    has_warn: &mut bool,
) {
    // 1. Executable verification (never spawn unverified binaries).
    let exe_result = if target.require_root {
        execution::verify_executable_file(target.executable, target.executable_digest)
    } else {
        verify_user_executable_strict(target.executable, target.executable_digest, euid)
    };
    let exe_verified = match exe_result {
        Ok(()) => {
            checks.push(DoctorCheck {
                name: format!("{}.executable", target.check_prefix),
                status: "ok",
                detail: format!(
                    "executable '{}' verified against admitted SHA-256 digest",
                    target.executable.display()
                ),
                hint: None,
            });
            true
        }
        Err(err) => {
            *has_error = true;
            checks.push(DoctorCheck {
                name: format!("{}.executable", target.check_prefix),
                status: "error",
                detail: err.message,
                hint: Some(format!(
                    "re-run `af worker enroll-provider {}` or update `executable`/`executable_digest` in host admission",
                    target.backend
                )),
            });
            false
        }
    };

    // 2. Private home directory verification.
    let home_result = if target.require_root {
        host::require_private_user_dir(target.home, "provider home")
    } else {
        verify_local_private_home(target.home, euid)
    };
    let home_ok = match home_result {
        Ok(()) => {
            checks.push(DoctorCheck {
                name: format!("{}.home", target.check_prefix),
                status: "ok",
                detail: format!(
                    "private home '{}' satisfies canonical ownership and 0700 mode",
                    target.home.display()
                ),
                hint: None,
            });
            true
        }
        Err(err) => {
            *has_error = true;
            checks.push(DoctorCheck {
                name: format!("{}.home", target.check_prefix),
                status: "error",
                detail: err.message,
                hint: Some(format!("run `chmod 700 '{}'`", target.home.display())),
            });
            false
        }
    };

    // 3. Companion binary check for Codex (`codex-code-mode-host`).
    if target.backend == CODEX_SUBSCRIPTION_BACKEND {
        check_codex_helper(
            &format!("{}.code_mode_host", target.check_prefix),
            target.executable,
            target.code_mode_host_digest,
            target.require_root,
            false,
            checks,
            has_error,
            has_warn,
        );
    }

    // 4. Environment variable auth-path skew detection (zero-token).
    check_auth_path_skew(target, checks, has_warn);

    // 5. Optional bounded zero-token auth health probe (strictly after exe + home verification).
    if check_auth && exe_verified && home_ok {
        probe_verified_provider_auth(target, checks, has_error, has_warn);
    }
}

fn verify_user_executable_strict(
    path: &Path,
    expected_digest: &str,
    euid: u32,
) -> super::Result<()> {
    antigravity::verify_user_executable_file(path, expected_digest)?;
    let meta = fs::symlink_metadata(path).map_err(super::refused)?;
    let mode = meta.mode() & 0o7777;
    if mode & 0o111 == 0 {
        return Err(super::refused(format!(
            "executable '{}' has mode {:04o} (not executable)",
            path.display(),
            mode
        )));
    }
    if meta.uid() != 0 && meta.uid() != euid {
        return Err(super::refused(format!(
            "executable '{}' is owned by uid {}, expected uid 0 or {euid}",
            path.display(),
            meta.uid()
        )));
    }
    Ok(())
}

fn verify_local_private_home(path: &Path, euid: u32) -> super::Result<()> {
    host::require_canonical(path, "provider home")?;
    let meta = fs::symlink_metadata(path).map_err(|err| {
        super::refused(format!(
            "provider home '{}' cannot be inspected: {err}",
            path.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(super::refused(format!(
            "provider home '{}' must be a real directory",
            path.display()
        )));
    }
    let mode = meta.mode() & 0o7777;
    if meta.uid() != euid {
        return Err(super::refused(format!(
            "provider home '{}' is owned by uid {}, expected uid {euid}",
            path.display(),
            meta.uid()
        )));
    }
    if mode & 0o077 != 0 {
        return Err(super::refused(format!(
            "provider home '{}' has mode {:04o} (group/world accessible); run: chmod 700 '{}'",
            path.display(),
            mode,
            path.display()
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_codex_helper(
    check_name: &str,
    executable: &Path,
    admitted_digest: Option<&str>,
    require_root: bool,
    required_by_workflow: bool,
    checks: &mut Vec<DoctorCheck>,
    has_error: &mut bool,
    has_warn: &mut bool,
) {
    if let Some(expected) = admitted_digest {
        match codex_subscription::verify_codex_code_mode_host_for(
            executable,
            Some(expected),
            require_root,
        ) {
            Ok(helper) => checks.push(DoctorCheck {
                name: check_name.into(),
                status: "ok",
                detail: format!(
                    "verified companion helper '{}' against admitted SHA-256 digest",
                    helper.display()
                ),
                hint: None,
            }),
            Err(err) => {
                *has_error = true;
                checks.push(DoctorCheck {
                    name: check_name.into(),
                    status: "error",
                    detail: err,
                    hint: Some(
                        "install the matching `codex-code-mode-host` next to `codex` and re-run `af worker enroll-provider codex-subscription` or update `code_mode_host_digest`"
                            .into(),
                    ),
                });
            }
        }
        return;
    }

    match codex_subscription::inspect_codex_code_mode_host(executable, require_root) {
        Ok((helper, actual_digest)) => {
            if required_by_workflow {
                *has_error = true;
                checks.push(DoctorCheck {
                    name: check_name.into(),
                    status: "error",
                    detail: format!(
                        "companion helper '{}' exists ({actual_digest}) but `code_mode_host_digest` is not pinned for this filesystem-tool workflow",
                        helper.display()
                    ),
                    hint: Some(format!(
                        "re-run `af worker enroll-provider codex-subscription` or set `code_mode_host_digest = \"{actual_digest}\"`"
                    )),
                });
            } else {
                *has_warn = true;
                checks.push(DoctorCheck {
                    name: check_name.into(),
                    status: "warn",
                    detail: format!(
                        "companion helper '{}' found ({actual_digest}) but `code_mode_host_digest` is not pinned yet",
                        helper.display()
                    ),
                    hint: Some(format!(
                        "re-run `af worker enroll-provider codex-subscription` or set `code_mode_host_digest = \"{actual_digest}\"` to enable filesystem-tool workflows"
                    )),
                });
            }
        }
        Err(err) => {
            if required_by_workflow {
                *has_error = true;
                checks.push(DoctorCheck {
                    name: check_name.into(),
                    status: "error",
                    detail: err,
                    hint: Some(
                        "install the matching `codex-code-mode-host` binary alongside `codex` and pin `code_mode_host_digest`"
                            .into(),
                    ),
                });
            } else {
                *has_warn = true;
                checks.push(DoctorCheck {
                    name: check_name.into(),
                    status: "warn",
                    detail: format!(
                        "{err} (required only for Codex filesystem-tool workflows)"
                    ),
                    hint: Some(
                        "install the matching `codex-code-mode-host` binary alongside `codex` and re-run `af worker enroll-provider codex-subscription`"
                            .into(),
                    ),
                });
            }
        }
    }
}

fn check_auth_path_skew(
    target: &ProviderTarget<'_>,
    checks: &mut Vec<DoctorCheck>,
    has_warn: &mut bool,
) {
    let env_var = match target.backend {
        CODEX_SUBSCRIPTION_BACKEND => "CODEX_HOME",
        CLAUDE_SUBSCRIPTION_BACKEND => "CLAUDE_CONFIG_DIR",
        _ => return,
    };
    let Some(raw_env) = std::env::var_os(env_var).filter(|v| !v.is_empty()) else {
        return;
    };
    let env_path = PathBuf::from(&raw_env);
    let normalized_env = fs::canonicalize(&env_path).unwrap_or(env_path);
    let normalized_home =
        fs::canonicalize(target.home).unwrap_or_else(|_| target.home.to_path_buf());
    if normalized_env != normalized_home {
        *has_warn = true;
        checks.push(DoctorCheck {
            name: format!("{}.auth_skew", target.check_prefix),
            status: "warn",
            detail: format!(
                "environment `{env_var}` ('{}') differs from configured provider home ('{}'); CLI logins and AFL runs may read different credentials",
                normalized_env.display(),
                normalized_home.display()
            ),
            hint: Some(format!(
                "align `{env_var}` with '{}' or re-enroll with `--home '{}'`",
                normalized_home.display(),
                normalized_env.display()
            )),
        });
    }
}

fn probe_verified_provider_auth(
    target: &ProviderTarget<'_>,
    checks: &mut Vec<DoctorCheck>,
    has_error: &mut bool,
    has_warn: &mut bool,
) {
    let check_name = format!("{}.auth", target.check_prefix);
    let deadline = Instant::now() + AUTH_PROBE_TIMEOUT;
    match target.backend {
        CODEX_SUBSCRIPTION_BACKEND => {
            let mut cmd = Command::new(target.executable);
            cmd.env("CODEX_HOME", target.home).args([
                "-c",
                "cli_auth_credentials_store=\"file\"",
                "-c",
                "forced_login_method=\"chatgpt\"",
                "login",
                "status",
            ]);
            match run_supervised_captured_bounded_until(
                &mut cmd,
                None,
                deadline,
                ExitPolicy::KillProcessGroup,
                None,
                AUTH_PROBE_MAX_BYTES,
            )
            .into_result()
            {
                Ok(out) => {
                    let logged_in = out.status.success()
                        && [&out.stdout, &out.stderr].iter().any(|bytes| {
                            std::str::from_utf8(bytes)
                                .is_ok_and(|s| s.contains("Logged in using ChatGPT"))
                        });
                    if logged_in {
                        checks.push(DoctorCheck {
                            name: check_name,
                            status: "ok",
                            detail: format!(
                                "Codex ChatGPT login verified for '{}'",
                                target.home.display()
                            ),
                            hint: None,
                        });
                    } else {
                        *has_error = true;
                        checks.push(DoctorCheck {
                            name: check_name,
                            status: "error",
                            detail: format!(
                                "Codex ChatGPT login is missing or expired in '{}' (exit {})",
                                target.home.display(),
                                out.status
                            ),
                            hint: Some(format!(
                                "run `CODEX_HOME='{}' codex login`",
                                target.home.display()
                            )),
                        });
                    }
                }
                Err(err) => {
                    *has_error = true;
                    checks.push(DoctorCheck {
                        name: check_name,
                        status: "error",
                        detail: format!("Codex auth status probe failed: {err}"),
                        hint: Some(format!(
                            "verify '{}' and run `CODEX_HOME='{}' codex login status`",
                            target.executable.display(),
                            target.home.display()
                        )),
                    });
                }
            }
        }
        CLAUDE_SUBSCRIPTION_BACKEND => {
            let mut cmd = Command::new(target.executable);
            cmd.env("CLAUDE_CONFIG_DIR", target.home)
                .args(["auth", "status", "--json"]);
            match run_supervised_captured_bounded_until(
                &mut cmd,
                None,
                deadline,
                ExitPolicy::KillProcessGroup,
                None,
                AUTH_PROBE_MAX_BYTES,
            )
            .into_result()
            {
                Ok(out) => {
                    let logged_in = out.status.success()
                        && serde_json::from_slice::<Value>(&out.stdout)
                            .ok()
                            .and_then(|v| v.get("loggedIn").and_then(Value::as_bool))
                            == Some(true);
                    if logged_in {
                        checks.push(DoctorCheck {
                            name: check_name,
                            status: "ok",
                            detail: format!(
                                "Claude subscription login verified for '{}'",
                                target.home.display()
                            ),
                            hint: None,
                        });
                    } else {
                        *has_error = true;
                        checks.push(DoctorCheck {
                            name: check_name,
                            status: "error",
                            detail: format!(
                                "Claude subscription login is missing or expired in '{}' (exit {})",
                                target.home.display(),
                                out.status
                            ),
                            hint: Some(format!(
                                "run `CLAUDE_CONFIG_DIR='{}' claude auth login`",
                                target.home.display()
                            )),
                        });
                    }
                }
                Err(err) => {
                    *has_error = true;
                    checks.push(DoctorCheck {
                        name: check_name,
                        status: "error",
                        detail: format!("Claude auth status probe failed: {err}"),
                        hint: Some(format!(
                            "verify '{}' and run `CLAUDE_CONFIG_DIR='{}' claude auth status --json`",
                            target.executable.display(),
                            target.home.display()
                        )),
                    });
                }
            }
        }
        ANTIGRAVITY_BACKEND => {
            let mut cmd = Command::new(target.executable);
            cmd.arg("--help");
            match run_supervised_captured_bounded_until(
                &mut cmd,
                None,
                deadline,
                ExitPolicy::KillProcessGroup,
                None,
                AUTH_PROBE_MAX_BYTES,
            )
            .into_result()
            {
                Ok(out) if out.status.success() => {
                    let help_text = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    let required = ["--sandbox", "--settings", "--disable-slash-commands"];
                    let missing_flags: Vec<&str> = required
                        .into_iter()
                        .filter(|flag| !help_text.contains(flag))
                        .collect();
                    if !missing_flags.is_empty() {
                        *has_error = true;
                        checks.push(DoctorCheck {
                            name: check_name,
                            status: "error",
                            detail: format!(
                                "Antigravity CLI '{}' is missing required isolation flag(s): {}",
                                target.executable.display(),
                                missing_flags.join(", ")
                            ),
                            hint: Some("upgrade `agy` with `agy update` and re-enroll".into()),
                        });
                        return;
                    }
                    let has_marker = [
                        "installation_id",
                        "jetski_state.pbtxt",
                        "conversation_summaries.db",
                        "config",
                    ]
                    .iter()
                    .any(|marker| target.home.join(marker).exists());
                    if has_marker {
                        checks.push(DoctorCheck {
                            name: check_name,
                            status: "ok",
                            detail: format!(
                                "Antigravity CLI flags and auth state markers verified in '{}'",
                                target.home.display()
                            ),
                            hint: None,
                        });
                    } else {
                        *has_warn = true;
                        checks.push(DoctorCheck {
                            name: check_name,
                            status: "warn",
                            detail: format!(
                                "Antigravity CLI verified, but no auth markers found in '{}'",
                                target.home.display()
                            ),
                            hint: Some(format!(
                                "sign in with `agy acp --login --gemini-dir '{}' --app-data-dir .`",
                                target.home.display()
                            )),
                        });
                    }
                }
                Ok(out) => {
                    *has_error = true;
                    checks.push(DoctorCheck {
                        name: check_name,
                        status: "error",
                        detail: format!(
                            "Antigravity CLI '{}' --help failed with status {}",
                            target.executable.display(),
                            out.status
                        ),
                        hint: Some("verify your `agy` installation and re-enroll".into()),
                    });
                }
                Err(err) => {
                    *has_error = true;
                    checks.push(DoctorCheck {
                        name: check_name,
                        status: "error",
                        detail: format!("Antigravity CLI probe failed: {err}"),
                        hint: Some("verify your `agy` installation and re-enroll".into()),
                    });
                }
            }
        }
        _ => {}
    }
}

fn check_workflow_dry_run(
    workflow_path: &Path,
    env_override: Option<&Path>,
    host: Option<&host::Host>,
    user_profiles: &[ProviderProfile],
    checks: &mut Vec<DoctorCheck>,
    has_error: &mut bool,
    has_warn: &mut bool,
) {
    let loaded = match package::load(workflow_path, LockMode::Check) {
        Ok(loaded) => loaded,
        Err(err) => {
            *has_error = true;
            checks.push(DoctorCheck {
                name: "workflow.compile".into(),
                status: "error",
                detail: format!("failed loading '{}': {err}", workflow_path.display()),
                hint: Some(format!(
                    "run `af lang pkg lock '{}'` and `af lang check '{}'`",
                    workflow_path.display(),
                    workflow_path.display()
                )),
            });
            return;
        }
    };
    let source_label = workflow_path.to_string_lossy();
    let compiled = match loaded.compile(&source_label, None) {
        Ok(compiled) => compiled,
        Err(diagnostics) => {
            *has_error = true;
            checks.push(DoctorCheck {
                name: "workflow.compile".into(),
                status: "error",
                detail: format!(
                    "workflow '{}' failed compilation ({} diagnostic(s))",
                    workflow_path.display(),
                    diagnostics.diagnostics.len()
                ),
                hint: Some(format!("run `af lang check '{}'`", workflow_path.display())),
            });
            return;
        }
    };
    checks.push(DoctorCheck {
        name: "workflow.compile".into(),
        status: "ok",
        detail: format!(
            "workflow '{}' compiled cleanly ({})",
            compiled.ir.workflow_id, compiled.ir.ir_digest
        ),
        hint: None,
    });

    // Check static implementer input & mount keys across all built-in implementer calls.
    let contexts: BTreeMap<&str, &afl_ir::Opcode> = compiled
        .ir
        .opcodes
        .iter()
        .filter(|op| op.op == "context")
        .map(|op| (op.path.as_str(), op))
        .collect();
    let mut impl_issues = 0usize;
    for op in &compiled.ir.opcodes {
        if op.op != "call" || op.operands["operation"] != "@std/agent@1.run@1" {
            continue;
        }
        if op.operands["read_only"] == false
            && op.operands["tools"]
                .as_array()
                .is_some_and(|tools| implementer::selects_tools(tools))
            && implementer::patch_result(&op.operands["result_type"])
        {
            let ctx_op = op.operands["args"]
                .get("context")
                .and_then(|v| v["expression"]["ref"].as_str())
                .and_then(|path| contexts.get(path).copied());
            if let Some(detail) = implementer::diagnose_static_input(
                &op.operands["args"],
                ctx_op.map(|c| &c.operands),
            ) {
                impl_issues += 1;
                *has_error = true;
                checks.push(DoctorCheck {
                    name: format!("workflow.implementer.{}", op.path),
                    status: "error",
                    detail: format!("[E_IMPLEMENTER_INPUT_SCHEMA] `{}`: {detail}", op.path),
                    hint: Some(
                        "pass exact keys [base_sha, base_tree_ref, prior_sha, round] in `input` and move extra notes into `context.include`"
                            .into(),
                    ),
                });
            }
        }
    }
    if impl_issues == 0 {
        checks.push(DoctorCheck {
            name: "workflow.implementer".into(),
            status: "ok",
            detail: "no static implementer input or mount schema mismatches found".into(),
            hint: None,
        });
    }

    // Resolve afl.env.toml (explicit --env or sibling afl.env.toml).
    let env_path = env_override.map(Path::to_path_buf).or_else(|| {
        let sibling = workflow_path.parent()?.join("afl.env.toml");
        sibling.is_file().then_some(sibling)
    });
    let env = match env_path {
        Some(path) => match fs::read_to_string(&path)
            .map_err(|err| format!("cannot read '{}': {err}", path.display()))
            .and_then(|raw| config::parse_environment(&raw))
        {
            Ok(env) => Some(env),
            Err(err) => {
                *has_error = true;
                checks.push(DoctorCheck {
                    name: "workflow.env".into(),
                    status: "error",
                    detail: err,
                    hint: Some(format!("fix '{}' or pass `--env <path>`", path.display())),
                });
                return;
            }
        },
        None => {
            *has_warn = true;
            checks.push(DoctorCheck {
                name: "workflow.env".into(),
                status: "warn",
                detail: "no `afl.env.toml` found; skipped provider admission bounds dry-run".into(),
                hint: Some(
                    "pass `--env <afl.env.toml>` to check provider timeout and attempt bounds"
                        .into(),
                ),
            });
            None
        }
    };

    let mut referenced_providers = BTreeSet::new();
    for op in &compiled.ir.opcodes {
        if op.op == "call"
            && op.operands["operation"] == "@std/agent@1.run@1"
            && let Some(alias) = provider::alias(&op.operands["args"]["provider"])
        {
            referenced_providers.insert(alias.to_owned());
        }
    }

    let mut min_request_bytes: Option<usize> = None;
    if let Some(env) = &env {
        for alias in &referenced_providers {
            let Some(env_provider) = env.provider(alias) else {
                *has_error = true;
                checks.push(DoctorCheck {
                    name: format!("workflow.provider.{alias}"),
                    status: "error",
                    detail: format!(
                        "provider `{alias}` referenced by workflow is absent from `afl.env.toml`"
                    ),
                    hint: Some(format!("declare `[providers.{alias}]` in `afl.env.toml`")),
                });
                continue;
            };
            let Some(route) = resolve_workflow_route(alias, env_provider, host, user_profiles)
            else {
                if matches!(
                    env_provider.backend.as_str(),
                    CODEX_SUBSCRIPTION_BACKEND | ANTIGRAVITY_BACKEND | CLAUDE_SUBSCRIPTION_BACKEND
                ) {
                    *has_error = true;
                    checks.push(DoctorCheck {
                        name: format!("workflow.provider.{alias}"),
                        status: "error",
                        detail: format!(
                            "provider `{alias}` (`{}`) has no admitted route in host admission or enrolled provider profiles",
                            env_provider.backend
                        ),
                        hint: Some(format!(
                            "enroll with `af worker enroll-provider {}` or configure it in `/etc/af/host-admission.toml`",
                            env_provider.backend
                        )),
                    });
                }
                continue;
            };

            if let Some(limit) = route.max_request_bytes {
                min_request_bytes = Some(min_request_bytes.map_or(limit, |cur| cur.min(limit)));
            }

            match codex_subscription::bounded_subscription_attempts(
                &compiled.ir.opcodes,
                alias,
                route.label,
                route.max_attempt_ms,
                route.is_implementer,
            ) {
                Ok(count) if (1..=route.max_attempts).contains(&count) => {
                    checks.push(DoctorCheck {
                        name: format!("workflow.provider.{alias}.bounds"),
                        status: "ok",
                        detail: format!(
                            "provider `{alias}` satisfies admission bounds ({count}/{} attempts, max_attempt_ms={})",
                            route.max_attempts, route.max_attempt_ms
                        ),
                        hint: None,
                    });
                }
                Ok(count) => {
                    *has_error = true;
                    checks.push(DoctorCheck {
                        name: format!("workflow.provider.{alias}.bounds"),
                        status: "error",
                        detail: format!(
                            "provider `{alias}` requires {count} bounded attempt(s), exceeding admitted `max_attempts={}`",
                            route.max_attempts
                        ),
                        hint: Some(format!(
                            "raise `max_attempts` >= {count} in host admission / provider profile or tighten loop bounds"
                        )),
                    });
                }
                Err(err) => {
                    *has_error = true;
                    checks.push(DoctorCheck {
                        name: format!("workflow.provider.{alias}.bounds"),
                        status: "error",
                        detail: err.message,
                        hint: Some(
                            "align workflow step timing/tools with the admitted provider profile or host admission"
                                .into(),
                        ),
                    });
                }
            }

            if route.backend == CODEX_SUBSCRIPTION_BACKEND {
                let uses_filesystem = compiled.ir.opcodes.iter().any(|op| {
                    if op.op != "call"
                        || op.operands["operation"] != "@std/agent@1.run@1"
                        || provider::alias(&op.operands["args"]["provider"]) != Some(alias.as_str())
                    {
                        return false;
                    }
                    if op
                        .operands
                        .get("filesystem_access")
                        .is_some_and(|v| !v.is_null())
                    {
                        return true;
                    }
                    op.operands["args"]
                        .get("context")
                        .and_then(|v| v["expression"]["ref"].as_str())
                        .and_then(|path| contexts.get(path))
                        .is_some_and(|ctx| {
                            ctx.operands.get("filesystem").is_some_and(|v| !v.is_null())
                        })
                });
                if uses_filesystem {
                    check_codex_helper(
                        &format!("workflow.provider.{alias}.code_mode_host"),
                        &route.executable,
                        route.code_mode_host_digest.as_deref(),
                        route.require_root,
                        true,
                        checks,
                        has_error,
                        has_warn,
                    );
                }
            }
        }
    }

    // Check admitted local_repository changed_paths existence and aggregate size vs max_request_bytes.
    if let Some(exec) = host.and_then(|h| h.execution.as_ref()) {
        let request_limit = min_request_bytes.unwrap_or(DEFAULT_MAX_REQUEST_BYTES);
        for (slug, repo_cfg) in exec.local_repositories() {
            let changed = repo_cfg.changed_paths();
            if changed.is_empty() {
                continue;
            }
            let check_name = format!("workflow.repository.{slug}.changed_paths");
            let mut missing = Vec::new();
            let mut total_bytes = 0u64;
            for rel in changed {
                let full = repo_cfg.repository().join(rel);
                match fs::metadata(&full) {
                    Ok(meta) if meta.is_file() => {
                        total_bytes = total_bytes.saturating_add(meta.len());
                    }
                    _ => missing.push(rel.as_str()),
                }
            }
            if !missing.is_empty() {
                *has_error = true;
                checks.push(DoctorCheck {
                    name: check_name,
                    status: "error",
                    detail: format!(
                        "admitted `changed_paths` for `{slug}` references {} missing/non-file path(s): {}",
                        missing.len(),
                        missing.join(", ")
                    ),
                    hint: Some(
                        "update `changed_paths` in host admission / repositories.d to existing repository-relative files"
                            .into(),
                    ),
                });
            } else if total_bytes > request_limit as u64 {
                *has_error = true;
                checks.push(DoctorCheck {
                    name: check_name,
                    status: "error",
                    detail: format!(
                        "admitted `changed_paths` for `{slug}` ({} file(s), {total_bytes} bytes) exceeds effective `max_request_bytes={request_limit}`",
                        changed.len()
                    ),
                    hint: Some(format!(
                        "narrow `changed_paths` or raise `max_request_bytes` above {total_bytes} bytes"
                    )),
                });
            } else if total_bytes.saturating_mul(10) >= (request_limit as u64).saturating_mul(8) {
                *has_warn = true;
                checks.push(DoctorCheck {
                    name: check_name,
                    status: "warn",
                    detail: format!(
                        "admitted `changed_paths` for `{slug}` ({} file(s), {total_bytes} bytes) is close to effective `max_request_bytes={request_limit}`",
                        changed.len()
                    ),
                    hint: Some(
                        "consider narrowing `changed_paths` or raising `max_request_bytes` for headroom"
                            .into(),
                    ),
                });
            } else {
                checks.push(DoctorCheck {
                    name: check_name,
                    status: "ok",
                    detail: format!(
                        "admitted `changed_paths` for `{slug}` ({} file(s), {total_bytes}/{request_limit} bytes) verified",
                        changed.len()
                    ),
                    hint: None,
                });
            }
        }
    }
}

fn resolve_workflow_route(
    alias: &str,
    env_provider: &config::Provider,
    host: Option<&host::Host>,
    user_profiles: &[ProviderProfile],
) -> Option<ResolvedWorkflowRoute> {
    match env_provider.backend.as_str() {
        CODEX_SUBSCRIPTION_BACKEND => {
            if let Some(cfg) = host
                .and_then(|h| h.execution.as_ref())
                .and_then(|e| e.codex_subscription_explicit(alias))
            {
                return Some(ResolvedWorkflowRoute {
                    backend: CODEX_SUBSCRIPTION_BACKEND.into(),
                    label: "AFL Codex subscription",
                    executable: cfg.executable.clone(),
                    code_mode_host_digest: cfg.code_mode_host_digest.clone(),
                    max_attempts: cfg.max_attempts,
                    max_attempt_ms: cfg.max_attempt_ms,
                    max_request_bytes: cfg.max_request_bytes,
                    is_implementer: cfg.codex_implementer.is_some(),
                    require_root: true,
                });
            }
            if let Some(p) = host
                .into_iter()
                .flat_map(|h| h.system_profiles.iter())
                .chain(user_profiles.iter())
                .find(|p| p.matches(alias, env_provider))
            {
                return Some(ResolvedWorkflowRoute {
                    backend: CODEX_SUBSCRIPTION_BACKEND.into(),
                    label: "AFL Codex subscription",
                    executable: p.executable.clone(),
                    code_mode_host_digest: p.code_mode_host_digest.clone(),
                    max_attempts: p.max_attempts,
                    max_attempt_ms: p.max_attempt_ms,
                    max_request_bytes: p.max_request_bytes,
                    is_implementer: false,
                    require_root: !p.user_local,
                });
            }
            None
        }
        ANTIGRAVITY_BACKEND => {
            if let Some(cfg) = host
                .and_then(|h| h.execution.as_ref())
                .and_then(|e| e.antigravity_explicit(alias))
            {
                return Some(ResolvedWorkflowRoute {
                    backend: ANTIGRAVITY_BACKEND.into(),
                    label: "AFL Antigravity",
                    executable: cfg.executable.clone(),
                    code_mode_host_digest: None,
                    max_attempts: cfg.max_attempts,
                    max_attempt_ms: cfg.max_attempt_ms,
                    max_request_bytes: cfg.max_request_bytes,
                    is_implementer: cfg.implementer.is_some(),
                    require_root: true,
                });
            }
            if let Some(p) = host
                .into_iter()
                .flat_map(|h| h.system_profiles.iter())
                .chain(user_profiles.iter())
                .find(|p| p.matches(alias, env_provider))
            {
                return Some(ResolvedWorkflowRoute {
                    backend: ANTIGRAVITY_BACKEND.into(),
                    label: "AFL Antigravity",
                    executable: p.executable.clone(),
                    code_mode_host_digest: None,
                    max_attempts: p.max_attempts,
                    max_attempt_ms: p.max_attempt_ms,
                    max_request_bytes: p.max_request_bytes,
                    is_implementer: false,
                    require_root: !p.user_local,
                });
            }
            None
        }
        CLAUDE_SUBSCRIPTION_BACKEND => {
            if let Some(cfg) = host
                .and_then(|h| h.execution.as_ref())
                .and_then(|e| e.claude_subscription_explicit(alias))
            {
                return Some(ResolvedWorkflowRoute {
                    backend: CLAUDE_SUBSCRIPTION_BACKEND.into(),
                    label: "AFL Claude subscription",
                    executable: cfg.executable.clone(),
                    code_mode_host_digest: None,
                    max_attempts: cfg.max_attempts,
                    max_attempt_ms: cfg.max_attempt_ms,
                    max_request_bytes: cfg.max_request_bytes,
                    is_implementer: cfg.implementer.is_some(),
                    require_root: true,
                });
            }
            if let Some(p) = host
                .into_iter()
                .flat_map(|h| h.system_profiles.iter())
                .chain(user_profiles.iter())
                .find(|p| p.matches(alias, env_provider))
            {
                return Some(ResolvedWorkflowRoute {
                    backend: CLAUDE_SUBSCRIPTION_BACKEND.into(),
                    label: "AFL Claude subscription",
                    executable: p.executable.clone(),
                    code_mode_host_digest: None,
                    max_attempts: p.max_attempts,
                    max_attempt_ms: p.max_attempt_ms,
                    max_request_bytes: p.max_request_bytes,
                    is_implementer: false,
                    require_root: !p.user_local,
                });
            }
            None
        }
        _ => None,
    }
}
