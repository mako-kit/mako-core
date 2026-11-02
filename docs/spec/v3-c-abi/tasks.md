# mako-core v3 C ABI — 任务（tasks）

> 对应 requirements / design。按依赖顺序，可增量编译验证。每条标注覆盖需求。
> 验证门槛：既有 85+ 测试不回归（Rust 直调）；C ABI 新用例全绿；engine/taskmemo/tools 零改动。
> 实现状态：已按 `src/cabi/` 与 C ABI 测试回勾（2026-10-30 接手盘点）。
> **冻结清单**：`docs/spec/v3-c-abi/abi-freeze.md`（头文件/实现/符号三向门禁：`tests/abi_manifest.rs`）。

- [x] 1. 工程准备
  - [x] 1.1 `Cargo.toml` 加 `[lib] crate-type = ["rlib", "cdylib"]`
  - [x] 1.2 建 `src/cabi/{mod.rs, handles.rs, funcs.rs, errors.rs}`，`lib.rs` 加 `pub mod cabi;`
  - [x] 1.3 守零改动：engine/taskmemo/tools 不打开（grep 门禁）
  - _需求：7、硬约束_

- [x] 2. 错误码 + 边界守卫
  - [x] 2.1 稳定错误码枚举（OK/NULL/INVALID_ARG/STATE_MISUSE/INTERNAL/PANIC + poll 四态）
  - [x] 2.2 `ffi_guard`（catch_unwind 包每个 C 函数，panic → ERR_PANIC）
  - [x] 2.3 `mako_last_error`（**线程本地 thread_local、不带句柄**，裁决 P0-1）：最近错误消息（长度前缀 UTF-8）；EngineError → 错误码 + LAST_ERROR 写入。last_error 只记入口同步错误；后台运行期错误走事件流 `Event::Error`
  - [x] 2.4 **ffi_guard 只兜入口 panic**（裁决 P0-2）；后台 task panic 不在此保证内，不产 ERR_PANIC。**ERR_PANIC 分支也写固定文案 last_error**（code 指出，否则验收 9.5 "可读"不成立）
  - _需求：6_

- [x] 3. 句柄生命周期
  - [x] 3.1 `MakoEngine`（engine + 自持 multi-thread tokio Runtime）/ `MakoRun`（handle + events + rt + pending 暂存）。**last_error 不挂句柄**，是线程本地 thread_local（同步项，纠正旧稿）
  - [x] 3.2 `mako_engine_create(config_json, len, out_engine) -> i32`（**返回码+出参**，裁决 P0-1；api_key 只读 env；config 含 `image_support` 默认 false，裁决 A 的 load 兼容）/ `mako_engine_destroy`（标准裸指针契约：null 安全，释放后不得再用/再 destroy，裁决 P0-3）
  - [x] 3.3 `mako_run_destroy`（含关事件队列；同 P0-3 契约）；**C 头写明一个 taskdir 同时只允许一个 engine**（code 指出）
  - [x] 3.4 **句柄线程亲和**（裁决 P1-4 + P0-1 收紧）：同一句柄全部调用 + 对应 last_error 必须同一线程（不提供加锁跨线程），core 不加锁；写进 C 头注释
  - _需求：1、4.4_

- [x] 4. 提交与推进
  - [x] 4.1 `mako_submit(engine,goal,len,out_run)` / `mako_continue_task(...)` / `mako_resume(engine,out_run)`（**resume 不接 goal**，已核）：`rt.block_on` 转发 core 三入口 → `*mut MakoRun`。只接 `goal` 文本（裁决 A，不开图片入口）
  - [x] 4.2 `mako_task_status`：映射 `task_view().status`，宿主选入口零回放
  - [x] 4.3 入口误用 → STATE_MISUSE + last_error（TaskAlreadyStarted/NoRun/NotResumable），不 panic
  - _需求：2_

- [x] 5. 事件 poll（约束三核心）
  - [x] 5.1 `mako_poll_event`：`try_recv` → serde JSON 长度前缀；三态 OK/EMPTY/CLOSED
  - [x] 5.2 **BufferTooSmall 不丢事件**：pending 暂存已序列化事件，下次 poll 先发 pending；返回所需长度供扩容重试
  - [x] 5.3 确认 core 不回调宿主线程（无函数指针回调；事件只经 poll 拉）
  - _需求：3_

