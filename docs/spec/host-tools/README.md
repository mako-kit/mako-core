# mako-core 宿主工具接缝

## Auto 模型路由接入（2026-11-19）

宿主负责 `/models` 获取和任务分类。Core 不发现模型、不识别 CAD/CAM、不按名字猜能力。引擎 config 可追加 `routing` 作为默认 Auto；既有 `*_input_with_options` 的 options JSON 也接受相同字段覆盖。显式 `model` 与同一 options 的 `routing` 互斥；显式 model 绕过引擎默认 Auto。不得把 `auto` 当 model；不带 routing 的旧调用保持固定模式。

```json
{
  "routing": {
    "mode": "auto",
    "requires": ["chat", "tools"],
    "candidates": [
      {
        "model": "host-confirmed-model-a",
        "priority": 100,
        "capabilities": ["chat", "tools", "image"],
        "context_profile": {
          "effective_context_tokens": 8192,
          "reserved_output_tokens": 1024,
          "estimator_id": "compat_bytes_v1",
          "safety_margin_tokens": 256
        }
      },
      {
        "model": "host-confirmed-model-b",
        "priority": 90,
        "capabilities": ["chat", "tools", "image"]
      }
    ]
  }
}
```

能力仅允许 `chat/tools/image/reasoning_effort`；缺席表示未知／未声明，不能当已验证。显式 effort 另要求 reasoning_effort，实际消息有图片／工具时自动增加 image／tools 要求，附件和参数不删。priority 大者先，同优先级保持输入顺序。profile 缺省使用 adapter 配置的该模型 profile 或 compatibility guard，解析时补全并冻结，不声称精确窗口。RunStarted 冻结策略、候选、能力与 profile；实际 RequestSnapshot/model_usage 记录当前候选真实 model。

每个逻辑推进最多选择 3 个不同模型，共用 model_timeout 总时限。同一 run 优先延续最近成功的实际候选，仍合格时不因旧候选冷却到期而抢回。剩余总时间按剩余可尝试候选数（最多 3）均分给当前候选，覆盖准备、stream 和同模型最多一次 nonstream fallback；可选摘要最多使用当前份额的 1/3，且所有候选共用 v9 的最多 10 秒余额。这样首候选无首响应也留有切换余量；所有等待可取消。

仅在请求边界切换：503/502/504、模型 404、transport/timeout 可换下一个；401、普通／未知 403、参数／能力／普通 404 配置错误立即终止。唯一已确认的模型范围 403 例外：HTTP 403 且 JSON `error.message` 精确为 `This model is not available in your region.`、`error.code` 为数字 403，映射新 reason `model_unavailable`（retryable=false）；Auto 可以选其他合格模型，不重试该受限模型、不改变地区或访问权限。缺 code、不同 code、大小写／文本变化均不命中该例外。历史模型名不决定健康，只有实际成功请求建立当前 run 的延续偏好。

429 立即停止本次推进，不换候选绕过等待；`Retry-After` 的秒数或 IMF-fixdate 被转换为等待下限，同一 engine 的整个 gateway 暂停至 `max(60 秒, Retry-After)` 到期。可切换的服务失败候选冷却 60 秒，本次推进不绕回；认证／配置错误不靠给单候选降温而让下一句绕到其他模型。冷却作用域是当前 engine 实例（固定 gateway/key），使用不含凭证的随机 scope_id；新建／load engine 不继承旧实例健康状态。历史事件保留供审计，恢复仍保留同一 run 成功模型偏好与逻辑请求已选模型／deadline。没有可用候选时明确列出已选择模型和能力／冷却原因。换模型前重新渲染、压缩与计量；工具执行入口不参与重试，完整成功回复落盘后才发布工具批次。部分文字失败先 StreamReset 再继续。

图片：Auto 使用候选自身的 image 声明，允许全局 `image_support=false` 时选择支持 image 的候选并原样携带图片；手动 model 仍遵守全局 image_support。effort 同样按候选声明筛选，拒绝时不去参重试。

`model_route.stage` 精确枚举为 `selected | cooldown | failed | succeeded`。selected 在任何该候选请求（含摘要）前落盘；cooldown 表示跳过、没有新 attempt；failed/succeeded 是候选结果，若已调用推进模型则 attempt_id 关联最后一个物理 attempt。切换表现为同一 logical_request_id 下 failed(A) → selected(B)。每候选 request_id 不同，同模型 stream/nonstream fallback 共用 request_id，model_usage.attempt_index 为 1/2、attempt_id 各自不同；最多 3 个候选不等于最多 3 个物理请求，摘要另有 purpose=compaction。首次 selected 保存总 deadline，resume 不重置同一逻辑请求的已选模型、总／摘要 deadline；崩溃前只 selected 而无结果的候选也不绕回。

```json
{"type":"model_route","scope_id":"engine-uuid","logical_request_id":"step-uuid","run_id":"run-uuid","turn_id":2,"request_id":"candidate-request-uuid","model":"host-confirmed-model-a","stage":"failed","attempt_id":"physical-attempt-uuid","reason":"endpoint_unreachable","http_status":503,"cooldown_until_ms":1795080060000,"deadline_ms":1795080120000,"summary_deadline_ms":1795080010000,"restored":false}
```

先落盘再发事件，resume 重放带 restored=true；export/load 保留记录，但旧 scope 的冷却不影响新 engine。TaskMemo envelope 升为 schema 6，reader 接受 1..=6；旧 reader 明确拒绝 6，旧 C consumer 忽略未知事件。C ABI 仍为 28 个符号，不增加 Key/BaseURL 的 run 级覆盖。Rust RunOptions/ResolvedRunOptions 新增可选 routing 字段，已有 struct literal 需补 routing:None；旧 JSON 缺省为 None，既有 trait 方法有默认实现。

> 状态：宿主工具接缝已在 `d5f7ae3` 落地；第 9 节的“纯 core + 系统适配包”拆分已实现；第 10、11 节各追加两个入口，第 12 节追加 conversation projection，当前 C ABI 为 28 个符号。本文不承载 CAD/CAM、工程或设备业务。

## 1. 场景与范围

Cavo 的 Qt 宿主在本地调用 `mako-core`：同一任务支持模型流式事件、取消、图片输入和多轮对话；模型需要读写工程、执行 `check -> refresh`、生成预览或访问设备时，只能调用宿主注册的 `mako-tools` 能力。手动操作与 AI 使用同一工程和同一组领域实现，不在 core 内复制一套业务能力。

已落地的宿主接缝补齐了“宿主能力如何进入既有 `ToolRegistry`、异步执行结果如何回到既有循环”。以下成熟能力保持不变：

- C ABI opaque engine/run 句柄、同线程调用、宿主拥有缓冲区和 `mako_poll_event` 非阻塞拉取；
- `text_delta` / `stream_reset` 流式渲染，`done` / `error` 终态，`mako_cancel` 后继续拉到终态；
- `mako_submit_input` / `mako_continue_task_input` 图片帧，多轮、resume、steer、队列和 TaskMemo；
- `Tool` / `ToolRegistry`、审批策略、结果入 DetailBook/TaskLine 和 `action_result`；
- `d5f7ae3` 中既有内置工具、worker/平台沙箱、MCP/Skills 仍可用；第 9 节会把通用系统工具和 OS 执行迁出 core，MCP 暂不在本次拆分中改写。

