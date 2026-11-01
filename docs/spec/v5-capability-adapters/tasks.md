# mako-core v5 外部能力接入 — 任务（tasks）

> 对应 requirements / design。按依赖顺序，可增量编译验证。每条标注覆盖需求。
> 验证门槛：既有测试（MVP/v1/v2/v3）不回归；新增用例全绿；engine/taskmemo/tools 零改动；v3 C ABI 函数签名不变。
> **未亲验**：未对真实 MCP server（如 npx 启动的第三方 server）做 dogfood；MCP 验收覆盖协议帧、进程内执行、审批与 journal 洁净，属替身级验证。

- [x] 1. 模块骨架与落点
  - [x] 1.1 建 `src/capability/{mod.rs, mcp/{mod,transport,client,tool}.rs, skills/mod.rs}`，`lib.rs` 加 `pub mod capability;`
  - [x] 1.2 守依赖单向：capability 可 use 内核契约；engine/taskmemo 不得 use capability（grep 门禁）
  - _需求：硬约束_

- [x] 2. MCP Transport
  - [x] 2.1 `McpTransport` trait（request(method,params)->Value）
  - [x] 2.2 `StdioTransport`：tokio::process 起子进程 + JSON-RPC over stdio（Content-Length 分帧）+ initialize
  - [x] 2.3 `FakeTransport`（cfg(test)）：脚本化 list_tools/call_tool
  - _需求：1.1、6_

- [x] 3. McpConnection（资源持有者）
  - [x] 3.1 connect / list_tools / call_tool；内部串行化保并发安全；Drop 关连接
  - [x] 3.2 `McpError` 全集（Spawn/Protocol/ServerError/Closed）
  - [x] 3.3 单测：并发 call 不竞态；连接信息不外泄到任何可序列化结构
  - _需求：2.1–2.3、1.6_

- [x] 4. McpTool（适配器）
  - [x] 4.1 spec 映射：McpToolDecl → ToolSpec，name=`mcp__<srv>__<tool>`
  - [x] 4.2 impl Tool：**`effect()` 默认 Network（洞1，v4 已删 needs_confirm，不再实现它），装配可按 server/tool 声明、不得声明 ReadOnly 绕审批**；execute timeout 包裹 + 结果映射三路
  - [x] 4.3 边界：不吃 workspace_root；超时/协议错 → ToolOutput{is_error}，不 panic、不卡循环
  - [x] 4.4 **MCP 与 v4 安全关系（洞2）**：MCP server 不施 v4 OS 沙箱（宿主可信声明的外部能力）；但 MCP tool 调用过 v4 审批+权限层（effect=Network/ApprovalMode/allowed_tools）。MCP server env 走声明、与 v4 worker 不继承凭证是两套（洞5）
  - [x] 4.5 单测（FakeTransport）：spec 映射、execute 三路、超时、effect 默认 Network 与装配声明
  - _需求：1.1–1.7_

- [x] 5. Skills
  - [x] 5.1 `Skill{name,instructions,allowed_tools}` + `load_skill(dir)`（json 清单；缺失/格式错 → Err）
  - [x] 5.2 `filter_registry(reg, allowed)`：装配期白名单筛选；引用不存在 tool → Err。**与 v4 profile 的 allowed_tools 取交集、两层独立（洞4）：Skill 筛 registry（能看到哪些）、v4 运行时校验（能真调哪些），MCP 前缀名两边统一**
  - [x] 5.3 单测：解析成功 + 三类失败；白名单结果；无 Skill 零副作用
  - _需求：3.1–3.5_

- [x] 6. 装配面（Rust 路径）
  - [x] 6.1 `McpServerSpec` / `CapabilitySpec` / `AssembledCapabilities`
  - [x] 6.2 `assemble(base, base_prompt, spec)`：连 MCP → 叠 tool → 解析 Skill → 筛白名单 → **prompt 组合走 v7 的追加 section 机制（洞3，不自造拼接；v7 已预留 Skill 槽）** → 持有 connections
  - [x] 6.3 装配期错误（MCP 连不上 / Skill 解析失败）明确 Err，不塞半死 server、不静默空白名单
  - [x] 6.4 密钥只经 `McpServerSpec.env`，不落盘/journal/仓库/config 明文
  - [x] 6.5 lib.rs re-export 装配面公共类型
  - _需求：4.1、4.3–4.5、3.2–3.4、2.1_

- [x] 7. 装配面（C ABI 路径，v5 对 v3 唯一接触面）
  - [x] 7.1 v3 `mako_engine_create` 的 config JSON **扩** `mcp_servers` / `skill_dir` 可选字段；解析成 `CapabilitySpec`
  - [x] 7.2 create 内部多一步 `assemble` → `Engine::new`；`AssembledCapabilities._connections` 交 `MakoEngine` 持有
  - [x] 7.3 **v3 C 函数签名/错误码/五约束不变**（grep 确认未改 cabi 函数形状）；密钥不进 config JSON 明文
  - _需求：4.2、4.5、硬约束"v3 签名不变"_

- [x] 8. 内核零改动核对
  - [x] 8.1 grep 确认 engine/taskmemo 无 `use crate::capability`、无新 `#[cfg]`
  - [x] 8.2 tools/mod.rs 未改；EngineConfig.system_prompt 原样复用；cabi 函数签名未改
  - _需求：硬约束_

- [x] 9. 验收（fake / 轻验证）
  - [x] 9.1 MCP：list_tools 映射、execute 三路、超时、并发安全（FakeTransport）；**MCP tool 用 effect()=Network、过审批（洞1/2，不用已删的 needs_confirm）**
  - [x] 9.2 journal 洁净：带 MCP 调用跑一轮 → replay 只含 tool name/args/result，rg 无 transport/endpoint 字样
  - [x] 9.3 Skills：解析四态、白名单生效、无 Skill 零副作用、指令进 system_prompt
  - [x] 9.4 装配集成（Rust）：assemble(default_registry, 默认prompt, {1 fake mcp,1 skill}) → registry=白名单交集、prompt 含 skill 指令、Engine 跑通一轮 fake 模型
  - [x] 9.5 C ABI：config JSON 带 mcp_servers+skill_dir → mako_engine_create 装出含 MCP tool、按白名单筛过的 engine
  - [x] 9.6 既有测试全绿（MVP/v1/v2/v3 不回归，含 v3 C ABI）
  - [x] 9.7 安全：密钥不进 config JSON 明文/journal/日志
  - _需求：全部的集成验证_

---

## 实现顺序
- 1 → 2 → 3 → 4 建 MCP 整条（FakeTransport 全程可测、无需真 server）。
- 5 Skills 独立于 MCP，可并行。
- 6 Rust 装配面汇合 MCP+Skills。
- 7 C ABI 装配面（扩 config，不动 v3 签名）。
- 8/9 守零改动 + 验收。

## 可独立验收的完整能力（版本粒度自证）
交付一个新能力维度：**core 能把外部声明的 MCP server tools 与本地 Skill 接入统一 Tool 执行面，经 Rust 直调与 C ABI 两路可用，内核零改动**。验收门槛即任务 9，全程 fake。

## 边界 / 不做
stdio 一种传输；不做 HTTP/SSE、MCP tools 以外能力、远程 Skill 仓库、运行中热插拔、拆独立 crate。不改 engine/taskmemo/tools；不改 v3 C ABI 函数签名。
