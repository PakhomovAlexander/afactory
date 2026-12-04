use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

const RECIPE: &str = "@af/review/quick_pr_check";
const SOURCE: &str = include_str!("../../../afl-lang/tests/fixtures/quickstart.afl");
const SIMULATION: &str = include_str!("quickstart/quick-pr-check.sim.json");

pub(super) fn directory(file: &Path) -> &Path {
    file.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(super) fn init(file: &Path, recipe: &str) -> Result<Vec<PathBuf>, String> {
    if recipe != RECIPE {
        return Err(format!("unknown AFL recipe `{recipe}`"));
    }
    if file.extension().and_then(|extension| extension.to_str()) != Some("afl") {
        return Err("quickstart destination must have an .afl extension".into());
    }
    let parent = directory(file);
    let mut suite = OsString::from(file.file_name().expect("validated filename"));
    suite.push(".sim.json");

    let lock = afl_ir::package::starter_lock(SOURCE).map_err(|error| error.to_string())?;
    let mut simulation: serde_json::Value =
        serde_json::from_str(SIMULATION).expect("embedded quickstart suite parses");
    simulation["scenario"] = serde_json::json!(
        file.file_name()
            .and_then(|name| name.to_str())
            .ok_or("quickstart filename must be UTF-8")?
    );
    let mut simulation = serde_json::to_vec_pretty(&simulation).expect("suite serializes");
    simulation.push(b'\n');
    let files = [
        (file.to_path_buf(), SOURCE.as_bytes()),
        (parent.join(suite), simulation.as_slice()),
        (
            parent.join("afl.env.example.toml"),
            include_bytes!("quickstart/afl.env.example.toml").as_slice(),
        ),
        (
            parent.join("afl-policy.example.toml"),
            include_bytes!("quickstart/afl-policy.example.toml").as_slice(),
        ),
        (
            parent.join("afl-trust.example.toml"),
            include_bytes!("quickstart/afl-trust.example.toml").as_slice(),
        ),
        (parent.join("afl.lock"), lock.as_slice()),
    ];
    for (path, _) in &files {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(format!("destination already exists: {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
        }
    }
    // Stage all bytes before publishing any file. Each publish independently
    // refuses concurrent conflicts and never overwrites an existing destination.
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    let staged = files
        .iter()
        .map(|(_, bytes)| stage(parent, bytes))
        .collect::<io::Result<Vec<_>>>()
        .map_err(|error| format!("cannot stage quickstart in {}: {error}", parent.display()))?;
    let mut created = Vec::new();
    for ((path, _), staged) in files.into_iter().zip(staged) {
        staged
            .persist_noclobber(&path)
            .map_err(|error| format!("cannot create {}: {}", path.display(), error.error))?;
        created.push(path);
    }
    Ok(created)
}

pub(super) fn write_lock(file: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let parent = directory(file);
    let lock = parent.join("afl.lock");
    stage(parent, bytes)?.persist(&lock)?;
    Ok(lock)
}

fn stage(parent: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    Ok(staged)
}
