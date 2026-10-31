# mako-core v6 交互式推进（流式 + steering + 输入队列）— 需求（requirements）

> 范围：把 core 从"非流式、一问一答、跑到终态才接下一条"升级为"流式输出 + 生成中可继续输入（队列）+ 生成中可插话引导（steering）"。
> 上位依据：`../../../../docs/arch/mako-core架构决策-v1.md`、`../../../../docs/arch/review原则.md`。
> 前置：MVP / v1 / v2 / v3（C ABI）；与 v4（安全）、v5（MCP/Skills）正交。
> 实现：core 的 code agent。

## 为什么是一个版本

三件事同属"交互式推进"这一个能力维度——**让用户和正在跑的 agent 实时互动**，而不是"发一条、等整段、再发下一条"：
- **流式**：模型输出逐步可见（现在整段返回，等待期像卡住）。
- **输入队列**：生成中还能打字，发送后排队，当前轮消费完再执行。
- **steering**：生成中插话，引导正在跑的 run（不必等它结束）。

三者共享"run 不再是一次性黑盒、而是可观测可干预的过程"这同一本质。合一个版本（第十二条）。

## 现状（要改的起点）

- **非流式**：MVP 裁决 D1 把流式推迟（`TextDelta`→`Text`）。`OpenAiClient.chat` 一次整段返回，engine 一次 `emit(Event::Text{整段})`。
- **一次性 run**：一个 goal 跑到终态；生成中无法接收新输入。
- 壳侧：desktop 生成中输入框被锁（这正是本版本要解除的）。

## 三块（一期范围）

### 块一：流式输出（TextDelta）

需求：
1. `ModelClient` SHALL 支持流式：新增流式 chat 接口（如 `chat_stream`），逐步产出文本增量 + 工具调用。非流式保留兼容（流式失败可回退整段）。
2. `OpenAiClient` SHALL 支持 OpenAI 兼容的流式（SSE `stream: true`），解析增量。**tool_calls 的流式累积（洞2）**：function call 按 `index` 分片、`arguments` 逐 chunk 拼成完整 JSON，SHALL 按 index 累积，流结束后才得完整 tool_calls；**tool_call 的 arguments 不逐片 emit TextDelta**（只文本 content 走 TextDelta）；**流中断致 arguments 残缺 → 本轮失败走回退，不拿残缺 arguments 执行工具**。
3. engine SHALL 新增 `Event::TextDelta{text}`（增量）；`Event::Text` 保留为"一段完成"的语义或由 delta 累积。壳按 delta 实时渲染。**回退时丢弃已显示 delta（洞7）**：回退前若已 emit 若干 delta，回退后整段可能不一致（模型非确定性）→ SHALL 先发"本轮流式作废"信号（`StreamReset` 或 delta 带重置标记），壳清掉已渲染流式预览再按整段重渲，不留半截作废文本。
4. **TaskMemo 不受流式影响**：journal 仍落"一轮的最终文本/动作"（delta 是运行时渲染事件，不逐条落 journal——它是过程不是事实）。回放时按既有 Text/FinalAnswer，不依赖 delta。
5. C ABI：`Event::TextDelta` 经既有 poll 事件队列传出（它已是 serde JSON 事件流，加个变体即可，不改 C 函数签名）。

### 块二：输入队列（生成中可继续输入）

需求：
1. 生成中（run 未终态）SHALL 允许宿主继续提交输入；这些输入 SHALL 排入一个**队列**，当前 run 终态后**按序**逐个作为下一轮 goal 执行（复用 v2 的 continue_task 语义）。
2. 队列的 owner SHALL 在 core（不是壳各自维护）——换壳行为一致。壳只管"提交"和"看到队列状态"。
3. 队列项 SHALL 可被用户取消（终态前移除未执行项）。
4. 队列与 TaskMemo：排队中的输入在执行前不进 journal（还没成为 run）；执行时按 continue_task 正常落 RunStarted。**队列易失、不跨重启（洞3）**：crash/重启后未执行的排队项全丢（排队项非事实，与 delta 不落同理）；core 不持久化队列，壳若要"重启记住未发"自留草稿。

