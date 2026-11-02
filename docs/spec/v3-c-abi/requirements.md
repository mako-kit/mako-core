# mako-core v3 C ABI（Host Protocol 绑定层）— 需求（requirements）

> 范围：把 core 已有的 Rust async API，暴露成一层**语言无关宿主可调用的 C ABI**，让非 Rust 宿主（Electron desktop 为首个）能驱动 core。
> 上位依据：`../../../../docs/arch/mako-core架构决策-v1.md` §4（Host Protocol + C ABI 五约束，已冻结）、`../../../../docs/arch/review原则.md`（§二边界、§十二版本粒度）。
> 前置：MVP / v1 / v2 均已验收提交（`d313675`）。
> 定调：**从 v3 起，core 全面优先面向 desktop。** C ABI 是 desktop 这个最重要载体的硬前置——desktop 是非 Rust 宿主，只能经 C ABI 调 core。

## 为什么是一个独立版本（版本粒度自证，对齐第十二条）

C ABI 是一个可独立验收的新能力维度：**core 第一次能被非 Rust 宿主驱动**。它不改 core 的推进语义，只新增一层绑定——但这层是 desktop/mobile 全系壳的唯一入口，换人也认得出是"让外部语言调得动核"这件独立的事。成立。

不与 v4（Skills+MCP）合并：那是"接外部能力进来"，这是"把 core 暴露出去"，方向相反、互不依赖。

## 架构定调（§4 已冻结，本版本把"约束"落成"实现"）

core 先定义**语言无关的 Host Protocol**，C ABI 只是它的一种绑定。五条约束不可违反：
1. **opaque handle**：宿主拿不透明句柄，不碰 core 内部结构。
2. **长度前缀字符串**：跨 FFI 的字符串/事件按长度前缀传，不依赖 NUL 结尾。
3. **事件队列 + poll**：core→宿主经事件队列，宿主主动 poll；**core 线程绝不回调宿主线程**。
4. **不跨 FFI unwind**：panic 不穿过 C ABI 边界。
5. **具体 async 模型 / 内存 ownership 细节**属本实现阶段裁决（§4 原话"属实现阶段"）。

## 关键事实（已核 core 真实形状，本版本据此）

- `EventStream` 内部即 `mpsc::UnboundedReceiver<EventEnvelope>`，已有 `recv/try_recv/close`——**天然是队列**，poll 模型几乎零改造。
- `Event` 已 `Serialize`（serde `tag="type"`）——跨边界直接 JSON 序列化成长度前缀字节块，不手搓 `repr(C)` 结构。
- `Engine`/`RunHandle` 都 `Clone` + `Arc` 共享——opaque handle 包 `Box<Engine>`/`Box<RunHandle>`，ownership 清晰。

**由此 v3 是一层薄绑定**：不改 core runtime，只新增 `src/cabi/` 把已有 async API 包成 C 函数。

## 明确不做（边界）

- ❌ 改 engine/taskmemo/tools 的推进语义或内部结构。v3 只加绑定层。
- ❌ 在 C ABI 里塞业务逻辑（多轮判定、消息构造等）——那是 core 内部已有的，绑定层只转发。
- ❌ 生成特定语言的高级 binding（TS 类型、C++ wrapper）。v3 只出 C 头 + 动态库；语言侧 wrapper 由各宿主（desktop code agent）做。
- ❌ 流式 token、MCP/Skills、热重载。流式归 v1.1、能力接入归 v4。
- ❌ 同步阻塞式 API。宿主通过 submit + poll 事件推进，不提供阻塞等待终态的 C 函数。
- ❌ **图片输入入口（裁决 A：v3 只做纯文本 C ABI）**。core v1 的多模态（`submit_input`/`continue_task_input`/`TaskInput.images`）暂不在 v3 暴露 C 入口；v3 的 submit/continue 只接 `goal` 文本。图片输入入口归后续版本（随 v4 或单列）。
  - **但含图 TaskMemo 的 load 不拒绝（A 的子裁决）**：跨端交接可能载入带图 TaskMemo，load SHALL 不因含图而失败。为避免 resume 时 `OpenAiClient` 默认 `image_support=false` 导致 `UnsupportedImages`，config JSON SHALL 暴露 `image_support` 开关（默认 false；载入带图任务要续写时宿主置 true）。这是 v3 对 v1 多模态的最小兼容面——只保证"存量带图任务能被 load+resume"，不开新的图片**输入**入口。

