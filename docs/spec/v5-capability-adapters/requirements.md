# mako-core v5 外部能力接入（MCP 适配器 + Skills 资源包）— 需求（requirements）

> 范围：把"外部能力"接入 core 的统一 Tool 执行面。两种形态一次做透：MCP（远程能力适配成 Tool）、Skills（上下文/配置资源包）。
> 上位依据：`../../../../docs/arch/mako-core架构决策-v1.md` §3（一个执行面 + 多种适配/表达，Skills 为资源包）、`../../../../docs/arch/review原则.md`（§一不碎片化、§二边界、§十二版本粒度）。
> 前置：MVP / v1 / v2 / v3（C ABI）均已验收。
> 定调：v5 在 v3 之后——装配产物须同时供 **Rust 直调（CLI）** 与 **C ABI（desktop）** 两条消费路径。（v4 号位留给多模态图片输入入口。）

## 为什么是一个版本（版本粒度，第十二条）

MCP 与 Skills 是"把 core 之外的能力/资源接进统一 Tool 执行面"这**同一件事**的两种形态（架构定调 §3 同一句话下定义）。共享同一条接入主线：外部声明 → 适配/加载 → 落到既有 `Tool` trait / `ToolRegistry` / `EngineConfig`，内核零改动。拆成两个版本是同一件事的前后半步 → 合并为一个版本。

## 架构定调（§3 已冻结，本版本的地基）

1. **Tool 是唯一执行面**。MCP、Skills 都不新增执行机制，最终落到既有 `Tool` trait + `ToolRegistry`。
2. **MCP 协议栈不进内核**：MCP 是外围适配器，把远程能力适配成 `Tool`。内核只认 `Tool` trait。
3. **MCP connection 是"资源"不是"状态"**：有连接/重连生命周期，不适用"用完即弃"，与 per-run 运行时状态分开，不进 TaskMemo。
4. **Skills 是上下文/配置资源包**：注入指令 + 声明可用 Tool 白名单，不是执行契约。
5. **依赖单向**：适配器/加载器依赖 core 契约，core 不反向依赖。

## 明确不做（边界）

- ❌ 把 MCP 协议解析、Skills 格式解析写进 `engine`/`taskmemo` 内核。住外围 `src/capability/`。
- ❌ MCP 传输一次铺满：本版本只做 **stdio** 一种；HTTP/SSE 留到有真实需求（加 = 加一个 `Transport` 实现，不动契约）。
- ❌ Skills 远程仓库 / 版本管理 / 市场。只认**本地目录**。
- ❌ 运行中热插拔（增删 MCP server / Skill）。构建 Engine 前一次性装配。
- ❌ MCP 的 resources / prompts / sampling。只接 MCP **tools**（对齐"唯一执行面是 Tool"）。

---

## 需求 1：MCP 适配器 — 远程 MCP tool 适配成 core 的 Tool

**用户故事**：作为内核，我不认识 MCP 协议；但要能把一个 MCP server 的 tools 当普通 `Tool` 执行，与内置工具无差别。

