#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod plugin_boundaries;

use std::collections::BTreeMap;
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

const SIZE_CAP: usize = 1000;

const FILE_SIZE_BASELINE: &str = include_str!("baselines/file_size.txt");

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

fn collect_manifests(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str());
        if matches!(name, Some("target" | "node_modules" | ".git")) {
            continue;
        }
        let manifest = path.join("Cargo.toml");
        if manifest.is_file() {
            out.push(manifest);
        }
        if depth > 1 {
            collect_manifests(&path, depth - 1, out);
        }
    }
}

fn crate_lint_failures(root: &Path) -> Vec<String> {
    let mut manifests = Vec::new();
    for (dir, depth) in [("crates", 1), ("plugins", 3)] {
        let path = root.join(dir);
        if !path.is_dir() {
            return vec![format!("{dir}: directory missing, run from the repository")];
        }
        collect_manifests(&path, depth, &mut manifests);
    }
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
    collect_rs_files(&root.join("plugins"), &mut files);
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

fn non_test_sources(root: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    collect_rs_files(&root.join("plugins"), &mut files);
    files.sort();
    files
        .iter()
        .map(|path| (rel_path(root, path), path))
        .filter(|(rel, path)| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            !rel.contains("/tests/") && name != "tests.rs" && !name.ends_with("_tests.rs")
        })
        .map(|(rel, path)| (rel, read(path)))
        .collect()
}

fn size_baseline() -> (BTreeMap<&'static str, usize>, Vec<String>) {
    let mut entries = BTreeMap::new();
    let mut malformed = Vec::new();
    for (index, line) in FILE_SIZE_BASELINE.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match line
            .split_once('\t')
            .and_then(|(path, count)| Some((path, count.trim().parse().ok()?)))
        {
            Some((path, count)) => {
                entries.insert(path, count);
            }
            None => malformed.push(format!(
                "tests/baselines/file_size.txt:{}: malformed, expected path<TAB>lines",
                index + 1
            )),
        }
    }
    (entries, malformed)
}

fn size_failure(path: &str, lines: usize, baseline: Option<usize>) -> Option<String> {
    match baseline {
        None if lines > SIZE_CAP => Some(format!(
            "{path}: {lines} lines, cap is {SIZE_CAP}, split it into modules"
        )),
        None => None,
        Some(before) if lines > before => Some(format!(
            "{path}: grew from {before} to {lines} lines, split instead of growing"
        )),
        Some(_) if lines <= SIZE_CAP => Some(format!(
            "{path}: now {lines} lines, remove it from tests/baselines/file_size.txt"
        )),
        Some(before) if lines < before => Some(format!(
            "{path}: now {lines} lines, lower its baseline to {lines}"
        )),
        Some(_) => None,
    }
}

#[test]
fn source_files_stay_under_the_size_cap() {
    let root = repo_root();
    let (baseline, mut failures) = size_baseline();
    let sources = non_test_sources(&root);
    failures.extend(sources.iter().filter_map(|(rel, content)| {
        size_failure(
            rel,
            content.lines().count(),
            baseline.get(rel.as_str()).copied(),
        )
    }));
    failures.extend(
        baseline
            .keys()
            .filter(|path| !sources.iter().any(|(rel, _)| rel == *path))
            .map(|path| format!("{path}: missing, remove it from tests/baselines/file_size.txt")),
    );
    assert!(
        failures.is_empty(),
        "source files are capped at {SIZE_CAP} lines and the baseline only shrinks:\n{}",
        failures.join("\n")
    );
}

fn strip_attributes(mut text: &str) -> &str {
    text = text.trim_start();
    while text.starts_with("#[") {
        let Some(end) = text.find(']') else {
            return "";
        };
        text = text[end + 1..].trim_start();
    }
    text
}

fn strip_visibility(text: &str) -> &str {
    ["pub(crate)", "pub(super)", "pub"]
        .iter()
        .find_map(|visibility| text.strip_prefix(visibility))
        .unwrap_or(text)
        .trim_start()
}

fn declares_inline_module(lines: &[&str], index: usize) -> bool {
    let first = lines[index].trim();
    if !(first.starts_with("#[cfg(") && first.contains("test")) {
        return false;
    }
    let declaration = lines[index..]
        .iter()
        .map(|line| strip_attributes(line))
        .find(|text| !text.is_empty())
        .unwrap_or("");
    let declaration = strip_visibility(declaration);
    declaration.starts_with("mod ") && declaration.ends_with('{')
}

#[test]
fn source_files_declare_no_inline_test_modules() {
    let root = repo_root();
    let mut failures = Vec::new();
    for (rel, content) in non_test_sources(&root) {
        let lines: Vec<&str> = content.lines().collect();
        for index in 0..lines.len() {
            if declares_inline_module(&lines, index) {
                failures.push(format!(
                    "{rel}:{}: inline test module, move the tests to their own module file",
                    index + 1
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn source_has_no_clippy_allows_outside_tests() {
    let root = repo_root();
    let mut failures = Vec::new();
    for (rel, content) in non_test_sources(&root) {
        for (index, line) in content.lines().enumerate() {
            if line.contains("allow(clippy::") || line.contains("expect(clippy::") {
                failures.push(format!(
                    "{rel}:{}: lint allow, fix the code instead of silencing the lint",
                    index + 1
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
