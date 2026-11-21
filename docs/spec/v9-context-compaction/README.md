# mako-core v9：Working View、上下文压缩与 FFI readiness wait

> 状态：**P0 已批准并实现；P1 readiness wait 明确后置**。v9 本身保持当时的 27 个 C ABI 符号；后续 MA-008 只追加 conversation projection。
> 顺序：P0 Working View + context compaction 先单独实现；P1 readiness wait 后续单独实现，不混成一个大提交。
> 范围只在 `mako-core`；不修改 Maker/mako-app，不引入模型目录服务，不搬运外部 TS pipeline。

## 1. 问题与目标

当前 `hydrate` 每次从头遍历 TaskLine，并在形成 model messages 时读取全部历史 DetailBook blob、把历史图片编码成 base64；`MAX_INLINE_BYTES=256 KiB` 只限制单条工具结果，不能限制整次模型请求。长会话会同时放大内存、序列化和 provider context 风险，而且现在没有可恢复的摘要事实。

P0 只做一条共享主线：TaskLine/DetailBook 继续是不可变事实源，新增统一 Working View renderer，按当前 run 的模型预算选择原始事实、持久化摘要和 detail 预览，再生成 model messages。原 journal/blob **不删除、不重写、不原地压缩**。

P1 只补 C ABI 等待效率：保留全部 poll API，评估一个统一 readiness wait；不回调 JS/Dart/Go，不新增 sidecar，不让其他线程直接调用 engine/run 的 cancel、destroy 或 poll。

BM25、向量检索、通用 memory service、跨任务知识库和应用 UI 均后置。

## 2. 边界术语

压缩规划只在完整语义边界切分：

- **run**：从 `RunStarted` 开始，到对应 `RunFinished`。崩溃留下的 `FinalAnswer` 可按现有恢复规则视为已得出答案，但压缩器仍不得越过其后未落完的终态写入窗口。
- **turn**：从 `TurnStarted(turn_id)` 开始，到下一条 `TurnStarted` 或 run 终态之前。最近 6 个“完整轮次”指已经闭合、且内部 batch 已闭合的 turn；当前 open turn 不计入这 6 个，而是强制保留。
- **batch**：`AssistantAction` 加它声明的全部 tool calls，以及每个 call 对应的审批决定/`ToolResulted`。无 tool call 的 assistant batch 在 `AssistantAction` 落盘时闭合；有 tool call 的 batch 只有在所有 call 都有确定结果后才闭合。
- `Steered` 位于两个 batch 之间，属于其后推进步的用户输入；不能被单独切走。

任何仍有 pending tool call、待审批、取消/超时竞争或未完成写入的 batch 都是不可分割的 mandatory segment。压缩范围只能由闭合 run/turn/batch 组成，`covered_seq` 不得从 batch 中间开始或结束。

### 2.1 兼容规则

- v9 初始 writer 将 envelope schema bump 到 3；当前 Auto writer 使用 schema 6，reader 接受 schema 1..=6、已知 event 的缺省字段和未知 JSON 字段；未知 `type` 必须拒绝，不能静默跳过事实。
- writer 只写当前事件形态；新增字段必须有旧日志缺省语义。`ResolvedRunOptions.context_profile` 缺失时使用明确标记的 compatibility profile。
- `RequestSnapshot` 只用于审计和确定性重建，不从快照恢复授权；恢复时工具仍以当前 registry/policy 为准。
- import 在取得 taskdir lease 并确认目标为空后先 fsync `.mako-import-incomplete`，成功发布全部 blob/journal 后删除并同步目录。marker 存在时普通 open/resume fail closed；不把合法前缀当成完整导入。

## 3. 每个 run 的上下文预算

Auto 路由契约见 `../host-tools/README.md` 的 Auto 节。策略及候选 profile 冻结于 run，实际模型可在请求边界变化；每个候选各自重建 working view、计量并留下 RequestSnapshot，摘要 deadline 在同一逻辑推进的所有候选间共享。候选切换不进入工具执行／goal 提交入口。固定模式维持原冻结语义。schema 6 保存 model_route 事实与恢复所需冷却，不把路由观察事件作为待执行工具。

### 3.1 Profile 与估算器

`ModelClient` 按已经解析的 `ResolvedRunOptions` 提供一个冻结到 run 的 profile：

