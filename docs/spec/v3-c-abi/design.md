# mako-core v3 C ABI — 设计（design）

> 对应 requirements。读薄，只给骨架。
> 一句话：**core 的 async Rust API 已经是"opaque Engine/Run + 事件队列 poll"的形状；C ABI 只是在 `src/cabi/` 加一层 `extern "C"` 外壳——把句柄 Box 成不透明指针、把 Event serde 成长度前缀 JSON、把 recv 换成 try_recv poll、在边界 catch_unwind。零 runtime 改动。**

## 0. 落点与 async 裁决（先钉死，避免返工）

- **落点**：core 仓新模块 `src/cabi/`（与 `tools`/`taskmemo` 并列），`lib.rs` 加 `pub mod cabi;`。不新开 crate（原则第一条：无当下真实理由不拆）。
- **crate-type 裁决**：`Cargo.toml` 设 `crate-type = ["rlib", "cdylib"]`。rlib 给 CLI 的 path 直调（不回归），cdylib 给 desktop 链接。
- **async 模型裁决（§4 留给实现阶段的点，现在定清）**：C ABI 全部函数是**同步签名**；core 的 async 在 `src/cabi/` 内部用一个 **core 自持的 tokio runtime** 驱动（`Runtime::block_on` 包住 submit/decide/cancel/export 这些 async 调用；poll 用 `try_recv` 本就非阻塞）。
  - 理由：宿主（Electron/C）不认 Rust Future。C ABI 必须同步。推进不靠阻塞等待，靠 submit 立即返回 + 宿主循环 poll 事件——与 §4 "事件队列、core 不回调宿主" 完全一致。
  - runtime 的 ownership：绑在 `MakoEngine` 里（`Box<MakoEngine>` 持有 `Engine` + `Arc<Runtime>`）。run 共享 engine 的 runtime。
  - **runtime SHALL 是 multi-thread（硬约束，否则死锁）**：已核 core `submit`/`resume` 内部 `spawn_run` 用 `tokio::spawn` 起后台 `run_task`，推进在后台 task 里跑、事件推进 mpsc 队列。`block_on(submit())` 只是启动后台 task 后立即返回；**后台 task 需要 runtime 的 worker 线程持续驱动**。若用 `current_thread` runtime，`block_on` 占住唯一线程、后台 task 饿死、宿主永远 poll 不到事件。故 `Runtime` 必须 `new_multi_thread().enable_all()`。
  - **推论**：`block_on` 只用于"启动一个 run / 发一次 decide/cancel / 一次 export" 这类瞬时 async 调用；run 的实际推进不靠 `block_on`，靠后台 worker 线程 + 宿主 poll。两者不冲突。

## 1. opaque handle 形状

```rust
// 不透明：宿主只拿 *mut，看不到内部。
pub struct MakoEngine {       // Box 成 *mut MakoEngine
    engine: Engine,           // core 既有，Clone/Arc 共享
    rt: Arc<tokio::runtime::Runtime>,
}

pub struct MakoRun {          // Box 成 *mut MakoRun
    handle: RunHandle,        // core 既有
    events: EventStream,      // core 既有（内部就是 mpsc 队列）
    pending: Option<Vec<u8>>, // BufferTooSmall 暂存（§3）
    rt: Arc<tokio::runtime::Runtime>,    // 与 engine 同一个
}

// 错误诊断：线程本地（thread_local），不挂句柄（裁决 P0-1：create 失败也能取；配合线程亲和契约）。
thread_local! { static LAST_ERROR: RefCell<Option<CString>> = RefCell::new(None); }
```

- `create` = 建好 Box 后 `*out_engine = Box::into_raw`，返回错误码（裁决 P0-1，不返回指针）。
- `destroy` = `Box::from_raw` drop。**标准裸指针契约（裁决 P0-3）**：null 安全；调用后指针失效，宿主不得再用/再 destroy。不做双重释放的运行时记账（裸 `*mut` 做不到，也不是 core 的责任）。
- **线程模型（裁决 P1-4 + P0-1 二轮收紧为线程亲和）**：同一 engine/run 句柄的全部 C 调用 + 对应 `mako_last_error` 必须**同一线程**（不是"加锁跨线程"——thread_local last_error 跨线程取不到）。故 `*mut → &mut` 安全 + last_error 取得到，都以线程亲和为前提。写进 C 头。core 不在 events/pending/control 上加锁。
- **一个 taskdir 一个 engine（code 指出）**：`active_run` 是 engine 实例内的锁、非 taskdir 级。两个 engine 指同一 taskdir 会并发写坏 journal。C 头写明：一个 taskdir 同时只允许一个 engine。

