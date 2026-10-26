# mako-core MVP — 需求（requirements）

> 范围：最小可验证内核（MVK）。目标是用最小闭环验证 TaskMemo 状态模型与推进循环这一核心架构主张是否立得住。
> 上位依据：`../../../docs/arch/mako-core架构决策-v1.md`（v1.1）、`../../../paper/docs/note.md`（TaskMemo 概念）。
> 语言：Rust。宿主：CLI（直接用 Rust API，MVP 不做 C ABI）。

## 目标闭环（一句话验收）

给一个目标 → 内核推进循环 → 调模型 → 模型请求调 Tool → 执行 → 结果原文写进 DetailBook、线索事件写进 TaskLine → 再调模型 → 给出终止回答。全程 TaskMemo 可导出；进程 kill-9 后重新加载 TaskMemo 能回放恢复并继续。

## 明确不在 MVP 范围（见架构 §6.5）

MCP、Skills、上下文压缩与 BM25 检索、多 model 运行时切换、C ABI、跨端并发（lease/fencing）、WorkspaceBinding、完整版本迁移、GC/大小限制/脱敏、副作用对账。MVP 不压缩，因此不测「压缩安全」。

---

## 需求 1：推进循环

**用户故事**：作为宿主，我提交一个目标，内核自动推进「调模型 → 执行工具 → 回传」直到产出终止回答，我能观察到每一步。

验收标准：
1. WHEN 宿主提交一个目标 THEN 内核 SHALL 启动一次 run，进入推进循环。
2. WHEN 模型返回纯文本（无工具调用）THEN 内核 SHALL 结束本次 run 并产出终止回答。
3. WHEN 模型返回工具调用 THEN 内核 SHALL 执行对应 Tool，并把结果回传模型后继续循环。
4. 内核 SHALL 有预算上限（最大轮次）；WHEN 超过上限 THEN 内核 SHALL 终止并报明原因。
5. 内核 SHALL 通过事件流向宿主暴露：文本、动作请求、动作结果、需要确认、完成、出错；每个事件 SHALL 带 run_id 与单调 seq（裁决 D2，供去重/断线恢复）。
6. 内核 SHALL 以 `submit(goal) -> (RunHandle, EventStream)` 暴露控制面；RunHandle SHALL 提供 decide(call_id, Approve/Reject)、cancel、status、export（裁决 D2）。
7. WHEN 宿主请求取消 THEN 内核 SHALL 在当前步后停止推进，并 append RunFinished(Cancelled)。
8. WHEN 工具结果回传模型 THEN 内核 SHALL 注入结果全文（裁决 D3），超过 256 KiB 上限时注入截断预览 + DetailRef + 已截断说明；同时结果全文 SHALL 存入 DetailBook。

## 需求 2：TaskLine（append-only journal）

**用户故事**：作为架构，我要求任务主线是只追加的事件日志，使得崩溃后能精确回放恢复。

验收标准：
1. 内核 SHALL 把以下事件 append 到 TaskLine：目标设定、模型动作请求、工具结果引用、终止回答、run 状态变更。
2. TaskLine SHALL 只追加、不覆盖既有事件。
3. WHEN 一个事件被 append THEN 内核 SHALL 在确认落盘（fsync）后再推进下一步。
4. 内核 SHALL 能从 TaskLine 回放出「当前真相」（目标、进度、已执行动作、引用）。
5. TaskLine 事件 SHALL 不含工具结果原文，只含指向 DetailBook 的引用（key）。

## 需求 3：DetailBook（content-addressed）

**用户故事**：作为架构，我要求工具产生的原文无损外置，按内容寻址，天然去重、可校验。

验收标准：
1. WHEN 一个工具结果（或被读取的文件原文）需要保存 THEN 内核 SHALL 以内容哈希（sha256）为 key 存为一个 blob。
2. WHEN 两次保存的内容相同 THEN 内核 SHALL 复用同一 blob，不重复存储。
3. 内核 SHALL 支持按 key 直取 blob 原文（get）。
4. WHEN 取出一个 blob THEN 内核 SHALL 能用 key（哈希）校验内容完整性。
5. DetailBook blob SHALL 落盘保存（不常驻内存）。
6. MVP 的 blob SHALL 为明文；文档 SHALL 声明不含脱敏，验证阶段不存真实密钥。

## 需求 4：TaskMemo 导出 / 加载 / 恢复

**用户故事**：作为用户，我希望任务进程被强杀后，重新加载还能从最后一步继续，而不是从头再来。