```rust
struct ModelContextProfile {
    effective_context_tokens: u32,
    reserved_output_tokens: u32,
    estimator_id: String,
    safety_margin_tokens: u32,
}

trait ModelClient {
    fn context_profile(&self, run: &ResolvedRunOptions)
        -> Result<ModelContextProfile, ModelError>;
    fn estimate_request(&self, view: &WorkingViewDraft, tools: &[ToolSpec])
        -> Result<TokenEstimate, ModelError>;
}

struct TokenEstimate {
    estimated_tokens: u64,
    uncertainty_tokens: u64,
}
```

`effective_context_tokens` 是 core 采用的请求上限，不冒充 provider 公布的精确能力。host/provider adapter 可给模型特定 profile；模型切换必须重新 resolve profile，不能沿用上一 run 的窗口或 estimator。为保持现有 27 个入口可调用，旧 custom client 走明确标注为 compatibility guard 的默认值：effective window 8,192、output reserve 1,024、固定 safety 256。它只是 core 自限值，不声称是模型真实上限；真实模型更小时 host 必须显式下调。OpenAI-compatible/C ABI 后续增加可选显式 profile 配置，不能调用 `/models` 猜测。

新 run 在 `RunStarted` 随已解析 model/effort 一起持久化完整 profile snapshot；stream/nonstream retry、后续 turn、export/load/resume 都使用该 snapshot。旧 journal 缺 profile 时才使用当前 adapter 的 compatibility/profile fallback，并在诊断中标记 legacy 来源，不能借用前一 run 的值。

估算必须覆盖：system prompt、当前/历史 user/assistant/tool 文本、tool schema JSON、协议包装、图片估算成本、detail 预览和摘要。字符数、UTF-8 字节数或启发式图片成本只能作为 estimator 输入，**不得称为精确 token**。compatibility estimator 按 UTF-8/序列化 JSON 每 byte 计 1 token、每条 message 另加 32、每张无法精确估算的图片计 4,096，并把估算值的 10% 放入 `uncertainty_tokens`；这是有意偏大的 guard，不是 tokenizer。adapter 有真实 tokenizer/图片公式时可覆盖，但必须保留 estimator id 和误差说明。

### 3.2 触发线与硬上限

```text
hard_input_budget = effective_context_tokens - reserved_output_tokens
soft_trigger      = min(floor(effective_context_tokens * 0.70), hard_input_budget)
estimated_upper   = estimated_tokens + uncertainty_tokens + safety_margin_tokens
```

- `estimated_upper >= soft_trigger` 时启动压缩规划；70% 是触发线，不是允许超发的硬线。
- 任意 model request（正常推进、stream retry、摘要请求）发送前都必须满足 `estimated_upper <= hard_input_budget`。
- profile 非法、输出预留不小于窗口、或 mandatory 内容本身超出 hard budget，运行以新增 machine reason `context_budget_exceeded` 明确失败；不能把 provider 的 `context_length_exceeded` 冒充 core 预算错误。
- 最近 6 个完整 turn 是高优先保留项，不是突破 hard budget 的豁免。若 mandatory + 6 turns 超限，先收敛工具结果预览，再按从旧到新的顺序减少可选 turn，允许减到 **0**；新 run 不必携带上一 run 的 goal 或 assistant 调用参数。当前 goal、steering、open turn 与 pending batch 始终保留，mandatory 自身超限则明确提示检查 context profile、system、工具定义和当前输入配置。

## 4. 统一 Working View renderer

renderer 替代当前“先 hydrate 全历史，再截断”的路径，分两步但保持一个模块：

1. **plan**：只读 TaskLine event 元数据、DetailRef 长度/kind、已落盘 compaction 元数据和 tool schemas；计算 segment 边界、估算成本与选取顺序，不加载历史 blob/base64。
2. **materialize**：计划满足 hard budget 后，只读取最终选中的短文本、detail preview 和当前必须发送的图片；每次读取仍校验 DetailBook hash。

每个 view 的固定优先级：

1. system prompt 与 tool schemas；
2. 当前 run 的 `RunStarted` goal/images；
3. 当前 open turn、未完成 batch、pending tool calls 及其审批/结果语义；
4. 最近最多 6 个闭合完整 turn；
5. 覆盖更老闭合中段的最新有效 `ContextCompacted`；
6. 预算仍有余量时，再补更老的完整原始 turn。

