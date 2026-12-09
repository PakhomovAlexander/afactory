//! Host `umask` readiness checks for Linux/Unix AF workers (#1350).
//!
//! Debian/Ubuntu non-login SSH sessions default to `umask 0002` (User Private Groups),
//! which makes `mkdir` / `fs::create_dir` produce group-writable `0775` directories that
//! AF's own privacy and executable-ancestor guards intentionally refuse.

/// Group-write (`0o020`) and other-write (`0o002`) bits must both be masked out.
pub(crate) const REQUIRED_UMASK_BITS: u32 = 0o022;

/// Parse the octal `Umask:` field from Linux `/proc/self/status` without mutating process state.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_status_umask(status: &str) -> Option<u32> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Umask:") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return u32::from_str_radix(trimmed, 8).ok();
            }
        }
    }
    None
}

/// Read the current process umask without leaving it modified.
pub(crate) fn current_umask() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status")
            && let Some(mask) = parse_proc_status_umask(&status)
        {
            return Some(mask);
        }
    }
    #[cfg(unix)]
    {
        use nix::sys::stat::{Mode, umask};
        use std::sync::Mutex;
        static LOCK: Mutex<()> = Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let current = umask(Mode::from_bits_truncate(0o077));
        let _ = umask(current);
        Some(current.bits() as u32)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Verify that `mask` strips both group-write and other-write bits (`0o022` / `0o077`).
pub(crate) fn validate_umask(mask: u32) -> Result<(), String> {
    if (mask & REQUIRED_UMASK_BITS) == REQUIRED_UMASK_BITS {
        return Ok(());
    }
    Err(format!(
        "worker host umask {mask:04o} permits group or other writes (required: mask out 0022, e.g. 0022 or 0077); \
         configure Linux worker PAM/login.defs with `pam_umask.so umask=0022 nousergroups` and `USERGROUPS_ENAB no`, \
         or set `UMask=0077` in the worker service unit"
    ))
}

/// Check the current process umask before advertising or executing Linux/Unix cluster worker tasks.
pub(crate) fn ensure_non_group_writable_umask() -> Result<(), String> {
    match current_umask() {
        Some(mask) => validate_umask(mask),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_non_group_writable_umasks() {
        for mask in [0o0022, 0o0027, 0o0077, 0o0066] {
            assert!(
                validate_umask(mask).is_ok(),
                "expected {mask:04o} to be accepted"
            );
        }
    }

    #[test]
    fn refuses_group_or_world_writable_umasks() {
        for mask in [0o0002, 0o0000, 0o0020, 0o0007] {
            let err = validate_umask(mask).expect_err("expected refusal");
            assert!(err.contains(&format!("{mask:04o}")), "{err}");
            assert!(err.contains("pam_umask.so"), "{err}");
            assert!(err.contains("UMask=0077"), "{err}");
        }
    }

    #[test]
    fn parses_linux_proc_self_status_umask() {
        let sample = "Name:\taf\nUmask:\t0022\nState:\tR (running)\n";
        assert_eq!(parse_proc_status_umask(sample), Some(0o0022));
        let group_writable = "Name:\taf\nUmask:\t0002\n";
        assert_eq!(parse_proc_status_umask(group_writable), Some(0o0002));
        assert_eq!(parse_proc_status_umask("Name:\taf\n"), None);
    }
}
