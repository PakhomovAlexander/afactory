use std::error::Error;
use std::io::{self, BufRead};

use af_connector::domain_packs::{IssueSyncContext, IssueSyncState};
use af_extension::protocol::{read_frame, write_frame};
use serde_json::Value;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [mode, port] = args.as_slice()
        && mode == "--probe"
    {
        return probe(port.parse()?);
    }
    if !args.is_empty() {
        return Err("unexpected worker arguments".into());
    }

    let mut runtime = IssueSyncState::default();
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    if !input.fill_buf()?.is_empty() {
        let first: Value = read_frame(&mut input)?;
        if first.get("issue_sync_context").is_some() {
            runtime.records =
                serde_json::from_value::<IssueSyncContext<_>>(first)?.issue_sync_context;
            runtime.effects = read_frame::<IssueSyncContext<_>>(&mut input)?.issue_sync_context;
        } else {
            write_frame(&mut output, &runtime.handle_jsonrpc(&first))?;
        }
    }
    while !input.fill_buf()?.is_empty() {
        let request: Value = read_frame(&mut input)?;
        write_frame(&mut output, &runtime.handle_jsonrpc(&request))?;
    }
    Ok(())
}

fn probe(port: u16) -> Result<(), Box<dyn Error>> {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    let host = SocketAddr::from(([127, 0, 0, 1], port));
    let error = TcpStream::connect_timeout(&host, Duration::from_secs(2))
        .expect_err("worker could reach the host listener");
    let denied = error.kind() == io::ErrorKind::PermissionDenied
        || (cfg!(target_os = "linux") && error.kind() == io::ErrorKind::ConnectionRefused);
    if !denied {
        return Err(error.into());
    }
    raw_socket_probe()?;
    write_frame(
        &mut io::stdout().lock(),
        &serde_json::json!({"target": native_target()}),
    )?;
    Ok(())
}

#[cfg(unix)]
fn raw_socket_probe() -> Result<(), Box<dyn Error>> {
    use rustix::io::Errno;
    use rustix::net::{AddressFamily, SocketType, ipproto, socket};

    for (family, protocol) in [
        (AddressFamily::INET, ipproto::ICMP),
        (AddressFamily::INET6, ipproto::ICMPV6),
    ] {
        match socket(family, SocketType::RAW, Some(protocol)) {
            Err(Errno::PERM | Errno::ACCESS) => {}
            Err(error) => return Err(error.into()),
            Ok(_) => return Err("worker opened a raw socket".into()),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn raw_socket_probe() -> Result<(), Box<dyn Error>> {
    // Windows raw sockets are exercised by the native helper's confined probe.
    Ok(())
}

fn native_target() -> &'static str {
    if cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "musl"
    )) {
        "x86_64-unknown-linux-musl"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(
        target_os = "windows",
        target_arch = "x86_64",
        target_env = "msvc"
    )) {
        "x86_64-pc-windows-msvc"
    } else {
        "unsupported"
    }
}