**裁决 A：v3 纯文本 C ABI + 含图 load 兼容**
- submit/continue 只接 `goal`；**不暴露 `submit_input`/图片入口**（归后续版本）。
- `mako_resume(engine, out_run)` **不接 goal**（`Engine::resume()` 无参，已核）。
- **含图 TaskMemo 的 load 不拒绝**：config 的 `image_support`（默认 false）传给 `OpenAiClient`；宿主要续写带图任务时置 true，否则 resume 到带图历史会 `UnsupportedImages`。v3 只保证"存量带图任务 load+resume 不炸"，不开图片输入入口。

**ERR_PANIC 也写 last_error**：`ffi_guard` 的 `unwrap_or(ERR_PANIC)` 分支 SHALL 在返回前写一条固定文案 last_error（如 `"internal panic at C ABI boundary"`），否则验收 9.5 的"可读"不成立。

## 2. 边界通用骨架（五约束落在这一层）

```rust
// 每个 C 函数都套这个壳：catch_unwind（约束四）+ 长度前缀出参（约束二）
#[no_mangle]
pub extern "C" fn mako_submit(
    eng: *mut MakoEngine,
    goal_ptr: *const u8, goal_len: usize,     // 长度前缀 UTF-8 入参
    out_run: *mut *mut MakoRun,
) -> i32 {                                     // 稳定错误码（约束+需求6）
    ffi_guard(|| {                             // catch_unwind：panic → 错误码，不穿边界
        let eng = unsafe { &mut *eng };        // null 在 guard 前查
        let goal = unsafe { bytes_to_str(goal_ptr, goal_len)? };
        let (handle, events) = eng.rt.block_on(eng.engine.submit(goal.to_owned()))
            .map_err(record_err)?;             // async → 同步，错误存 thread_local LAST_ERROR
        let run = Box::new(MakoRun { handle, events, pending: None, rt: eng.rt.clone() });
        unsafe { *out_run = Box::into_raw(run); }
        OK
    })
}

// ffi_guard：catch_unwind 只兜【入口代码自身】的 panic（裁决 P0-2）。
// 它【兜不住】core spawn_run 后台 task 的 panic —— 那是独立 tokio task，
// 后台 panic 表现为事件流断开，宿主经 poll 的 POLL_CLOSED（且未见终态）感知，不产 ERR_PANIC。
fn ffi_guard(f: impl FnOnce() -> i32 + UnwindSafe) -> i32 {
    std::panic::catch_unwind(f).unwrap_or_else(|_| {
        set_last_error("internal panic at C ABI boundary");  // ERR_PANIC 也写 last_error（否则 9.5 "可读"不成立）
        ERR_PANIC
    })
}
```

**last_error 写入**：`block_on` 得到的 `Err(EngineError)` 在 map_err 里写进 `LAST_ERROR`（thread_local），返回错误码。`mako_last_error(out...)` 读 thread_local，不需句柄 —— create 失败路径同样写得进、取得到。
- **last_error 只记入口同步调用的错误**：`block_on` 在宿主调用线程执行，map_err 在同线程写 thread_local，宿主外部串行化（P1-4）保证取的是自己刚才那次。
- **后台 run task 的错误不走 last_error**：它经事件流 `Event::Error` 抵达宿主（与取消同路径）。last_error 与事件流错误两条道不混：入口失败查 last_error，运行期失败看事件流。

**poisoned engine 恢复（裁决 P0-2 二轮）**：后台 task panic 不进 `finalize`，core `active_run` 永留 → 同一 engine 再 submit/continue/resume 全返 `RunAlreadyActive`，engine 死。C ABI 不改 core 去救（零改动），而是定清宿主恢复路径：
```
poll 未见终态即 POLL_CLOSED  →  判为 poisoned
  → mako_run_destroy(run)
  → mako_engine_destroy(eng)
  → mako_engine_create(...)  得到新 engine（同 taskdir）
  → mako_task_status == Running  → mako_resume() 续上未完成的那轮
```
taskdir 的 journal 仍是 Running（panic 没写终态），新 engine replay 后 status==Running，resume 正好接得上。宿主不得对 poisoned engine 重试。

**约束对位自查**：
- opaque handle → `*mut MakoEngine`/`*mut MakoRun`，内部不暴露。✅
- 长度前缀 → 入参 `(ptr,len)`，出参见 §3。✅
- poll 队列不回调 → §3，宿主拉；无任何函数指针回调宿主。✅
- 不跨 FFI unwind → `ffi_guard`/`catch_unwind` 每函数套。✅
- 事件 JSON → §3，`serde_json::to_vec(&EventEnvelope)`。✅

