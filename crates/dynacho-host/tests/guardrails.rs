#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};

const CLIPPY_LINES: [&str; 7] = [
    "cognitive-complexity-threshold = 15",
    "too-many-lines-threshold = 60",
    "too-many-arguments-threshold = 5",
    "max-struct-bools = 2",
    "allow-unwrap-in-tests = true",
    "allow-expect-in-tests = true",
    "allow-panic-in-tests = true",
];

const DENIED_CLIPPY_LINTS: [&str; 9] = [
    "cognitive_complexity",
    "too_many_lines",
    "too_many_arguments",
    "struct_excessive_bools",
    "unwrap_used",
    "expect_used",
    "panic",
    "todo",
    "dbg_macro",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|name| name.to_str()) == Some("target") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn section_lines<'a>(content: &'a str, header: &str) -> Vec<&'a str> {
    content
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter(|line| !line.is_empty())
        .collect()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn clippy_toml_failures(root: &Path) -> Vec<String> {
    let content = read(&root.join("clippy.toml"));
    let lines: Vec<&str> = content.lines().map(str::trim).collect();
    CLIPPY_LINES
        .iter()
        .filter(|expected| !lines.contains(expected))
        .map(|expected| format!("clippy.toml: missing `{expected}`, restore it"))
        .collect()
}

fn workspace_lint_failures(root: &Path) -> Vec<String> {
    let content = read(&root.join("Cargo.toml"));
    let clippy = section_lines(&content, "[workspace.lints.clippy]");
    let mut failures: Vec<String> = DENIED_CLIPPY_LINTS
        .iter()
        .filter(|lint| !clippy.contains(&format!("{lint} = \"deny\"").as_str()))
        .map(|lint| {
            format!(
                "Cargo.toml: [workspace.lints.clippy] `{lint}` is not \"deny\", set it back to \"deny\""
            )
        })
        .collect();
    if !section_lines(&content, "[workspace.lints.rust]").contains(&"unsafe_code = \"warn\"") {
        failures.push(
            "Cargo.toml: [workspace.lints.rust] `unsafe_code` is not \"warn\", set it back to \"warn\""
                .to_owned(),
        );
    }
    failures
}

fn crate_lint_failures(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root.join("crates")) else {
        return vec!["crates: directory missing, run from the repository".to_owned()];
    };
    let mut manifests: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path().join("Cargo.toml"))
        .filter(|path| path.is_file())
        .collect();
    manifests.sort();
    manifests
        .iter()
        .filter(|path| section_lines(&read(path), "[lints]") != ["workspace = true"])
        .map(|path| {
            format!(
                "{}: [lints] is not `workspace = true`, inherit the workspace lints",
                rel_path(root, path)
            )
        })
        .collect()
}

#[test]
fn lints_stay_as_strict_as_nachos() {
    let root = repo_root();
    let mut failures = clippy_toml_failures(&root);
    failures.extend(workspace_lint_failures(&root));
    failures.extend(crate_lint_failures(&root));
    assert!(
        failures.is_empty(),
        "lint configuration got looser than Nacho's:\n{}",
        failures.join("\n")
    );
}

#[test]
fn rust_sources_contain_no_comments() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    files.sort();
    let mut failures = Vec::new();
    for path in files {
        let content = read(&path);
        for (index, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("/*") {
                failures.push(format!(
                    "{}:{}: comment, delete it (string data: move it to a fixture file)",
                    rel_path(&root, &path),
                    index + 1
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "Rust source has no comments; explanatory text belongs in the PR description or README, and docs in docs/ prose:\n{}",
        failures.join("\n")
    );
}