验收标准：
1. TaskMemo SHALL 以 envelope 包裹 `{ schemaVersion, payload }`。
2. 内核 SHALL 支持导出 TaskMemo（TaskLine journal + DetailManifest + 选中 blobs）。
3. 内核 SHALL 支持从导出物加载并重建「当前真相」。
4. WHEN 进程在任意一步后被 kill-9 并重启加载 THEN 内核 SHALL 回放 TaskLine 恢复到最后一次成功 append 的状态。恢复保证（裁决 D5）：**journal 级不重复写入；未确认/非幂等的 pending 动作不自动重放；不承诺外部副作用 exactly-once**（副作用对账在 v2）。具体按 design §3.1 的恢复表。
5. WHEN 加载一个 schemaVersion 不认识的 TaskMemo THEN 内核 SHALL 明确拒绝并报错（不静默误用）。
6. 导出 wire format SHALL 为 JSON + base64（blob 不以数字数组落 JSON）；加载目标 taskdir SHALL 为空（不隐式合并）。

## 需求 5：能力接入（Tool 执行面）

**用户故事**：作为开发者，我要注册工具并让模型调用它们，工具契约统一、可扩展。

验收标准：
1. 内核 SHALL 定义统一 Tool 契约：`{ name, description, 入参 schema, execute, cancel?, idempotent? }`。
2. 内核 SHALL 提供 Tool 注册表，按名称注册与查找。
3. 内核 SHALL 把已注册 Tool 的描述与 schema 提供给模型（function calling 形式）。
4. Tool 契约 SHALL 预留 cancel 与 idempotent 字段（MVP 可不实现其语义）。
5. 内核 SHALL 内置三个真实工具：文件读写、网络请求、命令行执行（见需求 6）。

## 需求 6：三个内置工具

**用户故事**：作为用户，我要 agent 能读写文件、发网络请求、执行命令，以完成真实任务。

验收标准：
1. 文件工具 SHALL 支持读文件与写文件；读到的原文 SHALL 存入 DetailBook，TaskLine 只留引用。
2. 网络请求工具 SHALL 支持对给定 URL 发起请求并返回响应；大响应体 SHALL 存入 DetailBook。
3. 命令行工具 SHALL 执行给定命令并返回输出；大输出 SHALL 存入 DetailBook。
4. 文件写、命令执行、网络请求 SHALL 标记为需确认的动作；WHEN 执行前 THEN 内核 SHALL 发「需要确认」事件、由宿主决定放行。
5. WHEN 工具执行失败 THEN 内核 SHALL 捕获错误、作为工具结果回传模型，而非崩溃。

## 需求 7：模型接入

**用户故事**：作为开发者，我要内核通过标准协议调模型，便于接各家。

验收标准：
1. 内核 SHALL 通过 OpenAI 兼容协议调用模型（base_url + api_key + model）。
2. 内核 SHALL 把模型配置作为注入的资源，而非写死。
3. 内核 SHALL 以非流式方式调用模型（裁决 D1）；流式文本增量移 v1.1。
4. WHEN 模型返回工具调用 THEN 内核 SHALL 解析为内部 Tool 调用；模型可同时返回 text 与 tool_calls。

---

## MVP 验收测试清单

- [ ] 冒烟：给「读取 X 文件并总结」目标，完成一次含工具调用的完整闭环，产出终止回答。
- [ ] 真实任务：给「把某文件里的 foo 改成 bar」，agent 读文件（入 DetailBook）→ 写文件（经确认）→ 终止回答。
- [ ] TaskLine 回放：同一任务，检查当前真相可由 journal 回放得出。
- [ ] DetailBook 去重：同一文件读两次，只存一个 blob。
- [ ] 完整性：篡改一个 blob 文件后取出，校验报错。
- [ ] kill-9 恢复：在工具执行后、下一轮模型调用前强杀进程，重启加载 TaskMemo，能继续而不重跑已完成步骤。
- [ ] 跨模型 handoff（同机）：用模型 A 推进若干步，导出 TaskMemo，换模型 B 加载并继续。
- [ ] 坏输入：加载一个 schemaVersion 非法 / 结构损坏的 TaskMemo，明确报错不崩溃。
- [ ] 确认拒绝：宿主 Reject 后，模型收到 is_error 结果，run 继续。
- [ ] 取消：模型调用中 / 确认等待中取消，正确 append RunFinished(Cancelled)，恢复不续跑。
- [ ] 预算：超过 max_turns，append RunFinished(BudgetExceeded)，恢复不续跑。
- [ ] 多 tool call：一次返回 3 个调用，崩在第 2 个后恢复，不丢第 3 个 pending call。
- [ ] 半截 journal：最后一行不完整时截断告警；非末行损坏时报错。
- [ ] 坏 blob：缺失、篡改、路径穿越 key，均明确报错。