## 3. 事件 poll（约束三的核心）

```rust
#[no_mangle]
pub extern "C" fn mako_poll_event(
    run: *mut MakoRun,
    out_buf: *mut u8, out_cap: usize,
    out_len: *mut usize,                       // 写回实际/所需长度
) -> i32 {
    ffi_guard(|| {
        let run = unsafe { &mut *run };
        match run.events.try_recv() {                       // 非阻塞，本就是队列
            Ok(env) => {
                let json = serde_json::to_vec(&env)?;       // Event 已 Serialize
                unsafe { *out_len = json.len(); }
                if json.len() > out_cap { return POLL_BUFFER_TOO_SMALL; }  // 需求3.4：不截断不丢
                // 注意：BufferTooSmall 时事件必须留在队列 —— try_recv 已取出，需用 peek 或暂存。
                // 实现：先 to_vec 再比长度；不足则把 env 暂存回 run.pending，下次 poll 先发 pending。
                unsafe { copy(out_buf, json) }
                POLL_OK
            }
            Err(TryRecvError::Empty) => POLL_EMPTY,          // 队列空但未关
            Err(TryRecvError::Disconnected) => POLL_CLOSED,  // 流终结
        }
    })
}
```

**BufferTooSmall 的正确处理（避免丢事件，一次钉死）**：`try_recv` 已把事件从队列取出，若缓冲不足不能直接丢。`MakoRun` 带一个 `pending: Option<Vec<u8>>` 暂存已序列化但未发出的事件；poll 先查 pending，有则先发 pending、按 cap 判断，无 pending 才 `try_recv`。这样扩容重试不丢事件。

**poll 三态**（需求3.2）：`POLL_OK`（取到）/ `POLL_EMPTY`（空未关，宿主稍后再 poll）/ `POLL_CLOSED`（流终结，本轮结束）。取消走 `Event::Error` 经 `POLL_OK` 正常发出，随后 run 终结 → 下次 poll `POLL_CLOSED`。

## 4. 控制面（decide / cancel）

```rust
mako_decide(run, call_id_ptr,len, decision_code) -> i32   // rt.block_on(handle.decide(call_id, Approve/Reject))
mako_cancel(run) -> i32                                     // rt.block_on(handle.cancel())  只发信号
```
`decision_code`：0=Reject,1=Approve（稳定枚举）。cancel 后宿主继续 poll 到 `Event::Error{"run cancelled"}` → `POLL_CLOSED`。

## 5. 状态/入口选择（需求 2.2）

```rust
mako_task_status(eng) -> i32   // task_view() → 状态码（MAKO_STATUS_*；非负）
```
宿主启动读 status：无历史→submit；终态→continue_task；Running→resume。映射 core `task_view().status`，宿主零回放——与 CLI 同纪律。

## 6. 错误码（需求 6，稳定枚举）

```
0   OK
-1  ERR_NULL_HANDLE
-2  ERR_INVALID_UTF8 / INVALID_ARG
-3  ERR_STATE_MISUSE      // TaskAlreadyStarted/NoRun/NotResumable 归此，细节进 last_error
-4  ERR_INTERNAL          // core 其它 EngineError
-5  ERR_PANIC             // ffi_guard 兜住的【入口代码】panic（非后台 task，裁决 P0-2）
poll: 1 POLL_OK / 2 POLL_EMPTY / 3 POLL_CLOSED / 4 POLL_BUFFER_TOO_SMALL
```
`mako_last_error(out_buf, out_cap, out_len)` 读 thread_local LAST_ERROR，**不带句柄参数**（裁决 P0-1：create 失败也能取）。不把 Rust 错误类型结构泄露给宿主。

## 7. 产物（需求 7）

- `Cargo.toml`：`[lib] crate-type = ["rlib","cdylib"]`。
- C 头：cbindgen 生成（配置 `cbindgen.toml`）或手写，声明 `mako_*` + 错误码。实现自选，属实现细节。
- CLI 的 Rust 直调走 rlib，不受影响；lib.rs 既有导出不动，只加 `pub mod cabi;`。

## 8. 零 runtime 改动核对（硬约束自查）

- engine/taskmemo/tools：不打开。grep 确认无改动。
- 新增全集中 `src/cabi/`（mod.rs + handles + funcs + errors）+ `lib.rs` 一行 `pub mod cabi;` + `Cargo.toml` crate-type。
- 绑定层只 `block_on` 转发既有 async API + serde 既有类型，无任何多轮/状态/消息逻辑。

## 9. 验证（轻）

