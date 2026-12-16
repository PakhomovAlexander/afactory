use rusqlite::Connection;
use sha2::{Digest, Sha256};

use super::Result;
use crate::cluster::OwnerFence;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request<'a> {
    pub device: nix::libc::dev_t,
    pub inode: nix::libc::ino_t,
    pub run_id: &'a str,
    pub fence: OwnerFence,
    #[serde(borrow)]
    pub action: Action<'a>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Action<'a> {
    Open {
        published: Option<&'a str>,
    },
    Stage {
        token: &'a str,
        base: i64,
        changes: std::borrow::Cow<'a, str>,
    },
    Project {
        token: &'a str,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
pub enum Reply {
    Committed(Option<i64>),
    Fence,
    Conflict,
    Failed(String),
}

pub fn identity(run_id: &str, epoch: i64, base: i64, changes: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"afl/cluster-journal@1\0");
    hash.update(run_id.as_bytes());
    hash.update(epoch.to_be_bytes());
    hash.update(base.to_be_bytes());
    hash.update(changes.as_bytes());
    af_contracts::hex::encode(&hash.finalize())
}

pub fn revision(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT revision FROM store_identity", [], |row| row.get(0))?)
}

pub(super) fn advance(conn: &Connection) -> Result<()> {
    conn.execute("UPDATE store_identity SET revision = revision + 1", [])?;
    Ok(())
}
