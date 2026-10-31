# mako-core v6 交互式推进 — 任务（tasks）

> 对应 requirements / design。按依赖顺序。每条标注覆盖需求。
> 实现：core code agent。验证门槛：既有测试（含 v2 多轮、v3 C ABI）不回归；三块各有 fake 验收。

- [x] 1. 流式输出（块一）
  - [x] 1.1 `ModelClient` 加 `chat_stream(messages, tools, sink)`；保留 `chat`（非流式/回退）
  - [x] 1.2 `OpenAiClient.chat_stream`：请求 `stream:true`，解析 SSE 增量，文本 delta push 到 sink；**tool_calls 按 index 累积 arguments 分片成完整 JSON（洞2），arguments 不走 TextDelta，残缺中断→回退不执行**；累积成最终 ModelReply
  - [x] 1.3 engine：`Event::TextDelta{text}`；run_loop 用 chat_stream、sink emit TextDelta；一段完成按现有 append journal
  - [x] 1.4 **delta 不落 journal**（运行时事件）；journal 仍落最终文本
  - [x] 1.5 回退：chat_stream 失败 → chat 整段 → Text；**回退先发流式作废信号（StreamReset/delta 重置标记）让壳丢弃已显示 delta（洞7）**
  - [x] 1.6 单测：delta 累积=整段、delta 不落 journal、回退不崩
  - _需求：块一 1–5_

- [x] 2. 输入队列（块二）
  - [x] 2.1 core 持 per-task `InputQueue`（FIFO，**内存态、易失、不跨重启——洞3**）；`enqueue_input` 生成中入队、不立即执行
  - [x] 2.2 消费：当前 run 终态后队列非空 → 取队首走 continue_task，逐个消费
  - [x] 2.3 `cancel_queued` 移除未执行项
  - [x] 2.4 owner 在 core（per-task 状态）；壳只 enqueue/cancel/读快照
  - [x] 2.5 journal：排队项执行前不落、执行时 continue_task 落 RunStarted
  - [x] 2.6 单测：FIFO 按序、取消、core 单一真相
  - _需求：块二 1–4_

- [x] 3. steering（块三）
  - [x] 3.1 `ControlMessage::Steer{text}`；`steer(text)` 经 RunHandle control channel 送入
  - [x] 3.2 run_loop 下一个推进步前取 Steer，作为 user message 并进本轮 messages；**run 已终态时到达的 Steer 降级为队列项（洞4），不丢不报错**
  - [x] 3.3 **steering 消息 append journal**（`Steered{turn_id,text}`，当前 run 用户输入，回放可还原）；**落在两个 batch 之间、不落 batch 内部；同步 TaskView::from_journal/hydrate/latest_batch/batch_end 及 exhaustive match（洞1，与 v4 五轮卡点5 同源）**
  - [x] 3.4 steering ⊥ 队列：Steer 进当前 run 下一步；enqueue 进之后新 run；仅终态竞态时 Steer 降级队列项
  - [x] 3.5 steering 引发的步仍过 v4 审批/沙箱、计入 max_turns
  - [x] 3.6 单测：注入→下一步含引导→落 journal→resume 回放一致；与队列区分
  - _需求：块三 1–4_

- [x] 4. C ABI 增量（不改既有签名）
  - [x] 4.1 `Event::TextDelta` 变体经 poll 自动带出
  - [x] 4.2 新增 `mako_steer` / `mako_enqueue` / `mako_cancel_queued` / 队列快照查询
  - [x] 4.3 确认 v3 既有 C 函数签名全不变（grep 核）
  - _需求：块一5、块二/三的壳接口_

- [x] 5. 验收（fake，轻）
  - [x] 5.1 流式累积=整段、delta 不落 journal、回退；**tool_calls 分片按 index 累积成完整 JSON、残缺中断回退不执行（洞2）；回退发流式作废信号、壳不残留半截 delta（洞7）**
  - [x] 5.2 队列 FIFO + 取消 + core 单一真相；**重启后未执行队列项丢失（洞3，验证有意易失）**
  - [x] 5.3 steering 注入→下一步→落 journal→resume 回放一致；vs 队列区分；**Steered 落 batch 之间不破 batch_end/hydrate（洞1）；run 终态时 steer 降级队列项（洞4）**
  - [x] 5.4 安全/预算仍生效（steering 过审批、计 turns）
  - [x] 5.5 既有测试全绿（v2 多轮、v3 C ABI 不回归）
  - _需求：全部集成_

## 实现顺序
- 1 流式先做（独立、价值最直接——解决"等待像卡住"）。
- 2 队列（复用 v2 continue_task）。
- 3 steering（最深，碰 control channel + run_loop + journal）。
- 4 C ABI 增量汇总；5 验收。

## 可独立验收的完整能力（版本粒度）
交付：**用户与正在跑的 run 实时互动——流式看增量、生成中排队续发、生成中插话引导**。验收即任务 5，全 fake。

## 边界 / 不做
并行多 run、reasoning 展示、复杂队列调度。不改 v3 C ABI 函数签名（只加变体+新函数）。
