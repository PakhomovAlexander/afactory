fn main() {
    let source = "src/bin/issue_sync_ref_host/rollback_vfs.c";
    println!("cargo:rerun-if-changed={source}");
    let sqlite_include = std::env::var_os("DEP_SQLITE3_INCLUDE").expect("bundled SQLite headers");
    // Link the registration object directly so its initializer is retained.
    for object in cc::Build::new()
        .file(source)
        .include(sqlite_include)
        .compile_intermediates()
    {
        println!(
            "cargo:rustc-link-arg-bin=issue-sync-ref-host={}",
            object.display()
        );
    }
}
