# mako-core MVP — 任务（tasks）

> 对应 `requirements.md` / `design.md`。按依赖顺序排列，可增量编译验证。每条标注覆盖的需求。
> 原则：先把 TaskMemo 三件（journal / detailbook / envelope）立住，再接 tool、model，最后合成推进循环。

- [x] 1. 工程脚手架
  - 初始化 Cargo 项目，加依赖：tokio、serde、serde_json、reqwest、sha2、async-trait、thiserror
  - 建模块骨架：engine / taskmemo / tool / model / event（空实现 + 类型占位）
  - _需求：全部的前置_

- [x] 2. DetailBook（内容寻址 blob 库）
  - [x] 2.1 定义 `DetailRef` / `DetailKind` / `DetailBook` trait
  - [x] 2.2 实现 `FsDetailBook`：put 算 sha256、已存在则复用、落盘 `<taskdir>/details/<hash>`
  - [x] 2.3 实现 get（按 key 读）与 verify（重算哈希比对）
  - [x] 2.4 单测：相同内容只存一份；篡改后 verify 失败
  - _需求：3.1–3.6_

- [x] 3. TaskLine（append-only journal）— 依赖裁决 D4/D5
  - [x] 3.1 定义 `TaskEvent`（RunStarted/TurnStarted/AssistantAction/ConfirmationDecision/ToolResulted/FinalAnswer/RunFinished）、`Journaled{seq,event}`、`RunStatus`、`TaskLine` trait、`TaskView`（含 status/last_seq/pending_calls/turns/actions/done）
  - [x] 3.2 实现 `FsTaskLine`：append 写一行 JSONL + fsync，分配单调 seq；replay 返回 Result
  - [x] 3.3 replay → TaskView 折叠；pending_calls = AssistantAction 中无 ToolResulted 的调用
  - [x] 3.4 半截/损坏处理：末行不完整→截断告警；非末行损坏→报错
  - [x] 3.5 单测：append 顺序与 seq 单调；多 tool call 崩在第 2 个后 pending 正确；原文不入 journal
  - _需求：2.1–2.5_

- [x] 4. TaskMemo envelope + 导出/加载 — 依赖裁决 D6
  - [x] 4.1 定义 `Envelope` / `TaskMemoPayload`（snapshot_upto_seq + taskline + manifest + blobs）/ `BlobEntry`(base64) / `SCHEMA_VERSION`
  - [x] 4.2 export(upto_seq)：打包到稳定 seq；manifest 覆盖 journal 引用的全部 key；blob base64
  - [x] 4.3 load：校验 schema_version、manifest/journal 引用一致、blob hash 一致、无重复/缺失 key、taskdir 必须为空
  - [x] 4.4 单测：导出再加载等价；非法 schema_version / 损坏结构 / 非空 taskdir 明确报错
  - _需求：4.1–4.6_

- [x] 5. Tool 契约与注册表
  - [x] 5.1 定义 `ToolSpec`（idempotent 预留）、`ToolOutput`、`Tool` trait（needs_confirm(args) 动态 + 空 cancel）、`ToolError`（注：v4 已按架构裁决删除 `needs_confirm`，改为 `effect()` + 权限/审批）
  - [x] 5.2 实现 `ToolRegistry`：注册、查找、导出 specs 给模型
  - _需求：5.1–5.4_

- [x] 6. 四个内置工具（P1 拆分读写）
  - [x] 6.1 read_file（不确认，原文交 engine 存 DetailBook）
  - [x] 6.2 write_file（确认）
  - [x] 6.3 http_request（确认，保留 status/headers 到 metadata）
  - [x] 6.4 shell（确认，保留 exit code、stderr 分离）
  - [x] 6.5 执行边界：workspace_root、timeout、最大输出、UTF-8/二进制策略
  - [x] 6.6 统一错误：工具失败返回 Err，由 engine 转 ToolResulted(is_error) 而非崩溃
  - _需求：6.1–6.5、5.5_

- [x] 7. 模型接入（OpenAI 兼容，非流式 D1）
  - [x] 7.1 定义 `ModelClient` trait、`Message` / `ModelReply{text,tool_calls}` / `ToolCall`
  - [x] 7.2 实现 `OpenAiClient`：base_url + key + model 注入资源；ToolSpec 转 function 定义
  - [x] 7.3 解析响应：text + tool_calls 同返；无 tool_calls 且有 text → 终止
  - _需求：7.1–7.4_

- [x] 8. 控制面与事件流（D2）
  - [x] 8.1 定义 `Event` / `EventEnvelope{run_id,seq}` / `Decision` / `RunStatus`
  - [x] 8.2 `RunHandle`：decide / cancel / status / export；await_decision 的等待与超时（超时→Interrupted）
  - _需求：1.5、1.6、6.4_