---

## 需求 1：生命周期与句柄（opaque handle）

**用户故事**：作为宿主，我要能创建一个 engine、用完释放，全程只持有不透明句柄。

验收标准：
1. SHALL 提供 `mako_engine_create(config_json: *const u8, len, out_engine: *mut *mut MakoEngine) -> i32`：成功写 opaque handle 到 `out_engine` 并返回 OK；失败返回错误码、`out_engine` 置 null。**返回码形式而非返回指针**（裁决 P0-1：create 失败时没有 engine 可挂 last_error，错误经**线程本地 thread_local** 诊断取，见需求 6）。config JSON 字段**分两组**（已核 core 真实结构）：
   - **EngineConfig 侧**：`taskdir`/`workspace_root`/`system_prompt`/`max_turns`/各 timeout（`EngineConfig::new(taskdir)` 已给合理默认，JSON 只需覆盖要改的）。
   - **ModelClient 侧**：`base_url`/`model`/`image_support`（默认 false，裁决 A 的 load 兼容面）属构造 `OpenAiClient`，**不是 EngineConfig 字段**；api_key 经 env（`MAKO_API_KEY`）、不进 JSON。
   - create 内部：先据 JSON 建 `OpenAiClient`（base_url/model/env key）→ `default_registry(tool_config)` → `Engine::new(config, Arc<model>, registry)`。
2. SHALL 提供 `mako_engine_destroy(*mut MakoEngine)`：释放 engine。**C ownership 契约（裁决 P0-3，标准裸指针）**：对 null 安全；调用后该指针即失效，宿主 SHALL NOT 再使用或再次 destroy（重复 destroy 是宿主违约，非 core 保证）。engine/run 两个 destroy 同口径。
3. 句柄 SHALL 不透明：宿主看不到也不依赖内部字段布局。
4. api_key SHALL 只从进程环境读取（`MAKO_API_KEY`），SHALL NOT 出现在 config_json、句柄、事件、日志里（对齐原则第十）。

## 需求 2：提交与推进（宿主 → 内核）

**用户故事**：作为宿主，我要能首轮 submit、终态后 continue、Running 时 resume，拿到一个 run 句柄与事件队列。

