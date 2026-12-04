fn main() {
    println!("cargo:rerun-if-changed=src/storage/linux_vfs.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    let sqlite_headers = std::env::var_os("DEP_SQLITE3_INCLUDE").expect("bundled SQLite headers");
    cc::Build::new()
        .include(sqlite_headers)
        .file("src/storage/linux_vfs.c")
        // The archive registers the VFS through an ELF constructor.
        .link_lib_modifier("+whole-archive")
        .compile("afl_store_vfs");
}
