#ifndef MAKO_CORE_H
#define MAKO_CORE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/*
 * mako-core additive C ABI (v3 freeze through host-tools)
 *
 * ABI compatibility: every v3 function keeps its exact signature. v6 only adds
 * new functions (mako_steer / mako_enqueue / mako_cancel_queued /
 * mako_queue_snapshot / mako_next_run) and a new Event variant ("text_delta",
 * "stream_reset") that flows through the unchanged mako_poll_event.
 * v8 adds mako_submit_input / mako_continue_task_input for image input; the
 * v3 text entry points above are unchanged.
 * host-tools adds three functions, explicit-key adds two engine constructors,
 * and run-options adds two image-capable run entry points below. Every earlier
 * symbol is unchanged.
 *
 * Threading and ownership:
 * - All calls using the same MakoEngine or MakoRun handle, and the matching
 *   mako_last_error() call, must run on the same OS thread. The binding does
 *   not add cross-thread locking.
 * - Only one live MakoEngine may own a given taskdir at a time.
 * - Destroy a run before its engine: mako_run_destroy(run), then
 *   mako_engine_destroy(engine), after the run reaches a terminal event or
 *   POLL_CLOSED. Handles are invalid after destruction and must not be used or
 *   destroyed again.
 * - Destroy functions accept NULL. Other functions reject NULL handles.
 * - Byte pointers are borrowed only for the duration of the call. The binding
 *   never retains host pointers.
 * - core never invokes a host callback. Events are pulled with
 *   mako_poll_event(); executable host-tool calls are pulled separately with
 *   mako_poll_host_tool().
 */

typedef struct MakoEngine MakoEngine;
typedef struct MakoRun MakoRun;

/* Return codes for non-polling functions. */
enum MakoErrorCode {
    MAKO_OK = 0,
    MAKO_ERR_NULL_HANDLE = -1,
    MAKO_ERR_INVALID_ARG = -2,
    MAKO_ERR_STATE_MISUSE = -3,
    MAKO_ERR_INTERNAL = -4,
    MAKO_ERR_PANIC = -5,
    MAKO_ERR_BUFFER_TOO_SMALL = -6
};

/* Return codes from mako_poll_event(). */
enum MakoPollCode {
    MAKO_POLL_OK = 1,
    MAKO_POLL_EMPTY = 2,
    MAKO_POLL_CLOSED = 3,
    MAKO_POLL_BUFFER_TOO_SMALL = 4
};

/* Return codes from mako_task_status(). */
enum MakoTaskStatus {
    MAKO_STATUS_IDLE = 0,
    MAKO_STATUS_RUNNING = 1,
    MAKO_STATUS_DONE = 2,
    MAKO_STATUS_CANCELLED = 3,
    MAKO_STATUS_FAILED = 4,
    MAKO_STATUS_BUDGET_EXCEEDED = 5,
    MAKO_STATUS_INTERRUPTED = 6
};

/* decision_code for mako_decide(). */
enum MakoDecisionCode {
    MAKO_DECISION_REJECT = 0,
    MAKO_DECISION_APPROVE = 1
};

