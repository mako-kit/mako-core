# mako-core MVP — 设计（design）

> 对应 `requirements.md`。本文件把需求落成 Rust 的模块结构、数据类型、trait 接口与推进循环。
> 原则：读薄——先给骨架与第一性，砍掉未进 MVP 的外围。类型用自解释命名。

## 1. 分层与 crate 结构

单 crate、多模块（MVP 不拆多 crate，避免过早切分）：

```
mako-core/
  src/
    lib.rs            // 对外 API：Engine::new / submit / step 事件流
    engine.rs         // 推进循环（需求 1）
    taskmemo/
      mod.rs
      taskline.rs     // append-only journal（需求 2）
      detailbook.rs   // content-addressed blob store（需求 3）
      envelope.rs     // schema envelope + 导出/加载（需求 4）
    tool/
      mod.rs          // Tool trait + Registry（需求 5）
      builtin/
        fs.rs         // 文件读写（需求 6）
        http.rs       // 网络请求
        shell.rs      // 命令行执行
    model/
      mod.rs          // ModelClient trait（需求 7）
      openai.rs       // OpenAI 兼容实现
    event.rs          // Engine → 宿主 的事件流
```

owner 分明：
- **TaskMemo（taskline + detailbook + envelope）**：持久任务状态，owner 是 core，设备无关。
- **engine 内的 per-run 运行时状态**：messages 视图、当前轮次、预算计数——per-run、可丢弃、不回写 TaskMemo。
- **model client / tool 的外部句柄**：资源，有生命周期，由宿主注入。

## 2. 核心数据类型

### 2.1 控制面与事件流（Engine ↔ 宿主）

MVP **非流式**（裁决 D1）：模型一次返回完整文本或 tool_calls，不做 token 增量。流式移 v1.1。

控制面用 `submit -> (RunHandle, EventStream)`（裁决 D2）。宿主通过 handle 回传确认、取消、导出；事件带 `run_id + seq` 供去重与断线恢复。

```rust
/// 提交任务，拿到控制句柄 + 事件流
impl Engine {
    pub async fn submit(&self, goal: String) -> Result<(RunHandle, EventStream), EngineError>;
}

pub struct RunHandle { /* run_id + 内部控制通道 */ }
impl RunHandle {
    pub async fn decide(&self, call_id: &str, d: Decision) -> Result<(), EngineError>;
    pub async fn cancel(&self) -> Result<(), EngineError>;
    pub fn status(&self) -> RunStatus;
    pub async fn export(&self, upto_seq: Option<u64>) -> Result<Envelope, EngineError>; // D6
}

/// 事件外层带 run_id/seq（裁决 D2）
pub struct EventEnvelope { pub run_id: String, pub seq: u64, pub event: Event }

pub enum Event {
    Text          { text: String },          // 非流式整段（D1）
    ActionRequest { call_id: String, tool: String, args: serde_json::Value },
    NeedConfirm   { call_id: String, tool: String, args: serde_json::Value },
    ActionResult  { call_id: String, detail_ref: DetailRef, summary: String, is_error: bool }, // P1：带 summary 供 CLI 显示
    Done          { answer: String, turns: u32 },
    Error         { message: String },
}

pub enum Decision { Approve, Reject }

/// run 终局状态（cancel/budget 也要落账，见 §3）
pub enum RunStatus { Running, Done, Cancelled, Failed, BudgetExceeded, Interrupted }
```

**控制面边界行为（需在实现中定义）**：宿主断开、确认超时、重复 decide、decide 的 call_id 已失效时，engine 的处理；MVP 取「超时 = 视为未决、标 Interrupted」「重复/失效 decide = 忽略并告警」。

### 2.2 DetailBook：内容寻址 blob

```rust
/// 指向 DetailBook 中一条原文的引用（TaskLine 里只存它，不存原文）——需求 2.5 / 3
pub struct DetailRef {
    pub key: String,      // sha256(content) 的十六进制
    pub bytes: u64,       // 原文大小
    pub kind: DetailKind, // FileRead / HttpBody / ShellOutput / Rejected / ToolError ...
}

pub enum DetailKind { FileRead, HttpBody, ShellOutput, Rejected, ToolError } // P1：拒绝/错误用独立 kind

/// 所有方法返 Result（P1：磁盘失败要可上报）
pub trait DetailBook {
    fn put(&mut self, kind: DetailKind, content: &[u8]) -> Result<DetailRef, DetailError>; // 3.1/3.2
    fn get(&self, key: &str) -> Result<Vec<u8>, DetailError>;                               // 3.3
    fn verify(&self, key: &str) -> Result<(), DetailError>;                                 // 3.4
}
```

