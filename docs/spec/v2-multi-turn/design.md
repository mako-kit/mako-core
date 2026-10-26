# mako-core v2 多轮续写 — 设计（design）

> 对应 requirements。读薄，只给骨架。
> 一句话：**TaskLine 本就是 append-only、多 run 的形状早已预留；本增量只做两件事——放开 `submit` 那道"非空即拒"的闸、让回放跨多个 RunStarted。** 不新造状态模型。

## 1. 入口三分（唯一真相）

| 入口 | 适用状态 | 动作 |
|---|---|---|
| `submit(goal)` / `submit_input` | task 空（无历史） | append 第一条 `RunStarted{run_number=1}` |
| `continue_task(goal)` / `continue_task_input` | 有历史且上一轮**已终结** | append `RunStarted{run_number = prev+1}` |
| `resume()` | 上一轮 **Running** | 不 append，接着跑未完成轮 |

三者判据同一个 `TaskView.status`，正交无重叠。壳只读 status 选入口，零回放。

## 2. 改动点（最小核心）

### 2.1 放开 submit 的闸，拆出共享的 "append 新一轮" 逻辑

现状 `submit_input` 里这段是死门：
```rust
if !entries.is_empty() { return Err(EngineError::TaskAlreadyStarted); }
```

改为：`submit` 与 `continue_task` 共用一个 `start_run(input)` 内部函数，差异只在**前置状态校验**：

```rust
// 内部共享：校验通过后 append RunStarted 并 spawn。run_number 由 journal 现算（已有逻辑）。
async fn start_run(&self, input: TaskInput, mode: StartMode) -> Result<(RunHandle, EventStream), EngineError> {
    // 1. goal 非空；2. active_run 无占用（现状）
    // 3. 按 mode 做状态门：
    //    Submit:    entries 必须为空        —— 非空 → TaskAlreadyStarted（职责收窄为"仅首轮"）
    //    Continue:  entries 非空 且 status 已终结
    //               - 空        → NoRun
    //               - Running   → UnfinishedRun
    //    （Running 的恢复仍由 resume 走，不进这里）
    // 4. normalize_host_images（复用 v1）→ append RunStarted{run_number 现算, goal, images} → spawn
}

pub async fn submit(&self, goal) -> ...        { self.start_run(TaskInput::text(goal), Submit).await }
pub async fn continue_task(&self, goal) -> ... { self.start_run(TaskInput::text(goal), Continue).await }
// *_input 版本同形，传 TaskInput。
```

关键：`run_number` 的计算（`RunStarted` 计数 + 1）v1 已经写好且正确，多轮下自然得到 2、3、…，**不用改**。归一化 `normalize_host_images` 直接复用，续轮带图走同一条路。

### 2.2 回放归一化（hydrate）—— 本增量真正的核心，不是"核对"

v1 的 journal 在单轮下合法、在多轮回放时非法。原因：v1 Done 后不再调模型，所以"重复答案/空 assistant/未闭合 tool_calls"从没进过模型上下文；多轮一续，这些历史就成了下一轮的 prompt，OpenAI 兼容端会拒。hydrate 必须在**读取时归一化**，且对 v1 旧 journal 同样生效。

三条归一化规则（读取时，全量遍历 entries 时套用）：