验收标准：
1. SHALL 提供 `mako_submit(engine, goal, len, out_run)` / `mako_continue_task(engine, goal, len, out_run)`（接 goal 长度前缀 UTF-8）与 `mako_resume(engine, out_run)`（**不接 goal**，`Engine::resume()` 本无参数，已核）→ 产出 opaque `MakoRun`（绑定 RunHandle + EventStream）。语义与 core 三入口一致（submit=首轮 / continue_task=终态后续轮 / resume=Running 轮）。
2. SHALL 提供 `mako_task_status(*mut MakoEngine) -> status_code`（或经 task_view JSON）：宿主启动即可读 status 选入口，映射 core `task_view().status`，宿主零回放。
3. 入口误用（submit 非空 / continue 空 task / resume 非 Running）SHALL 返回明确错误码，映射 core 的 `TaskAlreadyStarted`/`NoRun`/`NotResumable` 等，SHALL NOT panic。
4. run 句柄 SHALL 提供 `mako_run_destroy`：释放 run 绑定资源（含关闭事件队列）；对 null 安全。
5. 同一 engine 同时只允许一个活跃 run（core `active_run` 已保证）：宿主在前一个 run 未终结时再 submit/continue → C ABI 转发 core 的 `RunAlreadyActive` 错误码，SHALL NOT 额外记账或静默。
5b. **同一 taskdir 同一时刻只允许一个 engine（已核，code 指出）**：core `active_run` 是 engine 实例内的锁、非 taskdir 级锁；两个 `mako_engine_create` 指向同一 taskdir 会各自看到空闲、并发写坏同一 journal。C 头 SHALL 写明：一个 taskdir 同时只允许一个 engine；销毁序为 `mako_run_destroy` → `mako_engine_destroy`；跨 engine/跨端并发不属 v3 保障。
6. **句柄线程契约：线程亲和（裁决 P1-4 + P0-1 二轮收紧）**：同一 `MakoEngine` / `MakoRun` 句柄的**全部 C 调用，以及对应的 `mako_last_error`，SHALL 发生在同一线程**。不提供"自行加锁跨线程"选项——因为 last_error 是 thread_local，跨线程取不到刚才的错误（见需求 6）。core 不在句柄内部加锁。desktop 宿主本就单线程 JS 调 FFI，天然满足。此契约 SHALL 写进 C 头注释。不同 engine 句柄之间、不同线程各自持有不同 engine 无约束。

## 需求 3：事件队列 + poll（内核 → 宿主）

**用户故事**：作为宿主，我在自己的事件循环里主动 poll core 的事件，core 不回调我的线程。

验收标准：
1. SHALL 提供 `mako_poll_event(*mut MakoRun, out_buf, out_cap, out_len) -> poll_code`：非阻塞取下一条事件，写成**长度前缀的 JSON 字节块**（序列化 core `EventEnvelope`，含 `Event`）。
2. poll_code SHALL 区分三态：取到一条 / 暂无（队列空但 run 未终结）/ 流已终结关闭。宿主据此驱动自己的循环与"本轮结束"判定。宿主据"CLOSED 前是否收到过 Done/Error"区分正常终态关闭与后台异常断开（见需求 6.3）。
3. core SHALL NOT 通过回调/函数指针主动调宿主线程（§4 约束三）；事件只经此 poll 拉取。
4. 缓冲区不足（事件 JSON 超 out_cap）SHALL 返回所需长度、不截断不丢事件，宿主扩容重试。
5. 取消在事件流里 SHALL 表现为 `Event::Error{message:"run cancelled"}`（已核 core finalize 语义），不是独立 cancel 事件；宿主 drain 到 Done/Error 即本轮终态。

## 需求 4：确认与取消（控制面）

**用户故事**：作为宿主，收到需确认事件时我回 approve/reject；用户要取消时我发取消。

验收标准：
1. SHALL 提供 `mako_decide(*mut MakoRun, call_id: 长度前缀, decision_code)`：映射 `RunHandle::decide(Approve/Reject)`。
2. SHALL 提供 `mako_cancel(*mut MakoRun)`：映射 `RunHandle::cancel()`；只发信号、不等终态；宿主须继续 poll 到终态事件（需求 3.5）。
3. 确认判定逻辑 SHALL 全在 core（`Tool::needs_confirm`）；C ABI 只转发决定，不新增判定。

## 需求 5：交接导出/导入（可选但 spec 内定清）

**用户故事**：作为宿主，我要能导出/导入 TaskMemo 做跨端交接。

验收标准：
1. SHALL 提供 `mako_export(*mut MakoEngine, upto_seq, out...)`：映射 `Engine::export`，产出 envelope JSON（长度前缀）。
2. SHALL 提供 `mako_load`（或经 create 的 load 变体）：映射 `load`/`load_json`，载入 envelope 到空 taskdir。
3. base64 blob 经 envelope 既有格式，C ABI 不另造序列化（复用 core 的 `export_taskmemo`/`load_taskmemo`）。

## 需求 6：错误与不 unwind（§4 约束四）

