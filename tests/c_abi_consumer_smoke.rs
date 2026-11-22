#[cfg(unix)]
#[test]
fn current_header_links_and_runs_against_the_cdylib() {
    use std::process::Command;

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let target = root.join("target").join("debug");
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("consumer.c");
    let binary = temp.path().join("consumer");
    std::fs::write(&source, include_str!("c_abi_consumer.c")).unwrap();

    let status = Command::new("cc")
        .arg(&source)
        .arg("-I")
        .arg(root.join("include"))
        .arg("-L")
        .arg(&target)
        .arg("-lmako_core")
        .arg(format!("-Wl,-rpath,{}", target.display()))
        .arg("-o")
        .arg(&binary)
        .status()
        .expect("C compiler must be available");
    assert!(status.success(), "failed to compile C consumer");

    let status = Command::new(&binary)
        .arg(temp.path().join("task").to_string_lossy().as_ref())
        .status()
        .unwrap();
    assert!(status.success(), "C consumer exited with {status}");
}

#[cfg(not(unix))]
#[test]
fn current_header_links_and_runs_against_the_cdylib() {
    // The repository currently has Unix CI coverage for the native C smoke.
}
