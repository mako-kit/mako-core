# mako-core 宿主工具接缝

> 状态：一期规格已审核，实现已落地。本文只定义 `mako-core` 与宿主 `mako-tools` 的最小接缝；不改 agent 循环，不承载 CAD/CAM、工程或设备业务。

## 1. 场景与范围

Cavo 的 Qt 宿主在本地调用 `mako-core`：同一任务支持模型流式事件、取消、图片输入和多轮对话；模型需要读写工程、执行 `check -> refresh`、生成预览或访问设备时，只能调用宿主注册的 `mako-tools` 能力。手动操作与 AI 使用同一工程和同一组领域实现，不在 core 内复制一套业务能力。

本期核心是补齐“宿主能力如何进入既有 `ToolRegistry`、异步执行结果如何回到既有循环”。以下成熟能力保持不变：

- C ABI opaque engine/run 句柄、同线程调用、宿主拥有缓冲区和 `mako_poll_event` 非阻塞拉取；
- `text_delta` / `stream_reset` 流式渲染，`done` / `error` 终态，`mako_cancel` 后继续拉到终态；
- `mako_submit_input` / `mako_continue_task_input` 图片帧，多轮、resume、steer、队列和 TaskMemo；
- `Tool` / `ToolRegistry`、审批策略、结果入 DetailBook/TaskLine 和 `action_result`；
- 既有内置工具、worker/平台沙箱、MCP/Skills 继续兼容旧宿主。

不做：改写 agent 循环；把 CAD/CAM、Qt、工程格式或 IoT 类型引入 core；为每个平台复制 Tool trait；要求桌面 shell 或 stdio 子进程才能使用宿主工具；按旧 Electron sidecar 规格开工；把 MCP 移除或作为本接缝的前置条件。

## 2. 已核对现状与差距

| 项目 | 真实现状 | 本期处理 |
| --- | --- | --- |
| 工具抽象 | `Tool` 已提供 spec/effect/execution/async execute，`ToolRegistry` 按名注册并拒绝重复 | 复用，增加 host adapter/执行路由，不造第二套循环 |
| C ABI | v8 共 20 个冻结符号；core 不回调宿主，事件只拉取 | 原符号和语义不变，只追加宿主工具符号 |
| 模型交互 | OpenAI-compatible client 已支持流式文本和显式图片能力 | 直接复用 |
| 多轮与取消 | submit/continue/resume/steer/queue/cancel 已闭环 | 直接复用；把取消传到待执行宿主请求 |
| 内置执行 | read/write/http/shell 依 effect 走进程内或 `mako-worker`；平台选择集中在 tools/sandbox | 旧宿主默认行为不变；Cavo 关闭内置工具，外部能力走 `mako-tools` |
| MCP | tool adapter 已能注册和回传结果，但生产传输只有 core 启动的 stdio child | 保留兼容；Cavo 本地调用不依赖它 |
| 宿主能力 | 没有注册函数、待执行请求队列或异步结果提交函数；`action_request` 只是执行前观察事件 | 补 3 个追加式 C ABI 和一个 broker |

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