不做：改写 agent 循环；把 CAD/CAM、Qt、工程格式或 IoT 类型引入 core；为每个平台复制 Tool trait；要求桌面 shell 或 stdio 子进程才能使用宿主工具；按旧 Electron sidecar 规格开工；把 MCP 移除或作为本接缝的前置条件。

## 2. 已核对现状

| 项目 | `d5f7ae3` 现状 | 后续拆分约束 |
| --- | --- | --- |
| 工具抽象 | `Tool` 提供 spec/effect/execution/async execute，`HostTool` 复用 registry 和循环 | 保留通用契约，不造第二套循环 |
| C ABI | 28 个符号已冻结；core 不回调宿主，事件和宿主请求都只拉取 | 拆分不得改名、改签名或改变 register/poll/complete 语义 |
| 模型交互 | OpenAI-compatible client 已支持流式文本和显式图片能力 | 直接复用 |
| 多轮与取消 | submit/continue/resume/steer/queue/cancel 已闭环，取消会传到待执行宿主请求 | 直接复用 |
| 内置执行 | `d5f7ae3` 中 read/write/http/shell 依 effect 走进程内或 `mako-worker`；平台选择集中在 tools/sandbox | 第 9 节将其整体迁到 `mako-system-tools`；Cavo 始终关闭内置工具，外部能力走 `mako-tools` |
| MCP | tool adapter 已能注册和回传结果，但生产传输只有 core 启动的 stdio child | 保留兼容；Cavo 本地调用不依赖它 |
| 宿主能力 | 3 个追加式 C ABI 和 bounded broker 已落地；`action_request` 仍只是执行前观察事件 | 原样保留，系统能力也不得绕过 broker 的审批时点 |

`ActionRequest` 不能直接当宿主执行协议：它在权限/确认完成前发出，而且内置/MCP 工具也会发出；监听它执行会绕过确认并可能重复副作用。

## 3. 最小主线：宿主轮询，不回调

只采用一条主线：`mako-tools` 以 JSON 清单注册；core 在实际获准执行时把请求放入 engine 级有界队列；宿主在创建 engine 的同一 C ABI 工作线程轮询请求，转交 `mako-tools` 异步执行，再把结果送回 core。等待期间 agent run 保持异步，Qt UI 不被阻塞。

选择轮询而非回调的理由：现有 ABI 已冻结为“core 不回调宿主”且同一句柄线程亲和；回调会从 Tokio worker 进入 Qt，额外引入线程切换、重入和 userdata 生命周期问题。轮询可复用 `POLL_OK / EMPTY / BUFFER_TOO_SMALL`、缓冲区和 pending-event 纪律，改动半径最小。Qt 可用已有 core bridge 线程上的短间隔 timer 或事件循环驱动两个拉取面，不在 UI 线程忙等。

流程只有一条：

```text
Qt core bridge thread
  -> engine_create(config: builtin_tools=false)
  -> register_host_tools(mako-tools manifest)
  -> submit / continue / resume
  -> poll_event()                         # 模型/UI 事件
  -> poll_host_tool() 得到 call           # 只有此事件可执行
  -> mako-tools 按本地实现异步执行
  -> complete_host_tool(result)
  -> core 记录 ToolResulted/ActionResult，继续既有循环
```

## 4. C ABI 与 JSON 契约

### 4.1 追加符号

名称已由 `tests/abi_manifest.rs` 锁定；全部 28 个符号不得改签名、改返回值或改语义。

```c
int32_t mako_register_host_tools(
    MakoEngine *engine,
    const uint8_t *manifest_json, size_t manifest_len);

int32_t mako_poll_host_tool(
    MakoEngine *engine,
    uint8_t *out_buf, size_t out_cap, size_t *out_len);

int32_t mako_complete_host_tool(
    MakoEngine *engine,
    const uint8_t *request_id, size_t request_id_len,
    const uint8_t *result_json, size_t result_len);
```

- 注册必须发生在该 engine 第一次 submit/continue/resume 前；一次提交整份清单，重复注册、重复工具名、未知字段或非法 schema 原子失败，不留下半份 registry。
- `mako_load` 后也先注册再 resume/continue，使 journal 中已知的工具名能重新绑定当前平台实现。
- `mako_poll_host_tool` 非阻塞，复用 `MAKO_POLL_OK / EMPTY / BUFFER_TOO_SMALL`；缓冲不足时保留消息，扩容重试不得丢。engine 尚活时没有可用的 `CLOSED` 状态。
- `mako_complete_host_tool` 接受一次结果。未知、已完成、已取消、已超时的 request id 返回 `MAKO_ERR_STATE_MISUSE`；绝不恢复已终止 run。
- `d5f7ae3` 中 config 字段 `builtin_tools` 缺省为 `true`，Cavo 设为 `false`。纯 core 拆分后的兼容处理见 9.4：不会静默忽略或悄悄移除旧能力。MCP 字段仍可用，但不是 Cavo 本地宿主工具的必需链路。

### 4.2 能力清单

```json
{
  "schema_version": 1,
  "provider": "mako-tools",
  "tools": [
    {
      "name": "mako__project__check",
      "description": "Validate the current Cavo project and return structured diagnostics.",
      "input_schema": { "type": "object", "additionalProperties": false },
      "effect": "read_only",
      "idempotent": true,
      "timeout_ms": 30000
    },
    {
      "name": "mako__project__apply",
      "description": "Atomically apply an edit against an expected project revision.",
      "input_schema": { "type": "object" },
      "effect": "side_effect",
      "idempotent": false,
      "timeout_ms": 30000
    }
  ]
}
```

- 工具名稳定、全局唯一，建议 `mako__<domain>__<verb>`；core 视为不透明标识，不认识 project/CAM/device。
- `effect` 本期只有 `read_only` 与 `side_effect`。前者沿用只读策略；后者沿用 approval mode 的拒绝/询问/放行，但不解析 `args.path`，不冒充 file write/network。core 不增加“加工专用确认”；设备安全确认和是否允许自动启动由 Cavo/mako-tools 的既有策略决定。
- `idempotent` 可选且默认 `false`。只有工具实现能保证同一逻辑操作重复执行安全，或按稳定 `operation_id` 去重/对账时才能声明 `true`；`call_id` 不是去重证明。
- `timeout_ms` 必须有有限上限；description 与 JSON Schema 是模型可见契约。实际不可用的能力不得注册，不能在 UI 或结果里假成功。
- 清单只描述逻辑能力。macOS/Windows/Linux 或 Qt/原生库的实现选择由 `mako-tools` 注入；同名契约可用不同成熟实现，缺能力就从清单缺席，core 不新增平台条件编译。

### 4.3 待执行消息与结果

`mako_poll_host_tool` 返回以下两种 JSON 消息：

```json
{
  "type": "call",
  "request_id": "uuid",
  "run_id": "uuid",
  "call_id": "model-call-id",
  "operation_id": "stable-logical-operation-uuid",
  "tool": "mako__project__apply",
  "arguments": {},
  "deadline_ms": 30000
}
```

```json
{
  "type": "cancel",
  "request_id": "uuid",
  "reason": "run_cancelled"
}
```

