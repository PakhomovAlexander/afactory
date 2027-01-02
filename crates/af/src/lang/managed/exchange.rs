//! The two services have different private identities. Only their exchange
//! trees share a group. Neither service can write the other service's tree.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Directory {
    owner: u32,
    group: u32,
    mode: u32,
}

impl Directory {
    pub(super) fn read(path: &Path, owner: u32) -> Result<Self> {
        let meta = fs::symlink_metadata(path).map_err(|_| UNAVAILABLE)?;
        let mode = meta.mode() & 0o7777;
        if !meta.is_dir() || meta.uid() != owner || !matches!(mode, 0o750 | 0o2750) {
            return Err(UNAVAILABLE);
        }
        Ok(Self {
            owner,
            group: meta.gid(),
            mode,
        })
    }

    fn check_writer(self, uid: u32, egid: u32, bsd_groups: bool) -> Result<()> {
        // macOS inherits the parent's group. Linux normally assigns the
        // effective group unless the parent directory is setgid.
        if self.owner != uid || (!bsd_groups && self.mode != 0o2750 && egid != self.group) {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }

    pub(super) fn check_record(self, meta: &fs::Metadata, mode: u32) -> Result<()> {
        if !meta.is_file()
            || meta.uid() != self.owner
            || meta.gid() != self.group
            || meta.nlink() != 1
            || meta.mode() & 0o7777 != mode
        {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Exchange {
    records: Directory,
    issued: Directory,
}

impl Exchange {
    fn new(records: Directory, issued: Directory) -> Result<Self> {
        if records.group != issued.group {
            return Err(UNAVAILABLE);
        }
        Ok(Self { records, issued })
    }
}

pub(super) enum Writer {
    Runner,
    Issuer,
}

impl Access {
    pub(super) fn exchange(&self) -> Result<Exchange> {
        let records = Directory::read(&self.root.join("records"), self.runner_uid)?;
        let issued = Directory::read(&self.root.join("issued"), self.issuer_uid)?;
        let private_group = records.group != 0;
        #[cfg(test)]
        let private_group = private_group
            || (self.runner_uid == self.issuer_uid
                && std::env::var_os("AF_TEST_EXECUTION_ROOT").is_some()
                && self.root == control());
        if !private_group {
            return Err(UNAVAILABLE);
        }
        Exchange::new(records, issued)
    }

    pub(super) fn preflight_exchange(&self, writer: Writer) -> Result<Exchange> {
        let exchange = self.exchange()?;
        let (own, peer) = match writer {
            Writer::Runner => (exchange.records, "issued"),
            Writer::Issuer => (exchange.issued, "records"),
        };
        own.check_writer(
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
            cfg!(target_os = "macos"),
        )?;
        // Opening the peer's "." tests actual search and read privileges
        // (including supplementary groups) with the service's credentials.
        sync_directory(&self.root.join(peer).join("."))?;
        // Check actual inheritance and creation on each volume before
        // consuming a grant. These empty probes carry no job data.
        match writer {
            Writer::Runner => {
                let probe =
                    tempfile::tempdir_in(self.root.join("records")).map_err(|_| UNAVAILABLE)?;
                prepare_job_directory(probe.path(), self.runner_uid)?;
                stage_record(probe.path(), &[])?
                    .close()
                    .map_err(|_| UNAVAILABLE)?;
                probe.close().map_err(|_| UNAVAILABLE)?;
            }
            Writer::Issuer => {
                stage_record(&self.root.join("issued"), &[])?
                    .close()
                    .map_err(|_| UNAVAILABLE)?;
            }
        }
        Ok(exchange)
    }
}

pub(super) fn check_directory(path: &Path, owner: u32) -> Result<()> {
    let parent = Directory::read(path.parent().ok_or(UNAVAILABLE)?, owner)?;
    if Directory::read(path, owner)? != parent {
        return Err(UNAVAILABLE);
    }
    Ok(())
}

pub(super) fn prepare_job_directory(path: &Path, owner: u32) -> Result<()> {
    let parent = Directory::read(path.parent().ok_or(UNAVAILABLE)?, owner)?;
    // Restore the group read/search bits after umask, preserving setgid so
    // the claim, result, manifest and rejection marker inherit the same GID.
    fs::set_permissions(path, fs::Permissions::from_mode(parent.mode)).map_err(|_| UNAVAILABLE)?;
    check_directory(path, owner)
}

#[test]
fn supplementary_group_requires_inheritance_for_each_distinct_writer() {
    // Both writers can traverse the peer parent via supplementary group 700.
    // Neither writer has that group as its effective group.
    let records = Directory {
        owner: 41,
        group: 700,
        mode: 0o750,
    };
    let issued = Directory {
        owner: 42,
        group: 700,
        mode: 0o750,
    };
    assert_eq!(
        Exchange::new(
            records,
            Directory {
                group: 701,
                ..issued
            }
        ),
        Err(UNAVAILABLE)
    );
    let exchange = Exchange::new(records, issued).unwrap();
    for (parent, uid, egid) in [(exchange.records, 41, 401), (exchange.issued, 42, 402)] {
        assert_eq!(parent.check_writer(uid, egid, false), Err(UNAVAILABLE));
        assert_eq!(parent.check_writer(uid, 700, false), Ok(()));
        assert_eq!(parent.check_writer(uid, egid, true), Ok(()));
        let setgid = Directory {
            mode: 0o2750,
            ..parent
        };
        assert_eq!(setgid.check_writer(uid, egid, false), Ok(()));
        assert_eq!(setgid.check_writer(uid, egid, true), Ok(()));
        assert_eq!(setgid.check_writer(uid + 1, egid, true), Err(UNAVAILABLE));
    }
}

#[test]
fn exchange_rejects_a_record_with_an_unexpected_group() {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o750)).unwrap();
    let file = stage_record(root.path(), b"").unwrap();
    let meta = file.as_file().metadata().unwrap();
    let mut directory = Directory::read(root.path(), meta.uid()).unwrap();
    assert_eq!(directory.check_record(&meta, 0o640), Ok(()));
    directory.group = meta.gid().wrapping_add(1);
    assert_eq!(directory.check_record(&meta, 0o640), Err(UNAVAILABLE));
}