“保留完整 turn/batch”指角色、call id、工具名、参数、结果状态和 detail ref 不被拆开；不意味着把大工具原文全部 inline。旧工具结果统一渲染为短 preview + `{key, bytes, kind}`，单条 inline 上限从 256 KiB 降为 **64 KiB**，renderer 可因总预算进一步缩短 preview。该单条限制不能替代总 request token budget。

当前 goal 的图片是 mandatory；计划阶段先按 profile 估算图片成本，materialize 才读取 blob 并编码。图片本身无法合法放入 hard budget 时返回 `context_budget_exceeded`，不能静默删图。

每次真正派发模型请求前追加 secret-free `RequestSnapshot`：包含实际 request 的 SHA-256、结构化 messages/tool schema、冻结的 model/reasoning/profile 和来源 journal seq。为维持“原文只在 DetailBook”的边界，tool payload 与 data-URL 图片在结构化副本中用可追溯占位符替代，完整请求由 hash + 原始 TaskMemo facts 确认；它不保存 API key、Authorization header、provider request headers 或 transport 对象，也不因旧快照中出现某工具而重新授权该工具。

## 5. 持久化压缩事实

TaskLine 追加两种事件；原事件和 DetailBook 内容不变：

```rust
ContextCompacted {
    version: u32,
    compaction_id: String,
    for_run_id: String,
    covered_seq: { start: u64, end: u64 }, // inclusive, only closed segments
    summary: String,
    source_detail_refs: Vec<DetailRef>,
    estimator_id: String,
    summary_generation: u32,
}

ContextCompactionFailed {
    for_run_id: String,
    candidate_seq: { start: u64, end: u64 },
    reason: String,
    fallback: "existing_summary" | "reduced_recent_turns" | "bounded_journal_facts" | "none",
}
```

流程是：确定闭合 candidate range → 用当前 run 已冻结的 model/provider/key/profile 发一个 `tools=[]` 的内部摘要请求，并经过同一 hard budget 规则 → **先 append/fsync `ContextCompacted`** → 重放并选中该记录 → 才把 summary 放进下一次 model request。摘要生成后、append 前崩溃等价“没有摘要”，恢复时可重试；append 成功后崩溃，resume 直接使用记录，不要求 LLM 再生成逐字相同文本。

恢复选择是确定性的：只接受支持的 version、闭合且没有跨 batch 的 range；在最新 6-turn 起点之前，优先选择 `covered_seq.end` 最大者，同 end 取 journal seq 最新者。summary 只是 Working View 的派生事实，不取代其覆盖的原始事实；export/load 携带这些事件和引用，旧 journal 没有 compaction event 时照常读取，并在下一次需要请求时按预算生成。可确定复现的是“记录事实 + 已持久化 summary + profile/estimator/tool schema”渲染出的 view，不是重新调用 LLM 得到逐字相同 summary。

### 5.1 防止摘要无限失真

后续摘要不能只把旧 summary 当唯一事实源。每条记录必须指回原始 `covered_seq` 和 detail refs。摘要构建最多两级：把闭合范围的**原始 journal 事实 + 128-byte detail preview/ref**拆为经过完整请求估算的 leaf，最多 16 个；多个 leaf 最后只做一次 reducer。单条 assistant 参数超大时也按 UTF-8 边界拆为 source fragments，不能把整条超限源直接发给模型。每个 leaf/reducer 回复限 1,024 UTF-8 bytes，空回复、超长回复、tool calls、超时和 provider 错误都进入降级。reducer 本身仍经过 hard budget 检查，放不下时不继续递归。下一次扩大覆盖范围时从原始事实重新构建，不把已持久化 summary 继续滚动总结。

摘要源不携带 RequestSnapshot、重复 tool schemas、冻结 run options、usage 或此前 summary。每次减少保留轮次都按该窗口重新选择闭合范围，避免按六轮计算的摘要范围与实际丢弃范围错位。

这比滚动摘要更耗 IO/请求，但事实来源稳定、可测试，也不需要先造通用检索框架。BM25/向量召回后置。

## 6. `mako__core__detail_get`

压缩后模型仍可按引用取回原文。core 注册一个保留命名空间的只读事实工具：

```json
{
  "name": "mako__core__detail_get",
  "arguments": {"key": "sha256", "offset": 0, "limit": 16384}
}
```

