// Shared fixture for tests that use an actual Etcd v3 HTTP gateway.
use std::{
    io,
    net::TcpListener,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use afl_engine::cluster::{HttpEtcdConfig, HttpEtcdV3Backend};

pub struct EtcdProcess {
    pub endpoint: String,
    child: Child,
    _directory: tempfile::TempDir,
}

impl EtcdProcess {
    pub fn start() -> Option<Self> {
        let explicit = std::env::var_os("AF_TEST_ETCD_BIN");
        let program = explicit.clone().unwrap_or_else(|| "etcd".into());
        match Command::new(&program).arg("--version").output() {
            Err(error) if error.kind() == io::ErrorKind::NotFound && explicit.is_none() => {
                eprintln!("real Etcd fixture requires etcd on PATH or AF_TEST_ETCD_BIN");
                return None;
            }
            result => assert!(result.expect("run etcd --version").status.success()),
        }
        let client = TcpListener::bind("127.0.0.1:0").expect("reserve Etcd fixture client address");
        let peer = TcpListener::bind("127.0.0.1:0").expect("reserve Etcd fixture peer address");
        let endpoint = format!("http://{}", client.local_addr().unwrap());
        let peer_url = format!("http://{}", peer.local_addr().unwrap());
        let directory = tempfile::tempdir().unwrap();
        drop((client, peer));
        let child = Command::new(program)
            .args(["--name", "afl-fixture", "--data-dir"])
            .arg(directory.path())
            .args([
                "--listen-client-urls",
                &endpoint,
                "--advertise-client-urls",
                &endpoint,
                "--listen-peer-urls",
                &peer_url,
                "--initial-advertise-peer-urls",
                &peer_url,
                "--initial-cluster",
                &format!("afl-fixture={peer_url}"),
                "--max-txn-ops",
                "128",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("launch Etcd fixture");
        let mut process = Self {
            endpoint,
            child,
            _directory: directory,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            assert!(
                process.child.try_wait().unwrap().is_none(),
                "Etcd fixture exited"
            );
            if HttpEtcdV3Backend::connect(
                vec![process.endpoint.clone()],
                HttpEtcdConfig {
                    connect_timeout: Duration::from_millis(100),
                    io_timeout: Duration::from_millis(300),
                    ..HttpEtcdConfig::default()
                },
            )
            .is_ok()
            {
                return Some(process);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("Etcd fixture did not become ready");
    }
}

impl Drop for EtcdProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