验收标准：
1. SHALL 提供外围适配层（`src/capability/mcp/`，不在 engine/taskmemo），能连接一个 stdio MCP server、`list_tools`、把每个远程 tool 适配成实现 core `Tool` trait 的类型。
2. 适配出的 `Tool` 的 `spec()` 由 MCP tool 的 name/description/inputSchema 映射；`spec().name` SHALL 带命名空间前缀 `mcp__<server>__<tool>`，避免与内置工具/其它 server 撞名。
3. `execute(args)` SHALL 转成 MCP `call_tool` 请求，把结果映射回 `ToolOutput`（文本→summary+content，错误→is_error，结构化→metadata）。
4. **MCP tool 的审批走 v4 的 `ToolEffect`，不用已删的 `needs_confirm`（洞1，v4 后钉死）**：v4 五轮卡点7 已删 `Tool::needs_confirm`、审批改由 `ToolEffect + ApprovalMode` 判定。MCP tool SHALL 实现 `effect()`，**默认取副作用级 `Network`（远程调用），装配时可按 server/tool 显式声明**，但不得声明 `ReadOnly` 绕审批（除非装配方明确担保只读）。"默认需确认"由"默认非 ReadOnly + OnRequest 档"实现。
5. MCP 调用 SHALL 受超时约束；边界 SHALL NOT 用 `workspace_root`（那是本地文件工具的），其边界是"只连已声明 server + 超时"。
6. 连接/调用失败（server 起不来、协议错、超时）SHALL 转成 `ToolOutput{is_error}` 或装配期明确错误，SHALL NOT panic、SHALL NOT 卡死推进循环。
7. **MCP 与 v4 安全模型的关系（洞2，v4↔v5 接缝）**：MCP server 子进程是**宿主在装配面显式声明引入的外部能力**，其进程可信性由宿主担保——**core 不对 MCP server 本身施加 v4 的 OS 沙箱**（它是长生命周期资源、非每次起的 confined worker，套 worker 模型不合适；类比 `host_sandbox=Delegated` 的宿主可信声明）。但 MCP tool 的**调用仍过 v4 审批层 + 权限层**（effect=Network、过 ApprovalMode、过 allowed_tools）。即 core 管"调不调、谁批"，不管"sandbox 这个 server"。

## 需求 2：MCP connection 作为"资源"管理

**用户故事**：MCP 连接的生命周期清晰——不是用完即弃的 per-run 状态，绝不进 TaskMemo。

验收标准：
1. MCP connection SHALL 由独立于 per-run 状态的资源持有者管理（连接/复用/关闭）；生命周期绑装配出的能力集合/Engine，不随单 run 结束销毁。
2. 连接信息（endpoint、进程句柄、session）SHALL NOT 进 TaskLine/DetailBook/Envelope。journal 只出现"调了哪个 tool、参数、结果"（与内置工具一致），不出现 MCP 传输细节。
3. 多个适配 `Tool` 复用同一 server connection 时并发调用 SHALL 安全（持有者串行化或多路复用，不把竞态暴露给 engine）。

## 需求 3：Skills — 上下文/配置资源包

**用户故事**：作为用户，我提供一个 Skill（一段指令 + 一组允许用的 tool），让本次会话按它工作、只暴露白名单内 tool。

验收标准：
1. SHALL 定义 Skill 本地形态：一个目录，含清单（指令文本 + 可用 tool 名单），解析成 `{name, instructions, allowed_tools}`。
2. Skill 指令 SHALL 经 core 既有 `EngineConfig.system_prompt` 通道注入——**走 v7 的"追加 section"机制（洞3），不自造拼接**。v7 在 v5 之前实施、已建"默认+覆盖+追加"组合体系并预留 Skill 追加槽；v5 的 Skill instructions 作为追加 section 经 v7 接口拼接，最终落 system_prompt。对齐"Skills 不新增执行机制"。
3. Skill `allowed_tools` SHALL 作用于**装配阶段**：只把白名单内 tool 放进交给 Engine 的 `ToolRegistry`（白名单为 tool name 列表，支持 `mcp__server__tool` 前缀）。SHALL NOT 在 engine 推进循环里按轮过滤。
   - **与 v4 profile 的 allowed_tools 协同（洞4）**：两者不同层、都生效、取交集——Skill 的 allowed_tools 装配期筛 registry（模型能看到哪些 tool）；v4 profile 的 allowed_tools 运行时权限层校验（能真调哪些）。MCP 前缀名两边统一。不冲突、是两道独立关卡。
4. 未声明 Skill 时行为 SHALL 与 v3 完全一致（全量 registry + 默认 system prompt），Skill 是纯增量、零默认副作用。
5. Skill 解析失败（目录缺失、格式错、白名单引用不存在 tool）SHALL 在装配期返回明确错误，SHALL NOT 静默忽略或静默跑空白名单。

