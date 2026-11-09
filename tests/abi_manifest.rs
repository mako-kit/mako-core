//! Executable C ABI manifest (v3 freeze).
//!
//! Three drift-sensitive checks:
//! 1. the public header declares exactly `ABI_SYMBOLS`;
//! 2. the Rust implementation exports exactly `ABI_SYMBOLS`;
//! 3. every exported `extern "C"` function carries `#[no_mangle]` and is
//!    reachable by its Rust path (removing or renaming a symbol fails the build).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use mako_core::cabi::{
    mako_cancel, mako_cancel_queued, mako_complete_host_tool, mako_continue_task,
    mako_continue_task_input, mako_continue_task_input_with_options, mako_conversation_page,
    mako_decide, mako_engine_create, mako_engine_create_with_api_key, mako_engine_destroy,
    mako_enqueue, mako_export, mako_last_error, mako_load, mako_load_with_api_key, mako_next_run,
    mako_poll_event, mako_poll_host_tool, mako_queue_snapshot, mako_register_host_tools,
    mako_resume, mako_run_destroy, mako_steer, mako_submit, mako_submit_input,
    mako_submit_input_with_options, mako_task_status,
};

const ABI_SYMBOLS: &[&str] = &[
    "mako_cancel",
    "mako_cancel_queued",
    "mako_complete_host_tool",
    "mako_continue_task",
    "mako_continue_task_input",
    "mako_continue_task_input_with_options",
    "mako_conversation_page",
    "mako_decide",
    "mako_engine_create",
    "mako_engine_create_with_api_key",
    "mako_engine_destroy",
    "mako_enqueue",
    "mako_export",
    "mako_last_error",
    "mako_load",
    "mako_load_with_api_key",
    "mako_next_run",
    "mako_poll_event",
    "mako_poll_host_tool",
    "mako_queue_snapshot",
    "mako_register_host_tools",
    "mako_resume",
    "mako_run_destroy",
    "mako_steer",
    "mako_submit",
    "mako_submit_input",
    "mako_submit_input_with_options",
    "mako_task_status",
];

/// Collects `mako_*` from declaration lines that start with `prefix`.
fn declared_with(source: &str, prefix: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for line in source.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix(prefix) {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            names.insert(format!("mako_{}", &rest[..end]));
        }
    }
    names
}

#[test]
fn header_and_implementation_match_the_frozen_symbol_set() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let header = fs::read_to_string(root.join("include/mako_core.h")).unwrap();
    let funcs = fs::read_to_string(root.join("src/cabi/funcs.rs")).unwrap();

    let expected: BTreeSet<String> = ABI_SYMBOLS.iter().map(|s| s.to_string()).collect();
    let mut from_header = declared_with(&header, "int32_t mako_");
    from_header.extend(declared_with(&header, "void mako_"));
    let from_impl = declared_with(&funcs, "pub extern \"C\" fn mako_");

    assert_eq!(from_header, expected, "header drifted");
    assert_eq!(from_impl, expected, "implementation drifted");
}

#[test]
fn every_exported_function_is_no_mangle() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = fs::read_to_string(root.join("src/cabi/funcs.rs")).unwrap();
    let lines: Vec<&str> = source.lines().map(str::trim).collect();

    let mut offenders = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let Some(name) = line.strip_prefix("pub extern \"C\" fn mako_") else {
            continue;
        };
        let name_end = name
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(name.len());
        let previously_exported = lines[..index]
            .iter()
            .rev()
            .take(3)
            .any(|line| line.starts_with("#[no_mangle]"));
        if !previously_exported {
            offenders.push(format!("mako_{}", &name[..name_end]));
        }
    }

    assert!(offenders.is_empty(), "missing #[no_mangle]: {offenders:?}");
}

#[test]
fn every_frozen_symbol_is_reachable_by_its_rust_path() {
    let symbols: [*const (); 28] = [
        mako_engine_create as *const (),
        mako_engine_create_with_api_key as *const (),
        mako_load as *const (),
        mako_load_with_api_key as *const (),
        mako_engine_destroy as *const (),
        mako_run_destroy as *const (),
        mako_submit as *const (),
        mako_continue_task as *const (),
        mako_submit_input as *const (),
        mako_submit_input_with_options as *const (),
        mako_continue_task_input as *const (),
        mako_continue_task_input_with_options as *const (),
        mako_resume as *const (),
        mako_task_status as *const (),
        mako_poll_event as *const (),
        mako_decide as *const (),
        mako_cancel as *const (),
        mako_steer as *const (),
        mako_enqueue as *const (),
        mako_cancel_queued as *const (),
        mako_queue_snapshot as *const (),
        mako_conversation_page as *const (),
        mako_next_run as *const (),
        mako_export as *const (),
        mako_last_error as *const (),
        mako_register_host_tools as *const (),
        mako_poll_host_tool as *const (),
        mako_complete_host_tool as *const (),
    ];
    for symbol in symbols {
        assert!(!symbol.is_null());
    }
}
