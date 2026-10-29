use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use mako_core::taskmemo::taskline::{FsTaskLine, TaskEvent, TaskLine, TaskView};
use mako_core::{RunStatus, ToolCall};
use serde_json::json;
use tempfile::tempdir;

#[cfg(target_os = "macos")]
#[test]
fn kill9_recovery_executes_a_pending_action_once() {
    let temp = tempdir().unwrap();
    let taskdir = temp.path().join("task");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();

    {
        let mut line = FsTaskLine::new(&taskdir).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-1".into(),
            goal: "append once".into(),
            images: Vec::new(),
            run_number: 1,
        })
        .unwrap();
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![ToolCall::new(
                "call_1",
                "shell",
                json!({"command": "printf x >> count.txt"}),
            )],
        })
        .unwrap();
    }

    let binary = env!("CARGO_BIN_EXE_mako");
    let common_args = [
        "--taskdir",
        taskdir.to_str().unwrap(),
        "--workspace",
        workspace.to_str().unwrap(),
        "--base-url",
        "http://127.0.0.1:1",
        "--api-key",
        "test",
        "--model",
        "fake",
        "--host-sandbox",
        "delegated",
    ];

    let mut crashed = Command::new(binary)
        .args(common_args)
        .arg("--resume")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(crashed.stdout.take().unwrap()).lines();
    let asked_for_confirmation = loop {
        match lines.next() {
            Some(Ok(line)) if line.contains("confirm shell") => break true,
            Some(Ok(_)) => {}
            Some(Err(_)) | None => break false,
        }
    };
    assert!(asked_for_confirmation);
    crashed.kill().unwrap();
    assert!(!crashed.wait().unwrap().success());
    assert!(!workspace.join("count.txt").exists());
    let view = replay_view(&taskdir);
    assert_eq!(view.status, RunStatus::Running);
    assert_eq!(view.pending_calls.len(), 1);

    let mut resumed = Command::new(binary)
        .args(common_args)
        .args(["--resume", "--crash-after-event", "3"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    resumed.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let resumed = resumed.wait_with_output().unwrap();
    assert!(!resumed.status.success());
    assert_eq!(std::fs::read(workspace.join("count.txt")).unwrap(), b"x");
    let view = replay_view(&taskdir);
    assert_eq!(view.status, RunStatus::Running);
    assert_eq!(view.actions.len(), 1);
    assert!(view.pending_calls.is_empty());

    let continued = Command::new(binary)
        .args(common_args)
        .arg("--resume")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(continued.status.success());
    assert_eq!(std::fs::read(workspace.join("count.txt")).unwrap(), b"x");
    let view = replay_view(&taskdir);
    assert_eq!(view.status, RunStatus::Failed);
    assert_eq!(view.actions.len(), 1);
    assert!(view.pending_calls.is_empty());
}

#[cfg(target_os = "macos")]
fn replay_view(taskdir: &std::path::Path) -> TaskView {
    let line = FsTaskLine::new(taskdir).unwrap();
    TaskView::from_journal(&line.replay().unwrap())
}
