#ifndef MAKO_CORE_H
#define MAKO_CORE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/*
 * mako-core v3 C ABI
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
 *   mako_poll_event().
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
 *   "workspace_root": "/path",                    // optional
 *   "system_prompt": "text",                      // optional
 *   "max_turns": 20,                              // optional
 *   "model_timeout_ms": 120000,                   // optional, > 0
 *   "tool_timeout_ms": 30000,                     // optional, > 0
 *   "max_output_bytes": 8388608,                  // optional
 *   "decision_timeout_ms": 300000,                // optional, > 0
 *   "base_url": "https://api.openai.com/v1",      // optional
 *   "model": "gpt-4o-mini",                       // optional
 *   "image_support": false                        // optional; set true before
 *                                                 // resuming a journaled task
 *                                                 // whose history contains images
 *   "approval_mode": "on-request",                // read-only | on-request | full-access
 *   "allowed_tools": ["read_file"],                // optional; empty means all
 *   "read_paths": ["/workspace"],                  // optional; defaults to workspace + system reads
 *   "write_paths": ["/workspace"],                 // optional; defaults to workspace
 *   "cred_denylist": ["/home/me/.ssh"],            // optional credential paths
 *   "shell_allow_network": false,                  // optional; default false
 *   "http_allow_ips": ["203.0.113.0/24"],           // optional IP/CIDR allowlist
 *   "escape_hatch_tools": ["shell"],               // optional; always asks, skips OS sandbox
 *   "worker_path": "/path/to/mako-worker",         // optional; default searches host dir
 *   "host_sandbox": "none"                         // none | delegated | full_responsibility
 * }
 *
 * On failure, returns a negative code and writes NULL to *out_engine. On
 * success, writes an opaque handle to *out_engine.
 */
int32_t mako_engine_create(const uint8_t *config_json,
                           size_t config_len,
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
 * Resume the single unfinished run in the task journal. This function takes no
 * goal. On failure, writes NULL to *out_run.
 */
int32_t mako_resume(MakoEngine *engine, MakoRun **out_run);

/* Returns one MAKO_STATUS_* value on success, otherwise a negative error code. */
int32_t mako_task_status(MakoEngine *engine);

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
