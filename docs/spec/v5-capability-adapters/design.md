# mako-core v5 外部能力接入 — 设计（design）

> 对应 requirements。读薄，只给骨架。
> 一句话：**MCP = 一个把远程 tool 包成 `Tool` 的适配器 + 一个管连接的资源持有者；Skills = 一个本地清单解析器 + 装配期白名单筛选 + system_prompt 注入。两者都只落到既有 `Tool`/`ToolRegistry`/`EngineConfig`，内核一行不改。v3 C ABI 只扩 config JSON 字段、函数签名不动。**

## 0. 落点裁决

- **住 `src/capability/`（含 `mcp/` 与 `skills/`），不新开 crate**（原则第一条：无当下真实理由不拆）。与 `tools/` 并列，被装配路径组合。
- 边界守卫：`capability/` 可 `use` core 的 `Tool`/`ToolRegistry`/`EngineConfig`；`engine`/`taskmemo` **禁止** `use capability`（依赖单向，grep 门禁）。

```
src/
  engine.rs / taskmemo/ / tools/   # 零改动
  cabi/                            # v3，只扩 config JSON 解析，函数签名不动
  capability/                      # ← v5 新增
    mod.rs      # 装配 API（需求 4）
    mcp/{mod,transport,client,tool}.rs
    skills/mod.rs
```

## 1. MCP 适配：三层，契约只认 Tool

```
Transport (stdio 子进程 / 将来 http-sse)   ← 可替换，fake 替身在此层注入
   ↑
McpConnection (资源：连接/复用/关闭，并发安全)   ← 需求 2
   ↑
McpTool: impl Tool  (适配器：spec 映射 + execute 转 call_tool)  ← 需求 1
   ↑
ToolRegistry  (内核只认到这一层)
```

### 1.1 Transport（可替换，验证接缝）
```rust
#[async_trait]
trait McpTransport: Send + Sync {
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError>;
}
```
- `StdioTransport`：`tokio::process` 起 server 子进程，JSON-RPC over stdio（Content-Length 分帧）。
- `FakeTransport`（测试，cfg(test)）：脚本化 list_tools/call_tool 响应，不起真进程、不走网络。
- 加 HTTP/SSE = 加一个 `impl McpTransport`，不动上两层。

### 1.2 McpConnection（资源持有者，需求 2）
```rust
struct McpConnection { transport: Arc<dyn McpTransport>, server: String /* +内部串行化 */ }
impl McpConnection {
    async fn connect(server, spec) -> Result<Self, McpError>;   // 起进程 + initialize
    async fn list_tools(&self) -> Result<Vec<McpToolDecl>, McpError>;
    async fn call_tool(&self, name, args) -> Result<McpCallResult, McpError>;
    // Drop：关子进程。生命周期绑装配产物，不随 run 结束。
}
```
- **资源不是状态**：`Arc<McpConnection>` 被该 server 适配出的所有 `McpTool` 共享；run 结束不销毁；能力集合/Engine drop 时才关。
- **绝不进 TaskMemo**：journal 只有 `McpTool::execute` 产生的 ToolResulted，无 connection 字段。
- **并发安全**：同 server 多个 McpTool 并发 execute → 打到同一 connection，内部串行化（MCP MVP 取串行，简单够用），engine 不感知。

### 1.3 McpTool（适配器，需求 1）
```rust
struct McpTool { spec: ToolSpec /* name=mcp__srv__tool */, conn: Arc<McpConnection>, effect: ToolEffect, timeout: Duration }
impl Tool for McpTool {
    fn spec(&self)->&ToolSpec { &self.spec }
    fn effect(&self)->ToolEffect { self.effect }            // v4 后用 effect，不用已删的 needs_confirm（洞1）
    async fn execute(&self, args)->Result<ToolOutput,ToolError> {
        match tokio::time::timeout(self.timeout, self.conn.call_tool(&raw, args)).await {
            Err(_)=>Ok(ToolOutput::error(Text,"mcp call timed out")),   // 超时不崩（需求1.6）
            Ok(Err(e))=>Ok(ToolOutput::error(Text,e.to_string())),
            Ok(Ok(r))=>Ok(map_result(r)),                  // 文本→summary+content，结构化→metadata
        }
    }
}
```
- **MCP tool 的 effect（洞1，v4 后钉死）**：v4 五轮卡点7 已把 `Tool::needs_confirm` 从 trait 删除、审批改由 `ToolEffect + ApprovalMode` 判定。McpTool SHALL 实现 `effect()`。远程能力 core 无法静态判定其副作用，故 **MCP tool 的 effect 默认取副作用级（`Network`——它本就是远程调用），装配时可按 server/tool 显式声明**（但不得声明为 `ReadOnly` 来绕过审批，除非装配方明确担保该远程 tool 只读）。即"默认需确认"这层语义由"默认非 ReadOnly effect + OnRequest 档"实现，取代原 `needs_confirm=true`。
- spec 映射：`McpToolDecl{name,description,input_schema}` → `ToolSpec{name:"mcp__<srv>__<tool>", description, parameters:input_schema, idempotent:false}`。execute 内把带前缀 name 还原成 raw 再调。
- 边界：不吃 `workspace_root`；timeout 取装配值（语义是网络超时，非本地执行超时）。