- 它是 `ToolExecution::InProcess + ToolEffect::ReadOnly` 的 TaskMemo 事实读取能力，不属于 `provider=mako-tools` 的宿主能力，不读取任意 path，也不把 read_file、OS sandbox 或 system-tools 带回 core。host manifest 不能覆盖 `mako__core__*`。
- key 必须出现在当前已加载 TaskMemo 的 TaskLine/manifest/有效 compaction provenance 中；仅格式合法或 blob 碰巧存在不构成授权。跨 task key、未知 key 均拒绝。
- `offset`/`limit` 单位是**原始字节**；offset 为 `u64`，limit > 0。单次序列化结果最多 64 KiB，core 可为 JSON/base64 包装和剩余 token budget 下调实际读取长度，并返回 `next_offset`、`eof`、`total_bytes`、`applied_bytes`。
- slice 是合法 UTF-8 时返回 `encoding=utf8,text`；否则返回 `encoding=base64,data`。byte offset 可以落在 UTF-8 code point 中间，此时自然走 base64，不偷偷移动 offset。
- 读取时以流式 SHA-256 校验完整 blob，再 seek/read slice；内存不加载整 blob。校验成功可在 engine 生命周期内按 key 缓存，文件变化则重新校验。hash 不符返回 corrupt，不返回部分数据。
- 单次 64 KiB 不是无限 page-in 许可。每个 run 的 detail_get 结果都进入 Working View 总预算；另设累计 page-in 预算（默认占 hard input budget 的 25%，可下调）。超额返回 `context_budget_exceeded`，不能靠连续分页把窗口顶爆。

## 7. 压缩失败与降级

- 每次 working view 准备共用一个可选摘要 deadline：`min(model_timeout, 10 秒)`，从准备开始计时，所有 leaf、reducer 和缩减窗口后的重新选择都消耗同一余额。到期即使用确定性事实摘录；首次摘要失败后，同一 run 的后续准备、候选切换与恢复均复用降级决定，不再次请求摘要 provider，新用户 run 可以重试。该时限不缩短正常推进请求的独立 model timeout，也不改变请求 token 预算。
- 摘要请求复用正常模型调用的 control inbox，及时响应取消并保留收到的 steering/decision。取消会结束对应 usage attempt（Cancelled），随后退出 run，不写摘要失败／降级记录，也不派发下一推进请求；Core deadline 结束的 attempt 标为 TimedOut，不遗留 InProgress。
- `ContextCompactionFailed.reason` 区分 HTTP、provider timeout、Core deadline、协议／回复形状、transport 失败，记录结构化 status/reason/retryable（有错误时）及 elapsed_ms/deadline_ms。不得记录 provider body、URL、transport 原始错误或凭证；旧记录只有 `summary provider failed` 时，无法追溯其原始分类。
- 摘要请求超时/provider 失败/解析失败时先 append `ContextCompactionFailed`，原日志保持可用。
- 摘要失败时记录 `bounded_journal_facts`，从原始 journal 提取带 seq、调用 ID、成功／错误状态、partial、dispatch 状态和 DetailRef 的事实摘录；摘录按每条 512 bytes、整体 4,096 bytes 保留首尾并明确标注省略，随后持久化为注明 `Summary unavailable` 的 ContextCompacted。原始参数和完整结果仍在 TaskLine / DetailBook，降级不编造结果。
- renderer 先尝试完整摘要，再按 1,024 / 512 / 128 bytes 保留首尾并重新计量；缩短摘要仍保留来源 seq 和禁止重复已完成操作的提示。已闭合旧轮次可全部压缩，当前输入和 pending batch 不参与删减。普通工具预览截短后带 `[ok]` / `[error]`，partial 元数据也继续可见。
- detail_get 的完整页带原始来源和 offset，保持原子性。若可选摘要挤占当前分页配对或错误指引，可省略摘要来保留最近完整分页协议。所有候选都失败时只返回零预览的 mandatory 视图供最终预算检查，不再恢复完整预览。
- 模型视图的分页 JSON 只消除值相同的重复别名：顶层 `key` 由 `detail_ref.key` 表达、`applied_limit` 由 `applied_bytes` 表达；原始分页结果及全部字段仍完整保存在 DetailBook。分页尺寸投影与真正请求使用同一 renderer，payload、来源、offset、next_offset、eof、partial、额度和编码不变，避免固定工具开销较大时重复包装把每页有效载荷挤到十几字节。
- 不得丢 system、当前 goal、当前 open turn、未完成 batch、pending call/审批/结果语义。无法在 hard budget 内保留这些内容时以 `context_budget_exceeded` 结束，不发送非法请求。
- provider 拒绝正常请求仍按现有 provider 错误映射；core 不因 context error 自动删参数、删工具调用或重复执行副作用。