### 块三：steering（生成中插话引导）

需求：
1. SHALL 支持在**当前 run 运行中**注入一条用户消息，引导正在跑的推进（不等它终态）。
2. **语义裁决（架构要定清，这是本块的命门）**：steering 注入的消息是"对当前 run 的额外上下文/引导"，在**下一个推进步（下一轮模型调用）**被纳入 messages，而非开启新 run。它 SHALL 落 journal（作为当前 run 的一条用户输入事件），保证回放一致。
   - **journal 事件与 v4 batch 边界一致（洞1，与 v4 五轮卡点5 同源）**：新增的 steering 事件（如 `Steered{turn_id, text}`）SHALL 同步 v4 已改的消费点 `TaskView::from_journal`/`hydrate`/`latest_batch`/`batch_end` 及 exhaustive match；**事件落在两个 batch 之间（下一个 batch 起点），不落 batch 内部**，否则误判边界/错位还原。v6 实现时若 v4 已把 SCHEMA_VERSION bump 到 2，Steered 变体并入 v2，不再单独 bump。
   - **终态竞态（洞4）**：steer 到达时 run 已终态（无下一步接收）→ SHALL **降级为一个输入队列项**（等价"排下一条"），不丢弃、不报错；壳反馈能看出被降级。
3. steering ⊥ 队列：队列是"排在当前 run 之后的新 goal"；steering 是"注入当前 run 内的引导"。两者不同，壳 UI 要能区分（如"追加到当前"vs"排队下一条"）；仅终态竞态时 steer 降级为队列项。
4. steering 与安全/预算：注入的引导仍受 v4 审批/沙箱、受 max_turns 预算约束。

## 硬约束（review 卡点）

- **owner 在 core**：流式事件、队列、steering 注入全在 core；壳只提交 + 渲染 + 看状态。壳零业务逻辑不变。
- **TaskMemo 完整性**：流式 delta 不逐条落 journal（过程非事实）；steering 消息落 journal（它是当前 run 的真实输入）；队列项执行时才落 journal。回放语义不被破坏。
- **C ABI 签名不变**：只加 `Event` 变体 + 可能加队列/steering 的入口函数；不破坏 v3 已放行的函数形状（新增函数可以，改签名不行）。
- **向后兼容**：非流式路径保留（流式失败回退）；不启用 steering/队列时行为等价 v2。

## 验收测试清单（fake 模型，轻验证）

- [ ] 流式：fake 模型逐步吐 delta → engine emit `TextDelta` → 累积等于整段；journal 只落最终文本不落每个 delta。
- [ ] 流式回退：流式失败 → 回退非流式整段，不崩。
- [ ] 输入队列：run 中提交第二、三条 → 排队 → 当前终态后按序执行（经 continue_task）；中途取消未执行项生效。
- [ ] 队列 owner 在 core：两个壳/两次提交，队列状态一致（core 单一真相）。
- [ ] steering：run 中注入引导 → 下一个推进步 messages 含该引导 → 落 journal → resume 回放一致。
- [ ] steering ≠ 队列：注入引导进当前 run；排队 goal 开新 run，两者区分正确。
- [ ] 安全/预算：steering 引导仍过审批、仍计入 max_turns。
- [ ] 既有测试不回归（含 v2 多轮、v3 C ABI）。

## 不做（一期边界）
- 并行多 run（steering 不是并发跑多轮，是注入当前轮）。
- 流式的 reasoning/thinking 内容展示（reasoning 另议，见下）。
- 复杂队列调度（优先级/重排）；一期只做 FIFO + 取消。

## 关联（reasoning，待定）
用户提过"不展示思考过程"。reasoning（思考内容）是模型输出的另一种形态，与流式相关但独立。**一期不做 reasoning 展示**；若要做，另起（解析 reasoning_content + 作为独立事件/折叠区）。本 spec 聚焦 流式文本 + 队列 + steering。
