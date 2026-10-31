# mako-core v2 多轮续写 — 任务（tasks）

> 对应 requirements / design。一份 spec 三文件。
> 验收门槛：v1 全部测试不回归（`submit_rejects_a_second_goal` 按需求 5 调整）。
> 实现状态：已按代码与 `tests/multi_turn_acceptance.rs`（13 项）回勾（2026-10-30 接手盘点）。

- [x] 1. 放开入口闸，拆共享 `start_run`
  - [x] 1.1 从 `submit_input` 抽出内部 `start_run(input, StartMode)`：goal 非空 + active_run 无占用 + 按 mode 的状态门 + normalize_host_images（复用 v1）+ append RunStarted（run_number 现算，复用现有计数）+ spawn
  - [x] 1.2 `StartMode::Submit`：entries 非空 → `TaskAlreadyStarted`（职责收窄"仅首轮"）
  - [x] 1.3 `StartMode::Continue`：空 → `NoRun`；Running → `UnfinishedRun`；已终结 → 放行
  - [x] 1.4 `submit`/`submit_input` 改为调 `start_run(.., Submit)`；行为对空 task 不变
  - _需求：1、2_

- [x] 2. 新增 `continue_task`
  - [x] 2.1 `Engine::continue_task(goal)` → `start_run(TaskInput::text(goal), Continue)`
  - [x] 2.2 `Engine::continue_task_input(TaskInput)` 同形（带图复用 v1 归一化）
  - [x] 2.3 lib.rs 无需导出新类型（方法即可）
  - _需求：1_

- [x] 3. hydrate 回放归一化（本增量核心，实现而非核对）
  - [x] 3.1 规则1 跳空 assistant：`AssistantAction` 无 text 且无 tool_calls → 不产出消息
  - [x] 3.2 规则2 不重复 FinalAnswer：与紧邻前一条同文无 calls 的 assistant → 跳过
  - [x] 3.3 规则3 闭合未结 tool_calls，含两条硬约束：
    - **resume 豁免**：当前 Running run `latest_batch.pending` 的 `(turn_id,call_id)` 不合成（交 `execute_batch`）；只有不在豁免集合的缺失才合成。continue / 前置探测时豁免集合为空
    - **匹配键 `(turn_id,call_id)`**（非仅 call_id）；合成顺序按 tool_calls、与真实结果同段；Reject 缺结果用 "user rejected"，否则 "run ended before execution"
  - [x] 3.4 跨多个 RunStarted 全量拼接、不截断/重置；`current_run_turns` 按本轮 run 计
  - [x] 3.5 `continue_task` 前置回放探测：历史不可回放（缺 blob）→ 明确报错、不 append RunStarted
  - _需求：3、1.7_

- [x] 4. finalize 终态 pending 闭合（写侧）
  - [x] 4.1 Cancelled/Interrupted/Failed/BudgetExceeded 在 append `RunFinished` 前，对每个未闭合 pending 补 `ToolResulted`（Rejected/ToolError，reason "run ended before execution"）
  - [x] 4.2 pending 的 turn_id 取自其所属 `AssistantAction`；闭合匹配同用 `(turn_id, call_id)` 作用域（与读侧一致）
  - [x] 4.3 与读侧（任务 3.3）幂等：写侧已闭合的不被读侧重复补
  - _需求：4_

- [x] 5. 验收语义调整 + 边界口径
  - [x] 5.1 `submit_rejects_a_second_goal`：保留 submit 对非空报错断言，**另加**正向多轮用例
  - [x] 5.2 保留 "Running 轮不能叠 goal"（`continue_task → UnfinishedRun`）
  - [x] 5.3 边界口径落地（design §5）：FinalAnswer/RunFinished 间崩溃 status=Done→走 continue（非 resume）；`TaskView.pending_calls` 语义明确（v1 旧终态 journal 在 continue 前仍非空、读侧不改 journal）；actions 跨轮累积 / goal·done 取最新 / turns·pending 按本轮；P2 文案同步（TaskAlreadyStarted、continue_task_input SHALL）
  - _需求：5、边界_

- [x] 6. 验收（含迁移与精确断言）
  - [x] 6.1 空 task `continue_task` → `NoRun`
  - [x] 6.2 submit→Done→continue_task → `run_number==2` 且启动成功
  - [x] 6.3 第二轮 hydrate 含第一轮 goal/动作/结果/答案（上下文贯穿）
  - [x] 6.4 Running 时 `continue_task` → `UnfinishedRun`；`resume` 仍可恢复
  - [x] 6.5 **精确序列断言**：Done→continue 第一轮 answer 恰好一次；空回复 Failed→continue 无空 assistant
  - [x] 6.6 **pending 闭合**：Cancelled/Interrupted（含 pending）→ continue（append 新 RunStarted 后）每个 tool_call_id 有对应 tool 消息；export/load 后仍成立
  - [x] 6.6a **resume 不重复合成（P0 回归）**：resume 含 pending 的 crashed batch → 每个 call 只一条真实 tool 消息、不含合成占位；对照 continue 终态 pending 才合成
  - [x] 6.6b **跨轮同名 call_id（P1）**：run1/run2 都有 `call_0`，一有一缺 → 只给缺的那轮合成，反向亦然
  - [x] 6.7 **终态覆盖**：Failed（含 pending）、BudgetExceeded 都能 continue
  - [x] 6.8 **迁移**：直接构造 v1 形状 journal（重复 answer / 带 pending / 空 assistant）→ hydrate 归一化合法
  - [x] 6.9 多轮 turn 预算按本轮 run 计
  - [x] 6.10 多轮 export/load 往返（含旧 journal 修复后）不丢
  - [x] 6.11 `continue_task_input` 带图一条用例
  - [x] 6.12 历史不可回放（缺 blob）→ continue 明确报错、不 append
  - [x] 6.13 v1 全部测试不回归
  - _需求：全部_

## 实现顺序

- 任务 1→2：入口地基，放开闸、拆 `start_run`、加 continue_task。
- 任务 3：hydrate 三条归一化是多轮合法性的核心（读侧，兼容 v1 旧 journal），必须实现。
- 任务 4：finalize 写侧闭合（治本），与任务 3.3 幂等配对。
- 任务 5：动既有断言 + 边界口径。
- 任务 6：验收，含迁移测试与精确序列断言。整个作为一个事务。

## 要点 / 边界

- 不新造状态模型：`RunStarted.run_number` 与 run_number 计数 v1 已有，本增量复用。
- 不做会话分叉、历史压缩、跨 task 引用、壳层改动。
- 续写带图走 v1 归一化同一条路，不另开。