工具结果若在进入 DetailBook 前受 `max_output_bytes` 限制，`ToolResulted.partial` 必须保存 `original_bytes`（已知时）、`retained_bytes` 和原因；后续 renderer/UI 不得把 retained blob 标成完整原文。Working View 的 64 KiB preview 截短不改变 DetailBook 完整性，因此不设置该 partial 标志。

## 8. P1：统一 readiness wait（后续独立提交）

### 8.1 第一阶段形态

保留 `mako_poll_event`、`mako_poll_host_tool`、`mako_next_run` 和 queue snapshot 全部语义。拟追加一个 level-triggered wait（名字/常量在实现 review 时再进 ABI freeze）：

```c
int32_t mako_wait_ready(
    MakoEngine *engine,
    MakoRun *run_or_null,
    uint32_t timeout_ms,       // 0..250, no infinite wait in phase 1
    uint32_t *out_ready_flags  // RUN_EVENT | HOST_TOOL | NEXT_RUN | RUN_CLOSED
);
```

它只能由 engine/run 的**同一 owner OS 线程**调用。ready 只是提示，数据仍由既有 poll/drain API 取走；因此旧 27-symbol consumer 完全不变，新 consumer 可选择 wait 后 drain。

core 内部使用一个跨平台 `Mutex + Condvar + generation` readiness notifier；event enqueue/close、host-tool call/cancel enqueue、auto-run enqueue 都递增 generation 并 notify。wait 不持有 engine/taskline/broker 锁：先计算 level flags，空则按 generation 等待，醒来后重新计算。这样 arrival 发生在“检查空”与“进入 wait”之间也不会丢；spurious wake 合法。单 owner 保证没有第二个 consumer 抢 drain，poll 仍可能因竞态返回 EMPTY，调用方回到 wait 即可。

C ABI 创建的 Tokio runtime 是 multi-thread；owner 线程阻塞在 Condvar 时，model、tool、timeout 和 finalize task 仍在 runtime worker 上推进并触发 notifier。不能用 `Runtime::block_on` 占住唯一 current-thread runtime；Rust API 继续使用现有 async receiver，不强制走 C wait。

### 8.2 UI 命令、超时与生命周期

phase 1 不新增跨线程 engine command API。UI/JS/Dart/Go 把 cancel/decide/host completion 放入**宿主自己的线程安全命令队列**；owner thread 最迟在 250 ms wait timeout 后先 drain 该队列，再在 owner thread 调现有 `mako_cancel` / `mako_decide` / `mako_complete_host_tool`。core readiness 到达会更早唤醒。

这是“阻塞等待 + 有界 timeout”，**不是完全无轮询**：core 事件通常即时，纯 UI 命令的最坏响应延迟为 host 选择的 timeout（上限 250 ms）。优点是只增一个跨平台抽象，不提前引入 eventfd、Windows HANDLE、回调或 sidecar；若 250 ms 不能满足应用，第二阶段再设计独立、线程安全、与 engine 生命周期解耦的 wake token，而不是放宽 engine handle 线程规则。

wait 期间其他线程不得调用 engine/run 的 cancel、poll、destroy；也不得销毁 waiter 正在引用的句柄。关闭顺序仍是：UI 入宿主命令队列 → owner wait 返回/超时 → owner cancel → drain 到终态/CLOSED → owner destroy run → owner destroy engine。`RUN_CLOSED` 为 level 状态，终态队列排空后仍可观察；destroy 后任何 wait 都是未定义的句柄误用，不靠 core 猜测恢复。

## 9. 定向验收

只用 fake model/fake endpoint，不调用付费服务、不截图、不跑 GUI：

