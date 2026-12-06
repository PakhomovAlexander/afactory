//! Host-side egress for an exact, pre-authorized HTTPS read.
use crate::{Error, protocol::PermitResult};
use af_process::{ExitPolicy, run_supervised_captured_bounded_until};
use std::net::IpAddr;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

const MAX_REMOTE_BYTES: usize = 64 * 1024;

/// A host-issued permit. The caller fixes the operation, resource, and exact GET route at
/// admission. Untrusted agents receive only a disposable handle and supply no URL or headers.
pub struct ReadPermit {
    operation: String,
    resource: String,
    host: String,
    pinned_ip: IpAddr,
    path: String,
    #[cfg(test)]
    loopback_port: Option<u16>,
}

impl ReadPermit {
    pub fn https_get(
        operation: String,
        resource: String,
        host: String,
        pinned_ip: IpAddr,
        path: String,
    ) -> Result<Self, Error> {
        if operation.is_empty() || resource.is_empty() || !valid_https_route(&host, &path) {
            return Err(Error::InvalidDeclaration);
        }
        Ok(Self {
            operation,
            resource,
            host,
            pinned_ip,
            path,
            #[cfg(test)]
            loopback_port: None,
        })
    }

    pub(crate) fn matches(&self, operation: &str, resource: Option<&str>) -> bool {
        self.operation == operation && Some(self.resource.as_str()) == resource
    }

    pub(crate) fn consume(self, deadline: Instant, cancellation: &AtomicBool) -> PermitResult {
        #[cfg(test)]
        let (scheme, port) = self
            .loopback_port
            .map_or(("https", 443), |port| ("http", port));
        #[cfg(not(test))]
        let (scheme, port) = ("https", 443);
        let ip = match self.pinned_ip {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };

        let mut command = Command::new("/usr/bin/curl");
        command.env_clear().current_dir("/").args([
            "--disable",
            "--silent",
            "--noproxy",
            "*",
            "--proto",
            scheme,
            "--request",
            "GET",
            "--path-as-is",
            "--resolve",
            &format!("{}:{port}:{ip}", self.host),
            "--max-filesize",
            &MAX_REMOTE_BYTES.to_string(),
            "--write-out",
            "\n%{http_code}",
            "--",
            &format!("{scheme}://{}:{port}{}", self.host, self.path),
        ]);
        let output = run_supervised_captured_bounded_until(
            &mut command,
            None,
            deadline,
            ExitPolicy::KillProcessGroup,
            Some(cancellation),
            MAX_REMOTE_BYTES + 4,
        );
        // Remote failure details are deliberately withheld. Never reflect a response body or
        // curl diagnostic from a failed request across the credential boundary.
        if !output.status.is_ok_and(|status| status.success()) || output.truncation.stdout.is_some()
        {
            return PermitResult::Failed;
        }
        let Ok(text) = String::from_utf8(output.stdout) else {
            return PermitResult::Failed;
        };
        match text.rsplit_once('\n') {
            Some((body, status))
                if status.starts_with('2')
                    && status.len() == 3
                    && body.len() <= MAX_REMOTE_BYTES
                    && !af_redact::carries_auth_material(body.as_bytes())
                    && !body.lines().any(af_redact::looks_like_credential) =>
            {
                PermitResult::Ok(body.into())
            }
            _ => PermitResult::Failed,
        }
    }

    #[cfg(test)]
    pub(crate) fn loopback(port: u16) -> Self {
        let mut permit = Self::https_get(
            "fixture.read@1".into(),
            "fixture".into(),
            "fixture.invalid".into(),
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "/fixture".into(),
        )
        .unwrap();
        permit.loopback_port = Some(port);
        permit
    }
}

pub(crate) fn valid_https_route(host: &str, path: &str) -> bool {
    let valid_host = host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
        && host.bytes().any(|byte| byte.is_ascii_lowercase());
    let valid_path = path.len() <= 2048
        && path.strip_prefix('/').is_some_and(|suffix| {
            suffix.split('/').all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
            })
        });
    valid_host && valid_path
}
