# mako-core C ABI 冻结清单

> 状态：**冻结**（2026-11-08）。权威头文件 `include/mako_core.h`。
> 可执行门禁：`tests/abi_manifest.rs`（头文件 / 实现 / 链接三向一致）。
> 变更规则见文末「冻结规则」。下游壳（mako-desktop / maker / mobile）只依赖本清单。

## 1. 句柄与线程模型

- 句柄：`MakoEngine`（taskdir 所有者）、`MakoRun`（一次推进）。均为 opaque 指针。
- **同一句柄的所有调用 + 对应 `mako_last_error()` 必须在同一 OS 线程**；core 不加跨线程锁。
- 同一 taskdir 同时只允许一个活着的 `MakoEngine`。
- 销毁顺序：`mako_run_destroy(run)` → `mako_engine_destroy(engine)`，在 run 到达终态事件或
  `MAKO_POLL_CLOSED` 之后。销毁后句柄不可再用、不可重复销毁。
- destroy 接受 NULL；其余函数拒绝 NULL 句柄（`MAKO_ERR_NULL_HANDLE`）。
- 字节指针只在调用期间借用，core 不保留宿主指针。
- **core 从不回调宿主**；事件靠 `mako_poll_event()` 拉取，可执行宿主工具调用靠
  `mako_poll_host_tool()` 单独拉取。
- 除 `mako_last_error()` 外所有函数不 panic 穿越 FFI：panic 转 `MAKO_ERR_PANIC` 并写 last_error。

## 2. 符号表（28 个，v3 冻结 + v6/v8/host-tools/explicit-key/run-options/conversation 增量）

| # | 符号 | 签名 | 归属 |
|---|------|------|------|
| 1 | `mako_engine_create` | `int32_t(const uint8_t*, size_t, MakoEngine**)` | v3 |
| 2 | `mako_load` | `int32_t(const uint8_t*, size_t, const uint8_t*, size_t, MakoEngine**)` | v3 |
| 3 | `mako_engine_destroy` | `void(MakoEngine*)` | v3 |
| 4 | `mako_run_destroy` | `void(MakoRun*)` | v3 |
| 5 | `mako_submit` | `int32_t(MakoEngine*, const uint8_t*, size_t, MakoRun**)` | v3 |
| 6 | `mako_continue_task` | `int32_t(MakoEngine*, const uint8_t*, size_t, MakoRun**)` | v3 |
| 7 | `mako_submit_input` | `int32_t(MakoEngine*, const uint8_t*, size_t, const uint8_t*, size_t, MakoRun**)` | v8 |
| 8 | `mako_continue_task_input` | 同上 | v8 |
| 9 | `mako_resume` | `int32_t(MakoEngine*, MakoRun**)` | v3 |
| 10 | `mako_task_status` | `int32_t(MakoEngine*)` | v3 |
| 11 | `mako_poll_event` | `int32_t(MakoRun*, uint8_t*, size_t, size_t*)` | v3 |
| 12 | `mako_decide` | `int32_t(MakoRun*, const uint8_t*, size_t, int32_t)` | v3 |
| 13 | `mako_cancel` | `int32_t(MakoRun*)` | v3 |
| 14 | `mako_steer` | `int32_t(MakoRun*, const uint8_t*, size_t, uint64_t*)` | v6 |
| 15 | `mako_enqueue` | `int32_t(MakoEngine*, const uint8_t*, size_t, uint64_t*)` | v6 |
| 16 | `mako_cancel_queued` | `int32_t(MakoEngine*, uint64_t, int32_t*)` | v6 |
| 17 | `mako_queue_snapshot` | `int32_t(MakoEngine*, uint8_t*, size_t, size_t*)` | v6 |
| 18 | `mako_next_run` | `int32_t(MakoEngine*, MakoRun**)` | v6 |
| 19 | `mako_export` | `int32_t(MakoEngine*, uint64_t, uint8_t*, size_t, size_t*)` | v3 |
| 20 | `mako_last_error` | `int32_t(uint8_t*, size_t, size_t*)` | v3 |
| 21 | `mako_register_host_tools` | `int32_t(MakoEngine*, const uint8_t*, size_t)` | host-tools |
| 22 | `mako_poll_host_tool` | `int32_t(MakoEngine*, uint8_t*, size_t, size_t*)` | host-tools |
| 23 | `mako_complete_host_tool` | `int32_t(MakoEngine*, const uint8_t*, size_t, const uint8_t*, size_t)` | host-tools |
| 24 | `mako_engine_create_with_api_key` | `int32_t(const uint8_t*, size_t, const uint8_t*, size_t, MakoEngine**)` | explicit-key |
| 25 | `mako_load_with_api_key` | `int32_t(const uint8_t*, size_t, const uint8_t*, size_t, const uint8_t*, size_t, MakoEngine**)` | explicit-key |
| 26 | `mako_submit_input_with_options` | `int32_t(MakoEngine*, const uint8_t*, size_t, const uint8_t*, size_t, const uint8_t*, size_t, MakoRun**)` | run-options |
| 27 | `mako_continue_task_input_with_options` | 同上 | run-options |
| 28 | `mako_conversation_page` | `int32_t(MakoEngine*, uint64_t, uint32_t, uint8_t*, size_t, size_t*)` | conversation |

缓冲区约定（poll / export / queue_snapshot / conversation_page / last_error）：缓冲区过小 → 不拷字节、
`*out_len` 写所需长度、返回 BUFFER_TOO_SMALL；允许 `buf = NULL, cap = 0` 做长度查询。