只有 `type=call` 是执行授权。`action_request` 继续是统一观察事件，不能触发宿主副作用。`request_id` 标识一次 broker 投递，重试时会变化；`operation_id` 标识写入 TaskMemo 的稳定逻辑操作，宿主用它去重或对账；`call_id` 只是模型调用键，三者不能混用。

core 在实际派发前 fsync `ToolExecutionStarted`。崩溃、取消或超时后，未闭合的只读调用可在当前策略仍授权时重试；副作用调用只有持久事实和当前清单都声明幂等时才复用同一 `operation_id` 重试。其余调用闭合为 `outcome_unknown`，不得按 `call_id` 自动重放。

宿主完成时提交：

```json
{
  "ok": true,
  "content": { "revision": 18, "invalidated": ["cam"] },
  "summary": "Project updated to revision 18",
  "metadata": {}
}
```

或：

```json
{
  "ok": false,
  "error": {
    "code": "conflict",
    "message": "Expected revision 17, current revision is 18",
    "retryable": false,
    "details": { "current_revision": 18 }
  }
}
```

`content/error` 作为结构化 JSON 写入现有 detail，并以既有截断规则进入下一轮模型上下文；`summary` 进入 `action_result`。`cancelled`、`timeout` 映射既有 machine reason，其余宿主错误映射 `tool_failed`，原始 `code/details` 不丢。最小错误码集为 `invalid_arguments / conflict / permission_denied / cancelled / timeout / unavailable / failed`。

## 5. 生命周期、取消、线程与所有权

- `MakoEngine` 持有 host broker、注册清单和所有 pending 请求；`MakoRun` 仍只持有一次 run。一个 engine 同时只有一个活动 run，宿主工具请求仍按当前循环顺序执行。
- run 取消或宿主工具超时会先从 pending 表原子移除，再排入一条 `cancel` 消息并终结等待；晚到结果返回 state misuse。取消是协作信号，不承诺回滚已提交的设备/文件副作用。
- `mako-tools` 在提交副作用前再次检查取消，并对声明幂等的工具用 `operation_id` 去重或对账。工程写入必须带 `expected_revision`、事务式全成或全败；冲突不得局部落盘。成功结果返回新 revision 和旧 CAM/预览失效信息；手动编辑与 AI 编辑都遵守同一规则。
- 关闭顺序：停止投递新调用 -> cancel 活动 run -> 继续拉取并转发 cancel -> 等 `done/error` 或 CLOSED -> run destroy -> engine destroy。不得为省事在活动请求期间提前 destroy。
- 所有使用同一 engine/run 的 ABI 调用和对应 `mako_last_error` 保持在创建它们的 core bridge OS 线程。`mako-tools` 可在 UI、线程池或平台服务异步执行，但完成结果必须 marshal 回该线程再调 C ABI。
- 输入字节只借用到函数返回；core 在注册/complete 时复制所需 JSON。输出缓冲由宿主分配；core 不持有 Qt 指针，不保存 userdata，也不从 Tokio 线程调用宿主代码。

## 6. 已落地的宿主接缝

1. 在 `tools` 领域增加 `HostTool` 和共享 `HostToolBroker`。adapter 实现现有 `Tool`，执行时排队并等待 one-shot 结果；future drop guard 负责精确取消该 request。
2. 工具的“执行位置”和“副作用分类”继续分开：增加 host execution 路由；host side effect 走 allowed-tools/approval，但不走内置 worker，也不套文件路径规则。
3. 注册阶段把整份 manifest 校验后一次性合并到 registry；Engine 在首次运行后冻结 registry。为此只给 registry 增加受控的 pre-run 装配入口，不支持运行中热插拔。
4. C ABI 只做 JSON/缓冲/错误码薄转发；broker 和状态机留在 Rust 领域层。此提交没有改内置 worker、平台沙箱或 MCP stdio transport；后续系统能力拆分由第 9 节单独约束。
5. Cavo 配置关闭默认内置工具并注册 `mako-tools`；模型能力清单来自实际宿主 registry。外部文件、工程、CAD/CAM、相机、云和设备操作不得绕开该宿主门面。

## 7. 宿主接缝验收基线

验收以 fake host executor 完成，不依赖 Qt、真实模型、shell 或 stdio 子进程：

- 28 个 C ABI 符号及已有 C ABI 测试不回归；`d5f7ae3` 的当前实现中，`builtin_tools` 缺省仍得到当前平台默认工具集。
- 注册 2 个 fake 工具后，模型能看到清单；重复名/坏 schema/运行后注册均原子失败。
- `poll_host_tool -> async complete -> action_result -> 下一次模型调用` 跑通，content/summary/error 保真，BUFFER_TOO_SMALL 重试不丢请求。
- 宿主工具等待期间 `text_delta`、普通 event poll 和 Qt 线程不被阻塞；同一任务连续 submit/continue 及图片输入不回归。
- cancel、timeout、late result、duplicate result、engine close 四条竞态 fail closed；不会双执行、不会把旧结果交给新 run。
- `builtin_tools=false` 时没有 read/write/http/shell；无 MCP 配置、无 worker、无桌面 shell仍能跑通 fake 宿主工具闭环。
- 静态检查确认 engine/taskmemo 不引用 Cavo/CAD/CAM/Qt 类型，平台 cfg 没有散入 host adapter。

上述 broker、3 个追加 C ABI、manifest/result 校验、registry freeze 和竞态测试已随 `d5f7ae3` 一并落地。第 9 节的系统适配包拆分必须保留这条验收基线。

## 8. 待总架构统一的跨域项

- `mako-tools` 首批逻辑工具名、逐工具 JSON Schema 与哪些能力一期真实可用；core 只规定通用 envelope。
- 工程并发字段的最终命名（本文建议 `project_id / expected_revision / revision / invalidated`）以及 `check -> refresh` 后 CAM 失效的领域语义。
- Cavo 的 approval mode 与设备启动安全策略；core 不新增加工专用确认，也不替宿主绕过确认。
- Flutter 后续宿主可复用同一 C ABI/manifest/result 契约，但不要求与 Qt 共用具体实现，也不纳入一期同步交付。

## 9. 纯 core 与系统适配包拆分设计

### 9.1 边界与依赖方向

`mako-core` 只保留平台无关的 agent 大脑：模型循环、上下文、事件、持久化，通用 `Tool` / registry / host broker 契约，通用 timeout/cancel/result-size 限制，可注入的 allow/confirm policy，以及追加演进后冻结的 28-symbol C ABI。core 不理解参数中的 path、URL、IP、credential，也不识别 CAD/CAM/IoT 领域；宿主才是实际能力和安全边界的所有者。

以下能力整体迁出 core：`read_file`、`write_file`、`http_request`、`shell`，OS sandbox，worker 的发现/启动/协议/执行，路径/IP/credential 专用约束，以及消费这些能力的二进制。MCP 保持 core 中的 opt-in 兼容能力，本次不重写；Cavo 本地能力继续直接使用 host broker，不经 MCP stdio。

仓库改为保留根包的最小 Cargo workspace：

```text
mako-core/                              # package mako-core: pure brain + cdylib
  Cargo.toml                            # [package] + [workspace], default-members=["."]
  src/tools/                            # generic contracts/broker/policy only
  adapters/system-tools/                # package mako-system-tools
    src/lib.rs                          # SystemToolsConfig + default_registry
    src/tools/                          # read/write/http/shell
    src/sandbox/                        # OS sandbox + worker protocol
    src/platform/                       # centralized macOS/Linux/unsupported cfg
    src/bin/mako-worker.rs              # preserves the mako-worker binary name
```

