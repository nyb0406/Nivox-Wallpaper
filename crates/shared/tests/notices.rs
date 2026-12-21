use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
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

    let mut indexed_crates = HashSet::new();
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
        if let Some(crate_name) = lhs.split_whitespace().next() {
            indexed_crates.insert(crate_name.to_string());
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

    // Verify all direct external dependencies from crates/*/Cargo.toml appear in the index.
    let expected_direct = [
        "anyhow",
        "bytemuck",
        "eframe",
        "egui_extras",
        "image",
        "interprocess",
        "png",
        "pollster",
        "raw-window-handle",
        "rfd",
        "rustfft",
        "serde",
        "serde_json",
        "tempfile",
        "tray-icon",
        "wasapi",
        "webview2-com",
        "wgpu",
        "window-vibrancy",
        "windows",
        "windows-core",
    ];
    for dep in expected_direct {
        assert!(
            indexed_crates.contains(dep),
            "direct dependency {dep} missing from THIRD-PARTY-NOTICES.txt"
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