## 3. 返回码（冻结值，不可重排）

| 域 | 常量 | 值 |
|---|---|---|
| 通用 | `MAKO_OK` / `NULL_HANDLE` / `INVALID_ARG` / `STATE_MISUSE` / `INTERNAL` / `PANIC` / `BUFFER_TOO_SMALL` | 0 / -1 / -2 / -3 / -4 / -5 / -6 |
| poll | `MAKO_POLL_OK` / `EMPTY` / `CLOSED` / `BUFFER_TOO_SMALL` | 1 / 2 / 3 / 4 |
| status | `IDLE` / `RUNNING` / `DONE` / `CANCELLED` / `FAILED` / `BUDGET_EXCEEDED` / `INTERRUPTED` | 0…6 |
| decide | `REJECT` / `APPROVE` | 0 / 1 |
| 常量 | `MAKO_STEER_INJECTED` / `MAKO_EXPORT_ALL` | `UINT64_MAX` |

`mako_next_run` 复用 POLL 码（OK + 非空 run / EMPTY + NULL）。
`mako_poll_host_tool` 复用 POLL 码（OK / EMPTY / BUFFER_TOO_SMALL），engine 存活时不返回 CLOSED。

## 4. 事件流（`mako_poll_event` 的 JSON）

`EventEnvelope = { "run_id": string, "seq": u64, "event": Event }`，`Event.type` 取值冻结：

`text`、`text_delta`、`stream_reset`、`action_request`、`need_confirm`、`action_result`、
`done`、`error`。

- `text_delta` / `stream_reset` 是运行时渲染信号，不落 journal，回放不重发。
- 正常 run 必发 `done` 或 `error` 后再 CLOSED；未见到终态就 CLOSED = 异常终止，
  engine 已中毒：销毁后对同 taskdir 重建 engine 并 `mako_resume()`。
- 新增事件类型只能**追加**；新增字段必须带默认值语义。

## 5. 配置 JSON（`mako_engine_create` / `mako_load`）

字段 schema 以 `include/mako_core.h` 注释为准，此处只冻结约束：

- 旧 create/load 的 API key 与 MCP 凭据仍只从环境变量读取；显式-key 两个入口只使用独立的 key bytes，完全不读取或回退到进程环境，因此要求 `mcp_servers[].env` 为空。两种路径都绝不把凭证写进 config JSON；旧入口的 `mcp_servers[].env` 只接受变量名，缺失即装配期失败。
- 未知字段被忽略（前向兼容）；已定义字段的类型与语义不可变。
- 图片输入二进制帧（`u32` 数量 + 逐项 `u8` kind / `u16` mime / `u32` data 长度前缀）冻结；
  上限 16 张、单张 8 MiB、合计 32 MiB。
- run-options 两个入口复用同一图片帧；options JSON 只允许可选 `model` 与
  `reasoning_effort=auto|low|medium|high`。解析后的 model、请求 effort 与实际 request
  语义按 run 冻结并写入 TaskMemo；旧日志缺字段时回退当前 engine 默认。
- 宿主传入的图片路径和访问策略由宿主负责；pure core 不解析 path。
- 为避免旧调用静默失去能力，`builtin_tools` 缺省仍解码为 `true`，但 pure core 对显式或
  缺省的 `true` 返回 `MAKO_ERR_INVALID_ARG`；宿主必须显式设为 `false` 并注册能力。
- `workspace_root / read_paths / write_paths / cred_denylist / shell_allow_network /
  http_allow_ips / escape_hatch_tools / worker_path / host_sandbox` 只要出现就返回
  `MAKO_ERR_INVALID_ARG`，不得静默忽略。

## 6. 宿主工具增量契约

- 一份 engine 只能在第一次运行前原子注册一次 `provider=mako-tools` 清单；运行中不热插拔。
- `mako_poll_host_tool` 的 BUFFER_TOO_SMALL 不交付、不丢请求；只有成功返回的 `type=call`
  才授权宿主执行，`action_request` 仍只是观察事件。
- `mako_complete_host_tool` 对每个 request id 只接受一次；取消、超时、晚到和重复结果均
  fail closed，不恢复终态 run。manifest、call/cancel 与 result 的 JSON 形状以头文件和
  `docs/spec/host-tools/README.md` 为准。
- manifest 的可选 `idempotent` 默认 false；call 消息的 `operation_id` 是跨恢复稳定的逻辑
  操作键。`request_id` 只标识本次 broker 投递，`call_id` 只标识模型调用，两者都不能授权
  未知副作用自动重放。

## 7. 不属于 ABI

以下为实现细节，壳不得依赖：`mako-worker` 的进程内 IPC 协议、TaskMemo 磁盘布局、
journal 行格式、沙箱策略内部结构、模型请求体。壳只依赖本清单 + 事件 JSON。

## 8. 冻结规则

1. 已有符号的**签名、返回码数值、事件 `type` 字符串**不可改。
2. 演进只允许**追加**符号 / 返回码 / 事件类型；删除或改名 = 破坏性变更。
3. 任何破坏性变更必须先报总架构裁决，并同步所有下游壳。
4. 每次改动 `include/mako_core.h` 或 `src/cabi/funcs.rs`，`tests/abi_manifest.rs`
   必须保持全绿——它是本清单的可执行版本。