/*
 * Create or open a task directory. The required API key is read only from the
 * MAKO_API_KEY environment variable and is never accepted in config_json.
 *
 * config_json is UTF-8 JSON:
 * {
 *   "taskdir": "/absolute/or/host/path",          // required
 *   "system_prompt": "text",                      // optional; empty -> core default
 *   "system_prompt_append": ["text"],             // optional; appended after base
 *   "disable_system_prompt": false,               // optional; true omits system message
 *   "max_turns": 20,                              // optional
 *   "model_timeout_ms": 120000,                   // optional, > 0
 *   "tool_timeout_ms": 30000,                     // optional, > 0
 *   "max_output_bytes": 8388608,                  // optional
 *   "decision_timeout_ms": 300000,                // optional, > 0
 *   "base_url": "https://api.openai.com/v1",      // optional
 *   "model": "gpt-4o-mini",                       // optional
 *   "image_support": false,                       // optional; set true before
 *                                                 // resuming a journaled task
 *                                                 // whose history contains images
 *   "reasoning_effort_support": "unknown",        // unknown | supported |
 *                                                 // unsupported; host-declared
 *   "usage_reporting": "passive",                // passive (default) or
 *                                                 // stream_include_usage;
 *                                                 // host-declared capability
 *   "approval_mode": "on-request",                // read-only | on-request | full-access
 *   "allowed_tools": ["mako__project__check"],      // optional; empty means all
 *   "mcp_servers": [{                              // optional external MCP servers
 *     "name": "git",
 *     "command": "npx",
 *     "args": ["-y", "@modelcontextprotocol/server-git"],
 *     "env": ["GITHUB_TOKEN"],                     // variable NAMES only; values
 *                                                  // are read from the host env
 *     "effect": "side_effect",                     // read_only | side_effect
 *     "timeout_ms": 30000                          // optional, > 0
 *   }],
 *   "skill_dir": "/path/to/skill",                 // optional; dir with skill.json
 *   "builtin_tools": false                         // required for pure core
 * }
 *
 * For migration safety, an omitted builtin_tools field still decodes as true,
 * and true is rejected with MAKO_ERR_INVALID_ARG. The following legacy
 * system-tools fields are also rejected when present rather than ignored:
 * workspace_root, read_paths, write_paths, cred_denylist,
 * shell_allow_network, http_allow_ips, escape_hatch_tools, worker_path, and
 * host_sandbox. Register host capabilities through mako_register_host_tools(),
 * or use the Rust mako-system-tools adapter outside this C ABI.
 *
 * MCP servers run as host-declared external processes, not confined workers.
 * Their env is the complete extra environment; secret values MUST come from
 * the host environment and MUST NOT be written into config_json.
 *
 * On failure, returns a negative code and writes NULL to *out_engine. On
 * success, writes an opaque handle to *out_engine.
 */
int32_t mako_engine_create(const uint8_t *config_json,
                           size_t config_len,
                           MakoEngine **out_engine);

/*
 * Create an engine with an explicit per-engine API key. api_key must be
 * non-empty UTF-8 containing at least one non-whitespace character. The bytes
 * are borrowed only for this call and copied into the engine on success.
 *
 * This entry point does not read, write, or fall back to process environment.
 * Therefore mcp_servers[].env must be empty when using this entry point. The
 * key is model transport state only: it is not added to config, prompts,
 * events, tools, TaskMemo exports, logs, or diagnostics. Concurrent engines
 * may use different keys when each remains on its owning OS thread.
 *
 * On failure, returns a negative code and writes NULL to *out_engine.
 */
int32_t mako_engine_create_with_api_key(const uint8_t *config_json,
                                        size_t config_len,
                                        const uint8_t *api_key,
                                        size_t api_key_len,
                                        MakoEngine **out_engine);

/*
 * Load a TaskMemo envelope JSON into an empty target taskdir. The config uses
 * the same schema as mako_engine_create(). Images already present in the
 * TaskMemo are accepted; image input entry points are not part of this ABI.
 *
 * On failure, returns a negative code and writes NULL to *out_engine.
 */
int32_t mako_load(const uint8_t *config_json,
                  size_t config_len,
                  const uint8_t *envelope_json,
                  size_t envelope_len,
                  MakoEngine **out_engine);

/*
 * Load a TaskMemo envelope using an explicit per-engine API key. The API-key
 * validation, ownership, isolation, and environment rules are identical to
 * mako_engine_create_with_api_key().
 *
 * On failure, returns a negative code and writes NULL to *out_engine.
 */
int32_t mako_load_with_api_key(const uint8_t *config_json,
                               size_t config_len,
                               const uint8_t *envelope_json,
                               size_t envelope_len,
                               const uint8_t *api_key,
                               size_t api_key_len,
                               MakoEngine **out_engine);

void mako_engine_destroy(MakoEngine *engine);
void mako_run_destroy(MakoRun *run);

/*
 * Start the first run. goal is UTF-8 and must be non-empty.
 * On failure, returns a negative code and writes NULL to *out_run.
 */
int32_t mako_submit(MakoEngine *engine,
                    const uint8_t *goal,
                    size_t goal_len,
                    MakoRun **out_run);

/*
 * Start another run after the previous run reached a terminal state. goal is
 * UTF-8 and must be non-empty. On failure, writes NULL to *out_run.
 */