名称供实现阶段以 `tests/abi_manifest.rs` 锁定；已有 20 个符号不得改签名、改返回值或改语义。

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
- 新增 config 字段 `builtin_tools`，缺省 `true`，保证旧宿主逐字面兼容；Cavo 设为 `false`。MCP 字段仍可用，但不是 Cavo 本地宿主工具的必需链路。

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
      "timeout_ms": 30000
    },
    {
      "name": "mako__project__apply",
      "description": "Atomically apply an edit against an expected project revision.",
      "input_schema": { "type": "object" },
      "effect": "side_effect",
      "timeout_ms": 30000
    }
  ]
}
```

- 工具名稳定、全局唯一，建议 `mako__<domain>__<verb>`；core 视为不透明标识，不认识 project/CAM/device。
- `effect` 本期只有 `read_only` 与 `side_effect`。前者沿用只读策略；后者沿用 approval mode 的拒绝/询问/放行，但不解析 `args.path`，不冒充 file write/network。core 不增加“加工专用确认”；设备安全确认和是否允许自动启动由 Cavo/mako-tools 的既有策略决定。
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

只有 `type=call` 是执行授权。`action_request` 继续是统一观察事件，不能触发宿主副作用。`request_id` 是一次宿主执行的幂等键；`call_id` 仍是模型调用键，两者不能混用。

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
- `mako-tools` 在提交副作用前再次检查取消，并用 `request_id` 去重。工程写入必须带 `expected_revision`、事务式全成或全败；冲突不得局部落盘。成功结果返回新 revision 和旧 CAM/预览失效信息；手动编辑与 AI 编辑都遵守同一规则。
- 关闭顺序：停止投递新调用 -> cancel 活动 run -> 继续拉取并转发 cancel -> 等 `done/error` 或 CLOSED -> run destroy -> engine destroy。不得为省事在活动请求期间提前 destroy。
- 所有使用同一 engine/run 的 ABI 调用和对应 `mako_last_error` 保持在创建它们的 core bridge OS 线程。`mako-tools` 可在 UI、线程池或平台服务异步执行，但完成结果必须 marshal 回该线程再调 C ABI。
- 输入字节只借用到函数返回；core 在注册/complete 时复制所需 JSON。输出缓冲由宿主分配；core 不持有 Qt 指针，不保存 userdata，也不从 Tokio 线程调用宿主代码。

## 6. 主要实现

1. 在 `tools` 领域增加 `HostTool` 和共享 `HostToolBroker`。adapter 实现现有 `Tool`，执行时排队并等待 one-shot 结果；future drop guard 负责精确取消该 request。
2. 工具的“执行位置”和“副作用分类”继续分开：增加 host execution 路由；host side effect 走 allowed-tools/approval，但不走内置 worker，也不套文件路径规则。
3. 注册阶段把整份 manifest 校验后一次性合并到 registry；Engine 在首次运行后冻结 registry。为此只给 registry 增加受控的 pre-run 装配入口，不支持运行中热插拔。
4. C ABI 只做 JSON/缓冲/错误码薄转发；broker 和状态机留在 Rust 领域层。内置 worker 的协议、平台沙箱和 MCP stdio transport 不改。
5. Cavo 配置关闭默认内置工具并注册 `mako-tools`；模型能力清单来自实际宿主 registry。外部文件、工程、CAD/CAM、相机、云和设备操作不得绕开该宿主门面。

## 7. 验收与最小升级任务

验收以 fake host executor 完成，不依赖 Qt、真实模型、shell 或 stdio 子进程：

- 旧 C ABI manifest、旧 config 缺省值和已有 C ABI 测试不回归；`builtin_tools` 缺省仍得到当前平台默认工具集。
- 注册 2 个 fake 工具后，模型能看到清单；重复名/坏 schema/运行后注册均原子失败。
- `poll_host_tool -> async complete -> action_result -> 下一次模型调用` 跑通，content/summary/error 保真，BUFFER_TOO_SMALL 重试不丢请求。
- 宿主工具等待期间 `text_delta`、普通 event poll 和 Qt 线程不被阻塞；同一任务连续 submit/continue 及图片输入不回归。
- cancel、timeout、late result、duplicate result、engine close 四条竞态 fail closed；不会双执行、不会把旧结果交给新 run。
- `builtin_tools=false` 时没有 read/write/http/shell；无 MCP 配置、无 worker、无桌面 shell仍能跑通 fake 宿主工具闭环。
- 静态检查确认 engine/taskmemo 不引用 Cavo/CAD/CAM/Qt 类型，平台 cfg 没有散入 host adapter。

实现任务保持一个事务，不拆小版本门禁：

1. broker + HostTool + pre-run registry freeze；
2. 3 个追加 C ABI、manifest/result 校验、`builtin_tools` 兼容开关和头文件/ABI manifest；
3. Rust/C ABI 竞态与兼容测试，更新冻结清单。

## 8. 待总架构统一的跨域项

- `mako-tools` 首批逻辑工具名、逐工具 JSON Schema 与哪些能力一期真实可用；core 只规定通用 envelope。
- 工程并发字段的最终命名（本文建议 `project_id / expected_revision / revision / invalidated`）以及 `check -> refresh` 后 CAM 失效的领域语义。
- Cavo 的 approval mode 与设备启动安全策略；core 不新增加工专用确认，也不替宿主绕过确认。
- Flutter 后续宿主可复用同一 C ABI/manifest/result 契约，但不要求与 Qt 共用具体实现，也不纳入一期同步交付。