MVP 实现 `FsDetailBook`（崩溃安全，修 review 1.7）：
- blob 落 `<taskdir>/details/<sha256>`；**写临时文件 + fsync + rename + fsync 目录**，杜绝半截 blob。
- 已存在的 blob **先 verify 再复用**，坏 blob 不被静默复用。
- key 必须是合法 sha256 hex，**拼路径前校验**，防 `../` 穿越。

### 2.3 TaskLine：append-only journal

事件集按裁决 D4 补全——关键是必须有「模型响应批次」这个事实（`AssistantAction`），且它在执行任何 tool 之前落盘，否则一次多 tool call 崩溃后会丢 pending、恢复不可靠。

```rust
/// 每条带 seq；只追加不覆盖（需求 2.1/2.2）
pub struct Journaled { pub seq: u64, pub event: TaskEvent }

pub enum TaskEvent {
    RunStarted   { run_id: String, goal: String, run_number: u32 },
    TurnStarted  { turn_id: u32 },
    /// 模型一次返回的完整批次；执行任何 tool 前必须先落盘（恢复据此算 pending）
    AssistantAction { turn_id: u32, text: Option<String>, tool_calls: Vec<ToolCall> },
    ConfirmationDecision { turn_id: u32, call_id: String, decision: Decision },
    ToolResulted { turn_id: u32, call_id: String, detail: DetailRef, is_error: bool },
    FinalAnswer  { text: String },
    RunFinished  { status: RunStatus, reason: Option<String> }, // cancel/budget 也必须落账
}

pub trait TaskLine {
    /// 追加并 fsync（需求 2.2/2.3）；返回分配的 seq
    fn append(&mut self, ev: TaskEvent) -> Result<u64, TaskLineError>;
    /// 顺序读出全部事件用于回放（需求 2.4 / 4）；损坏不静默吞
    fn replay(&self) -> Result<Vec<Journaled>, TaskLineError>;
}

/// 由 replay 折叠出的「当前真相」——只读视图，不持久化
pub struct TaskView {
    pub goal: String,
    pub status: RunStatus,
    pub last_seq: u64,
    pub turns: u32,
    pub actions: Vec<ActionRecord>,       // 已完成动作 + 结果引用
    pub pending_calls: Vec<ToolCall>,     // AssistantAction 里尚无 ToolResulted 的调用
    pub done: Option<String>,             // 终止回答（若已完成）
}
```

MVP 实现 `FsTaskLine`：journal 落 `<taskdir>/taskline.jsonl`，每行一个 `Journaled`（JSON Lines），append + fsync。回放 = 逐行解析 + 折叠成 TaskView；**最后一行不完整 → 截断并告警；非末行损坏 → 报错**（见验收）。

### 2.4 TaskMemo envelope + 导出/加载

裁决 D6：wire format 用 **JSON + base64**（`Vec<u8>` 直接进 JSON 会变海量数字数组，不可用）；导出到稳定 seq；加载只允许空 taskdir（不隐式合并）。

```rust
pub struct Envelope {
    pub schema_version: u32,   // 需求 4.1/4.5
    pub payload: TaskMemoPayload,
}

/// 交接单位 = journal + 细节清单 + 选中 blobs（架构 §2.3）
pub struct TaskMemoPayload {
    pub snapshot_upto_seq: u64,         // 导出截止的稳定 seq（D6）
    pub taskline: Vec<Journaled>,       // 主线日志（到 snapshot_upto_seq 为止）
    pub manifest: Vec<DetailRef>,       // DetailManifest：清单（key + 元信息）
    pub blobs: Vec<BlobEntry>,          // 选中随身带的原文，base64 编码
}
pub struct BlobEntry { pub key: String, pub content_b64: String, pub bytes: u64 }

pub const SCHEMA_VERSION: u32 = 1;
```

- **export(upto_seq)**：只导到稳定 seq（运行中导出或 idle 时导出）；manifest 覆盖 journal 引用到的全部 key，MVP 同机把这些 blob 全带上。
- **load 校验**：schema_version 匹配（否则 Err，需求 4.5）、manifest 与 journal 引用一致、每个 blob 的 sha256 与 key 一致、无重复 key、无缺失 blob、**目标 taskdir 必须为空**（非空则拒绝，不合并）。

### 2.5 Tool 契约