1. **跳空 assistant**：`AssistantAction` 既无 text 又无 tool_calls → 不产出消息。（修 v1：模型返回 `text=None,calls=[]` 时先 append 了空 `AssistantAction` 再 Failed。）
2. **不重复 FinalAnswer**：遍历到 `FinalAnswer{text}` 时，若紧邻的前一条已产出 assistant 消息是同文本且无 tool_calls → 跳过。（修 v1：Done 路径先 append `AssistantAction{text=answer}`、finalize 再 append `FinalAnswer{answer}`，两条都转 assistant → 答案出现两次。）
3. **闭合未结 tool_calls（带 resume 豁免 + 作用域匹配）**：对每条 `AssistantAction{tool_calls}`，若其中某 call 在后续没有对应 `ToolResulted`，且该 call **不属于当前 Running run 的待执行 batch** → hydrate 为它产出一条合成 `tool` 消息。保证 `assistant(tool_calls)` 与 `tool` 一一对应，否则 OpenAI 端 400。两个关键约束：
   - **resume 豁免（P0，否则破坏 v1 kill-9 恢复）**：resume 时当前 Running run 的 `latest_batch.pending` 的 call 是"马上要 `execute_batch` 执行"的，不是"已终结未闭合"。它们**不合成**占位——否则会和随后 `execute_batch` push 的真实 tool 结果形成同一 call 两条 tool 消息。豁免集合 = 当前 Running run `latest_batch.pending` 的 `(turn_id, call_id)`。
     - `resume`：当前 pending batch 豁免；历史终态 batch 照常闭合。
     - `continue_task`（append 新 RunStarted 后）：当前 run 无 pending batch；旧终态 batch 照常闭合。
     - `continue_task` 前置探测（新 RunStarted 未 append）：无当前 pending batch；旧终态照常闭合。
   - **匹配键用 `(turn_id, call_id)`，不能只用 `call_id`（P1）**：`OpenAiClient` 空 id fallback 是 `call_{index}`，跨轮会重名；只按 call_id 会让 run1 的缺失被 run2 的同名结果误闭合、静默产出非法历史。"缺对应 ToolResulted" 与写侧 finalize 取 turn_id，都用同一 `(turn_id, call_id)` 作用域。
   - 合成消息插入顺序：按该 `AssistantAction.tool_calls` 的顺序补齐，与该 batch 的真实 tool 结果放同一段（部分 OpenAI 兼容端对 tool 消息顺序敏感）。
   - 旧 journal 若该 call 有 `ConfirmationDecision(Reject)` 但缺 `ToolResulted`，合成内容用 "user rejected" 而非通用 "run ended before execution"。

实现骨架（意图，非最终代码）：
```rust
// 读取时归一化：一次遍历 + "上一条 assistant 是否同文无 calls" 记忆位 + resume 豁免集合
fn hydrate(entries, exempt: Set<(turn_id, call_id)>) -> Vec<Message> {
    // exempt = resume 时当前 Running run latest_batch.pending 的 (turn_id,call_id)；continue/探测时为空
    for e in entries {
        RunStarted{goal, images} => push user(goal + images)          // 每个 RunStarted 续一条 user（多轮）
        AssistantAction{turn_id, text, tool_calls} => {
            if text.is_none() && tool_calls.is_empty() { continue }    // 规则1：跳空
            push assistant(text, tool_calls)
            for c in tool_calls
                where no ToolResulted{turn_id, c.call_id} ahead        // 规则3：按 (turn_id,call_id) 判缺失
                   && !exempt.contains((turn_id, c.call_id)):          // resume 豁免：待执行 batch 不补
                push tool(c.call_id, closure_text(c))                  // Reject→"user rejected"，否则通用占位
        }
        ToolResulted{turn_id, call_id, detail} => push tool(call_id, render)
        FinalAnswer{text} => {
            if 紧邻上一条 assistant 同文且无 calls { continue }         // 规则2：不重复
            push assistant(text)
        }
    }
}
```

多轮续接：每个 `RunStarted` 都当一条新的 user 消息续上，中间各轮 assistant/tool 依序拼接 —— 全量遍历天然支持，关键是别在第二个 `RunStarted` 处截断/重置。

turn 预算：`current_run_turns` 必须只数**当前 run 的 `RunStarted` 之后**的 `TurnStarted`，不把历史轮计入。这是多轮下唯一容易算错的计数点，实现须核对并测。

### 2.3 终态集合（钉死）

- 终态 = `{Done, Failed, Cancelled, BudgetExceeded, Interrupted}`。
- `Idle` 只表示空 task（journal 无 run），**不是终态**；空 task 调 `continue_task` → `NoRun`。
- `Running` → `continue_task` 报 `UnfinishedRun`（恢复走 `resume`）。
- `Interrupted`（确认超时等）属终态、可续写，其 pending 走 §2.4 闭合。

### 2.4 终态 pending 闭合（写侧，与 §2.2 规则3 配对）

写侧治本、读侧兼容历史，两侧都要：

- **写侧**：finalize 在 append `RunFinished`（Cancelled/Interrupted/Failed/BudgetExceeded）前，对本轮每个未闭合 pending call 补一条 `ToolResulted`（kind `Rejected` 或 `ToolError`，reason "run ended before execution"）。保证**新写出的**终态 journal 可直接回放、`pending_calls` 为空。
- pending call 没带 `turn_id` → 从最后一条未闭合 `AssistantAction` 取 `turn_id`。
- **读侧**（§2.2 规则3）：对 v1 旧 journal 兜底——旧 `RunFinished` 已落、无法回头改写 journal，只在 hydrate 时产出合成 tool 消息，不改写 journal。
- 两侧幂等：写侧已补 `ToolResulted` 的 call，读侧扫描时已见到匹配结果、不再重复合成。