**用户故事**：作为宿主，C ABI 入口函数不会把 panic 炸穿 FFI 边界，我总能拿到错误码；后台 run 若异常终止，我能感知到是异常断开。

验收标准：
1. **不 unwind 的范围收窄为"C ABI 入口代码"（裁决 P0-2）**：所有 `mako_*` 函数体 SHALL 用 `catch_unwind` 兜住**入口代码自身**的 panic，转错误码返回，不穿边界。**返回 `ERR_PANIC` 时 SHALL 同时写一条可读 last_error（固定文案即可，不要求 panic payload）**（code 指出：否则验收 9.5 的"可读"不成立）。
2. **后台 run task 的 panic 不属本保证**：core `spawn_run` 的后台 task（真实 model/tool 执行处）panic 时，tokio 终止该 task、事件队列断开；C ABI **不**为此产出 `ERR_PANIC`（那需改 core runtime，违反零改动硬约束）。宿主经 poll 的 `POLL_CLOSED` 感知。
3. **异常断开必须可区分正常终态（补 P0-2 的闭环）**：宿主须能分辨"收到 Done/Error 后流关闭"（正常终态）与"未见任何终态事件流就断开"（后台异常）。见需求 3.2 的 poll 语义——`POLL_CLOSED` 前是否出现过终态事件由宿主记账；core 保证正常路径必发 Done/Error，故"无终态即 CLOSED"即异常信号。
3b. **异常断开后 engine 视作 poisoned，恢复路径必须定清（裁决 P0-2 二轮）**：已核 core `active_run` 只在 `finalize` 尾部清空；后台 task panic 不进 finalize，`active_run` 永留该 run_id，之后同一 engine 的 submit/continue/resume 一律返 `RunAlreadyActive`，engine 实际不可再用。零 runtime 改动前提下，**恢复契约 SHALL 为**：宿主检测到异常断开（3 的"无终态即 CLOSED"）后，SHALL `mako_run_destroy` + `mako_engine_destroy`，重新 `mako_engine_create`，再按 taskdir 里仍为 Running 的 journal 走 `mako_resume` 继续。此契约 SHALL 写进 C 头 + 验收。宿主 SHALL NOT 对同一 poisoned engine 重试。
4. SHALL 提供 `mako_last_error(out_buf, out_cap, out_len) -> i32`：取最近一次错误的可读消息（长度前缀 UTF-8），**线程本地（thread_local）存储、不需句柄参数**（裁决 P0-1：create 失败也能取；配合需求 1.6 线程亲和，取的是本线程刚才那次）。
5. 错误码 SHALL 是稳定枚举（成功/空句柄/无效参数/状态误用/内部错误/入口 panic/缓冲不足/流终结…），文档化；不把 Rust 错误类型细节泄露给宿主。

## 需求 7：产物形态

**用户故事**：作为宿主构建，我要一个动态库 + 一个 C 头文件就能链接。

验收标准：
1. core crate SHALL 能产出 `cdylib`（+ 保留 `rlib` 给 CLI 的 Rust 直调），经 Cargo `crate-type` 配置。
2. SHALL 产出一份 C 头（手写或 cbindgen 生成，实现自选），声明全部 `mako_*` 函数与错误码枚举。
3. Rust 直调路径（CLI 用）SHALL 不受影响：C ABI 是增量，lib.rs 既有导出不动。

## 需求 8：结构化错误（K5，宿主零文本推断）

**用户故事**：作为宿主，我要直接拿到机器可读的错误原因与是否可重试，不靠猜 message 文本。

