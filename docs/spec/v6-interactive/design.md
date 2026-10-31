# mako-core v6 交互式推进 — 设计（design）

> 对应 requirements。读薄，只给骨架。
> 一句话：**流式 = model 出 delta、engine 加 TextDelta 事件（delta 不落 journal）；队列 = core 持一个 FIFO，当前 run 终态后按序 continue_task；steering = 往运行中 run 的控制通道送一条用户消息，下一个推进步并进 messages 并落 journal。三者 owner 全在 core。**

## 1. 流式（块一）

```rust
// model trait 加流式
#[async_trait]
pub trait ModelClient {
    async fn chat(&self, messages, tools) -> Result<ModelReply, ModelError>;          // 保留（非流式/回退）
    async fn chat_stream(&self, messages, tools, sink: &mut dyn DeltaSink) -> Result<ModelReply, ModelError>;
    // 流式逐步 push 文本 delta 到 sink，结束返回完整 ModelReply（text+tool_calls 累积）
}
```
- `OpenAiClient.chat_stream`：请求 `stream:true`，解析 SSE，每个 chunk 的文本 push 给 sink，累积成最终 ModelReply。
- **tool_calls 的流式累积（洞2，钉死）**：OpenAI 流式下 function call 不是一次到达——`tool_calls` 按 `index` 分片，`name` 通常首片给全、`arguments` 逐 chunk 拼成完整 JSON 字符串。`chat_stream` SHALL 按 `index` 把各 tool_call 的 arguments 分片累积成完整串，流结束（`finish_reason`）后才得到完整 tool_calls，并入最终 ModelReply。
  - **tool_call 的 arguments 不逐片 emit TextDelta**（它不是给用户看的文本，是结构化调用）；只有文本 content 的 delta 走 TextDelta。
  - **累积不全/流中断**：若流在 `finish_reason` 前断、tool_call arguments 是残缺 JSON → 视为本轮失败，走回退（chat 非流式重取整段），不拿残缺 arguments 执行工具。
- engine run_loop：有流式则用 chat_stream，sink 把每个**文本** delta `emit(Event::TextDelta{text})`；一段完成后按现有逻辑 append journal（FinalAnswer/AssistantAction）。
- **delta 不落 journal**：TextDelta 是运行时事件，只走事件流给壳渲染。journal 落的还是最终文本（回放语义不变）。
- 回退：chat_stream 失败 → 退 chat 整段 → emit Text（现有）。
- **回退要让壳丢弃已显示的 delta（洞7）**：回退前可能已 emit 若干 TextDelta 给壳显示，但回退后非流式整段可能与已显示的不一致（模型非确定性）。故回退 SHALL 先 emit 一个"本轮流式作废"的信号（如 `Event::TextDelta` 带重置标记，或新增 `Event::StreamReset`），让壳清掉本轮已渲染的流式预览，再按整段 Text 重渲。不能让壳留着半截作废的流式文本 + 整段 Text 并存。
- C ABI：`Event::TextDelta` 是 `Event` 的新变体，serde 自动进 poll 的 JSON 事件块，**C 函数签名不变**。

## 2. 输入队列（块二）

```rust
// core 持一个 per-task 的输入队列
struct InputQueue { items: VecDeque<TaskInput> }  // FIFO
```
- 入口：生成中（run 未终态）宿主调 `enqueue_input(input)` → 推进 InputQueue，不立即执行。
- 消费：当前 run 到终态后，engine 若队列非空 → 取队首 → 走 `continue_task`（v2 既有）开下一轮；逐个消费直到空。
- 取消：`cancel_queued(index/id)` 移除未执行项。
- owner 在 core：队列是 core 的状态（per-task，随 engine）；壳只调 enqueue/cancel/读队列快照。
- journal：排队项执行前不落；执行时 continue_task 正常落 RunStarted。
- **队列易失、不跨重启（洞3，钉死）**：排队项执行前不落 journal，意味着 **crash/重启后未执行的排队项全丢**——这是有意的取舍：排队项还不是 run、不是事实（与"delta 不落"同理，过程非事实）。不为队列做持久化。重启后恢复的是 journal 已落的 run，不含待执行队列。壳侧若要"重启后还记得没发的"由壳自己留草稿，不是 core 的事。
- C ABI：加 `mako_enqueue` / `mako_cancel_queued` / 队列快照查询（新增函数，不改既有签名）。