int32_t mako_continue_task(MakoEngine *engine,
                           const uint8_t *goal,
                           size_t goal_len,
                           MakoRun **out_run);

/*
 * v8: Start the first run with a goal plus zero or more images.
 *
 * `images` is a little-endian, length-prefixed binary frame. It is not JSON,
 * so large base64 payloads never pass through config_json:
 *
 *   u32 count
 *   repeat count {
 *     u8  kind          // 0 = path, 1 = inline base64
 *     u16 mime_len
 *     u8[mime_len] mime // UTF-8; may be empty for kind=0 (inferred from ext)
 *     u32 data_len
 *     u8[data_len] data // kind=0: UTF-8 path; kind=1: standard base64 bytes
 *   }
 *
 * Limits: at most 16 images, 8 MiB per decoded image, 32 MiB decoded total.
 * `config.image_support` must be true whenever count > 0; otherwise the call
 * fails at this entry point before anything is journaled.
 *
 * Host-provided image paths are read directly by the C ABI layer. They are
 * user input, not agent read_file calls, so they deliberately do not pass the
 * v4 read_paths / cred_denylist checks; the host is responsible for what it
 * hands to the agent.
 */
int32_t mako_submit_input(MakoEngine *engine,
                          const uint8_t *goal,
                          size_t goal_len,
                          const uint8_t *images,
                          size_t images_len,
                          MakoRun **out_run);

/*
 * v8: Continue the task with a goal plus images, using the same framing and
 * limits as mako_submit_input. Reuses the existing TaskMemo.
 */
int32_t mako_continue_task_input(MakoEngine *engine,
                                 const uint8_t *goal,
                                 size_t goal_len,
                                 const uint8_t *images,
                                 size_t images_len,
                                 MakoRun **out_run);

/*
 * Start the first run with images plus immutable per-run model options.
 * `images` uses the same frame and limits as mako_submit_input(). options_json
 * is a UTF-8 object copied during the call:
 *
 *   {"model":"gpt-example","reasoning_effort":"auto|low|medium|high"}
 *
 * Both fields are optional. model overrides only the model name; endpoint and
 * credentials remain engine-scoped. auto omits the provider request field and
 * therefore uses the provider's default semantics. low/medium/high require
 * config.reasoning_effort_support="supported"; unknown or unsupported fails
 * before a run is journaled. The resolved model, requested effort, and actual
 * request semantics are frozen for every turn/retry and persisted in TaskMemo.
 * On failure, writes NULL to *out_run.
 */
int32_t mako_submit_input_with_options(MakoEngine *engine,
                                       const uint8_t *goal,
                                       size_t goal_len,
                                       const uint8_t *images,
                                       size_t images_len,
                                       const uint8_t *options_json,
                                       size_t options_len,
                                       MakoRun **out_run);

/* Continue a completed task with the same options contract as above. */
int32_t mako_continue_task_input_with_options(MakoEngine *engine,
                                              const uint8_t *goal,
                                              size_t goal_len,
                                              const uint8_t *images,
                                              size_t images_len,
                                              const uint8_t *options_json,
                                              size_t options_len,
                                              MakoRun **out_run);

/*
 * Resume the single unfinished run in the task journal. This function takes no
 * goal. On failure, writes NULL to *out_run.
 */
int32_t mako_resume(MakoEngine *engine, MakoRun **out_run);

/* Returns one MAKO_STATUS_* value on success, otherwise a negative error code. */
int32_t mako_task_status(MakoEngine *engine);

/*
 * Atomically register one mako-tools JSON manifest before the first
 * submit/continue/resume. Re-registration and registration after a run starts
 * return MAKO_ERR_STATE_MISUSE. The manifest is copied during this call.
 *
 * {"schema_version":1,"provider":"mako-tools","tools":[{
 *   "name":"mako__domain__verb","description":"...",
 *   "input_schema":{"type":"object"},
 *   "effect":"read_only|side_effect","idempotent":false,
 *   "timeout_ms":30000
 * }]}
 * idempotent is optional and defaults to false.
 */
int32_t mako_register_host_tools(MakoEngine *engine,
                                 const uint8_t *manifest_json,
                                 size_t manifest_len);