依赖只允许单向：

```text
Qt / Flutter hosts ── frozen C ABI + host broker ──> mako-core
                                                    ▲
external mako-cli ──> mako-system-tools ────────────┘
```

`mako-system-tools` 只依赖 core 的公开 Tool 契约；core 永远不得依赖或 feature-enable adapter，不得形成 adapter -> core -> adapter 环。现有兄弟仓包 `mako-kit/mako-cli` 继续是 CLI 应用，只把 `default_registry`、配置和 worker 定位迁到 adapter API；不得把 CLI 复制进 core workspace。core 中遗留的 `src/bin/mako.rs` 在迁移完成后移除，`mako-worker` 则随 adapter 迁移并保留名称。

### 9.2 通用策略与执行契约

core 用可注入、只处理通用事实的策略替换 path/IP 专用 `Profile` 逻辑：

```rust
trait ToolPolicy: Send + Sync {
    fn evaluate(&self, request: ToolPolicyRequest<'_>) -> PolicyDecision;
}

enum PolicyDecision {
    Allow,
    Confirm { remember: bool },
    Deny { reason: String },
}
```

`ToolPolicyRequest` 只包含 tool name、通用 effect/risk、execution route 和可选的不透明 arguments；core 不从 arguments 推断 path 或 URL。Rust 宿主通过 `Engine::new_with_policy` / `load_with_policy` 注入实现，现有构造器使用诚实的简单默认：read-only 允许，side-effect 默认确认，不提供静默 full access。显式 `FullAccess` 即使保留，也只能改变 core 的确认决策，绝不能绕过 adapter sandbox。

通用 taxonomy 收敛为 `ToolEffect::{ReadOnly, SideEffect}` 与 `ToolExecution::{InProcess, Host}`。删除 core 的 `Worker` execution route；系统 adapter 的 Tool 在自身 future 内调用 adapter-owned worker/sandbox，并对 core 统一声明 `SideEffect`。`HostSandbox`、路径/IP policy、escape hatch、worker config 及相关错误移入 adapter。冻结的 wire error/event（包括 `worker_missing`）为兼容可继续由 adapter 产生。

core 必须在持久化和注入模型上下文前，对所有 route 的 tool result 统一执行 `max_output_bytes` 限制。

### 9.3 系统适配包职责

`mako-system-tools` 提供 `SystemToolsConfig` 和 `default_registry(&SystemToolsConfig)`，并拥有 workspace root、读写/credential 路径、shell network、HTTP allowlist、worker path、sandbox、adapter timeout/output limit 及保留的 escape-hatch policy。所有平台 `cfg` 集中在一个 adapter platform module；adapter 在执行系统工具前完成 path/IP enforcement，在不支持的平台 fail closed。

根包不再直接依赖仅为系统执行使用的 `ipnet` 或 `libc`；`reqwest` 因 OpenAI model client 仍留在 core。Tokio `process` 仍由本次明确保留的 MCP stdio transport 使用，不能为了表面依赖数字移除。系统/sandbox/worker 测试移入 adapter；root acceptance 只保留纯 core 行为，并以 fake in-process/host tools 覆盖审批、取消和结果限制。

### 9.4 冻结 C ABI 与旧宿主迁移

原有 23 个符号的名称、签名、错误码以及 host register/poll/complete 语义全部保持不变；第 10 节只追加两个显式凭证入口，不创建第二套兼容 dylib，也不复制冻结 ABI。`allowed_tools`、`approval_mode`、`tool_timeout_ms`、`max_output_bytes`、模型/提示词/任务字段和 host manifest flow 继续由 core 支持。

纯 core 无法再兑现 `builtin_tools=true`。为避免无字段旧调用静默失去能力，JSON 缺省仍按 `true` 解码；无论显式还是缺省得到 `true`，engine create/load 都返回 `MAKO_ERR_INVALID_ARG`，错误信息明确要求调用方选择以下迁移路径之一：

1. 显式设置 `builtin_tools=false` 并通过 host broker 注册能力；
2. Rust/CLI 调用方使用 `mako-system-tools` 组装 registry。

Maker Qt 与当前 Mako 两端继续显式设置 `builtin_tools=false`。以下旧系统专用 C config 字段只要出现就返回 `MAKO_ERR_INVALID_ARG`，不得忽略：`workspace_root`、`read_paths`、`write_paths`、`cred_denylist`、`shell_allow_network`、`http_allow_ips`、`escape_hatch_tools`、`worker_path`、`host_sandbox`。Maker 当前还传入 `host_sandbox=full_responsibility`，其应用负责人必须在升级 core 的同一迁移中删除该字段；Mako 应用负责人按同一清单核对并更新自身调用点，core 不为这些旧字段保留平台执法实现。

Rust 调用方把 `mako_core::default_registry` / `ToolConfig` 迁到 `mako_system_tools::default_registry` / `SystemToolsConfig`。外部 `mako-cli` 保留 workspace/sandbox/worker 用户界面，但这些选项只配置 adapter，不再进入 `EngineConfig`。per-engine API key 注入是后续独立接口，不混入本次工具/sandbox 拆分。

### 9.5 实现门禁与检查命令

实现必须通过：

```sh
cargo fmt --all --check

cargo check -p mako-core --lib
cargo tree -p mako-core --depth 1
cargo check -p mako-system-tools --all-targets

cargo test -p mako-core --lib
cargo test -p mako-core --test abi_manifest
cargo test -p mako-core --test engine_acceptance
cargo test -p mako-core --test interactive_acceptance
cargo test -p mako-core --test c_abi_consumer_smoke

cargo test -p mako-system-tools
cargo clippy --workspace --all-targets -- -D warnings
```

`c_abi_consumer_smoke` 必须实际编译一个包含 `include/mako_core.h` 的最小 C consumer，链接/加载生成的 cdylib，并验证 28 个冻结符号可达、显式 key create、run-options 与 conversation page 入口可用，以及 `builtin_tools=false -> register fake host manifest` 可用；不得依赖真实模型、外部网络、截图或录屏。该 smoke 同时覆盖 `builtin_tools=true` 和旧系统字段的明确拒绝。

依赖门禁还要确认：`mako-core` 不依赖 `mako-system-tools`，不再直接依赖 `ipnet` / `libc`，adapter 到 core 只有单向边；根 workspace 的 `default-members=["."]` 保证现有 `cargo build --release` 只构建 pure core cdylib，`cargo build -p mako-system-tools --bin mako-worker` 才显式构建 worker。外部 CLI 在其仓内另行运行现有 build/test，确保只切换 adapter import 和配置。未在 iOS/Android target 上实际编译前，不宣称支持这些平台。

旧 root `mako` 二进制不复制到 adapter：正式承接点是兄弟包 `mako-kit/mako-cli` 的 `cargo build` / `cargo test`。旧 `cli_crash_recovery` 用例依赖已退役 CLI 私有的 `--crash-after-event` 开关，不作为新 CLI 通过项冒充保留；其 durable journal/pending-call 机制由 core 的 `multi_turn_acceptance` 和 `engine_acceptance` 继续覆盖。原 `sandbox_acceptance` 则完整迁入 adapter，不能删除或跳过来换取绿灯。