## 1.4 MCP 与 v4 安全模型的关系（洞2，v4↔v5 最硬接缝，钉死）

v4 把副作用工具下沉 confined worker + OS 沙箱；MCP 调用也是副作用（起 server 子进程、可能联网）。两者模型要对齐，不能各行其是：

- **MCP server 子进程 ≠ v4 的 confined worker**。v4 worker 是 core 对"自己执行的 shell/file/http"施加的沙箱；MCP server 是**宿主在装配面显式声明要连的外部进程**（命令+参数+env 都是宿主给的），性质上是"宿主信任并引入的能力源"，类比 `host_sandbox=Delegated` 里的"宿主可信声明"。
- **裁决**：MCP server 子进程**由装配方（宿主）负责其可信性，core 不对 MCP server 本身施加 OS 沙箱**（它是长生命周期资源、不是每次起的 worker，套 v4 worker 模型不合适）。但：
  - MCP tool 的**调用仍过 v4 的审批层 + 权限层**（effect=Network、过 ApprovalMode、过 allowed_tools 白名单）——即"要不要调这个 MCP tool"仍受控。
  - MCP server 子进程的 env 由装配声明提供（需求4.5），**与 v4 worker 的"默认不继承宿主凭证"是两套**（洞5）：MCP server 要它声明的 env 才能工作，v4 worker 不继承凭证——别把两者混成一个规则。
  - 这条 SHALL 写进文档：**引入 MCP = 引入宿主信任的外部能力,其进程可信性由宿主担保；core 管的是"调不调、谁批"（审批+权限），不是"sandbox 这个 server"。** 与 v4 "shell 的文件/网络只 OS 沙箱 enforce、Delegated 下宿主负责" 同一个思路谱系。

## 2. 错误面（MCP）
```rust
enum McpError { Spawn(io::Error), Protocol(String), ServerError{code,msg}, Closed }
```
- 装配期错误（connect/list_tools 失败）→ 装配 API 返回明确 Err，不塞半死 server 进 registry。
- 运行期错误（call_tool 失败/超时）→ `ToolOutput{is_error}`，engine 照既有路径转 ToolResulted(is_error)，循环不崩不卡。
- 绝不 panic、锁不跨 `.await` 持有超过单次请求/响应配对。

## 3. 装配面（需求 4，壳与 core 唯一接口，Rust + C ABI 双路）

```rust
// capability/mod.rs
pub struct McpServerSpec { pub command:String, pub args:Vec<String>, pub env:Vec<(String,String)>, pub confirm:Option<bool> }
pub struct CapabilitySpec { pub mcp_servers:Vec<(String,McpServerSpec)>, pub skill_dir:Option<PathBuf> }
pub struct AssembledCapabilities {
    pub registry: ToolRegistry,            // 内置 + MCP tools，按 Skill 白名单筛过
    pub system_prompt: Option<String>,     // 默认 prompt 与 Skill 指令组合
    _connections: Vec<Arc<McpConnection>>, // 资源：持有住不被 drop
}
pub async fn assemble(base: ToolRegistry, base_prompt: Option<String>, spec: CapabilitySpec)
    -> Result<AssembledCapabilities, CapabilityError>;
```

装配流程（全在 core 侧，壳不碰）：
1. 每个 McpServerSpec：connect → list_tools → 为每 decl 造 McpTool，register_arc 叠在 base 上。
2. 有 skill_dir：解析 Skill → allowed_tools 白名单 + instructions。
3. 白名单筛选：从工作 registry 过滤出只含白名单 tool 的新 registry（**装配期一次性**，不进 engine 循环）。无 Skill → 不筛。
4. prompt 组合：**走 v7 的"追加 section"机制（洞3），不自己拼字符串**。v7 已建"默认模板 + 覆盖 + 追加"的组合体系，并预留了 Skill 追加的槽（v7 洞3）。v5 实施在 v7 之后，Skill instructions SHALL 作为"追加 section"经 v7 的组合接口拼在默认之后，最终仍落 `EngineConfig.system_prompt`。不绕过 v7 自造一套拼接。无 Skill → 不追加。
5. MCP `Arc<McpConnection>` 收进 `_connections` 持有住（资源不提前 drop）。
   - **白名单筛选后的资源边界（易错点，钉死）**：Skill 白名单可能筛掉某些 MCP tool，那些 McpTool 不进最终 registry、其 `Arc<McpConnection>` 引用随之消失。但 connection 已 connect（起了子进程、initialize 过），**不能因为"碰巧没 tool 引用"就悬着或被误关**。`_connections` 持有**所有已连 server 的 connection**（与白名单无关），统一绑 engine 生命周期：engine drop 时一起关。被筛掉的 tool 不暴露给模型，但其 server 连接的开/关由 `_connections` 统一管，不随 tool 引用链波动。

