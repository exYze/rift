//! Release guard: `cargo publish` strips `path` from workspace dependencies,
//! so every internal `rift-*` dep must carry an explicit `version` that
//! matches `[workspace.package]`. Bump them together or publishing breaks.

use std::path::PathBuf;

fn workspace_root() -> PathBuf {
    // crates/rift-core -> workspace root
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn section<'a>(lines: &'a [&'a str], name: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut in_section = false;
    for line in lines {
        let t = line.trim();
        if t.starts_with('[') {
            in_section = t == format!("[{name}]");
            continue;
        }
        if in_section {
            out.push(t);
        }
    }
    out
}

#[test]
fn internal_dep_versions_match_workspace_version() {
    let root = std::fs::read_to_string(workspace_root().join("Cargo.toml")).unwrap();
    let lines: Vec<&str> = root.lines().collect();

    let pkg = section(&lines, "workspace.package");
    let ws_version = pkg
        .iter()
        .find_map(|l| l.strip_prefix("version"))
        .and_then(|rest| rest.trim_start_matches(['=', ' ']).strip_prefix('"'))
        .and_then(|v| v.split('"').next())
        .expect("[workspace.package] version");

    let deps = section(&lines, "workspace.dependencies");
    let mut checked = 0;
    for line in deps {
        if !line.starts_with("rift-") {
            continue;
        }
        let dep_version = line
            .split("version")
            .nth(1)
            .and_then(|rest| rest.trim_start_matches(['=', ' ', '{']).strip_prefix('"'))
            .and_then(|v| v.split('"').next())
            .unwrap_or_else(|| panic!("{line}: rift-* dep missing explicit version"));
        assert_eq!(
            dep_version, ws_version,
            "{line}: internal dep version must match workspace version {ws_version}"
        );
        checked += 1;
    }
    assert!(
        checked >= 6,
        "expected the rift-* workspace deps, found {checked}"
    );
}