## 10. 显式 per-engine API key

为让同一宿主进程中的不同 engine 使用彼此独立的模型凭证，ABI 在原 23 个符号不变的前提下只追加：

```c
int32_t mako_engine_create_with_api_key(
    const uint8_t *config_json, size_t config_len,
    const uint8_t *api_key, size_t api_key_len,
    MakoEngine **out_engine);

int32_t mako_load_with_api_key(
    const uint8_t *config_json, size_t config_len,
    const uint8_t *envelope_json, size_t envelope_len,
    const uint8_t *api_key, size_t api_key_len,
    MakoEngine **out_engine);
```

原 `mako_engine_create` / `mako_load` 的签名和 `MAKO_API_KEY` 环境语义不变。两个新入口只使用显式传入的 key，不读取、修改或回退到进程环境；因此这两个入口同时要求 `mcp_servers[].env` 为空，非空时明确返回 `MAKO_ERR_INVALID_ARG`，而不是为装配 MCP 子进程去查环境。key 必须是含至少一个非空白字符的 UTF-8。NULL + 非零长度、非法 UTF-8、零长度或纯空白均返回 `MAKO_ERR_INVALID_ARG`，把 `*out_engine` 写为 NULL，并给出稳定的纯文本 `mako_last_error`。输入 bytes 只借用到调用返回，成功后 engine 持有独立副本；不同 engine 可在各自所属 OS 线程并发使用不同 key，不引入全局锁或环境变量改写。

key 只属于 model transport：不得写入 config、prompt、事件、日志、工具请求/结果、TaskMemo/export 或诊断。`OpenAiClient` 的 `Debug` 固定显示 `[REDACTED]`，流式与非流式路径在 provider body、协议或 transport 错误离开 client 前按当前 engine 的完整 key 做精确替换。这里不承诺内存零化。

验收只使用 loopback fake model endpoint：并发 create/load 两个 engine 后核对各自 Authorization header，修改调用方原 key buffer 后仍保持正确；同时核对 request body、事件和 export 不含 key。显式凭证提交完成时 ABI 为 25 个符号；第 11 节追加后为 27 个，第 12 节再追加为 28 个。C consumer 至少实际调用一次显式-key create；不调用真实或付费模型服务。

## 11. Per-run model 与 reasoning effort

### 11.1 最小 API 与兼容边界

Rust core 增加 `RunOptions { model: Option<String>, reasoning_effort: Option<ReasoningEffort> }`，其中 effort 只接受 `auto / low / medium / high`。`submit_input_with_options` / `continue_task_input_with_options` 是主入口；纯文本调用可传空 images。旧 Rust 与 C 入口继续调用同一实现的默认 options，行为不变。C ABI 只追加两个图文统一入口，因此总数从 25 增到 27：

```c
int32_t mako_submit_input_with_options(
    MakoEngine *engine,
    const uint8_t *goal, size_t goal_len,
    const uint8_t *images, size_t images_len,
    const uint8_t *options_json, size_t options_len,
    MakoRun **out_run);

int32_t mako_continue_task_input_with_options(
    MakoEngine *engine,
    const uint8_t *goal, size_t goal_len,
    const uint8_t *images, size_t images_len,
    const uint8_t *options_json, size_t options_len,
    MakoRun **out_run);
```

`options_json` 是 `{"model":"...","reasoning_effort":"auto|low|medium|high"}`，两个字段均可省略，未知字段、空白 model 或未知 effort 返回 `MAKO_ERR_INVALID_ARG` 并保持 `out_run=NULL`。options 不能改 `base_url`、provider 或 API key；跨 provider 必须创建合适的新 engine。模型目录、`GET /models` 与列表 UI 仍归宿主，不进入 core。

### 11.2 手动模式的冻结、持久化与模型抽象

手动模式每次新 run 在占有 active-run 槽后原子解析并由 `ModelClient::resolve_run_options` 解析成 `ResolvedRunOptions`，随后先写入 `RunStarted.run_options` 再启动模型循环。记录包含实际 model、请求的 effort 以及实际 request 语义；reasoning_effort 的 `auto` 解析为 `reasoning_request=omitted`，表示请求体不发送该字段、由 provider 使用默认值，绝不声称知道 provider 内部实际推理计算。手动模式一个 run 的所有 turn、流式请求、流失败后的非流式 retry 都只引用这一份不可变值，活动 run 不接受切换，下一个 run 才能选另一组值。Auto 为本节的新例外：冻结策略与候选快照，允许实际模型/profile 在请求边界变化，具体以顶部 Auto 契约为准。

export/load 保留该记录，resume 先让当前 adapter 重新验证记录的值，再原样使用，不能用当前默认覆盖。旧 journal 缺 `run_options` 时才明确回退到当前 engine/model client 的默认值。内存 queue 存放入队时已经解析的 options，后续 UI 状态或调用方对象变化不会改变它；旧 enqueue ABI 没有 options，继续快照 engine 默认值。

`ModelClient` 保留既有 `chat` / `chat_stream` 必需面，并以有默认实现的 `resolve_run_options`、`chat_with_options`、`chat_stream_with_options` 扩展，所以旧自定义 client 不需改代码即可继续使用默认模型；它若收到显式 model/effort 会在请求前明确报 unsupported，而不是静默忽略。OpenAI-compatible adapter 支持 per-run model，并要求宿主通过 engine config 的 `reasoning_effort_support=unknown|supported|unsupported` 声明 effort 能力：默认 unknown 与明确 unsupported 都在请求前拒绝 low/medium/high；只有 supported 才发送字段。provider 自身返回 unsupported 时继续映射现有 `unsupported_param` 运行错误，不静默删参或降级重试。

### 11.3 相关验收

只使用 fake model client 与 loopback fake provider，不付费调用、不截图、不重复无关全量测试：

- 相邻 run 使用不同 model/effort，且同一 run 的 stream、nonstream fallback、所有 turn 完全一致；
- 图文与 options 同时传入，request body 的 model/reasoning/image 均正确；
- RunStarted、export/load/resume 保留解析值，旧 journal 缺字段按 legacy 默认读取；
- unknown/unsupported 在 transport 前明确失败，provider 拒绝映射 `unsupported_param`；
- queue 在入队时快照解析后的选择；
- 旧 Rust trait 实现、旧 C ABI 与旧 journal 不回归；header、manifest 和 C consumer 精确覆盖 28 个符号。

## 12. TaskMemo conversation 投影

core 从 append-only TaskLine 派生唯一 conversation projection；宿主不得另存第二份事实 transcript。Rust 使用 `Engine::conversation(after_cursor, limit)`，C ABI 追加第 28 个符号 `mako_conversation_page`，既有 27 个签名与语义不变：

```c
int32_t mako_conversation_page(
    MakoEngine *engine,
    uint64_t after_cursor,
    uint32_t limit,
    uint8_t *out_buf, size_t out_cap, size_t *out_len);
```

`after_cursor` 是独占的 journal seq，0 表示从头读取，绝不是进程重启后会重置的 runtime event seq；`limit` 必须在 1..=1000。返回 JSON 为 `{"items":[...],"next_cursor":N,"has_more":bool}`，item 只包含 `user / assistant / tool / terminal` 四类。user 覆盖 RunStarted goal 与 Steered，assistant 保留 text/tool calls 且不重复 FinalAnswer，tool 保留 DetailRef、partial/error 与关联工具名，terminal 来自 RunFinished。审批、request snapshot、compaction、dispatch marker 等内部事实不直接进入对话。

