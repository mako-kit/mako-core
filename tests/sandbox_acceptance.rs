use std::path::{Path, PathBuf};
use std::time::Duration;

use mako_core::tools::sandbox::{
    platform_sandbox, policy_from_profile, ConfinedAction, WorkerKind,
};
use mako_core::{default_profile, HostSandbox, Profile, ToolError};
use serde_json::json;
use tempfile::tempdir;

fn action(worker: &Path, workspace: &Path, tool: &str, args: serde_json::Value) -> ConfinedAction {
    ConfinedAction {
        tool: tool.into(),
        args,
        workspace_root: workspace.to_path_buf(),
        max_output_bytes: 1024 * 1024,
        timeout: Duration::from_secs(10),
        worker_path: Some(worker.to_path_buf()),
        skip_os_sandbox: false,
    }
}

fn worker() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mako-worker"))
}

#[tokio::test]
async fn missing_worker_fails_closed() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut profile = default_profile(&workspace);
    profile.host_sandbox = HostSandbox::Delegated;
    let policy = policy_from_profile(&profile);
    let missing = dir.path().join("missing-worker");
    let err = platform_sandbox()
        .run_confined(
            WorkerKind::File,
            &policy,
            action(
                &missing,
                &workspace,
                "write_file",
                json!({"path": "x", "content": "x"}),
            ),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::WorkerUnavailable { .. }));
    assert!(err.to_string().contains("does not exist"));
}

#[cfg(unix)]
#[tokio::test]
async fn worker_version_mismatch_fails_closed() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let worker = dir.path().join("wrong-version-worker");
    std::fs::write(
        &worker,
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"protocol_version\":1,\"worker_version\":\"9.9.9\",\"outcome\":{\"status\":\"ok\",\"content_base64\":\"\",\"kind\":\"generic\",\"is_error\":false,\"summary\":\"wrong\",\"metadata\":null}}'\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&worker).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&worker, permissions).unwrap();

    let mut profile = default_profile(&workspace);
    profile.host_sandbox = HostSandbox::Delegated;
    let policy = policy_from_profile(&profile);
    let err = platform_sandbox()
        .run_confined(
            WorkerKind::File,
            &policy,
            action(
                &worker,
                &workspace,
                "write_file",
                json!({"path": "x", "content": "x"}),
            ),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("version"));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn worker_env_and_ipc_fds_are_isolated() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut profile = default_profile(&workspace);
    profile.host_sandbox = HostSandbox::Delegated;
    let policy = policy_from_profile(&profile);
    let marker = "MAKO_TEST_HOST_SECRET";
    std::env::set_var(marker, "must-not-leak");
    let output = platform_sandbox()
        .run_confined(
            WorkerKind::Shell,
            &policy,
            action(
                &worker(),
                &workspace,
                "shell",
                json!({
                    "command": "if [ -n \"${MAKO_TEST_HOST_SECRET+x}\" ]; then printf leaked; else printf clean; fi; printf ' fds='; for fd in 0 1 2 3 4 5 6 7 8 9; do [ -e /dev/fd/$fd ] && printf '%s,' \"$fd\"; done; true"
                }),
            ),
        )
        .await
        .unwrap();
    std::env::remove_var(marker);
    assert!(
        !output.is_error,
        "{}",
        String::from_utf8_lossy(&output.content)
    );
    let text = String::from_utf8_lossy(&output.content);
    assert!(text.contains("clean"), "{text}");
    assert!(!text.contains("leaked"), "{text}");
    assert!(text.contains("0,1,2,"), "{text}");
    assert!(!text.contains("3,"), "{text}");
}

#[cfg(unix)]
#[tokio::test]
async fn worker_timeout_kills_the_whole_process_group() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut profile = default_profile(&workspace);
    profile.host_sandbox = HostSandbox::Delegated;
    let policy = policy_from_profile(&profile);
    let worker = worker();
    let workspace_for_task = workspace.clone();
    let task = tokio::spawn(async move {
        let mut action = action(
            &worker,
            &workspace_for_task,
            "shell",
            json!({"command": "sleep 30 & echo $! > child.pid; wait"}),
        );
        action.timeout = Duration::from_millis(1500);
        platform_sandbox()
            .run_confined(WorkerKind::Shell, &policy, action)
            .await
    });

    let pid_path = workspace.join("child.pid");
    for _ in 0..150 {
        if pid_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pid: i32 = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let result = task.await.unwrap();
    assert!(result.is_err());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(
        !alive,
        "grandchild process {pid} survived the worker timeout"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires an unsandboxed macOS host to apply Seatbelt"]
async fn seatbelt_allows_workspace_write_and_denies_parent_escape() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let profile: Profile = default_profile(&workspace);
    let policy = policy_from_profile(&profile);

    let inside = platform_sandbox()
        .run_confined(
            WorkerKind::Shell,
            &policy,
            action(
                &worker(),
                &workspace,
                "shell",
                json!({"command": "printf ok > inside.txt"}),
            ),
        )
        .await
        .unwrap();
    assert!(
        !inside.is_error,
        "{}",
        String::from_utf8_lossy(&inside.content)
    );
    assert_eq!(std::fs::read(workspace.join("inside.txt")).unwrap(), b"ok");

    let outside = platform_sandbox()
        .run_confined(
            WorkerKind::Shell,
            &policy,
            action(
                &worker(),
                &workspace,
                "shell",
                json!({"command": "printf escaped > ../escape.txt"}),
            ),
        )
        .await
        .unwrap();
    assert!(outside.is_error);
    assert!(!dir.path().join("escape.txt").exists());
}
