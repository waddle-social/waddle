//! Conformance guard for the CLAUDE.md hard rule: every implemented
//! XEP module (`src/xep/xepNNNN.rs`) must have a dedicated test suite
//! in either `waddle-xmpp/tests/it/` or `waddle-server/tests/it/`, as a
//! `xepNNNN*.rs` file or a `xepNNNN*/` suite directory.

use std::collections::BTreeSet;
use std::path::Path;

fn xep_numbers_in(dir: &Path) -> BTreeSet<String> {
    let mut numbers = BTreeSet::new();
    for entry in std::fs::read_dir(dir).expect("readable directory") {
        let name = entry.expect("readable entry").file_name();
        let name = name.to_string_lossy();
        // Numbered modules only (`xep0047.rs`), not `xep_waddle_*.rs`.
        if let Some(stem) = name.strip_prefix("xep").and_then(|s| s.strip_suffix(".rs")) {
            if !stem.is_empty() && stem.chars().all(|c| c.is_ascii_digit()) {
                numbers.insert(stem.to_owned());
            }
        }
    }
    numbers
}

fn registered_test_suites(dir: &Path) -> BTreeSet<String> {
    let harness = std::fs::read_to_string(dir.join("main.rs")).expect("read integration harness");
    harness
        .lines()
        .filter_map(|line| {
            line.strip_prefix("pub mod ")
                .or_else(|| line.strip_prefix("mod "))?
                .strip_suffix(';')
        })
        .filter(|module| {
            non_empty_suite(&dir.join(module).with_extension("rs"))
                || directory_suite_has_tests(&dir.join(module))
        })
        .map(str::to_owned)
        .collect()
}

fn suite_exists_for(number: &str, suites: &BTreeSet<String>) -> bool {
    suites.iter().any(|suite| {
        suite
            .strip_prefix("xep")
            .and_then(|suffix| suffix.strip_prefix(number))
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('_'))
    })
}

/// A suite file must contain at least one test — an empty file would
/// satisfy an existence-only check without testing anything.
fn non_empty_suite(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .map(|src| src.contains("#[test]") || src.contains("#[tokio::test"))
        .unwrap_or(false)
}

/// A directory suite counts when any of its Rust modules contains a test.
fn directory_suite_has_tests(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                let path = entry.path();
                path.extension().is_some_and(|ext| ext == "rs") && non_empty_suite(&path)
            })
        })
        .unwrap_or(false)
}

#[test]
fn every_numbered_xep_module_has_a_dedicated_test_suite() {
    let manifest_dir = std::path::PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("test runner sets CARGO_MANIFEST_DIR"),
    );
    let xep_src_dir = manifest_dir.join("src/xep");
    let waddle_xmpp_tests = manifest_dir.join("tests/it");
    let waddle_server_tests = manifest_dir.join("../waddle-server/tests/it");
    let mut suites = registered_test_suites(&waddle_xmpp_tests);
    suites.extend(registered_test_suites(&waddle_server_tests));

    let missing: Vec<String> = xep_numbers_in(&xep_src_dir)
        .into_iter()
        .filter(|number| !suite_exists_for(number, &suites))
        .collect();

    assert!(
        missing.is_empty(),
        "CLAUDE.md hard rule: every implemented XEP needs a dedicated test suite.\n\
         Modules without a `xepNNNN*.rs` file or `xepNNNN*/` directory \
         in crates/waddle-xmpp/tests/it or crates/waddle-server/tests/it: {}",
        missing
            .iter()
            .map(|n| format!("xep{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
}