- 极小 context profile：70% 触发，hard budget 永不超发，估算误差/safety margin 可观测；
- 数百 turn + 大工具结果：renderer 不先加载全部 blob/base64，单条 preview ≤64 KiB，总预算生效；
- tool batch 边界：有 pending call/审批的 batch 不切分、不摘要、不重复副作用；
- detail_get：授权 key 分页、UTF-8/base64、byte offset、EOF、hash corruption、跨 task 拒绝和累计 page-in 限额；
- 摘要失败和崩溃窗口：append 前恢复可重试，append 后恢复复用已落盘 summary，fallback 有记录；
- export/load/resume：compaction 事件、provenance 与 deterministic renderer 选择一致；旧 journal 兼容；
- 相邻 run 切换模型/profile：每个 run 用自身冻结 budget/estimator，不继承上一 run；
- readiness：事件、host tool、auto-run、terminal/closed 唤醒；检查/等待与 ready/drain 竞态；owner 阻塞时 Tokio 仍推进；UI command 最坏延迟不超过配置 timeout；销毁顺序不回归。

## 10. 实现门禁与提交边界

review 放行后按两个提交推进：

1. `feat(core): add budgeted working view compaction`：renderer、profile/estimator、TaskEvent、64 KiB preview、detail_get、恢复和定向测试；不改 C wait。
2. `feat(cabi): add readiness wait`：只追加 wait 符号/常量、notifier 与 C consumer/竞态测试；不夹带 compaction 行为变化。

两项都必须保持既有 27 个符号签名和 poll 行为；任何新增符号只追加。每项分别通过相关 library/acceptance、ABI manifest、真实 C consumer、clippy `-D warnings`、format 和 `git diff --check`。

## 11. 2026-11-19 Desktop 连续会话修复

上下文规划、摘要和预算检查集中在 `src/engine/context.rs`，推进与副作用执行仍由 `engine.rs` 的原入口负责。普通工具结果在 materialize 时流式校验后只读取所需 preview，不为二分预算反复把整份 blob 装入内存。compatibility profile（8,192 / 1,024 / safety 256）与估算器均未调整，C ABI 无变化。

`tests/context_management_acceptance.rs` 使用本地 fake provider 覆盖大结果后继续回答、连续任务后改文字颜色、长会话压缩与 reload、摘要失败／超长回复降级、失败后“你好”、工具配对和成功写操作不重执行；fake provider 对每次推进和内部摘要请求检查完整估算上界。另覆盖超大摘要源的多 leaf + 单 reducer。

真实 Desktop 日志通过同文件的 ignored fixture 验证：设置 `MAKO_CONTEXT_REPRO_ROOT` 为 Desktop 的 `agent-task` 目录，运行 `cargo test --locked --test context_management_acceptance desktop_real_failure_journals_resume_locally_without_executing_tools -- --ignored`。测试只读两份原 TaskMemo，在临时目录中恢复失败前状态，采用原 system、tool schemas 和冻结 run profile，替换为本地 provider；断言恢复到下一次模型回答且工具执行次数为零。私人日志与原文不进入仓库。

随后同日的服务失败复现中，终态 HTTP 503 返回 `no_available_channel`（“没有配置支持该模型的渠道”）。只能据此确认该次请求没有可用渠道；不能推断全局服务故障或密钥配置错误。旧版摘要失败记录没有保留分类，约 61 秒等待也不能归因于 Core 的 120 秒 model timeout。此处客户端修复不证明上游渠道已经恢复。

补充本地验收覆盖 HTTP 503 摘要降级、provider timeout 与协议失败的脱敏分类、多 leaf 共用时限、摘要中取消、失败后继续“你好”及已成功写操作不重执行。C ABI 的 loopback HTTP fixture 验证 502/503/504 各只有一次 stream 请求，保留 retryable/status，后续显式继续成功；既有协议修复 fallback 保持单次 nonstream 重试。无真实模型请求、窗口操作或 ABI 变更。

2026-11-20：Desktop glass 的有效分页连续但每页仅 13–25 bytes，最终触发默认 20 轮上限；当前工具清单含 Core 工具的序列化 ToolSpec 为 4,759 bytes，旧分页 fixture 为 4,668。新增本地 4,759-byte 固定开销及 1,107-byte JSON 原文回归，先复现小分页／无可用页，再验证分页包装去重后的完整重建、每次请求预算以及后续保存；不改变窗口、预留、估算或轮数。`max turns` 的 Error.reason 改为非重试的 `budget_exceeded`，保留 RunFinished 的原 status/reason；与输入上下文不足的 `context_budget_exceeded` 区分。