验收标准：
1. `Event::Error` SHALL 增加 `reason: ErrorReason`、`retryable: bool`、`http_status: Option<u16>`；三字段均 `#[serde(default)]`，旧事件/journal JSON 缺字段时 SHALL 仍可反序列化，`reason` 默认 `internal`、`retryable` 默认 false、`http_status` 默认 null。
2. `Event::ActionResult` SHALL 增加 `error_reason: Option<ErrorReason>`；仅 `is_error=true` 时有语义，`serde(default)` 保证旧 JSON 可读。
3. `ErrorReason` SHALL 是固定 12 项枚举，序列化为 snake_case：`missing_key / auth_failed / rate_limited / endpoint_unreachable / model_not_found / unsupported_param / context_length_exceeded / cancelled / timeout / worker_missing / tool_failed / internal`。
4. `retryable` SHALL 由 core 在源头判定：`rate_limited / endpoint_unreachable / timeout` 为 true，其余为 false。宿主 SHALL NOT 自行按 message 或 reason 重算重试策略。
5. 分类 SHALL 发生在错误产生处（model client / engine / confined worker），不靠宿主或壳侧正则：
   - model：401/403 → `auth_failed`；429 → `rate_limited`；指向模型的 404 → `model_not_found`；400 且响应含 unsupported/unknown parameter → `unsupported_param`；上下文超限 → `context_length_exceeded`；DNS/连接/TLS → `endpoint_unreachable`；超时 → `timeout`；缺 key → `missing_key`。
   - engine：用户取消 → `cancelled`；模型/后台 run 超时 → `timeout`；panic/未知 → `internal`。
   - tools：工具自身执行失败 → `tool_failed`；worker 未启动/不可用 → `worker_missing`。
6. `reason` 只承载机器语义；`message` 保持人类可读，且 SHALL NOT 包含 api_key。
7. 默认 `cred_denylist` SHALL 包含 `~/.mako/auth.json`（与 `~/.mako/mako.config.json` 同级保护）。

## 硬约束（review 卡点）

- **零 runtime 改动**：engine/taskmemo/tools 推进语义不变；C ABI 只转发已有 API。
- **五约束逐条可查**：opaque handle / 长度前缀 / poll 队列不回调 / 不跨 FFI unwind / 事件 JSON。
- **边界层无业务逻辑**：绑定层不做多轮判定、消息构造、确认决策——全在 core。
- **安全**：api_key 只经 env，不进 JSON/句柄/事件/日志。

## 验收测试清单（轻验证，对齐第九条）

- [ ] 生命周期：create → submit → poll 到 Done → destroy，无泄漏（Rust 侧集成测试直接调 C 函数）。
- [ ] 三入口经 C ABI：submit/continue_task/resume 语义与 Rust 直调一致（fake 模型驱动）。
- [ ] 事件队列：poll 三态正确；缓冲不足返回所需长度不丢事件；core 不回调宿主线程。
- [ ] 确认/取消：decide y/n 两路；cancel 后 poll 到 `Event::Error{"run cancelled"}`，本轮终态成立。
- [ ] 入口不 unwind：构造一个在 C ABI 入口代码触发 panic 的场景（如传入破坏性参数使入口逻辑 panic）→ 该 `mako_*` 返回 ERR_PANIC、进程不炸、`mako_last_error` 可读。**不测后台 task panic→ERR_PANIC**（裁决 P0-2 已排除）。
- [ ] 异常断开可区分：后台 run task panic → poll 在未收到 Done/Error 的情况下返回 POLL_CLOSED，宿主可据此判异常。
- [ ] poisoned 恢复：后台 panic 后同一 engine 再 submit 返 `RunAlreadyActive`；destroy run+engine → 重新 create → `mako_resume` 能继续 taskdir 里的 Running journal（验证恢复契约闭环）。
- [ ] 导出/导入经 C ABI 等价于 Rust 直调。
- [ ] 产物：cdylib + 头文件生成；CLI 的 Rust 直调不回归（既有 85+ 测试全绿）。
- [ ] 安全：全链路 grep 确认 api_key 不出现在 config_json/事件/日志。
- [x] 错误结构化：12 项 reason 各有映射单测；retryable/http_status 正确；旧 JSON 缺字段可读；取消/tool 失败/worker 不可用路径各自命中 reason。
