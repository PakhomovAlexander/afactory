use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=src/storage/vfs.c");
    if !matches!(
        env::var("CARGO_CFG_TARGET_OS").as_deref(),
        Ok("linux" | "macos")
    ) {
        return;
    }

    let sqlite = PathBuf::from(env::var_os("DEP_SQLITE3_INCLUDE").expect("bundled SQLite headers"));
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo build output"));
    let amalgamation = sqlite.join("sqlite3.c");
    println!("cargo:rerun-if-changed={}", amalgamation.display());
    // SQLite exposes its VFS file but has no Unix descriptor file control.
    // Check the pinned backend's layout before using its descriptor offset.
    let source = fs::read_to_string(amalgamation).expect("bundled SQLite amalgamation");
    for nofollow in [
        "openFlags |= (O_LARGEFILE|O_BINARY|O_NOFOLLOW);",
        "robust_open(zShm, O_RDWR|O_CREAT|O_NOFOLLOW,",
        "robust_open(zShm, O_RDONLY|O_NOFOLLOW,",
    ] {
        assert!(
            source.contains(nofollow),
            "recheck Unix SQLite no-follow opens"
        );
    }
    let prefix = source
        .split_once("struct unixFile {\n")
        .and_then(|(_, fields)| fields.split_once("  unsigned char eFileLock;"))
        .map(|(fields, _)| fields)
        .expect("Unix SQLite file layout");
    let fields: Vec<_> = prefix
        .lines()
        .map(|line| line.split("/*").next().unwrap().trim())
        .collect();
    assert_eq!(
        fields,
        [
            "sqlite3_io_methods const *pMethod;",
            "sqlite3_vfs *pVfs;",
            "unixInodeInfo *pInode;",
            "int h;",
        ],
        "recheck the AFL VFS descriptor access against the bundled SQLite backend"
    );
    fs::write(
        out.join("afl_unix_file.h"),
        format!("typedef struct unixInodeInfo unixInodeInfo;\ntypedef struct {{\n{prefix}}} afl_unix_file;\n"),
    )
    .expect("write AFL VFS descriptor layout");

    cc::Build::new()
        .include(sqlite)
        .include(out)
        .file("src/storage/vfs.c")
        .link_lib_modifier("+whole-archive")
        .compile("afl_store_vfs");
}