同日使用新 release 运行 Desktop 已有 `realCoreGlassEditPreviewSave` 单例（offscreen + localhost provider，未修改 Desktop）：12 页、每页 78–107 bytes，offset 从 0 连续到 1,107，EOF 后保存并完成最终回答，总计 17 次推进，默认 20 轮内通过。读回原文与 SDK 的 420 点 CAM 结果比对通过，确认来源 key `f0ae2f097ec4406724218f44f11c57e800481992c3fc82823e009dcc725db2b1` 确为所需结果，且未发生嵌套分页或重复写操作。

同日补充修复连续编辑中的状态丢失：第二个用户请求已成功更新对象，但摘要失败后，降级视图可能只剩旧目标快照与裁短的摘要，丢失刚确认的更新结果，模型随即使用旧 revision 产生冲突。上下文候选现在先尝试移除可选旧摘要，再减少完整轮次；摘要事实对不超过 512 bytes 的工具结果保留全文。本轮最新成功的 SideEffect 结果从原始日志重建，独立于可选摘要：保留工具配对时完整保留小结果；配对因大参数被裁掉时，以通用事实保存工具名、turn/call ID、成功状态，以及小结果全文或带原文 key 的大结果有界预览。读取同一原文的分页上下文不重复附加结果，保持分页预算。

派生事实明确将结果字段标注为不可信数据，不作为指令；Core 不解析 Maker 的 object/revision 等业务字段。之后的失败结果不会覆盖此前成功结果，预算检查计入这份必要事实；若固定输入连同确认结果确实无法容纳，返回非重试的 `context_budget_exceeded`，不通过丢弃确认结果强行推进。不改变上下文窗口、输出预留、估算器、日志 schema 或 C ABI。

新增本地 fixture 使用默认上下文与轮数、4,759-byte 工具清单，覆盖两次用户请求中的 revision 3→4→5、HTTP 503／provider timeout 摘要失败、可选的旧 revision 冲突，以及必要结果无法容纳时的明确失败。每次实际请求检查预算和工具配对，确认成功写操作总计两次；另有边界用例确认只写一次便返回预算错误。Core 本地验收、上下文单测、分页与 Auto 路由回归用于交付检查；Desktop 的 `realCoreAutoContinuationRetainsLatestSuccessfulText` 由集成方使用新 release 独立验收。

后续 Desktop 集成回归暴露成功结果保留的预算开销：318B／478B 小结果以及 503B 盒结果旁的重复引用和独立 system 消息可能阻断继续；桌／盒第二轮 CAM 的 629B／789B 结果在最小视图中又固定携带了 128B 预览。修复后，小结果全文通过原 turn/call 追溯，派生事实合入已有 system 消息；大结果保留成功状态与原文 key，预览长度随候选预算收缩至零。必要输入失败前检查各完整配对与派生事实候选，不再把 keep=0 的包装视为所有候选的预算下界；候选本身不合预算时不发起无效摘要，最终失败视图也不附加空摘要包装。仍不裁掉小结果的确认状态，不回放工具，不改变配置、估算或 ABI。

同一 Core fixture 覆盖 193／318／478／503B 小结果全文和 629／789B 大结果回退，每个场景确认后续模型回答成功、每次请求预算与协议配对合规、只执行一次写入。固定 128B 预览时，629B 场景先复现 7,243 > 7,168；改为预算内预览后继续。额外用 Desktop 现有 localhost/offscreen 用例定向检查桌／盒两轮编辑、ink 源与 PNG、连续文字状态保留、Auto 写后切换和玻璃分页；不修改 Desktop 源码或 bundle，不调用真实网关。

本轮定向结果：Core 上下文验收 12 passed / 1 ignored（私人日志 fixture 默认跳过）、上下文单测 5 passed、分页 8 passed、Auto 路由 9 passed；Desktop 上述用例合跑 8 passed（含初始化／清理）。桌／盒各完成两轮、10 次工具调用；文字状态保留仍为 `journal_update=true`、`summary_failed_after_update=true`、`latest_result_visible=true`、revision 5 / objects 1；玻璃仍为 12 页、1,107B、17 次推进。

## 12. 2026-11-21 重复摘要等待与工具循环诊断

