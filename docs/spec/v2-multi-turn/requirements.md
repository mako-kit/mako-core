# mako-core v2 多轮续写 — 需求（requirements）

> 范围：让同一个 TaskMemo 支持多轮 goal —— 一轮 run 终结后，在同一 task 上追加下一个 goal、复用已回放的历史继续 ReAct。
> 为什么现在做：这是 mako-cli MVP "持续对话" 的 core 依赖（CLI spec 需求 0）；也是所有壳（desktop/mobile）多轮的共同地基，必须在 core 一次做对。
> 上位依据：`../../../../docs/arch/mako-core架构决策-v1.md`（§2.1 TaskMemo）、`../../../../docs/arch/review原则.md`（§三 早期做对、§十一 review 粒度）。
> 前置：v1（tools + multimodal）已验收。

## 本质（设计前提）

多轮对话 = **同一 TaskMemo 上追加第 N 个 goal，基于回放出的全部历史继续 ReAct**。它动的是 TaskMemo 的事件序列与回放语义，owner 在 core，壳无权实现。TaskLine 是 append-only、`RunStarted.run_number` 字段已预留多 run 形状——本增量是放开入口、补全回放，不是新造状态模型。

## 问题现状（要改的那道闸）

`Engine::submit_input` 当前对非空 journal 直接拒：

```rust
if !entries.is_empty() { return Err(EngineError::TaskAlreadyStarted); }
```

MVP 验收 `submit_rejects_a_second_goal` 固化了这个行为。结果：一个 task 只能有一个 goal，第二轮对话进不去。

## 目标

1. 同一 TaskMemo 支持多轮：上一轮终结后，可追加新 goal 开启下一轮 run，共享 TaskLine / DetailBook。
2. 新一轮 run 的上下文 = 回放全部历史（含此前各轮的 goal / 动作 / 结果 / 答案）。
3. 三个入口语义清晰、互不重叠：`submit`（首轮）/ `continue_task`（续轮）/ `resume`（接未完成轮）。

## 明确不做

- ❌ 会话分叉 / 多分支（一个 task 一条线性 TaskLine，不做树）。
- ❌ 跨 task 的上下文引用、历史压缩/摘要（压缩是运行时视图的事，不在本增量）。
- ❌ 多模态、工具、MCP/Skills 相关（v1 已覆盖或后续）。
- ❌ 壳层改动（CLI 另有 spec）。

---

## 需求 1：续写入口 `continue_task`

**用户故事**：作为壳，我要在一轮 run 终结后，于同一 TaskMemo 上提交下一个 goal，复用全部历史继续执行。

验收标准：
1. SHALL 提供 `Engine::continue_task(goal: String) -> Result<(RunHandle, EventStream), EngineError>`，并 SHALL 提供带图的 `continue_task_input(TaskInput)`（复用 v1 归一化，不新造路径）。
2. `continue_task` SHALL 要求 goal 非空（空 → `InvalidGoal`）。
3. WHEN 当前 TaskMemo 无历史（空 task）THEN `continue_task` SHALL 报错（`NoRun` 或等价）——首轮必须走 `submit`，不用续写入口。
4. WHEN 上一轮仍 `Running` THEN `continue_task` SHALL 报错（`UnfinishedRun`）——未完成的轮只能 `resume`，不能叠新 goal。
5. WHEN 上一轮已终结 THEN `continue_task` SHALL 追加新一轮：append `RunStarted{run_number = 上一轮 + 1, goal, images}`，启动 run。
6. **终态集合（钉死）SHALL 为 `{Done, Failed, Cancelled, BudgetExceeded, Interrupted}`**；`Idle` 只表示空 task、不是终态（空 task 走 `NoRun`，见需求 1.3）。`Interrupted`（确认超时等）SHALL 可续写，走需求 5 的 pending 闭合路径。
7. WHEN 历史不可回放（旧轮引用的图 blob 缺失、坏图等）THEN `continue_task` SHALL 返回明确错误、SHALL NOT append 新 `RunStarted`——不把一个注定 hydrate 失败的轮续上去。