分页游标始终单调推进到已经扫描的 journal seq；即使中间只有内部事实，也不会让宿主反复扫描。投影不写回 TaskMemo、不进入 export payload、不成为第二份可漂移日志；export/load 后对同一 journal 必须得到相同 items 和 cursor。

## 13. 模型 token usage 事实与实时事件（已实现）

### 13.1 当前缺口与责任边界

当前 `ModelReply` 只有 text/tool calls；OpenAI-compatible 的非流式 `ChatResponse` 和流式 `StreamChunk` 都不解析 `usage`，流式请求也不声明 `stream_options.include_usage`。因此 usage-only 尾块会以空 choices 被跳过，engine/event/TaskMemo 均没有实际 token 消耗事实。`TokenEstimate` 只服务 Working View 的上下文硬预算，是带 uncertainty 的保守估算，**不得**冒充 provider 实际计费或消耗。

本增量只建立一条共享事实链：model adapter 接收 provider usage → engine 关联逻辑请求与物理 attempt、持久化完整 snapshot → 通过既有 event poll 给 Qt/Flutter/Go → 宿主展示。core 不内置模型价目表、币种、汇率或费用 UI；费用由宿主按 model/provider/account 的外部价格配置计算。以下三个概念保持分离：

- **token 总消耗**：provider 对实际物理请求报告的 usage，可能缺失或不完整；
- **当前上下文占用**：发送前的 `TokenEstimate` / profile budget，用于防超窗，不是账单事实；
- **费用**：宿主根据价格表对 usage 的派生值，不进入 TaskMemo 事实。

### 13.2 标准化 usage 与 unknown 语义

```rust
struct ModelUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    reasoning_output_tokens: Option<u64>,
}

struct UsageTotal {
    value: Option<u64>, // 已知 attempt 的和；没有任何已知值时为 None
    complete: bool,    // 所有纳入 attempt 都有该字段的 provider-final 值
}
```

每个字段只保存 provider 明确报告的值：未报告就是 `None`，不得填 0，不从字符数、UTF-8 bytes、TextDelta 数量、input/output 之和或 tokenizer 估算补造。provider 报了 0 才能保存 `Some(0)`。`total_tokens` 保留 provider 自己报告的 total；即使 input/output 都已知，也不替 provider 合成缺失 total。

`cached_input_tokens` 是 `input_tokens` 的子集，`reasoning_output_tokens` 是 `output_tokens` 的子集；二者用于拆分展示，绝不能再次加到 input/output/total 上。provider 只给子集而没给父项时仍按事实传递，父项保持 unknown。各字段独立累计：一个 run 有部分 attempt 缺字段时，`UsageTotal.value` 可显示已知小计，但 `complete=false`，不能把小计标成完整总量；没有 attempt 或没有任何已知值时必须返回 `{"value":null,"complete":false}`，不能显示完整的零消耗。

### 13.3 逻辑请求、物理 attempt 与幂等累计

每次 engine 准备一次模型推进或内部摘要时生成稳定 `request_id`；每次真正发 HTTP 请求前生成新的 `attempt_id` 和从 1 开始的 `attempt_index`。stream 失败后的 non-stream fallback 与原 stream 共享 `request_id`，但必须是不同 attempt；两个物理请求都可能产生消耗，不能互相覆盖。普通推进与上下文摘要用 `purpose=advance|compaction` 区分，二者都计入 run/task 总量。

TaskLine 使用一种重复 snapshot 事实，而不是 token delta：

```rust
ModelUsageSnapshot {
    run_id: String,
    turn_id: Option<u32>,
    request_id: String,
    attempt_id: String,
    attempt_index: u32,
    purpose: ModelRequestPurpose, // advance | compaction
    model: Option<String>,
    state: ModelAttemptState,     // in_progress | succeeded | failed | cancelled | timed_out
    revision: u32,
    provider_usage_final: bool,
    usage: ModelUsage,
}
```

同一 attempt 的每条记录都是截至该 revision 的**完整累计 snapshot**，不是增量。replay 按 `(attempt_id, revision, journal_seq)` 取最新 snapshot，再跨 attempt 求和；host 收到多次事件也必须按 attempt 替换，不能把每块累计值重复相加。所有已开始的物理 attempt 都纳入总量，不因 succeeded/failed/cancelled 而丢弃；存在 in-progress attempt、缺少 provider-final usage 或某字段未报告时，该字段的 aggregate `complete=false`。attempt 开始前先 append/fsync revision 1 的全 unknown `in_progress` snapshot；usage 更新和终态各 append 新 revision。正常推进的 `RequestSnapshot` 追加带 default 的 `request_id` 以关联审计请求，usage snapshot 自身保存 run/turn/request/attempt；compaction 没有对外 request snapshot 时仍用独立 request id 和 purpose 记录。新增 journal event 时 envelope schema 从 4 bump 到 5，新 reader 继续接受 1..=5，旧 reader 对 schema 5 明确拒绝。

取消、timeout、断流或失败时，engine 用最近一次已知 usage 写 terminal snapshot。没有 provider-final usage 就保持 `provider_usage_final=false`；已收到的字段保留，没收到的字段仍是 None。成功响应也可能完全没有 usage，此时 state 是 succeeded，但 usage 仍 unknown/incomplete，不能显示零消耗。持久化失败继续遵守 writer poison/fail-closed，不先向宿主发布未落盘的 usage。

### 13.4 ModelClient 兼容接缝与 provider 时序

不把 usage 直接加进公开 `ModelReply` 字面量，避免让既有 custom `ModelClient` 源码因缺字段失去兼容。`ModelClient` 追加带默认实现的 observer-aware 方法；默认委托既有 `chat_with_options` / `chat_stream_with_options` 且不报告 usage。OpenAI adapter 覆盖新方法，通过 `ModelUsageObserver` 上报 provider 的累计 snapshot；engine observer 负责附加 request/attempt id、持久化和发事件。

OpenAI 非流式从顶层 `usage` 读取最终 snapshot，并把 `prompt_tokens/completion_tokens` 规范化为 input/output；流式必须接受 `choices=[]` 且只带 usage 的尾块。收到 provider usage 的当时就上报，不等宿主按 TextDelta 猜测。若 provider 只在流尾返回 usage，UI 只能在流尾得到准确更新；core 不承诺逐 token 计数。若 provider 发送多次累计 usage，revision 递增、latest-wins，不能逐块求和。

流式 usage 请求采用显式 capability，不做探测重试：

- `usage_reporting=passive`（默认）：不修改请求，只解析 endpoint 自愿返回的 usage；
- `usage_reporting=stream_include_usage`：宿主确认兼容后才发送 `stream_options:{"include_usage":true}`；
- 不提供“先带参数，400 后悄悄去参重试”的 auto 模式。声明 supported 但 endpoint 明确拒绝 `stream_options/include_usage` 时映射专用的 non-fallback usage capability error（wire reason 仍可用 `unsupported_param`），记录 failed attempt，不因为 telemetry 参数再发一次模型请求；不能让现有“内容流失败后 non-stream fallback”吞掉这个错误。

