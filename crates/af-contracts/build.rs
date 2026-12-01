use std::{collections::BTreeMap, env, fmt::Write, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=../../scripts/performance/perflab/af_wire_versions.tsv");
    let inventory = include_str!("../../scripts/performance/perflab/af_wire_versions.tsv");
    let mut declarations = String::new();
    let mut include_arms = String::new();
    let mut families = BTreeMap::<_, BTreeMap<_, _>>::new();
    for row in inventory.lines() {
        let [name, family, field, value] = row.split('\t').collect::<Vec<_>>()[..] else {
            panic!("Invalid schema version inventory row: {row:?}");
        };
        assert!(
            name.starts_with(|c: char| c.is_ascii_uppercase())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
            "Invalid Rust constant name: {name}"
        );
        assert!(
            !family.is_empty()
                && family
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "Invalid schema family: {family}"
        );
        assert!(
            families
                .entry(family)
                .or_default()
                .insert(field, value)
                .is_none(),
            "Duplicate {field} identity for {family}"
        );
        match field {
            "schema" | "artifact" => {
                writeln!(&mut declarations, "pub const {name}: &str = {value:?};").unwrap();
            }
            "version" => {
                let version: i64 = value.parse().expect("Registry version is an integer");
                writeln!(&mut declarations, "pub const {name}: i64 = {version};").unwrap();
            }
            "resource" => {}
            _ => panic!("Unknown wire identity field: {field}"),
        }
    }
    for (family, identities) in families {
        // When the CAS artifact and its payload have separate generations, the
        // payload generation names the schema resource (e.g. CompiledTask).
        let version = match (
            identities.get("schema"),
            identities.get("version"),
            identities.get("resource"),
            identities.get("artifact"),
        ) {
            (Some(schema), None, None, _) => schema.rsplit_once(['@', '/']).unwrap().1,
            (None, Some(version), None, None) | (None, None, Some(version), None) => version,
            (None, None, None, Some(artifact)) => artifact.rsplit_once('@').unwrap().1,
            _ => panic!("Ambiguous schema resource version for {family}"),
        };
        assert!(
            version
                .parse::<u32>()
                .is_ok_and(|number| number > 0 && number.to_string() == version),
            "Invalid schema resource version for {family}: {version}"
        );
        let name = family.replace('-', "_").to_ascii_uppercase();
        let file = format!("{family}-v{version}.json");
        writeln!(&mut declarations, "pub const {name}_FILE: &str = {file:?};").unwrap();
        writeln!(
            &mut declarations,
            "pub const {name}_RESOURCE_ID: &str = \"urn:af:schema:{family}:{version}\";"
        )
        .unwrap();
        let contents = format!(
            "include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../schemas/{file}\"))"
        );
        writeln!(&mut include_arms, "({family:?}) => {{ {contents} }};").unwrap();
        if let Some(schema) = identities.get("schema") {
            writeln!(
                &mut include_arms,
                "(document {family:?}) => {{ ({schema:?}, {file:?}, {contents}) }};"
            )
            .unwrap();
        }
    }
    // Keep schema files out of builds that only need wire identities.
    writeln!(
        &mut declarations,
        "/// Embed a current schema in a workspace crate, or its (ID, filename, bytes) with `document`.\n\
         #[macro_export]\nmacro_rules! include_current_schema {{\n{include_arms}}}"
    ).unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    fs::write(out.join("schema_versions.rs"), declarations)
        .expect("Write schema version constants");
}