## 需求 2：入口分流语义（submit / continue_task / resume 三者边界）

**用户故事**：作为架构，我要三个入口语义正交，壳只按"当前 task 状态"选其一，不自己回放判断。

验收标准：
1. `submit` SHALL 只用于空 task（保持现状：非空 → 仍报错，但错误语义见需求 4）。
2. `continue_task` SHALL 只用于"有历史且上一轮已终结"。
3. `resume` SHALL 只用于"上一轮 Running"（保持现状）。
4. 三者 SHALL 基于同一份 `task_view().status` 可判定；core SHALL 暴露足够状态让壳零回放地选入口（status 已满足）。

## 需求 3：多轮回放归一化（本增量的真·核心，非"仅核对"）

**用户故事**：作为用户，第二轮里 Agent 要记得第一轮干了什么，且回放出的上下文对模型合法。

> 为什么是核心：v1 的 journal 落账方式在**单轮**下无害（Done 后不再调模型），但一旦多轮回放就非法——重复答案、空 assistant、未闭合 tool_calls 都会让 OpenAI 兼容端拒绝或上下文错乱。hydrate 必须做**读取时归一化**，且必须对 **v1 已产生的旧 journal** 同样生效（不能只管新写的）。

验收标准：
1. `hydrate()` SHALL 回放整条 TaskLine（跨多个 `RunStarted`）为完整 messages 序列：各轮 goal(user) → 动作(assistant) → 结果(tool) → 答案(assistant) 顺序拼接。
2. **一条模型回复最多产出一条 assistant 消息**。具体归一化（读取时，对旧 journal 亦生效）：
   - `AssistantAction` 无 text 且无 tool_calls → SHALL 跳过（不产出 `content=null` 的空 assistant）。
   - `FinalAnswer` 若与紧邻前一条 assistant 同文且该 assistant 无 tool_calls → SHALL NOT 重复产出（修 v1 "Done 答案落两遍"）。
3. **未闭合 tool_calls SHALL 在回放前闭合（带 resume 豁免 + 作用域匹配）**：任一 `AssistantAction{tool_calls}` 若某 call 缺对应 `ToolResulted`、且**不属于当前 Running run 的待执行 batch**，hydrate SHALL 为它产出一条合成 `tool` 消息，使 `assistant(tool_calls)` 与 `tool` 一一对应。对旧 journal 亦生效。两条硬约束：
   - **resume 豁免**：resume 时当前 Running run `latest_batch.pending` 的 call 马上由 `execute_batch` 执行，SHALL NOT 合成占位——否则与随后的真实结果形成同一 call 两条 tool 消息，破坏 v1 kill-9 恢复。
   - **匹配键 SHALL 为 `(turn_id, call_id)`**，不得只用 `call_id`（空 id fallback `call_{index}` 跨轮会重名，只按 call_id 会让 run1 缺失被 run2 同名结果误闭合）。
4. 新一轮 run SHALL 在此完整、合法历史之上继续，而非只看本轮 goal。
5. 多轮 turn 预算 SHALL 以**本轮 run** 为界计（`current_run_turns` 按当前 run 的 `RunStarted` 起算，历史轮 turn 不计入本轮预算）。
6. 既有单轮闭环与 v1 全部测试 SHALL 不回归。

## 需求 4：终态 pending 闭合（新写 journal 侧，与需求 3.3 配对）

**用户故事**：作为架构，我要任何新写出的终态 run 都是"可直接回放"的——不把未闭合 tool_calls 的修复全压到读取侧。

> 分工：**写侧（本需求）保证新数据干净；读侧（需求 3.3）兜底修复 v1 旧数据。** 两侧都要有：写侧治本、读侧兼容历史。