- [x] 9. 推进循环（engine）合成 — 依赖 D3/D4/D5
  - [x] 9.1 run：RunStarted → hydrate → 循环；AssistantAction 执行 tool 前先落盘
  - [x] 9.2 无 tool_calls → FinalAnswer + RunFinished(Done) + Done
  - [x] 9.3 工具：needs_confirm→NeedConfirm→await decide→ConfirmationDecision；执行→全文注入视图(≤256KiB，超则截断+DetailRef)→原文入 DetailBook→ToolResulted（注：v4 已按裁决改为 effect+审批）
  - [x] 9.4 预算/取消：append RunFinished(BudgetExceeded/Cancelled)
  - [x] 9.5 恢复：按 design §3.1 恢复表从 journal 续跑；pending 非幂等动作不自动重放
  - _需求：1.1–1.8、4.4_

- [x] 10. 对外 API（lib.rs）
  - [x] 10.1 `Engine::new(model, tools, taskdir, max_turns)`；`submit(goal) -> (RunHandle, EventStream)`；load
  - _需求：1.6、4.2、4.3_

- [x] 11. 最小 CLI 宿主（验证载体）
  - [x] 11.1 读 base_url/key/model，注册四工具，消费事件流打印（用 ActionResult.summary）
  - [x] 11.2 对 NeedConfirm 做 y/n 确认，经 RunHandle.decide 回传
  - [x] 11.3 测试开关：`--crash-after-event <seq>` 供 kill-9 集成测试
  - _需求：验收清单的运行载体_

- [x] 12. 验收测试（对应 requirements 验收清单；除 12.0 的 feature-gated hook 与 12.2 真实模型 dogfood 外完成）
  - [ ] 12.0 测试替身与 fault hook：FakeModel / FakeTool / after_append 等 hook（feature gated）——**未亲验**：FakeModel/FakeTool 与 CLI `--crash-after-event` 已覆盖主要场景；`after_append` 等 feature-gated hook 未单独实现
  - [x] 12.1 冒烟：读文件并总结（全文注入，模型拿到内容而非 hash）
  - [ ] 12.2 真实任务：改文件（读→写→确认→终止）——**未亲验**：无真实模型 dogfood 证据（需模型 key + 外网），未勾
  - [x] 12.3 TaskLine 回放：当前真相可由 journal 得出
  - [x] 12.4 DetailBook 去重 + 完整性校验 + 路径穿越拒绝
  - [x] 12.5 kill-9 恢复：AssistantAction 后强杀，重启续跑不丢 pending、不重放非幂等动作
  - [x] 12.6 同机跨模型 handoff：模型 A export(upto_seq) → 空 taskdir load → 模型 B 续跑
  - [x] 12.7 坏输入：非法 schema / 损坏 journal / 坏 blob 明确报错
  - [x] 12.8 确认拒绝、取消、预算、半截 journal 各一条（见 requirements 验收清单）
  - _需求：1–7 的集成验证_

---

## 验证里程碑（三个可独立检查的点）

1. **TaskMemo 立住**（任务 2–4 完成）：不接模型，纯单测证明 journal 回放 + content-addressed 去重/校验 + envelope 导出加载成立。这是核心主张的第一道证明。
2. **单轮闭环**（任务 5–10 完成）：接真实模型，完成一次「读文件→总结」闭环。
3. **恢复与交接**（任务 11–12 完成）：kill-9 恢复、跨模型 handoff 通过。这是 TaskMemo 相对业界「压缩即丢」的直接体现。

## 可开工范围（裁决 D1–D6 已定，全部解锁）

coder review 的 6 个裁决点均已拍板并并入 spec（见下「裁决记录」），原先需等裁决的 task 现已全部可开工。建议顺序仍按里程碑：先 task 1–2（无需 key），再 3–4（TaskMemo 立住，无需 key），再 5–10，最后 11–12。

## 裁决记录（回应交换区 review 的 D1–D6）

- **D1 流式**：MVP 非流式，`TextDelta`→`Text`，需求 7.3 移 v1.1。
- **D2 控制面**：批准 `submit -> (RunHandle, EventStream)` + `EventEnvelope{run_id,seq}`；handle 提供 decide/cancel/status/export。
- **D3 工具结果**：全文注入模型视图（上限 256 KiB，超则截断预览 + DetailRef），同时全文存 DetailBook（两者不互斥）。
- **D4 journal schema**：采用 AssistantAction 批次 + ToolResulted + ConfirmationDecision + RunStarted/Finished，每事件带 seq，AssistantAction 执行 tool 前落盘。
- **D5 恢复保证**：journal 级不重复 + 未确认/非幂等 pending 不自动重放 + 不承诺副作用 exactly-once；按 design §3.1 恢复表。
- **D6 导出格式**：JSON + base64 + snapshot_upto_seq，load 只允许空 taskdir。
- P1 采纳：ModelReply 改结构体、ToolOutput 带元信息、读写文件拆分 + 动态 needs_confirm、执行边界、trait 全返 Result、DetailBook 原子写 + 路径校验、cancel/budget 落账、测试替身 + fault hook。

## 需要用户提供（到任务 12.2 时）

OpenAI 兼容的 base_url + api_key + model（走 packy / CC switch 均可），用于真实模型验证。此前任务（1–5、TaskMemo 单测）不需要 key。
