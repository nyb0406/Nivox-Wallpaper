use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn parse_workspace_direct_deps(root: &Path) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    for manifest in [
        root.join("crates/shared/Cargo.toml"),
        root.join("crates/daemon/Cargo.toml"),
        root.join("crates/studio/Cargo.toml"),
    ] {
        let text = fs::read_to_string(&manifest).expect("read crate Cargo.toml");
        let mut in_deps = false;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                in_deps = line == "[dependencies]";
                continue;
            }
            if !in_deps {
                continue;
            }
            if let Some((key, _)) = line.split_once('=') {
                let name = key.trim().trim_end_matches(".workspace").trim();
                if !name.is_empty() && name != "nivox-shared" {
                    deps.insert(name.to_string());
                }
            }
        }
    }
    deps
}

fn parse_cargo_lock_versions(root: &Path) -> BTreeMap<String, Vec<String>> {
    let lock = fs::read_to_string(root.join("Cargo.lock")).expect("read Cargo.lock");
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut cur_name: Option<String> = None;
    let mut cur_ver: Option<String> = None;
    for raw in lock.lines() {
        let line = raw.trim();
        if line == "[[package]]" {
            if let (Some(n), Some(v)) = (cur_name.take(), cur_ver.take()) {
                map.entry(n).or_default().push(v);
            }
            cur_name = None;
            cur_ver = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("name = ") {
            cur_name = Some(rest.trim_matches('"').to_string());
        } else if let Some(rest) = line.strip_prefix("version = ") {
            cur_ver = Some(rest.trim_matches('"').to_string());
        }
    }
    if let (Some(n), Some(v)) = (cur_name, cur_ver) {
        map.entry(n).or_default().push(v);
    }
    map
}

#[test]
fn third_party_notices_complete_and_consistent() {
    let root = repo_root();
    let notices_path = root.join("THIRD-PARTY-NOTICES.txt");
    let notices = fs::read_to_string(&notices_path)
        .expect("read THIRD-PARTY-NOTICES.txt")
        .replace("\r\n", "\n");

    let (header, body) = notices
        .split_once("\n---\n")
        .expect("header separator and license body");
    assert!(
        header.contains("M7Wallpaper"),
        "header must preserve fork attribution"
    );
    assert!(
        header.contains("Nayab Kauser"),
        "header must preserve sleepy-cat credit"
    );
    assert!(
        header.contains("DXC is not bundled")
            || header.contains("DirectX Shader Compiler (DXC) is not bundled"),
        "header must preserve DXC not-bundled notice"
    );

    // Split body into package index lines (until first `[1]`) and license blocks.
    let first_block_pos = body.find("\n[1]\n").expect("[1] license block");
    let index_part = &body[..first_block_pos];
    let blocks_part = &body[first_block_pos..];

    let mut defined_blocks = HashSet::new();
    for line in blocks_part.lines() {
        let trimmed = line.trim();
        if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
            && !inner.is_empty()
            && inner.chars().all(|c| c.is_ascii_digit())
        {
            defined_blocks.insert(inner.to_string());
        }
    }

    let lock_versions = parse_cargo_lock_versions(&root);
    let mut indexed_crates: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (idx, line) in index_part.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((lhs, rhs)) = trimmed.split_once(':') else {
            panic!("index line {} missing colon: {trimmed}", idx + 1);
        };
        assert!(
            !rhs.trim().is_empty(),
            "empty license entry in THIRD-PARTY-NOTICES.txt: {trimmed}"
        );
        let mut parts = lhs.split_whitespace();
        if let (Some(crate_name), Some(ver)) = (parts.next(), parts.next()) {
            let lock_vers = lock_versions
                .get(crate_name)
                .unwrap_or_else(|| panic!("notice crate {crate_name} not found in Cargo.lock"));
            assert!(
                lock_vers.iter().any(|v| v == ver),
                "notice version mismatch for {crate_name}: notice {ver} vs Cargo.lock {:?}",
                lock_vers
            );
            indexed_crates
                .entry(crate_name.to_string())
                .or_default()
                .push(ver.to_string());
        }
        // Verify every `[N]` reference resolves to a defined block.
        let mut scan = rhs;
        while let Some(open) = scan.find('[') {
            let after = &scan[open + 1..];
            if let Some(close) = after.find(']') {
                let id = &after[..close];
                assert!(
                    !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()),
                    "invalid block reference [{id}] on line: {trimmed}"
                );
                assert!(
                    defined_blocks.contains(id),
                    "missing license block [{id}] referenced by: {trimmed}"
                );
                scan = &after[close + 1..];
            } else {
                break;
            }
        }
    }

    // Verify all direct external dependencies from crates/*/Cargo.toml appear in THIRD-PARTY-NOTICES.txt
    // matching their locked Cargo.lock version(s).
    for dep in parse_workspace_direct_deps(&root) {
        let notice_vers = indexed_crates.get(&dep).unwrap_or_else(|| {
            panic!("direct dependency {dep} missing from THIRD-PARTY-NOTICES.txt")
        });
        assert!(
            !notice_vers.is_empty(),
            "direct dependency {dep} has no version entry in THIRD-PARTY-NOTICES.txt"
        );
    }

    // Verify bundled sleepy-cat metadata and LICENSE.txt.
    let sleepy_dir = root.join("assets/default-wallpapers/sleepy-cat");
    assert!(
        sleepy_dir.join("LICENSE.txt").is_file(),
        "sleepy-cat LICENSE.txt must exist"
    );
    let info = fs::read_to_string(sleepy_dir.join("NivoxInfo.json")).expect("read NivoxInfo.json");
    assert!(
        info.contains(r#""Author": "Nayab Kauser""#),
        "NivoxInfo.json must keep Nayab Kauser Author"
    );
    assert!(
        info.contains(r#""License": "MIT""#),
        "NivoxInfo.json must declare MIT license"
    );
}