## 3. steering（块三）

```rust
// 往运行中 run 的控制通道送引导消息（复用现有 control channel，加一种消息）
enum ControlMessage { Decision{..}, Cancel, Steer{ text: String } }  // 新增 Steer
```
- 入口：run 运行中宿主调 `steer(text)` → 经 RunHandle 的 control channel 送 `Steer{text}`。
- engine run_loop 在**下一个推进步开始前**取出待处理的 Steer 消息，作为一条 user message 并进本轮 messages，并**append 一条 journal 事件**（当前 run 的用户输入，保证回放时下一步能看到这条引导）。
- **语义（裁决）**：steering 不开新 run、不是新 goal——它是"对当前 run 的追加引导"，在当前 run 的 journal 里作为一条 user 输入落账。回放时 hydrate 自然把它作为那一步的 user 消息还原。
- **steering 事件与 v4 batch 边界/消费点的一致（洞1，钉死——与 v4 五轮卡点5 同源）**：新增的 steering journal 事件（如 `TaskEvent::Steered{turn_id, text}`）SHALL 同步 v4 已改的所有消费点——`TaskView::from_journal`/`hydrate`/`latest_batch`/`batch_end` 及 exhaustive match。关键：**Steered 落在两个 batch 之间（推进步的边界处），不得落在一个 batch 内部**（否则 `batch_end` 会误判边界、`hydrate` 会把它当成错位的输入）。它是"下一步的 user 输入"，位置就在下一个 batch 的起点。若 v6 实现时 v4 已 bump SCHEMA_VERSION 到 2，新增 Steered 变体一并在 v2 内（不再单独 bump）。
- **终态竞态（洞4，钉死）**：用户 steer 的瞬间 run 可能刚到终态（run_loop 已结束，无"下一个推进步"接收）。裁决：**run 已终态时到达的 Steer SHALL 转成一个输入队列项**（等价"排队下一条"），不丢弃、不报错——因为"给已结束的 run 追加引导"在语义上就等于"开下一轮"。壳收到的反馈里应能看出它被转成了队列项（避免用户以为注入了当前 run）。
- steering ⊥ 队列：Steer 进**当前** run 的下一步；enqueue 进**之后**的新 run。两条不同通道、不同语义；仅终态竞态时 Steer 降级为队列项（上条）。
- 安全/预算：Steer 引发的下一步仍过 v4 审批/沙箱；仍计入 max_turns。

## 4. journal 落点总表（TaskMemo 完整性，钉死）
| 事件 | 落 journal? | 理由 |
|---|---|---|
| TextDelta（流式增量） | **否** | 运行时过程，非事实；回放靠最终文本 |
| 最终 Text / FinalAnswer / AssistantAction | 是（现有） | 一轮的事实 |
| steering 注入的 user 消息 | **是** | 它是当前 run 的真实输入，回放要还原 |
| 排队的 input（未执行） | 否 | 还不是 run |
| 排队 input 执行时 | 是（continue_task 的 RunStarted） | 成为新 run |

## 5. C ABI 增量（不改既有签名）
- 新增 `Event::TextDelta` 变体（poll 自动带出）。
- 新增函数：`mako_steer(run, text)`、`mako_enqueue(engine, input)`、`mako_cancel_queued(...)`、队列快照查询。
  - **handle 层级（洞5）**：`mako_steer` 挂 **run** handle——它针对"正在跑的那个 run"；`mako_enqueue`/`mako_cancel_queued` 挂 **engine** handle——队列是 per-task、跨 run 存在，不属某个 run。终态竞态下 steer 降级为队列项（§3 洞4）由 core 内部处理，壳仍调 `mako_steer`。
- v3 已放行的函数签名**全不变**；只加新函数 + 新事件变体。

## 6. 验证（轻）
- fake 模型支持"逐步吐 delta"：验流式累积、delta 不落 journal、回退。
- 队列 FIFO + 取消 + core 单一真相。
- steering：注入 → 下一步 messages 含引导 → 落 journal → resume 回放一致。
- steering vs 队列区分；安全/预算仍生效；既有不回归。

## 7. 不做
并行多 run、reasoning 展示、复杂队列调度。