usage 缺失本身不触发 retry，也不改变既有 tool/副作用执行。现有 stream 内容失败 → non-stream fallback 仍是两个明确 attempt；若第一次 attempt 已有 usage 就照实累计。取消和 timeout 不为补 usage 发额外请求。

### 13.5 宿主事件、恢复与 ABI 兼容

沿用 `mako_poll_event`，不为 usage 新增 C 函数。追加 JSON event `type=model_usage`：

```json
{
  "type": "model_usage",
  "request_id": "uuid",
  "attempt_id": "uuid",
  "attempt_index": 1,
  "purpose": "advance",
  "model": "provider-model",
  "state": "succeeded",
  "revision": 2,
  "provider_usage_final": true,
  "restored": false,
  "usage": {
    "input_tokens": 120,
    "output_tokens": 18,
    "total_tokens": 138,
    "cached_input_tokens": null,
    "reasoning_output_tokens": null
  },
  "run_total": {"input_tokens":{"value":120,"complete":true}},
  "task_total": {"input_tokens":{"value":120,"complete":true}}
}
```

event 是 attempt/run/task 的 snapshot，不是 delta；`EventEnvelope.seq` 仍只用于当前进程事件队列去重，跨重启的事实键是 attempt id + revision + journal seq。每次 append 成功后才 emit。正常 live event 带 `restored=false`；resume 在任何新 attempt 前，按 journal 顺序为当前 run 的每个 attempt 重发其 latest snapshot，并标记 `restored=true`。宿主仍按 attempt key 替换，因此 restored snapshot 不会重复累计。终态任务没有 run stream 时，既有 `mako_conversation_page` 响应追加可选顶层 `usage` view，宿主用同一投影恢复 task/per-run totals，不解析原始 TaskLine，也不另存第二份账本。

现有 28 个 C ABI 符号和签名不变。event taxonomy 做 additive minor 演进：新 core + 旧宿主必须按 `type` 分发并忽略未知 event；若某宿主当前对未知 type fail closed，升级 core 前必须先发布 unknown-event fallback。旧 core 不会发送 `model_usage`，新宿主将其视为 usage unavailable。conversation JSON 的新 `usage` 字段同样可选，旧消费者忽略未知字段。usage 不包含 API key、Authorization、prompt、response 正文或价格。

### 13.6 最小实现与验收边界

实现只改 model usage contract、OpenAI-compatible 解析、engine attempt ledger、TaskMemo snapshot/event 与既有 C JSON 转发；不顺带实施 MA-009/010/011/013，不实现 readiness wait，不改工具 dispatch、移动制品格式或宿主价格 UI。单独本地提交，至少验证：

- fake provider 非流式 final usage 与流式 usage-only 尾块；choices 为空也不丢 usage；
- 同一 attempt 多个累计 snapshot latest-wins，stream fallback 的多个 attempt 分别累计且不重复；
- 同一 run 多次 advance + compaction 按 purpose 区分，run/task totals 正确；
- usage 完全缺失、字段部分缺失、provider 显式 0 的三种语义；cache/reasoning 子集不二次加总；
- 取消、timeout、断流、失败在无 final usage 时保留已知小计并标 incomplete；不为补 usage 重试；
- export/load/resume 后 attempt revision、run/task totals 不重复、不归零，conversation usage view 一致；
- `passive` 不发送 stream_options；显式 include_usage 的拒绝不自动去参重试；
- 旧 custom ModelClient 继续编译，旧 C consumer 忽略新增 event/字段，ABI manifest 仍精确为 28 个符号。

测试只用 fake client/loopback provider，不调用付费模型，不截图录屏；review 放行前不改 runtime。

## 14. 移动 C ABI 产物（2026-11-22）

本次生产代码基线为 `ea608a73120fdae2ff4c5171da8eaa79e7ac67b4`，crate 版本 `0.1.0`、C ABI 28 个符号、TaskMemo schema 6。移动端沿用本文的 host-tools、显式 per-engine key、run options、Auto 和 conversation 接口；没有第二套 Agent loop 或移动专用领域规则。打包时检查 `src/`、Cargo manifest/lock 与 header 均等于该基线。旧 `target/aarch64-linux-android/release/libmako_core.so` 是 11 月 9 日产物，28 个导出本身不能证明包含后续修复，故本次使用既有工具链与缓存离线补建。未修改其他仓库。

首批 Android／simulator 交付目录为 `target/mobile/mako-core-mobile-ea608a7/`，压缩包为 `target/mobile/mako-core-mobile-ea608a7.tar.gz`，保持原包不变。device arm64 独立补充目录为 `target/mobile/mako-core-ios-device-arm64-ea608a7/`，压缩包同名追加 `.tar.gz`。两包均含统一 `include/mako_core.h`、Core MIT LICENSE、Cargo.lock、`manifest.json`、全包 `SHA256SUMS`、打包时的本文副本、同一份 C consumer 及第三方许可原文。首包许可索引 conservatively 包含正常与构建依赖共 128 个 crate（含编译期依赖），补充包按 device target 独立生成许可索引，另附 Rust 标准库 copyright／license；本次构建没有下载 crate 依赖。产物均不含 `mako-system-tools`、worker 或 CAD/CAM/IoT 实现；保留的 MCP stdio 是宿主显式配置的传输能力，移动 host-tools 接入不依赖它，移动端不应配置外部子进程。

| 目标 | 包内路径 | 实测要求与状态 |
| --- | --- | --- |
| Android arm64 | `android/arm64-v8a/libmako_core.so` | NDK `28.2.13676358`、API 24；ELF AArch64，LOAD 对齐 16 KiB；NEEDED 仅 `libc.so/libm.so/libdl.so`，由系统提供，不需要额外 C++／Rust 动态 runtime。C consumer 已交叉编译并链接，未上设备执行。 |
| iOS Simulator arm64 | `ios/simulator-arm64/libmako_core.a` | Xcode SDK 26.5、最低 iOS 15.0；静态链接 C consumer 为 Mach-O arm64，`LC_BUILD_VERSION.platform=IOSSIMULATOR`。Rust runtime 已入静态库；rustc 给出的 native libs 为 `-liconv -lSystem -lc -lm`，Apple clang 默认系统链接之外追加 `-liconv` 已链接通过。未启动或运行模拟器。 |
| iOS device arm64 | 补充包 `ios/device-arm64/libmako_core.a` | 总架构安装同版本 `aarch64-apple-ios` 标准库后，使用 Rust 1.99.1／SDK 26.5 离线构建成功。静态库为 arm64，实际链接 C consumer 的 `LC_BUILD_VERSION.platform=IOS`、minos 15.0；库及最终 executable 均匹配 28 个入口。追加 `-liconv` 链接通过，仅依赖系统 libiconv／libSystem，不需额外 Rust 动态 runtime。未在设备执行或签名。 |

库 SHA256：

```text
a628b773dbedd2fbe6e81b59fecacf2b871db61185fb099e48b5c8a8fc190dde  android/arm64-v8a/libmako_core.so
b3dc055b328eb57e1514bc2cac4e5eaf0a945f98c6558a323c94ce1cbf486920  ios/simulator-arm64/libmako_core.a
b2e6545f337c71ae2cf5932e856e0121ad5d5e53b1043f0616744b212ba2d779  ios/device-arm64/libmako_core.a
```

