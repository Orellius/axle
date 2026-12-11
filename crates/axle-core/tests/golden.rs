//! Golden tests: each fixture tree serializes (and diffs) to the text checked in next to it.
//! Regenerate after an intended format change with `AXLE_UPDATE_GOLDEN=1 cargo test -p axle-core`,
//! then review the diff of the .txt files.

use std::path::PathBuf;

use axle_core::serialize::{lines, render, Options};
use axle_core::{diff, Node};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn load(name: &str) -> Node {
    let s = std::fs::read_to_string(dir().join(name)).unwrap();
    serde_json::from_str(&s).unwrap()
}

fn check(golden: &str, actual: &str) {
    let path = dir().join(golden);
    if std::env::var_os("AXLE_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("missing golden {golden}; run with AXLE_UPDATE_GOLDEN=1"));
    assert_eq!(actual, expected, "golden {golden} differs");
}

#[test]
fn textedit_pruned() {
    check(
        "textedit.txt",
        &render(&lines(&load("textedit.json"), Options::default())),
    );
}

#[test]
fn textedit_unpruned() {
    check(
        "textedit.full.txt",
        &render(&lines(
            &load("textedit.json"),
            Options {
                prune: false,
                max_depth: None,
            },
        )),
    );
}

#[test]
fn textedit_diff() {
    let (a, b) = (load("textedit.json"), load("textedit-after.json"));
    let changes = diff::diff(&a, &b);
    check("textedit.diff.txt", &diff::render(&changes, &a, &b));
}

#[test]
fn hebrew_escaping() {
    check(
        "hebrew.txt",
        &render(&lines(&load("hebrew.json"), Options::default())),
    );
}

#[test]
fn fixture_app_expected_tree_parses() {
    // The live gate compares `axle tree fixture-app` with crates/fixture-app/expected-tree.txt;
    // here we only make sure that file exists and is non-empty, so a missing golden fails CI early.
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixture-app/expected-tree.txt");
    let s = std::fs::read_to_string(p).expect("crates/fixture-app/expected-tree.txt");
    assert!(s.lines().any(|l| l.contains("Axle Fixture")));
}

#[test]
fn finder_diff() {
    // A folder added where a file was removed (indices collide), a selection moved to a shifted
    // index, sidebar icons that jitter by a few points, a log that grew past the shown width, a
    // long status that changed in the middle.
    let (a, b) = (load("finder.json"), load("finder-after.json"));
    let changes = diff::diff(&a, &b);
    check("finder.diff.txt", &diff::render(&changes, &a, &b));
}