/*
 * Poll one executable host-tool call or cancellation without blocking. Uses
 * the MAKO_POLL_* codes and the same BUFFER_TOO_SMALL retention contract as
 * mako_poll_event. MAKO_POLL_CLOSED is not returned while engine is alive.
 * Messages are JSON tagged with type=call or type=cancel. Only a delivered
 * call authorizes execution; action_request remains an observation event.
 * A call includes request_id (this delivery), call_id (the model call), and
 * operation_id (stable across an authorized retry). Idempotent hosts must use
 * operation_id, not request_id or call_id, for deduplication/reconciliation.
 */
int32_t mako_poll_host_tool(MakoEngine *engine,
                            uint8_t *out_buf,
                            size_t out_cap,
                            size_t *out_len);

/*
 * Complete one delivered request exactly once with a UTF-8 JSON result.
 * Unknown, cancelled, timed-out, late, or duplicate request ids return
 * MAKO_ERR_STATE_MISUSE. Invalid result JSON/schema leaves the request pending
 * for retry.
 * Success: {"ok":true,"content":<json>,"summary":"...","metadata":<json>}
 * Failure: {"ok":false,"error":{"code":"failed","message":"...",
 *           "retryable":false,"details":<json>}}
 */
int32_t mako_complete_host_tool(MakoEngine *engine,
                                const uint8_t *request_id,
                                size_t request_id_len,
                                const uint8_t *result_json,
                                size_t result_len);

/*
 * Poll one event without blocking.
 *
 * On MAKO_POLL_OK, out_buf contains the UTF-8 JSON encoding of EventEnvelope
 * and *out_len is its byte length. On MAKO_POLL_BUFFER_TOO_SMALL, no bytes are
 * copied, *out_len is the required length, and the event is retained for the
 * next poll. A buffer query may pass NULL with out_cap == 0.
 *
 * MAKO_POLL_EMPTY means the queue is open but currently empty; *out_len is set
 * to 0. MAKO_POLL_CLOSED means the event stream has ended and *out_len is set
 * to 0. A normal run emits Done or Error before closing; seeing CLOSED before
 * either terminal event means the background run terminated abnormally. Such
 * an engine is poisoned: destroy the run and engine, create a new engine for
 * the same taskdir, then call mako_resume().
 *
 * Terminal error event shape (v3 K5, additive fields; old producers may omit
 * them and consumers must apply the defaults):
 * {
 *   "type": "error",
 *   "message": "human-readable text; never contains the api key",
 *   "reason": "internal",        // default when absent
 *   "retryable": false,          // default when absent
 *   "http_status": null          // default when absent
 * }
 *
 * reason is one of:
 *   missing_key / auth_failed / rate_limited / endpoint_unreachable /
 *   model_not_found / unsupported_param / context_length_exceeded /
 *   cancelled / timeout / worker_missing / tool_failed / internal
 *
 * retryable is true only for rate_limited / endpoint_unreachable / timeout.
 * Hosts SHALL branch on reason, never on message text.
 *
 * action_result events carry the same machine cause when is_error is true:
 * {"type":"action_result", ..., "is_error":true, "error_reason":"tool_failed"}
 * error_reason is null/absent for successful actions and user rejections.
 * model_usage is an additive snapshot event. Hosts must replace by attempt_id
 * rather than sum revisions, and must ignore event types they do not know.
 */
int32_t mako_poll_event(MakoRun *run,
                        uint8_t *out_buf,
                        size_t out_cap,
                        size_t *out_len);

/*
 * Send a confirmation decision for call_id. decision_code is 0 (reject) or
 * 1 (approve). Approval policy remains entirely inside core.
 */
int32_t mako_decide(MakoRun *run,
                    const uint8_t *call_id,
                    size_t call_id_len,
                    int32_t decision_code);

/* Request cancellation. This only sends the signal; continue polling events. */
int32_t mako_cancel(MakoRun *run);

/*
 * v6: Inject a steering message (UTF-8, non-empty) into the running run. It is
 * folded into the next advancement step and journaled as that step's user
 * input.
 *
 * Terminal race: if the run has already finished, the message is not lost —
 * it is downgraded into an input-queue item (equivalent to enqueueing the next
 * run). On success *out_queued_id receives MAKO_STEER_INJECTED when the message
 * reached the live run, or the queue item id when it was downgraded. Attaches
 * to the run handle.
 */