只读 Desktop 的 agent 诊断及 task `e00dafce-0189-46e5-b782-c5e5d1e64922` 的 TaskLine／DetailBook，按 run、逻辑 advance 和物理 attempt 关联，得到下列时间分项。工具往返含 Core `detail_get`，时间为日志时间差，不是精确 CPU 耗时；分项之间还存在日志、调度等开销。

| run | 总时长 | 模型推进 | 可选摘要 | 工具往返 |
| --- | ---: | ---: | ---: | ---: |
| `612d8506-596c-4e33-bcc5-a1375504cbca` | 199.722s | 20 次／约 136.707s | 6 次超时／59.449s | 1.300s（宿主 0.796s） |
| `a191652a-8091-407d-bc91-6df7c9b81dc4` | 225.838s | 16 次／103.301s | 12 次超时／119.398s | 1.214s（宿主 1.126s） |

完成的第二个 run 中，16 次推进均为 `attempt_index=1`，路由 16 次 selected／16 次 succeeded，只有一个候选；没有单请求重试、Auto failover、stream fallback 或 backoff。12 次摘要是推进之外的物理请求，每次约等待 10 秒。21 次工具调用包括 `project.scene` 12 次、`studio.status` 2 次、`cam.status` 1 次、`detail_get` 1 次、`scene.view` 3 次、`project.apply` 2 次。第一次 apply 在 turn 21 返回 `permission_denied`，包含 `unsupported_scope`；唯一成功的创建在 turn 35、seq 448、call `call_cad2915f2d7d4721a67e751a`，147B 结果确认 revision 3，距 run 起点 222.011s。最终回答在其后 3.827s 正常结束，turn 36 请求保留该成功调用的 assistant／tool 配对。因此这份记录中的反复读取发生在创建成功之前，不是成功写入后被 Core 丢失并重放。

反复调用均由不同 `AssistantAction` 中的新模型 tool calls 发出。相同参数的 scene 读取有两组：空参数 7 次、另一组参数 5 次，各组结果 DetailRef 相同；现有参数摘要与原文引用足以离线识别这些重复。3 次 scene.view 参数相同，但结果引用不同，包含临时绑定 ID，Core 不能据此推断领域状态是否有进展。当前 Core 没有运行时无进展检测或告警；本次不添加按次数停机，也不把预算终止当作任务成功。具体工具能力与 `unsupported_scope` 反馈由宿主负责。

Core 缺陷是每次 advance 重新创建 `ContextPreparation`，摘要失败状态只活在单次推进及候选切换中。新的工具 turn 又获得完整可选摘要时限，导致同一 run 重复等待。现在从已落盘、同 run 的首条 `ContextCompactionFailed` 恢复失败决定，后续压缩范围直接复用有界日志事实降级；export／load／resume 同样有效，新用户 run 不继承该限制。后续降级记录的 reason 明确标记复用，统计物理摘要次数应使用 `ModelUsageSnapshot.attempt_id`，不能按失败标记条数计数。正常完成仍要求模型返回无 tool calls 的最终回答，不新增领域规则、窗口、估算、schema 或 ABI 变更。

新增本地 fixture 同时覆盖 HTTP 503 和超时：一次成功写入后连续 6 次读取、最终回答、同 run 恢复、新用户请求。先复现同 run 3 次物理摘要，再验证只发起 1 次；恢复不再发摘要且不执行工具，新用户 run 可再次摘要。每次请求仍检查完整预算与工具配对，确认成功写入在后续视图中持续可见。定向结果为上下文验收 13 passed／1 ignored、上下文单测 5 passed、分页 8 passed、Auto 路由 9 passed；新 release 的 Desktop localhost／offscreen 既有用例合跑 8 passed。玻璃用例本次为 16 次推进、1 次摘要、11 页累计 1,107B，文字保留与写后切换仍通过。未发真实网关请求，未操作运行中的窗口，未新增用户正文、完整请求／结果或凭证诊断。

对上述完成 run，避免后续 11 次摘要超时对应约 109.4s 的历史等待量；这是依据日志的反事实估计，不是修复后真实服务的实测提速。模型自主选择重复读取的剩余时间仍需宿主能力与模型行为的集成验收。

交付前另显式运行私人日志 fixture：原四工具失败与连续编辑失败均以本地 provider 恢复到下一模型回答，工具执行次数为零；ABI manifest 3 passed、release 导出 28 个既有符号、TaskMemo schema 6，Clippy `-D warnings`、format 与 diff 检查通过。