必要构建命令如下，仅使用已批准 NDK 与已安装 Rust targets；不更改 `Cargo.toml` 的 crate type 或公开契约。Android 工具链路径以本机 SDK 根路径解析，下面在 Core 仓库执行：

```sh
ndk_bin=/Users/qy/Library/Android/sdk/ndk/28.2.13676358/toolchains/llvm/prebuilt/darwin-x86_64/bin
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$ndk_bin/aarch64-linux-android24-clang" \
CC_aarch64_linux_android="$ndk_bin/aarch64-linux-android24-clang" \
AR_aarch64_linux_android="$ndk_bin/llvm-ar" \
cargo build --offline --locked --release -p mako-core --lib --target aarch64-linux-android

IPHONEOS_DEPLOYMENT_TARGET=15.0 \
cargo rustc --offline --locked --release -p mako-core --lib \
  --target aarch64-apple-ios-sim --crate-type staticlib -- --print native-static-libs

IPHONEOS_DEPLOYMENT_TARGET=15.0 \
cargo rustc --offline --locked --release -p mako-core --lib \
  --target aarch64-apple-ios --crate-type staticlib -- --print native-static-libs

"$ndk_bin/aarch64-linux-android24-clang" -Wall -Wextra -Werror \
  tests/c_abi_consumer.c -I include -L target/aarch64-linux-android/release \
  -lmako_core -o target/aarch64-linux-android/release/mako-c-consumer

xcrun --sdk iphonesimulator clang -target arm64-apple-ios15.0-simulator \
  -isysroot "$(xcrun --sdk iphonesimulator --show-sdk-path)" \
  -Wall -Wextra -Werror tests/c_abi_consumer.c -I include \
  target/aarch64-apple-ios-sim/release/libmako_core.a -liconv \
  -o target/aarch64-apple-ios-sim/release/mako-c-consumer

xcrun --sdk iphoneos clang -target arm64-apple-ios15.0 \
  -isysroot "$(xcrun --sdk iphoneos --show-sdk-path)" \
  -Wall -Wextra -Werror tests/c_abi_consumer.c -I include \
  target/aarch64-apple-ios/release/libmako_core.a -liconv \
  -o target/aarch64-apple-ios/release/mako-c-consumer
```

同一 C consumer 的符号数组使用外部链接，确保全部 28 个地址在真实链接时可达；测试复用 `tests/c_abi_consumer.c`，不复制一套移动 API。Android 动态导出、simulator／device 静态定义及最终 C executable 中的 28 个 `mako_*` 均与 header 一致。Xcode 的 `nm` 解析 Rust 1.99 嵌入 LLVM 23 bitcode 时版本不匹配，检查静态库机器码符号应使用 `nm --no-llvm-bc --quiet -gU`；实际 Apple linker 已成功链接，无需修改或重建标准库。若宿主只用 FFI 按名称找符号，应在最终 app 链接时保留并导出这些入口，不能仅把 `.a` 放入工程后假定链接器会自动保留；本次验证的是直接 C 引用的消费方式。

宿主接入须显式 `builtin_tools=false`，不传 `host_sandbox` 等已退役系统字段；凭证走 `mako_engine_create_with_api_key`／`mako_load_with_api_key`，不改进程环境。engine/run 的全部 ABI 调用仍需回到创建它们的同一 OS 工作线程。Android 将 `.so` 放入 `jniLibs/arm64-v8a` 并链接 `mako_core`；iOS 将匹配平台的静态库与 header 链入宿主，不能合并同为 arm64 的 simulator/device slice。本轮不向其他仓复制产物或修改其固定旧 commit 的构建脚本，由两端 owner 按上述 provenance 和 header 接入。

本地验收：ABI manifest 3 passed、纯 Core 边界 2 passed、原生 C 编译链接运行 1 passed；另完成三种移动目标的 C 交叉链接与符号／平台检查。首批 device 构建曾因缺 target 报 `E0463`；总架构随后按授权安装当前 stable 对应标准库，本次实际构建与链接关闭该缺口，没有升级工具链或修改 Core 算法／ABI。没有真实模型或设备请求，没有启动窗口或模拟器；Core owner 未改系统配置。真机运行、签名及宿主集成由消费端验证，不据本次链接验收宣称已经完成。

## 15. Desktop 与移动统一 C ABI 产物（2026-12-03）

四个平台均使用 `53f13ad5477e282d2d16a3e8a2a556794bc9f10f` 的 Git 归档，在独立的空构建目录中使用 Rust 1.99.1 离线锁定构建。crate 版本为 `0.1.0`，四个库均逐项核对全部 28 个 C ABI 符号。与上一批 `ea608a7` 相比，公开头文件与 C ABI 实现一致。TaskMemo 写出 schema 6，读取 schema 1–6。

本地包位于 `target/delivery/mako-core-53f13ad.tar.gz`，解包目录内的 `manifest.json` 记录源码 commit、目标、链接要求、平台验证和各库 SHA256。包内还有统一头文件、锁文件、许可、C consumer、跨版本 TaskMemo 验收脚本及 `SHA256SUMS`。压缩包已实际解包并逐项验证 SHA256。

压缩包 SHA256 为 `64a07449226ce9ede9acd626e114e421c3a20da36c974fbc285ff1ff2e343628`。

| 目标 | 包内库 | 验证 |
| --- | --- | --- |
| macOS arm64 | `macos/arm64/libmako_core.dylib` | Xcode SDK 26.5，Mach-O 声明最低 macOS 11.0，install name 为 `@rpath/libmako_core.dylib`。C consumer 链接并运行。 |
| Android arm64 | `android/arm64-v8a/libmako_core.so` | NDK 28.2.13676358，API 24，ELF LOAD 段对齐 16 KiB。C consumer 交叉链接。系统提供 libc、libm、libdl。 |
| iOS Simulator arm64 | `ios/simulator-arm64/libmako_core.a` | SDK 26.5、最低 15.0。C consumer 追加 `-liconv` 交叉链接，标记 `IOSSIMULATOR`。 |
| iOS device arm64 | `ios/device-arm64/libmako_core.a` | SDK 26.5、最低 15.0。C consumer 追加 `-liconv` 交叉链接，标记 `IOS`。 |

移动构建沿用上一节命令。macOS 构建为 `cargo rustc --locked --offline --release -p mako-core --lib --target aarch64-apple-darwin -- -C link-arg=-Wl,-install_name,@rpath/libmako_core.dylib`，使直接链接方可以解析打包后的库路径。

Core 定向验收 263 通过、2 跳过。对交付的 macOS dylib 使用本地流式模型替身，经 C ABI 加载由 `ea608a7` 实际导出的 schema 6，完整快照重导一致。一个进程导入已落盘写操作结果的检查点并退出，另一进程打开同一目录并恢复到模型回答，原写入只执行一次。另验证未审批前宿主取不到写操作、审批后可派发并回填结果、取消等待审批后可继续且工具配对完整。

Desktop 可用 `CAVO_MAKO_CORE_LIBRARY` 指向新包内的 dylib。Mobile 和 Tablet 的制品准备脚本仍固定上一批目录与哈希，接入时应更新到本包清单。FFI 通过符号名调用时，iOS 最终 app 须保留并导出所需静态库入口。应用集成、Android 与 iOS 的设备／模拟器运行与签名，以及其他桌面架构或系统仍待验证。
