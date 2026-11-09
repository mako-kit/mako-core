#[cfg(unix)]
#[test]
fn current_header_links_and_runs_against_the_cdylib() {
    use std::process::Command;

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let target = root.join("target").join("debug");
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("consumer.c");
    let binary = temp.path().join("consumer");
    std::fs::write(
        &source,
        r#"
#include "mako_core.h"
#include <stdio.h>
#include <stdlib.h>

static void *symbols[] = {
  (void *)&mako_cancel, (void *)&mako_cancel_queued,
  (void *)&mako_complete_host_tool, (void *)&mako_continue_task,
  (void *)&mako_continue_task_input,
  (void *)&mako_continue_task_input_with_options, (void *)&mako_conversation_page,
  (void *)&mako_decide,
  (void *)&mako_engine_create, (void *)&mako_engine_create_with_api_key,
  (void *)&mako_engine_destroy,
  (void *)&mako_enqueue, (void *)&mako_export, (void *)&mako_last_error,
  (void *)&mako_load, (void *)&mako_load_with_api_key,
  (void *)&mako_next_run, (void *)&mako_poll_event,
  (void *)&mako_poll_host_tool, (void *)&mako_queue_snapshot,
  (void *)&mako_register_host_tools, (void *)&mako_resume,
  (void *)&mako_run_destroy, (void *)&mako_steer, (void *)&mako_submit,
  (void *)&mako_submit_input, (void *)&mako_submit_input_with_options,
  (void *)&mako_task_status
};

int main(int argc, char **argv) {
  if (argc != 2 || sizeof(symbols) / sizeof(symbols[0]) != 28) return 10;
  if (setenv("MAKO_API_KEY", "fake-local-key", 1) != 0) return 11;
  char config[4096];
  int written = snprintf(config, sizeof(config),
      "{\"taskdir\":\"%s\",\"base_url\":\"http://127.0.0.1:1/v1\","
      "\"model\":\"fake\",\"builtin_tools\":false}", argv[1]);
  if (written <= 0 || (size_t)written >= sizeof(config)) return 12;

  MakoEngine *engine = NULL;
  const char explicit_key[] = "fake-explicit-local-key";
  if (mako_engine_create_with_api_key(
          (const uint8_t *)config, (size_t)written,
          (const uint8_t *)explicit_key, sizeof(explicit_key) - 1,
          &engine) != MAKO_OK) return 13;
  const char manifest[] =
      "{\"schema_version\":1,\"provider\":\"mako-tools\",\"tools\":[{"
      "\"name\":\"fake__inspect\",\"description\":\"fake\","
      "\"input_schema\":{\"type\":\"object\"},\"effect\":\"read_only\","
      "\"timeout_ms\":1000}]}";
  if (mako_register_host_tools(engine, (const uint8_t *)manifest, sizeof(manifest) - 1) != MAKO_OK) return 14;
  const char run_options[] = "{\"reasoning_effort\":\"low\"}";
  MakoRun *run = (MakoRun *)1;
  if (mako_submit_input_with_options(
          engine, (const uint8_t *)"go", 2, NULL, 0,
          (const uint8_t *)run_options, sizeof(run_options) - 1,
          &run) != MAKO_ERR_INVALID_ARG || run != NULL) return 15;
  size_t conversation_len = 0;
  if (mako_conversation_page(engine, 0, 100, NULL, 0, &conversation_len) !=
          MAKO_ERR_BUFFER_TOO_SMALL || conversation_len == 0) return 19;
  mako_engine_destroy(engine);

  engine = NULL;
  if (mako_engine_create((const uint8_t *)config, (size_t)written, &engine) != MAKO_OK) return 16;
  mako_engine_destroy(engine);

  const char builtin_true[] = "{\"taskdir\":\"ignored\",\"builtin_tools\":true}";
  engine = (MakoEngine *)1;
  if (mako_engine_create((const uint8_t *)builtin_true, sizeof(builtin_true) - 1, &engine) != MAKO_ERR_INVALID_ARG || engine != NULL) return 17;
  const char legacy[] = "{\"taskdir\":\"ignored\",\"builtin_tools\":false,\"host_sandbox\":\"full_responsibility\"}";
  engine = (MakoEngine *)1;
  if (mako_engine_create((const uint8_t *)legacy, sizeof(legacy) - 1, &engine) != MAKO_ERR_INVALID_ARG || engine != NULL) return 18;
  return 0;
}
"#,
    )
    .unwrap();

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