```rust
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value, // JSON Schema
    pub idempotent: bool,              // 预留（需求 5.4），MVP 不据此做对账
}

/// 工具输出保留元信息（P1：不丢 http status/shell exit/stderr/mime）
pub struct ToolOutput {
    pub content: Vec<u8>,              // 原文 → engine 存 DetailBook
    pub kind: DetailKind,
    pub is_error: bool,
    pub summary: String,               // 供 CLI/事件显示的短摘要
    pub metadata: serde_json::Value,   // http status/headers、shell exit code 等
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> &ToolSpec;
    /// 是否需确认，按参数动态判断（P1：read 不确认、write 确认）
    fn needs_confirm(&self, args: &serde_json::Value) -> bool;
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, ToolError>;
    /// 预留取消钩子（需求 5.4），MVP 默认空实现
    fn cancel(&self) {}
}

pub struct ToolRegistry { /* name -> Box<dyn Tool> */ }
```

内置工具（需求 6，按 P1 拆分）：`read_file`（不确认）、`write_file`（确认）、`http_request`（确认）、`shell`（确认）。
执行边界（P1，必须定义，否则不可复现）：`workspace_root`（文件/shell 的根）、各工具 timeout、最大输出字节、UTF-8/二进制处理策略。

### 2.6 模型接入

```rust
/// P1：OpenAI 可同时返回 text + tool_calls，用结构体而非 either/or
pub struct ModelReply {
    pub text: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}
pub struct ToolCall { pub call_id: String, pub name: String, pub args: serde_json::Value }

#[async_trait]
pub trait ModelClient: Send + Sync {
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<ModelReply, ModelError>;
    // MVP 非流式（裁决 D1）；chat_stream 移 v1.1
}
```

终止判定（D1 下）：`tool_calls` 为空且有 `text` → 终止回答；否则执行 tool_calls 后续循环。
MVP 实现 `OpenAiClient`（OpenAI 兼容协议，base_url + key + model，作为注入的资源——需求 7.2）。

## 3. 推进循环（engine，需求 1）

最小核心伪代码。关键改动：`AssistantAction` 执行任何 tool 前落盘（D4）；工具结果**全文注入**模型视图、同时**存 DetailBook**（D3）；cancel/budget 都 append `RunFinished`（D5）。

```rust
// per-run 运行时状态：messages 视图 + turn。恢复时由 replay 重建，不依赖内存
async fn run(engine, goal) -> Result<()> {
    let run_id = new_id();
    taskline.append(RunStarted { run_id, goal, run_number })?;    // 先落账
    let mut messages = hydrate(&taskline.replay()?);              // 由主线渲染视图
    let mut turn = view.turns;                                    // 恢复时从 journal 续（P1：turns 持久化）

    loop {
        if engine.cancel_requested() {                            // 需求 1.6
            taskline.append(RunFinished { status: Cancelled, reason: None })?;
            return Ok(());
        }
        if turn >= engine.max_turns {
            taskline.append(RunFinished { status: BudgetExceeded, reason: Some("max turns") })?;
            emit(Error { message: "budget exceeded" }); return Ok(());
        }
        turn += 1;
        taskline.append(TurnStarted { turn_id: turn })?;

        let reply = engine.model.chat(&messages, &engine.tools.specs()).await?;

        // D4：先把「模型响应批次」整体落盘，再执行任何 tool
        taskline.append(AssistantAction { turn_id: turn, text: reply.text.clone(), tool_calls: reply.tool_calls.clone() })?;
        if let Some(t) = &reply.text { emit(Text { text: t.clone() }); }

        if reply.tool_calls.is_empty() {                          // 需求 1.2：无 tool = 终止
            let answer = reply.text.unwrap_or_default();
            taskline.append(FinalAnswer { text: answer.clone() })?;
            taskline.append(RunFinished { status: Done, reason: None })?;
            emit(Done { answer, turns: turn }); return Ok(());
        }

        for c in reply.tool_calls {                               // 逐个执行本批
            let tool = engine.tools.get(&c.name);
            if tool.needs_confirm(&c.args) {                      // 需求 6.4，按参数动态
                emit(NeedConfirm { call_id: c.call_id.clone(), tool: c.name.clone(), args: c.args.clone() });
                let d = handle.await_decision(&c.call_id).await;  // 经 RunHandle.decide 回传（D2）
                taskline.append(ConfirmationDecision { turn_id: turn, call_id: c.call_id.clone(), decision: d })?;
                if d == Reject {
                    let dref = detailbook.put(Rejected, b"user rejected")?;  // 独立 kind（P1）
                    taskline.append(ToolResulted { turn_id: turn, call_id: c.call_id.clone(), detail: dref.clone(), is_error: true })?;
                    messages.push(tool_msg(&c.call_id, "用户拒绝执行"));
                    emit(ActionResult { call_id: c.call_id, detail_ref: dref, summary: "rejected".into(), is_error: true });
                    continue;
                }
            }

            let out = match tool.execute(c.args).await {          // 需求 6.5：失败不崩
                Ok(o)  => o,
                Err(e) => ToolOutput { content: e.to_string().into_bytes(), kind: ToolError, is_error: true, summary: e.to_string(), metadata: json!({}) },
            };
            let dref = detailbook.put(out.kind, &out.content)?;   // 原文入书（事实源）
            taskline.append(ToolResulted { turn_id: turn, call_id: c.call_id.clone(), detail: dref.clone(), is_error: out.is_error })?;
            // D3：视图里注入全文（不是只给 hash），超上限则截断预览 + DetailRef
            messages.push(tool_msg_fulltext(&c.call_id, &out.content, MAX_INLINE /* 256 KiB */, &dref));
            emit(ActionResult { call_id: c.call_id, detail_ref: dref, summary: out.summary, is_error: out.is_error });
        }
    }
}
```