验收标准：
1. finalize 在 append `RunFinished`（Cancelled/Interrupted/Failed/BudgetExceeded 等含 pending 的终态）前，SHALL 对本轮所有未闭合 pending calls 逐条补 `ToolResulted`（kind 如 `Rejected`/`ToolError`，reason "run ended before execution"）。
2. pending call 缺 `turn_id` 时，SHALL 从最后一条未闭合 `AssistantAction` 取其 `turn_id`。
3. 补闭合后 `TaskView.pending_calls` SHALL 为空；该 journal SHALL 可被 hydrate 直接回放、无需读侧修复。
4. 读侧（需求 3.3）与写侧（本需求）SHALL 幂等共存：写侧已闭合的不被读侧重复补。

## 需求 5：验收语义调整（动 v1/MVP 的既有断言）

**用户故事**：作为架构，我要把"第二个 goal 一律拒"的旧断言，改成"按状态分流"的新断言，且不破坏其真正想保护的东西（未完成轮不能叠 goal）。

验收标准：
1. MVP 的 `submit_rejects_a_second_goal` SHALL 调整语义：`submit` 对非空 task 仍拒（职责收窄为"仅首轮"），但"第二个 goal"的正确路径 SHALL 由 `continue_task` 覆盖并新增用例验证。
2. SHALL 保留"Running 轮不能叠新 goal"的保护（由 `continue_task` 的 `UnfinishedRun` 承接）。
3. 调整 SHALL 限定在断言语义层面，不削弱崩溃恢复/未完成轮保护。

## 需求 6：v2 必须消费 v1 journal（迁移，非仅新写）

**用户故事**：作为架构，我要 v2 对线上已存在的 v1 journal 也正确——它们都带重复 final answer，部分带未闭合 pending。

验收标准：
1. 需求 3 的读取时归一化（跳空 assistant / 不重复 FinalAnswer / 闭合 pending）SHALL 对 **v1 形状的旧 journal** 生效，不只对 v2 新写的。
2. 测试 SHALL 直接构造 v1 形状 journal（重复 answer、带 pending、空 assistant）验证归一化，而非只测 engine 新写出的 journal。
3. 旧 journal 的 pending 闭合 SHALL 在读侧完成（旧 `RunFinished` 已落，无法回头改写）；读侧闭合为合成消息，不改写 journal。

---

## 验收测试清单

- [ ] 空 task 调 `continue_task` → `NoRun`。
- [ ] `submit`→Done 后 `continue_task` → 新一轮 `run_number==2`、启动成功。
- [ ] 第二轮 hydrate 含第一轮 goal/动作/结果/答案（上下文贯穿）。
- [ ] 上一轮 Running 时 `continue_task` → `UnfinishedRun`；`resume` 仍可恢复。
- [ ] **精确序列断言（非"含"）**：Done→continue 后第一轮 answer 恰好出现一次；空模型回复 Failed→continue 后无 `content=null` 的空 assistant。
- [ ] **pending 闭合**：Cancelled / Interrupted（含 pending）→ continue（append 新 RunStarted 后）每个 `tool_call_id` 都有对应 `tool` 消息；export/load 后仍成立。
- [ ] **resume 不重复合成（P0 回归）**：resume 一个含 pending 的 crashed batch → 模型视图每个 call **只有一条真实 tool 消息**，不含 "run ended before execution"；对照 continue 一个终态 pending → 才出现合成消息。
- [ ] **跨轮同名 call_id（P1）**：run1、run2 都有 `call_0`，run1 有结果 / run2 缺失 → 只给 run2 合成；反向亦然。
- [ ] **终态覆盖**：Failed（含 pending）与 BudgetExceeded 边界都能 continue。
- [ ] **迁移**：直接构造 v1 形状 journal（重复 answer / 带 pending / 空 assistant）→ hydrate 归一化后合法。
- [ ] 多轮 turn 预算按本轮 run 计，不被历史轮污染。
- [ ] 多轮 export/load 往返（含旧 journal pending 修复后）：多段 RunStarted 完整、DetailBook 不丢。
- [ ] `continue_task_input` 带图一条低成本用例（复用 v1 归一化路径）。
- [ ] 历史不可回放（缺 blob）→ `continue_task` 明确报错、不 append RunStarted。
- [ ] 既有单轮闭环与 v1 全部测试不回归（`submit_rejects_a_second_goal` 按需求 5 调整）。