## 需求 4：装配面 — 壳与 core 的唯一接口（Rust + C ABI 双路）

**用户故事**：作为壳（CLI / desktop），我声明"用哪些 MCP server、用哪个 Skill"，其余由 core 侧适配层完成，壳不碰 MCP 协议、不碰 Skill 解析。

验收标准：
1. SHALL 提供 Rust 装配 API：输入"MCP server 声明列表 + Skill 目录（可选）"，输出已装 MCP tools 并按 Skill 白名单筛过的 `ToolRegistry` + 组合好的 system prompt，供 `Engine::new` 消费。
2. **C ABI 侧（v3 之后新增）**：v3 的 `mako_engine_create` 的 config JSON SHALL 可选携带 `mcp_servers`（命令+参数+env+confirm）与 `skill_dir`；create 内部走同一 Rust 装配 API，desktop 宿主只传声明、不碰协议/解析。**这是 v5 对 v3 的唯一接触面，v3 的 C ABI 函数签名不变、只扩 config JSON 字段。**
3. 装配 API 是壳与 core 关于外部能力的**唯一**接口：壳 SHALL NOT 自己连 MCP、自己解析 Skill、自己拼白名单。
4. 装配产物 SHALL 与 `default_registry` 同形（都是 `ToolRegistry`），Engine/推进循环零改动。
5. MCP server 声明里的密钥 SHALL 只经 env 传递，SHALL NOT 写入文件/journal/仓库/config JSON 明文（对齐原则第十）。
   - **与 v4 worker 环境隔离是两套（洞5，别混）**：v4 规定 confined worker 默认不继承 `MAKO_API_KEY`/宿主凭证；但 **MCP server 子进程需要它在装配声明里给的 env 才能工作**——这是宿主显式给 MCP server 的、不是"继承宿主凭证"。两条规则不同对象：v4 worker（core 自己执行的沙箱子进程）默认不继承凭证；MCP server（宿主引入的能力进程）拿它被声明的 env。实现不要用一条规则套两者。

## 硬约束（review 卡点）

- **内核零改动**：engine/taskmemo/tools 不因 MCP/Skills 增模块或 `#[cfg]`；只认 Tool trait / ToolRegistry / EngineConfig。
- **MCP 协议不进内核**；**connection 是资源不是状态**（不进 TaskMemo、不随 run 销毁、并发安全）。
- **Skills 不新增执行机制**：只走 system_prompt + 装配期白名单两条既有通道。
- **依赖单向**：capability 依赖 core 契约，core 不依赖 capability。
- **v3 C ABI 签名不变**：v5 只扩 config JSON 字段，不动 v3 已放行的函数形状。

## 验收测试清单（fake / 轻验证）

- [ ] 进程内 fake MCP server（或 fake `Transport`）：`list_tools` → 适配成 N 个 Tool，name 带前缀、spec 映射正确。
- [ ] 适配 Tool `execute` 把 args 发给 fake、结果映射回 ToolOutput（成功/错误/metadata 三路）。
- [ ] MCP tool `effect()` 默认 Network、过 v4 审批（洞1）；装配可按 server/tool 声明 effect，不得声明 ReadOnly 绕审批。
- [ ] MCP 调用超时 → ToolOutput{is_error}，推进循环不卡死。
- [ ] connection 并发调用安全。
- [ ] journal 洁净：带 MCP 调用跑一轮，replay 只含 tool name/args/result，无 transport/endpoint 字样。
- [ ] Skill 解析四态（合法 + 三类失败）；白名单筛选生效；无 Skill 零副作用；指令进 system_prompt。
- [ ] 装配产物与 default_registry 同形，Engine 零改动消费。
- [ ] C ABI：config JSON 带 mcp_servers + skill_dir 时，`mako_engine_create` 装出含 MCP tool、按白名单筛过的 engine；v3 既有 C ABI 测试不回归。
- [ ] 安全：密钥不进 config JSON 明文/journal/日志。