**两条消费路径（v5 对 v3 的接触面）**：
- **Rust 直调（CLI）**：CLI 的 `build_engine` 调 `assemble(default_registry, default_prompt, spec)`，拿 `AssembledCapabilities` 喂 `Engine::new`。
- **C ABI（desktop）**：v3 `mako_engine_create` 的 config JSON **扩**两个可选字段 `mcp_servers` / `skill_dir`；create 内部解析成 `CapabilitySpec` → 调同一 `assemble` → `Engine::new`。**v3 的 C 函数签名、其余约束全不变**，只是 config JSON 多认两个字段 + create 内部多一步 assemble。`AssembledCapabilities._connections` 由 `MakoEngine` 持有（随 engine drop 关闭）。

**同形保证**：产物 `registry` 就是 `ToolRegistry`，`system_prompt` 就是喂 EngineConfig 的那个。Engine 构造零改动。

## 4. Skills（需求 3）

### 4.1 本地形态
一个 Skill = 一个目录含 `skill.json`：
```json
{ "name":"code-reviewer", "instructions":"...", "allowed_tools":["read_file","shell","mcp__git__diff"] }
```
- `instructions` 可内联或 `instructions_file` 指向目录内 .md（二选一，实现自决）。
- `allowed_tools`：tool name 列表，支持 MCP 前缀名。

### 4.2 解析与筛选
```rust
struct Skill { name:String, instructions:String, allowed_tools:Vec<String> }
fn load_skill(dir)->Result<Skill,CapabilityError>;                 // 缺失/格式错 → Err（需求3.5）
fn filter_registry(reg, allowed)->Result<ToolRegistry,CapabilityError>;  // 引用不存在 tool → Err
```
- 零默认副作用（需求3.4）：`skill_dir==None` → 不解析、不筛、不改 prompt，行为与 v3 逐字节一致。
- Skills 不新增执行机制：只走 system_prompt + 装配期白名单，engine 对 Skill 存在无感知。
- **Skill allowed_tools（v5）与 v4 profile allowed_tools 的协同（洞4，钉死不打架）**：两者是**不同层、都生效、取交集**——
  - v5 Skill 的 `allowed_tools` 作用在**装配期**：决定"哪些 tool 进交给 Engine 的 `ToolRegistry`"（registry 里根本没有的 tool，模型看都看不到）。
  - v4 profile 的 `allowed_tools` 作用在**运行时权限层**：决定"registry 里的 tool，哪些允许真调"。
  - 两者叠加 = 交集：Skill 先筛 registry，profile 再在运行时校验。MCP tool 的带前缀名（`mcp__srv__tool`）两边都用同一个名，不另立命名。不冲突，是两道独立关卡。

## 5. 内核零改动核对（硬约束自查）
- engine/taskmemo：本版本不打开。grep 确认无新 `use crate::capability`。
- tools/mod.rs：不改（`register_arc` 已能接 `Arc<dyn Tool>`）。
- EngineConfig.system_prompt：既有字段，复用，不新增上下文注入路径。
- cabi：只扩 config JSON 解析 + create 内多一步 assemble，**函数签名/错误码/五约束不变**。
- 新增集中在 `src/capability/` + `lib.rs` 的 `pub mod capability;` + cabi config 解析扩字段。

## 6. 验证（轻）
- FakeTransport 驱动全部 MCP 用例（映射、三路结果、超时、并发），不起真进程。
- Skill 用 tempfile 造临时目录 + 清单，验证解析四态、白名单、无 Skill 零副作用、指令进 prompt。
- 装配集成：`assemble(default_registry, 默认prompt, {1 fake mcp, 1 skill})` → registry=白名单交集、prompt 含 skill 指令、Engine 直接用该产物跑一轮 fake 模型。
- C ABI：config JSON 带 mcp_servers+skill_dir → `mako_engine_create` 装出含 MCP tool 的 engine；v3 既有 C ABI 测试不回归。
- journal 洁净断言 + 密钥不进 config 明文/日志。真实 MCP server 只手动 dogfood。

## 7. 不做
HTTP/SSE 传输、MCP resources/prompts/sampling、远程 Skill 仓库、运行中热插拔、拆独立 crate。加传输/能力按加法扩展，不碎片化。
