//! Executable replacement for the v1 task 5.1 CI `rg` gate.
//!
//! The kernel (engine + TaskMemo) must stay independent of concrete tool
//! implementations: it may use the tool traits and the policy layer, but never
//! import the platform tool modules. A repo-local test beats a CI-only check
//! because it runs on every `cargo test` and needs no runner configuration.

use std::fs;
use std::path::{Path, PathBuf};

const FORBIDDEN: &[&str] = &[
    "tools::common",
    "tools::macos",
    "tools::shell",
    "ShellTool",
    "ReadFileTool",
    "WriteFileTool",
    "HttpRequestTool",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn the_kernel_does_not_import_concrete_tool_implementations() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![root.join("src/engine.rs")];
    rust_files(&root.join("src/taskmemo"), &mut files);

    let mut violations = Vec::new();
    for file in &files {
        let source = fs::read_to_string(file).expect("kernel source is readable");
        for line in source.lines() {
            let code = line.split("//").next().unwrap_or_default();
            for needle in FORBIDDEN {
                if code.contains(needle) {
                    violations.push(format!("{}: {}", file.display(), line.trim()));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "kernel must not import concrete tools:\n{}",
        violations.join("\n")
    );
}

#[test]
fn core_manifest_has_no_system_adapter_or_os_policy_dependencies() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let package = manifest
        .split("[dependencies]")
        .nth(1)
        .unwrap()
        .split("[dev-dependencies]")
        .next()
        .unwrap();
    for forbidden in ["mako-system-tools", "ipnet", "libc"] {
        assert!(
            !package.contains(forbidden),
            "pure core must not directly depend on {forbidden}"
        );
    }
    assert!(manifest.contains("default-members = [\".\"]"));
}