#define MAKO_STEER_INJECTED UINT64_MAX

int32_t mako_steer(MakoRun *run,
                   const uint8_t *text,
                   size_t text_len,
                   uint64_t *out_queued_id);

/*
 * v6: Enqueue a host input (UTF-8, non-empty goal) while a run may be in
 * flight. The input is not executed now; it joins a per-task FIFO and runs
 * (via continue semantics) once the current run reaches a terminal state.
 * *out_id receives the queue item id for use with mako_cancel_queued.
 * If no run is in flight, the queued input is drained immediately as a
 * follow-up run (with no task history at all, the call fails instead of
 * leaving the item pending forever).
 *
 * The queue is in-memory and volatile: queued items are never journaled and do
 * not survive a restart. Attaches to the engine handle.
 */
int32_t mako_enqueue(MakoEngine *engine,
                     const uint8_t *goal,
                     size_t goal_len,
                     uint64_t *out_id);

/*
 * v6: Remove a not-yet-executed queued input by id. *out_removed receives 1 if
 * the item was still pending, 0 if it was already executed or unknown.
 * Cancelling a missing item is a no-op, not an error. Attaches to the engine
 * handle.
 */
int32_t mako_cancel_queued(MakoEngine *engine, uint64_t id, int32_t *out_removed);

/*
 * v6: Copy the pending input-queue snapshot as UTF-8 JSON, an array of
 * {"id":<u64>,"goal":<string>} ordered head first. This is core's single
 * source of truth for the queue. Buffer-too-small behaves like mako_export:
 * no bytes copied, *out_len is the required length. A buffer query may pass
 * NULL with out_cap == 0. Attaches to the engine handle.
 */
int32_t mako_queue_snapshot(MakoEngine *engine,
                            uint8_t *out_buf,
                            size_t out_cap,
                            size_t *out_len);

/*
 * Project a stable conversation page from TaskMemo facts as UTF-8 JSON.
 * after_cursor is an exclusive journal sequence (0 starts at the beginning),
 * never an event-poll sequence. limit must be in 1..=1000. The response is:
 * {"items":[...],"next_cursor":N,"has_more":bool,"usage":{...}}. Items are
 * tagged user/assistant/tool/terminal. Tool items carry their durable
 * DetailRef. usage is optional and contains task/per-run provider totals.
 * Buffer-too-small follows mako_queue_snapshot.
 */
int32_t mako_conversation_page(MakoEngine *engine,
                               uint64_t after_cursor,
                               uint32_t limit,
                               uint8_t *out_buf,
                               size_t out_cap,
                               size_t *out_len);

/*
 * v6: Retrieve the next run the engine auto-started by draining the input
 * queue after a previous run finished. Returns MAKO_POLL_OK with a non-null
 * *out_run, or MAKO_POLL_EMPTY with *out_run set to NULL when none is waiting.
 * The host owns the returned run and must destroy it with mako_run_destroy.
 * Attaches to the engine handle.
 */
int32_t mako_next_run(MakoEngine *engine, MakoRun **out_run);

/*
 * Export a TaskMemo envelope as UTF-8 JSON. upto_seq is an inclusive journal
 * sequence; pass MAKO_EXPORT_ALL to export the complete journal.
 *
 * If the buffer is too small, no bytes are copied, *out_len receives the
 * required length, and MAKO_ERR_BUFFER_TOO_SMALL is returned. A buffer query
 * may pass NULL with out_cap == 0.
 */
#define MAKO_EXPORT_ALL UINT64_MAX

int32_t mako_export(MakoEngine *engine,
                    uint64_t upto_seq,
                    uint8_t *out_buf,
                    size_t out_cap,
                    size_t *out_len);

/*
 * Copy the most recent synchronous C ABI error for the calling thread as
 * UTF-8 bytes. This function takes no handle so it also works after a failed
 * mako_engine_create(). It returns MAKO_OK when the message fits, or
 * MAKO_ERR_BUFFER_TOO_SMALL with the required length. The stored diagnostic is
 * not cleared by this call or by a later successful operation.
 */
int32_t mako_last_error(uint8_t *out_buf, size_t out_cap, size_t *out_len);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* MAKO_CORE_H */
