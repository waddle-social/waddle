//! The live-database SQL route exists for end-to-end suites only. AGENTS.md
//! forbids out-of-band APIs beyond telemetry, so a production binary must not
//! contain it: every reference to the route module outside the module itself
//! has to sit behind `cfg(feature = "test-support")`.

use std::fs;
use std::path::{Path, PathBuf};

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn every_reference_to_the_sql_route_is_behind_the_test_support_feature() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    let mut checked = 0;
    for file in files {
        if file
            .file_name()
            .is_some_and(|name| name == "test_sql_route.rs")
        {
            continue;
        }
        let text = fs::read_to_string(&file).expect("read source");
        let lines: Vec<&str> = text.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || !line.contains("test_sql_route") {
                continue;
            }
            checked += 1;
            let gated = lines[..index]
                .iter()
                .rev()
                .take(24)
                .any(|previous| previous.contains("cfg(feature = \"test-support\")"));
            assert!(
                gated,
                "{}:{} uses test_sql_route without `#[cfg(feature = \"test-support\")]`",
                file.display(),
                index + 1
            );
        }
    }
    assert!(
        checked >= 2,
        "found only {checked} references; the guard is stale"
    );
}

#[test]
fn the_route_is_not_part_of_the_production_router_wiring() {
    let http = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/server/http.rs"))
        .expect("read http.rs");
    let mounted = http.find("test_sql_route::router").expect("route mount");
    let before = &http[..mounted];
    let attr = before
        .rfind("#[cfg(feature = \"test-support\")]")
        .expect("cfg attribute");
    assert!(
        !before[attr..].contains("\n    }\n"),
        "the cfg attribute must guard the whole mounting block"
    );
}
