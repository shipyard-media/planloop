//! Schema 1 is shared with Musterbook by verbatim copy (no separate contract repo).
//!
//! * `secret_cases` always runs, from our copy of Musterbook's `fixtures/secrets/cases.json`.
//! * `musterbook_copies_match` compares against a Musterbook checkout at `$MUSTERBOOK_DIR`. It is
//!   `#[ignore]`d because CI has no Musterbook checkout; run it with `-- --ignored`. When run, it
//!   panics if `MUSTERBOOK_DIR` is unset or does not point at a checkout (it never passes silently).
//!   This is a test-time convenience only: planloopd never looks for Musterbook on disk; it finds
//!   it through `tools.mcp_servers` in config.yaml.
//!
//! What must match, ignoring `$id` lines (ours are `urn:planloop:schema:1:*`, Musterbook's own are
//! `urn:musterbook:schema:1:*`):
//! 1. Musterbook's `schemas/contract/<name>.schema.json` copies of our files, byte for byte.
//! 2. Every `$defs` entry in Musterbook's own schemas that our `common` also defines.
//! 3. `fixtures/secrets/cases.json`, byte for byte.

use std::path::{Path, PathBuf};

use planloop_contract::find_secret;
use serde_json::Value;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn without_id(text: &str) -> String {
    text.lines()
        .filter(|l| !l.trim_start().starts_with("\"$id\""))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn secret_cases() {
    let text =
        std::fs::read_to_string(repo().join("contract/fixtures/secrets/cases.json")).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    let cases = v["cases"].as_array().unwrap();
    assert!(
        cases.len() >= 23,
        "expected Musterbook's 23+ cases, got {}",
        cases.len()
    );
    let mut bad = Vec::new();
    for c in cases {
        let s: String = c["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        let want = c["flag"].as_bool().unwrap();
        if find_secret(&s).is_some() != want {
            bad.push(format!("{} (want flag={want})", c["name"]));
        }
    }
    assert!(
        bad.is_empty(),
        "find_secret disagrees with Musterbook on: {bad:#?}"
    );
}

fn musterbook_dir() -> PathBuf {
    let Some(d) = std::env::var_os("MUSTERBOOK_DIR").filter(|v| !v.is_empty()) else {
        panic!(
            "MUSTERBOOK_DIR is not set: point it at a Musterbook checkout to run this ignored test"
        );
    };
    let d = PathBuf::from(d);
    if !d.join("schemas").is_dir() {
        panic!(
            "MUSTERBOOK_DIR={} is not a Musterbook checkout (no schemas/ directory)",
            d.display()
        );
    }
    d
}

fn json_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            json_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "json") {
            out.push(p);
        }
    }
}

#[test]
#[ignore = "needs MUSTERBOOK_DIR; run with --ignored"]
fn musterbook_copies_match() {
    let alm = musterbook_dir();
    let ours = repo().join("contract/schemas");
    let mut diffs = Vec::new();

    // 1. Their copies of our files.
    let copies = alm.join("schemas/contract");
    let mut n_copies = 0;
    if copies.is_dir() {
        for e in std::fs::read_dir(&copies).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".schema.json") {
                continue;
            }
            n_copies += 1;
            let Ok(mine) = std::fs::read_to_string(ours.join(&name)) else {
                diffs.push(format!(
                    "schemas/contract/{name}: Musterbook copies a file we do not have"
                ));
                continue;
            };
            let theirs = std::fs::read_to_string(e.path()).unwrap();
            if without_id(&mine) != without_id(&theirs) {
                diffs.push(format!(
                    "schemas/contract/{name}: differs from contract/schemas/{name}"
                ));
            }
        }
    }
    assert!(
        n_copies > 0,
        "Musterbook has no schemas/contract/*.schema.json copies"
    );

    // 2. Overlapping $defs in Musterbook's own schemas.
    let common: Value =
        serde_json::from_str(&std::fs::read_to_string(ours.join("common.schema.json")).unwrap())
            .unwrap();
    let common = common["$defs"].as_object().unwrap();
    let mut files = Vec::new();
    json_files(&alm.join("schemas"), &mut files);
    let mut overlap = 0;
    for f in files.iter().filter(|f| !f.starts_with(&copies)) {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(f).unwrap()).unwrap();
        let Some(defs) = v["$defs"].as_object() else {
            continue;
        };
        for (k, d) in defs {
            if let Some(mine) = common.get(k) {
                overlap += 1;
                if mine != d {
                    diffs.push(format!(
                        "{}: $defs.{k} differs\n  ours:   {mine}\n  theirs: {d}",
                        f.display()
                    ));
                }
            }
        }
    }

    // 3. Secret cases.
    let a = std::fs::read(alm.join("fixtures/secrets/cases.json")).unwrap();
    let b = std::fs::read(repo().join("contract/fixtures/secrets/cases.json")).unwrap();
    if a != b {
        diffs.push("fixtures/secrets/cases.json differs from Musterbook's".into());
    }

    assert!(
        diffs.is_empty(),
        "shared schema drift with {}:\n{}",
        alm.display(),
        diffs.join("\n")
    );
    eprintln!(
        "checked {n_copies} copied files, {overlap} overlapping $defs, cases.json against {}",
        alm.display()
    );
}