关键点（讲本质）：
- **AssistantAction 先落盘**：有了「模型本轮要调哪几个 tool」这个事实，崩在第 2 个 tool 后，回放能算出第 3 个是 pending，不丢（修 review 1.4）。
- **全文注入 vs 事实源分离（D3）**：喂模型的 `messages` 放工具结果全文（超 256 KiB 截断），DetailBook 另存全文原件。前者是可丢弃视图，后者是事实源，互不替代。
- **先 append 再推进**：每个事实先 journal + fsync 才做下一步；恢复按 §3.1 的表。
- **cancel / budget 落账**：都 append `RunFinished`，恢复时能区分正常结束与异常停止（D5）。

### 3.1 恢复语义（裁决 D5）

MVP 保证：**journal 级不重复写入；未确认/非幂等的 pending 动作不自动重放；不承诺外部副作用 exactly-once**（副作用对账在 v2）。按最后一条 journal 事件决定恢复行为：

| 最后事件 | 恢复行为 |
|---|---|
| `RunStarted` / `TurnStarted` | 重新调模型（模型调用无外部副作用） |
| `AssistantAction` 有 pending call | 不自动执行；重发确认或标 `Interrupted`，交宿主 |
| `ConfirmationDecision` 无 `ToolResulted` | 同上，不自动执行 |
| `ToolResulted` | 继续下一轮模型调用 |
| `FinalAnswer` / `RunFinished(Done)` | 完成，不续跑 |
| `RunFinished(Cancelled/Failed/BudgetExceeded)` | 不续跑 |
| 最后一行 JSONL 不完整 | 截断该行并告警；非末行损坏则报错 |

## 4. MVP 刻意不做（对应架构 §6.5）

压缩/BM25（hydrate 直接全带最近事件，窗口够用即可）、MCP、Skills、多模型运行时切换、C ABI、跨端并发、WorkspaceBinding、迁移器、GC/脱敏、副作用对账。留接口位，不实现。

## 5. 测试与验证

### 5.1 验证纪律（轻，不许写重）

目标是证明 TaskMemo 立得住，不是追覆盖率。验证一律遵守：

- **只对 TaskMemo 三件（journal / detailbook / envelope）写扎实单测**——它们是核心命题、纯本地、快。
- **engine 用 fake 替身跑集成测试**，只覆盖验收清单那几条关键路径（闭环、恢复、handoff、拒绝、取消、预算）。
- **工具内部细节、模型适配器、真实网络不写自动化测试**；它们大多在测 std/OS/网络，无信息增量。
- **验证靠断言，不靠截图、不靠临时验证脚本、不靠贴一堆输出。** core 是 Rust 库、无 UI，验证即断言预期的 `TaskView` / blob / 报错，禁止用「跑脚本 + 人看输出」代替断言。
- **真实模型只手动 dogfood 一次**（task 12.2），人看一眼对不对，不沉淀成验证框架。
- 不为边角 case 堆测试。缺的用户会提，多的要花力气删。

### 5.2 测试可控性（review 1.8，必须有 seam 否则 kill-9 / handoff 测不了）

- `ModelClient` / `Tool` 提供测试替身（FakeModel 按脚本返回、FakeTool 返回固定输出），确定性 CI 用替身。
- engine 加 **fault hook**（`after_append`、`before_model_call`、`after_tool`），仅在 test/feature 下启用，用来精确控制 kill 时机。
- CLI 加 `--crash-after-event <seq>` 或独立测试 binary，供 kill-9 集成测试。

## 6. 依赖（最小）

`tokio`（含 `rt-multi-thread`/`macros`/`fs`/`process`/`sync`）、`serde` + `serde_json`、`reqwest`（http 工具 + 模型调用）、`sha2` + `hex`（内容寻址 key）、`base64`（envelope blob 编码）、`async-trait`、`thiserror`、`uuid`（run_id）。
dev：`tempfile`（临时 taskdir）、`wiremock`（假模型/http）、`assert_cmd`（CLI 集成测试）。
不引入上下文压缩、向量库、数据库。