- 集成测试在 Rust 侧**直接调 `extern "C"` 函数**（它们是普通 Rust 符号），用 fake 模型驱动：生命周期、三入口、poll 三态 + BufferTooSmall 不丢、decide/cancel。
- **入口 panic 不穿边界**：构造入口代码 panic（非后台 task）→ 收 ERR_PANIC + last_error（裁决 P0-2 收窄）。
- **异常断开可区分**：后台 task panic → poll 未见终态即 POLL_CLOSED，宿主判异常（不产 ERR_PANIC）。
- 不起真 Electron、不写临时脚本。真实 desktop 联调手动 dogfood。

## 10. 不做

同步阻塞等终态的 C 函数、语言专属高级 wrapper、流式、MCP/Skills、热重载。

## 11. 结构化错误（K5）

### 11.1 事件形状（additive）

```json
{"type":"error","message":"...","reason":"rate_limited","retryable":true,"http_status":429}
{"type":"action_result","call_id":"c1","detail_ref":{},"summary":"...","is_error":true,"error_reason":"worker_missing"}
```

- 新字段全部 `#[serde(default)]`：旧 JSON 无字段 → `reason=internal`、`retryable=false`、`http_status=null`、`error_reason=null`。
- 不新增 C 函数、不改既有函数签名；宿主仍按 `EventEnvelope` JSON 消费。

### 11.2 `ErrorReason` 与 `retryable`

| reason | retryable | 源头 |
|---|---|---|
| `rate_limited` | true | HTTP 429 |
| `endpoint_unreachable` | true | DNS/连接/TLS 失败；HTTP 502/503（保留 http_status） |
| `timeout` | true | model/tool/后台 run 超时；HTTP 408/504（保留 http_status） |
| `missing_key` | false | 未配置 api key |
| `auth_failed` | false | HTTP 401、普通／未知 403（窄模型范围例外见 model_unavailable） |
| `model_not_found` | false | 指向模型的 404 |
| `model_unavailable` | false | HTTP 403 且结构化 error.message 精确为 `This model is not available in your region.`、error.code 为数字 403；Auto 可换其他模型，手动不重试 |
| `unsupported_param` | false | 400 + unsupported/unknown parameter |
| `context_length_exceeded` | false | 上下文超限 |
| `context_budget_exceeded` | false | 完整请求的必要输入超出冻结上下文预算 |
| `budget_exceeded` | false | run 的推进轮数达到 max_turns；RunFinished.status=budget_exceeded，reason=max turns |
| `cancelled` | false | 用户取消 |
| `worker_missing` | false | worker 未启动/不可用 |
| `tool_failed` | false | 工具执行失败 |
| `outcome_unknown` | false | 工具已派发但无法证明外部副作用结果 |
| `internal` | false | panic/未知/协议错误 |

### 11.3 分类落点

- `ModelError::reason()/retryable()/http_status()`：集中把 transport/HTTP body 分类一次；engine 不重复解析文本。
- `engine`：`LoopOutcome::Failed` 携带结构化错误；`Cancelled → cancelled`、超时 → `timeout`、推进轮数用尽 → `budget_exceeded`、其余未知 → `internal`。新增原因不增加 C ABI 符号；旧宿主应保留未知 reason 的原始 message，不能把确定的资源限制解释为内部崩溃。
- `ToolOutput`：新增 `error_reason`；`ToolError::WorkerUnavailable` 由 confined worker 启动/通信失败产生 → `worker_missing`，其余工具失败 → `tool_failed`。
- `message` 只为人类阅读；`reason` 是壳侧唯一机器依据。
- HTTP 502/503/504 优先按 status 分类，不让 body 中的模型／参数／context 字样覆盖临时服务错误。retryable 表示后续调用者可重试，不触发立即重试或工具重放。stream → nonstream fallback 只修复协议异常或明确拒绝 stream 的 HTTP 400/405/422/501；服务不可用、限流、认证、context 和能力拒绝保持原错误。Core 不进行无限自动重试。

### 11.4 ABI 变更与兼容

- 变更性质：只给既有 JSON 事件增加可选字段；不新增/删除 C 函数，不改函数签名、返回码数值或事件 `type`。
- 新 core + 旧壳：旧壳按未知 JSON 字段忽略，行为不变；需要结构化错误时再升级壳。
- 旧 core + 新壳：新壳对缺失字段应用 `serde(default)`：`reason=internal`、`retryable=false`、`http_status=null`、`error_reason=null`。此时壳侧只显示原始 `message`，并提示 core 版本过旧，不自行从文本推断原因。
- 旧 journal：同样按默认值读取，不回写、不重写既有记录。