## 3. 错误面

- `EngineError::NoRun`：`continue_task` 用于空 task。
- `EngineError::UnfinishedRun(run_id)`：`continue_task` 时上一轮仍 Running（复用现有变体）。
- `EngineError::TaskAlreadyStarted`：`submit` 用于非空 task（语义收窄为"submit 仅首轮"，禁第二 goal 的正道交给 continue_task）。
- `EngineError::InvalidGoal`：goal 空。
- 历史不可回放（缺 blob/坏图）：`continue_task` 在 append 新 `RunStarted` 前先试回放历史，失败则返回明确错误、不 append（复用 v1 的 hydrate 错误如 `MissingImageBlob`，包装成 continue 侧明确错误）。
  - **澄清（避免误解为 hydrate 两次）**：此处"前置探测"只需对**已有历史 entries** 跑一次 hydrate（新 goal 的 `RunStarted` 尚未 append，豁免集合为空）。探测通过后再 append，随后 `run_loop` 的正常 hydrate 自然包含新 goal。两次 hydrate 对象不同、非重复劳动，实现可直接复用 `hydrate(inner, &entries, empty)`。
  - **成本注意**：前置探测会读全部历史 DetailBook 并把 Blob 解引用成 base64（与正常 hydrate 同），不是零成本——它是一次性的启动开销，可接受；若将来历史很大可换轻量校验（只验 blob 存在性、不解码），本期不做。

## 4. 验收语义调整（需求 5，动既有断言）

- `submit_rejects_a_second_goal`：保留"submit 对非空 task 报 TaskAlreadyStarted"的断言（submit 职责收窄即可，断言仍真），**另加**正向用例：Done 后 `continue_task` 成功开第二轮。旧断言不删、不削弱保护，只在旁边补"正确的多轮路径"。
- **精确序列断言**：涉及 Done→continue、空回复 Failed→continue 的用例，断言模型消息的精确 role/text 序列（不能用"含"，否则发现不了重复答案/空 assistant）。
- 保护不松：Running 轮不能叠 goal，由 `continue_task → UnfinishedRun` 承接并测试。

## 5. 边界口径（一次定清，不再回合）

- **崩溃在 `FinalAnswer` 与 `RunFinished` 之间**（旧 run 有 `FinalAnswer`、无 `RunFinished`）：`TaskView::from_journal` 遇 `FinalAnswer` 即置 `Done`，所以 status 已是终态——`resume` 会 `NotResumable`，**正确路径是 `continue_task`**：直接 append 新 `RunStarted`（旧轮事实已完成，缺的只是终态标记；hydrate 规则2 保证答案不重复）。不新增特判，按既有三分走即可。
- **`Failed` 来自历史 hydrate 失败**（坏图/缺 blob）：continue 会再次失败 → 按需求 1.7 返回明确错误、不 append RunStarted。
- **`TaskView` 多轮字段语义**（避免壳误读，补一句）：`actions` 跨轮累积；`goal`/`done` 取最新轮；`turns`/`pending_calls` 按**本轮** run。
- **文档同步（P2，随手改）**：`TaskAlreadyStarted` 文案从"create a new task directory for a new goal"改为"submit 仅首轮，续写用 continue_task"；requirements 1.1 的 `continue_task_input`"可同形提供"与 tasks 的"要求提供"统一为 SHALL。

## 6. 迁移影响面

- engine：`submit_input` 拆出 `start_run` + `StartMode`；新增 `continue_task`/`continue_task_input`；**hydrate 加三条归一化规则（§2.2）**；finalize 加终态 pending 闭合（§2.4）；`current_run_turns` 核对多轮计数；`continue_task` 前置回放探测（历史不可回放即拒）。
- taskmemo：无结构改动（`RunStarted.run_number` 已存在）。
- lib.rs：新增 `continue_task`（Engine 方法，无新类型导出）。
- 测试：见 requirements 验收清单；**含直接构造 v1 形状 journal 的迁移测试**；调整 `submit_rejects_a_second_goal`。

## 7. 不做

会话分叉/树、历史压缩摘要、跨 task 引用、壳层改动。