- [x] 6. 控制面
  - [x] 6.1 `mako_decide`（call_id 长度前缀 + decision_code 0/1）→ `handle.decide`
  - [x] 6.2 `mako_cancel` → `handle.cancel()`；取消走 `Event::Error` 由 poll 正常发出 → 随后 CLOSED
  - _需求：4_

- [x] 7. 交接导出/导入
  - [x] 7.1 `mako_export`（upto_seq → envelope JSON 长度前缀）映射 `Engine::export`
  - [x] 7.2 `mako_load` 映射 `load`/`load_json`（空 taskdir）；复用既有 base64 envelope，不另造序列化
  - _需求：5_

- [x] 8. 产物
  - [x] 8.1 C 头生成（cbindgen 或手写）：全部 `mako_*` + 错误码枚举
  - [x] 8.2 确认 CLI 的 Rust 直调（rlib）不回归；lib.rs 既有导出不动
  - _需求：7_

- [x] 9. 验收测试（fake / 轻验证）
  - [x] 9.1 生命周期：create→submit→poll 到 Done→destroy，无泄漏
  - [x] 9.2 三入口经 C ABI 与 Rust 直调语义一致（fake 模型）
  - [x] 9.3 poll 三态 + BufferTooSmall 返回所需长度不丢事件
  - [x] 9.4 decide y/n 两路；cancel 后 poll 到 `Event::Error{"run cancelled"}` → CLOSED
  - [x] 9.5 入口 panic 不穿边界：入口代码 panic → ERR_PANIC + last_error 可读、进程不炸（**不测后台 task panic→ERR_PANIC**，裁决 P0-2）
  - [x] 9.5b 异常断开可区分：后台 task panic → poll 未见终态即 POLL_CLOSED，宿主判异常
  - [x] 9.5c poisoned 恢复（裁决 P0-2 二轮）：panic 后同 engine submit 返 `RunAlreadyActive` → destroy run+engine → 重新 create → `mako_resume` 续上 Running journal
  - [x] 9.6 export/import 经 C ABI 等价 Rust 直调
  - [x] 9.6b 裁决 A 兼容：含图 TaskMemo 的 load 不拒绝；config `image_support=true` 时 resume 带图历史不报 UnsupportedImages
  - [x] 9.7 既有 85+ 测试全绿（Rust 直调不回归）
  - [x] 9.8 安全：grep 确认 api_key 不出现在 config_json/事件/日志
  - _需求：全部的集成验证_

- [x] 10. 结构化错误（K5）
  - [x] 10.1 `Event::Error` 增 `reason/retryable/http_status`（`serde(default)`），`ActionResult` 增 `error_reason`
  - [x] 10.2 `ErrorReason` 固定 12 项 + `retryable()` 映射
  - [x] 10.3 model 源头分类（HTTP/transport/缺 key/上下文/参数）并保留 message 可读
  - [x] 10.4 engine 源头分类（cancel/timeout/unknown）
  - [x] 10.5 tool 源头分类（`worker_missing` vs `tool_failed`）
  - [x] 10.6 默认 cred_denylist 加 `~/.mako/auth.json`
  - [x] 10.7 C 头事件契约 + 12 项映射单测 + 旧 JSON 兼容测试
  - _需求：8_

---

## 实现顺序

- 任务 1→2 先立产物形态 + 错误/守卫地基（后续每个 C 函数都套 ffi_guard）。
- 3→4→5 建起 create/submit/poll 主链（desktop 驱动一轮的最小闭环）。
- 6 控制面、7 交接补齐。
- 8 产物、9 验收收尾。

## 可独立验收的完整能力（版本粒度自证）

交付一个新能力维度：**core 第一次能被非 Rust 宿主经 C ABI 驱动跑通一轮（submit→poll 事件→确认/取消→终态），且 Rust 直调不回归**。这是 desktop 的硬前置。验收门槛即任务 9，全程 fake、不依赖真实宿主。

## 边界 / 不做

- 零 runtime 改动；绑定层无业务逻辑。
- 不做同步阻塞等终态 API、语言专属 wrapper、流式、MCP/Skills、热重载。
- C ABI 是增量，与 CLI 的 Rust 直调并存。
