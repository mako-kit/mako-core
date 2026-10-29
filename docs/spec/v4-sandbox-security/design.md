# mako-core v4 安全围栏 — 设计（design）

> 对应 requirements。读薄，只给骨架。
> 一句话：**权限 profile（所有工具执行前校验路径/IP/工具，含只读）→ 审批（副作用才问要不要）→ OS 沙箱（副作用的内核 enforce 兜底）。core 主体不被沙箱限（方案 A）。**

## 0. 落点

- **OS 沙箱**：新模块 `src/tools/sandbox/`（跟平台走，对齐原则第四）：
  ```
  tools/
    sandbox/
      mod.rs         # Sandbox trait + 按平台挂载（条件编译只在这里）
      macos.rs       # Seatbelt（sandbox-exec / 等价）实现
      linux.rs       # Landlock（或 bubblewrap）实现
      policy.rs      # 沙箱策略（允许的读/写路径、网络）
    common/ macos/ ...  # 既有工具
  ```
- **权限 profile**：`src/tools/permission.rs`（profile 模型 + 执行前校验）。
- **审批分档**：改 `engine` 执行工具前的审批逻辑（据 ToolEffect+ApprovalMode 决定是否发 NeedConfirm + 会话记忆）。
- 依赖方向：工具执行层用 sandbox/permission；engine 用审批分档。都不反向依赖壳。

## 1. 三层如何串起来（一次工具调用的路径）

```
engine 要执行一个工具调用，先读 Tool::effect() 分类：
  │
  ├─ [权限层] 所有 effect 都先过 check（四轮卡点2）：
  │     工具白名单(allowed_tools) / 读路径(read_paths)+凭据 denylist / 写路径 / http IP / shell 网络档
  │     不过 → ToolResulted(is_error)，不执行
  │     —— ReadOnly 也走这一层：read_file 必须受 read_paths/denylist/allowed_tools 约束，
  │        否则"默认读收紧"形同虚设（read_file 正是头号保护对象）
  │
  ├─ effect==ReadOnly → 过权限层后：免批、免沙箱，直接执行
  │     （只读只额外免掉"审批"和"沙箱"，不免权限校验）
  │
  └─ 有副作用（Write/Shell/Network）：权限层之上再加
      ├─ [审批层] 按 mode：
      │     read-only 档 → 拒（但写 ToolResulted(Rejected)+发 ActionResult，不"不 emit"）
      │     on-request  → 查"本会话已批"（shell 每条单独批）→ 否则 NeedConfirm 等 decide
      │     full-access → 不问；但逃生口工具【每次仍审批】（D-prio）
      └─ [沙箱层] 经对应 confined worker 执行（按 effect 路由 worker，见 §2）
            内核拒绝（写越界/连非法 IP）→ is_error；约束传播进程组
```

三层由外到里收紧：**权限层（所有工具都过，软校验+好报错）→ 审批（副作用才问要不要）→ 沙箱（副作用的内核硬兜底）**。ReadOnly 只跳过后两层，不跳权限层。

## 2. confined worker + OS 沙箱（第一层核心）

### 2.1 worker 可执行文件交付（裁决 D1-worker，回应三轮洞1）

- mako-core 是**库**（dylib），无法干净 fork 一个沙箱子进程。**core 产物新增一个独立可执行文件 `mako-worker`**（core crate 加一个 `[[bin]]`）。
- **定位与 config**：config 加 `worker_path`（可选）。查找顺序：config 显式 > 与 dylib/宿主同目录的 `mako-worker` > 环境变量。**找不到 → fail closed**（副作用工具拒绝执行，不裸跑）。
- **版本对齐**：worker 与 core 同源编译、版本须一致（启动时握手校验版本，不一致 fail closed）。
- **desktop 打包**：desktop 打包时须带上 `mako-worker`（spec 验收含 desktop 冒烟：能定位并启动 worker）。

### 2.2 worker 类型（按 effect 分，裁决 D1-b + 三轮洞5）

三类 worker，各自启动时约束不可变（D1-a）：
- **shell worker**：网络按 `shell_allow_network` 二档（默认关）；跑 shell 工具。
- **http worker**：可联网；跑 http 工具；网络再经 **http worker 内部**的 IP allowlist 校验（解析后 connect 前，见 §2.3 卡点3）。
- **file worker（无网络）**：跑 write_file；**永远无网络**（文件写不需要网络，三轮洞5 裁决：write_file 用独立无网络 worker，不混进 shell worker）。

### 2.3 结构与契约

```rust
// tools/sandbox/policy.rs
pub struct SandboxPolicy {
    pub read_paths: Vec<PathBuf>,       // 可读（默认收紧，见 §3 read_paths 默认）
    pub cred_denylist: Vec<PathBuf>,    // 凭据路径拒读，权限层+OS 沙箱共用（五轮卡点1）
    pub write_paths: Vec<PathBuf>,      // 可写（默认 [workspace_root]，不含 taskdir，D4）
    pub shell_allow_network: bool,      // shell 网络二档，默认 false
    pub http_allow_ips: Vec<IpCidr>,    // http worker 的不可变 IP/CIDR allowlist（四轮卡点3）
    pub host_sandbox: HostSandbox,      // 宿主责任声明，见 §2.4（取代旧 delegated bool）
}

enum WorkerKind { Shell, Http, File }   // 按 ToolEffect 路由

#[async_trait]
pub trait Sandbox: Send + Sync {
    // 按 kind + policy 启动一个受约束 worker（约束不可变），在其中执行；超时/取消杀进程组
    async fn run_confined(&self, kind: WorkerKind, policy: &SandboxPolicy, action: ToolAction)
        -> Result<ToolOutput, ToolError>;
}
#[cfg(target_os = "macos")] pub fn platform_sandbox() -> impl Sandbox { macos::SeatbeltSandbox::new() }
#[cfg(target_os = "linux")] pub fn platform_sandbox() -> impl Sandbox { linux::LandlockSandbox::new() }
// 无支持平台：fail-closed 实现——副作用工具一律拒（D7）
```

- **约束不可变（D1-a）**：worker 按 policy+kind 启动即固定；变 policy → 重启 worker。不在运行中切换。
- **http allowlist 进 worker 契约、校验在 worker 内（四轮卡点3，防 TOCTOU）**：`http_allow_ips` 是 `SandboxPolicy` 的字段，启动 http worker 时作为**不可变**配置传入 worker（随 worker 进程，启动后不可改）。校验 SHALL 在 **http worker 内部、每次连接"解析后、connect 前"**做——worker 解析目标域名得到 IP，核对在 allowlist 才 connect。core 主体侧的预检只作"好报错"的软校验，不作为安全边界（core 预检 → worker 再连之间有 DNS 变化窗口，TOCTOU）。**redirect 一期直接禁用**（`redirect(Policy::none())`）——不逐跳重校验那套复杂度留后续；收到 3xx 当失败返回，不自动跟。
- **worker 隔离 + IPC fd 不泄漏给子进程（D2-new + 四轮卡点4）**：worker 启动时最小环境白名单（**默认不继承 MAKO_API_KEY/宿主凭证**）、新进程组/会话。**IPC fd（无论 stdin/stdout 还是 socketpair）SHALL 对 worker 起的命令子进程 `CLOEXEC`/exec 前关闭**——否则 shell 子进程能读写/伪造 core↔worker 协议。"只保留 IPC fd"约束的是 worker 本身，子 shell 必须拿不到 IPC fd。
- **杀进程组**：超时/取消杀 worker 整个进程组（防孙进程逃）。
- **file/http worker 的无网络不靠 Landlock（四轮卡点4）**：Landlock 只管文件路径、不管网络。**file worker 的"永远无网络"和 shell worker 关网，在 Linux 都用 `unshare`(CLONE_NEWNET)/bubblewrap 等 network namespace 机制实现**，不是靠 Landlock。机制不可用 → fail closed。macOS 下 file worker 的 Seatbelt profile 显式 deny network。
- **macOS**：`mako-worker` 由 `sandbox-exec`（按 policy+kind 生成 Seatbelt profile；file/关网 worker 的 profile deny network）启动。
- **Linux**：`landlock` crate 施路径规则；禁网（file worker 恒禁、shell worker 按档）用 network namespace，不可用 fail closed。
- **方案 A**：只有 worker 被约束；core 主体（engine/taskmemo）不进沙箱。

### 2.4 host_sandbox：宿主责任声明（裁决 D-deleg，回应三轮洞3，取代旧 delegated bool）

config 用**一个三值枚举 `host_sandbox`** 明确宿主责任，取代旧的单 `delegated: bool`：
```rust
pub enum HostSandbox {
    None,              // 默认：core 自己施加 OS 沙箱
    Delegated,         // 宿主已整体沙箱：core 不重复 OS 沙箱层，但【仍经 worker 执行】（环境/fd 隔离、进程组照做）；未支持平台仍 fail closed
    FullResponsibility,// 宿主对副作用负全责（显式、可审计）：未支持平台也放行，core 不兜底
}
```
`SandboxPolicy` 持有 `host_sandbox: HostSandbox`（不再是 `delegated: bool`）。`run_confined` 据它分支：
- `None`：按 kind+policy 起 worker 并加 Seatbelt/Landlock 层（完整三层）。**受支持平台的默认行为。**
- `Delegated`：worker 照起、环境/fd 隔离与进程组照做，**只跳过 Seatbelt/Landlock 层**；权限+审批照旧；未支持平台仍 fail closed。
- `FullResponsibility`：未支持平台下**唯一**能放行副作用工具的档；SHALL 可审计（进 journal，见 §4b）；默认绝不启用，须宿主显式声明"负全责"。**在受支持平台上，`FullResponsibility` 仍加 OS 沙箱层**（它只解除"未支持平台 fail closed"这一条底线，不等于"全平台跳过 OS 沙箱"；要跳过 OS 沙箱层用 `Delegated`）。

**shell 的文件/网络策略只有 OS 沙箱能 enforce（四轮卡点2，钉死）**：权限层只看工具名/参数，**无法可靠判断任意 shell 命令行会写哪里、连哪里**。因此 `read_paths`/`write_paths`/`shell_allow_network` 对 shell 的**真实硬约束只来自 OS 沙箱层**。由此：
- **`Delegated` 跳过 OS 沙箱后，这些策略对 shell 不再由 core enforce**。`Delegated` 的语义被钉死为：**"宿主声明自己已提供不弱于 mako 的沙箱约束"，这是 core 无法验证的可信声明**；选它即接受"shell 的文件/网络边界由宿主负责"。core 不假装还在 enforce。
- **逃生口的 shell**：逃生口只豁免 OS 沙箱、保留"每次审批"。明确**不承诺 mako 的文件/网络策略**——逃生口 shell 一次审批通过后可能越界写或联网，这是逃生口的固有代价，审批界面/文档 SHALL 讲清。逃生口不是"沙箱内 + 跳过审批"，而是"跳过沙箱 + 每次审批"。
- **write_file/http 不受此断点影响**：它们是结构化工具（参数即目标路径/URL），权限层能精确校验；Delegated/逃生口下权限层对它们仍有效。这个断点是 **shell 独有**（命令行不可静态判定副作用）。

安全优先级钉死（D-prio）：`fail closed > 逃生口每次审批 > host_sandbox`。即 `host_sandbox` 只决定"加不加 OS 沙箱层"，不能解除未支持平台的 fail closed 底线（除非 `FullResponsibility` 显式负责），也不能让逃生口工具免审批。

### 2.5 网络限的分层（钉死，回应三轮洞2——http 已进 worker，不再"core 进程内发"）

**作废旧说法**：design 早期"http 在 core 进程内用 reqwest 发、只靠权限层软校验"的写法**已作废**。本版 http 工具**下沉到 http worker**（§2.2），IP 校验在 **http worker 内部**做（§2.3 卡点3）。网络落点按 worker 类型分（禁网机制见 §2.3——Linux 用 network namespace，不靠 Landlock）：
- **shell worker**：子进程可能 `curl`/外传，网络靠 network namespace 二档开关（mac Seatbelt deny network）；不可用 fail closed。默认关。
- **http worker**：可联网，但在 worker 内按**解析后 IP/CIDR** 校验（防 DNS rebinding）+ **一期禁 redirect**（3xx 当失败）+ 默认拒私网/metadata。
- **file worker**：**永远无网络**（§2.2），write_file 不需要网络。
- 一句话：**三类 worker 的网络各自在 worker 边界内硬限（shell 二档、http 走 IP allowlist、file 全关），不再有任何副作用工具"在 core 主体进程内联网"。**

## 3. 权限 profile（第二层）

```rust
// tools/permission.rs
pub struct Profile {
    pub allowed_tools: Vec<String>,     // 工具白名单
    pub read_paths: Vec<PathBuf>,       // 可读
    pub cred_denylist: Vec<PathBuf>,    // 凭据路径拒读（五轮卡点1），优先于 read_paths
    pub write_paths: Vec<PathBuf>,      // 可写（默认仅 workspace，不含 taskdir，D4）
    pub shell_allow_network: bool,      // shell 网络二档（D2），默认 false
    pub http_allow_ips: Vec<IpCidr>,    // http 的 IP/CIDR allowlist（D3，不是域名）
    pub escape_hatch_tools: Vec<String>,// 逃生口工具（默认空，D6）
    pub approval_mode: ApprovalMode,    // 审批档（D5）
    pub host_sandbox: HostSandbox,      // 宿主责任声明（None/Delegated/FullResponsibility，§2.4）
}
pub fn default_profile(workspace_root) -> Profile; // 安全默认见下

// 执行前校验（所有 effect 都过，含 ReadOnly——卡点2）：
// 工具白名单 / 读路径+cred_denylist / 写路径 / http IP / shell 网络；不过返回明确错误
fn check(profile: &Profile, call: &PendingCall, effect: ToolEffect) -> Result<(), ToolError>;
```

**default_profile 的安全默认（四轮卡点6，收紧可读面）**：
- `write_paths = [workspace]`（不含 taskdir，D4）。
- **`read_paths` 默认收紧到 `[workspace] + 必要系统运行目录`（如只读的系统库路径），不再"默认全盘可读"**。理由（四轮卡点6 的外传链）：若默认可读 `~/.ssh`、`~/.mako/mako.config.json` 等，shell 能把凭据读入上下文，再经任一被放行的网络通道外传，与"文件+网络双层隔离"目标冲突。
- **凭据路径 denylist（`cred_denylist`，权限层 + OS 沙箱共用，五轮卡点1）**：`~/.ssh`、`~/.aws`、`~/.mako/mako.config.json` 等默认拒读。权限层对结构化工具（read_file）能直接按 denylist 拒；但 **Landlock 只能加允许规则、不能从已允许父目录里减掉子目录**——所以"read_paths 配成 `$HOME` + denylist 减掉 `$HOME/.ssh`"在 Linux 对 shell 做不到。
  - 裁决（与 taskdir 同理）：**启动时 canonicalize，若任一 `cred_denylist` 路径落在任一 `read_paths` 之下，Linux 上 fail closed（拒绝这种配置，报清原因）**。macOS 额外用 Seatbelt deny 规则兜底。即不允许"先放开父目录再指望 denylist 减回来"。默认 profile 的 read_paths 本就不含 `$HOME`，天然满足。
- `shell_allow_network = false`、`http_allow_ips = []`、`approval_mode = OnRequest`、`host_sandbox = None`、`escape_hatch_tools = []`。
- 风险边界写明：**网络一旦放行（shell_allow_network=true 或 http_allow_ips 非空），read_paths 内可读到的内容即视为"可能被外传"**——收紧 read_paths 是减少这个面的主手段。

**taskdir 与 workspace 不相交（四轮卡点1，钉死）**：
- 事实纠正：CLI 当前默认 `taskdir = ~/.mako/task`（`default_taskdir()` 在 HOME 下），workspace 默认 cwd，**默认本就不相交**。code review 里"默认 taskdir 在 workspace 内"是对 `default_taskdir()` 的误读。
- 但用户可显式把 taskdir 设进 workspace。**Landlock 的路径规则是允许式、按层级继承**：允许写整个 workspace 后，作为其子目录的 taskdir 自动被允许，**无法用"再 deny 一条 taskdir"减掉**（卡点1 的真问题）。
- 裁决：**启动时把 taskdir 与 workspace 都 canonicalize，若 taskdir 在 workspace 之内（或反之），fail closed（拒绝启动，报清楚原因）**。不接受"taskdir 在 workspace 内但工具写不到"这种 Linux 做不到的承诺。CLI 默认已满足（不相交）；desktop/C ABI 传入时同样校验。
- 这样"工具写 taskdir 必被拒"成立的前提是 taskdir 在 workspace 外 → 不在 write_paths → 内核拒。
- **`EngineConfig` 默认 workspace 必须移出 taskdir（五轮卡点3）**：现 `EngineConfig::new` 默认 `workspace_root = taskdir.join("workspace")`（`engine.rs:51`），嵌在 taskdir 内——v4 不相交校验会让"不传 workspace 的 C ABI 默认配置"直接 fail closed 起不来。钉死：**core 默认 workspace 改为 cwd（与 CLI 一致，taskdir 外）**；C ABI `workspace_root` 不传时同样取 cwd，不再嵌 taskdir。不能只改 CLI 默认而留 `EngineConfig` 的嵌套默认。

**Tool 契约：`ToolEffect` 取代 `needs_confirm`（D-effect + 四轮卡点7，钉死单一真相源）**：
```rust
pub enum ToolEffect { ReadOnly, Write, Shell, Network }
// Tool trait 加 fn effect(&self) -> ToolEffect;
// engine 据 effect：ReadOnly 免批；Write/Shell/Network 审批 + 沙箱路由（Shell→shell worker、Write→file worker、Network→http worker）
```
- **`Tool::needs_confirm` SHALL 从 Tool trait 删除**。v4 审批**只以 `ToolEffect + ApprovalMode` 为准**，不保留 `needs_confirm` 作并行判定——否则工具能用 `needs_confirm=false` 绕过基于 effect 的审批，产生两个真相源（卡点7）。这是 Tool 公共契约改动，现有工具实现同步改为 `effect()`。
- profile 经**装配面**传入（CLI 参数/配置、desktop/maker 经 C ABI config）；core 不从模型输出等不可信来源取 profile。
- 校验在 engine 执行工具前跑；与沙箱层双保险。

## 4. 审批分档（第三层，以 ToolEffect+ApprovalMode 判定；engine 审批流程不变）

```rust
pub enum ApprovalMode { ReadOnly, OnRequest, FullAccess }   // 砍 OnFailure（D5）

// engine 执行工具前（据 ToolEffect）：
// - effect==ReadOnly：免批，直接执行（用户要求：只读不审批）
// - 有副作用（Write/Shell/Network）：
//     ReadOnly 档   → 拒；但【仍写 ToolResulted(Rejected) + 发 ActionResult】（不"不 emit"，D5/洞5）
//     OnRequest 档  → 查"本会话已批"（shell 每条单独批；write/http 按工具名）→ 否则 NeedConfirm 等 decide
//     FullAccess 档 → 不问（仍过权限+沙箱）；但逃生口工具【每次仍审批】（D-prio 覆盖）
// "本会话批这类"：per-run 内存集合，不进 TaskMemo
```

- 现有 engine 的 `NeedConfirm` 事件 / `decide` 契约不变，只在前面加 effect 分类 + mode 分支 + 会话记忆。**注意区分**：这里保留的是 engine 侧的审批**流程**（NeedConfirm 事件 + decide 回传）；被删的是 **Tool trait 的 `needs_confirm` 方法**（卡点7）——"要不要问"改由 `ToolEffect + ApprovalMode` 判定，不再由工具自报。
- **策略拒绝纳入 journal 契约**：拒绝写 `ToolResulted`、发 `ActionResult`，状态机/resume 不断。
- **分档不碰沙箱/权限边界**；逃生口的"每次审批"优先级高于 full-access（D-prio）。

## 4b. 逃生口审计事件（裁决 D-escape-audit，回应三轮洞4）

逃生口（§第一层需求6）让高危工具在 OS 沙箱外执行，是安全边界的显式豁免点，SHALL 全程可审计、可回放。落点：

- **新事件 `EscapeHatchUsed`**（进 `TaskEvent`，走既有 journal + envelope 通道）。**字段沿用 `taskline.rs` 现有约定（四轮卡点5），不自造**：
  ```rust
  EscapeHatchUsed {
      turn_id: u32,        // 用 turn_id，不是 turn（对齐现有 TaskEvent 字段名）
      call_id: String,     // 关联的工具调用
      tool: String,        // 用了逃生口的工具名
      reason: String,      // 为何走逃生口（沙箱不支持 / 宿主显式豁免）
      decision: Decision,  // 用现有 Decision 枚举（Approve/Reject），不是自由字符串
  }
  ```
- **时机**：命中逃生口工具、审批通过、即将在 OS 沙箱外执行**前**，emit `EscapeHatchUsed`；审批被拒也 emit（decision=Reject），留下"有人试图用逃生口"的痕迹。
- **事件顺序固定（四轮卡点5，关键）**：`ConfirmationDecision → EscapeHatchUsed → ToolResulted`（拒绝路径也有 `ConfirmationDecision(Reject)`，同序）。这个顺序 SHALL 钉死，否则 `batch_end` 只认 `ToolResulted/ConfirmationDecision`，遇到新事件会提前截断，`hydrate` 会把同一 call 误判成"run ended before execution"再追加一条 tool message。
- **同步所有 replay 消费点（四轮卡点5）**：新增 `TaskEvent` 变体后，SHALL 同步更新 `TaskView::from_journal`、`hydrate`、`latest_batch`、`batch_end` 及相关编译期 exhaustive match，让它们认识并正确跳过/归类 `EscapeHatchUsed`（它是审计事件，不改变 batch 边界判定）。
- **Envelope 兼容（四轮卡点5 + 五轮卡点4，钉死 load/export 版本语义）**：新增 journal 变体 → **bump `SCHEMA_VERSION`（1 → 2）**。但现有 `load_taskmemo` 是 `schema_version != SCHEMA_VERSION` 即拒（`envelope.rs:188`），直接改 2 会连 v1 envelope 一起拒，与"新 core 读旧 envelope 正常"矛盾。**钉死**：
  - `export_taskmemo` 写 `SCHEMA_VERSION=2`。
  - `load_taskmemo` **接受 `{1, 2}`**（v1 无 EscapeHatchUsed，正常回放），其它版本拒（`UnsupportedSchema`）。即把"精确相等"改成"在已知版本集合内"。
  - 旧 core 读 v4 的 v2 envelope 仍会因 v2 不在它的集合 → 拒（预期，不向后兼容旧 core）。
  - 补一条 v1→v2 读取验收（旧 v1 envelope 能被新 core load 并回放）。
- **持久化**：随既有 journal 落盘、随 envelope 导出，resume 可回放——与 `ToolResulted` 同级别的一等审计事实，不是日志行。
- **与 host_sandbox 的关系**：`FullResponsibility` 在未支持平台放行副作用工具时，同样 emit（reason 标明 host 负全责），不留黑箱。

## 5. 与 C ABI / 装配面的接口（给壳）

- profile（含 approval_mode、sandbox policy）经既有装配/配置传入：
  - CLI：参数/配置文件。
  - desktop/maker：C ABI 的 config JSON 扩字段（**完整 schema，D3/二轮洞3；与 tasks 7.1 完全一致**）：`approval_mode / allowed_tools / read_paths / cred_denylist / write_paths / shell_allow_network / http_allow_ips（IP/CIDR）/ escape_hatch_tools / worker_path / host_sandbox（none/delegated/full_responsibility）`。localhost/私网默认拒、可经 http_allow_ips 显式覆盖。**workspace 不传时默认 cwd（不嵌 taskdir，四轮卡点3）。v3 C ABI 函数签名不变，只扩 config。**
- 审批决定仍走现有 `mako_decide`。壳不实现围栏逻辑，只传声明 + 转发决定。

## 6. 内核边界核对（硬约束自查）

- engine/taskmemo 不被沙箱约束（方案 A）；只有 `run_confined` 包的工具 exec 被约束。
- 条件编译只在 `sandbox/mod.rs` 的平台挂载；`macos.rs`/`linux.rs` 内零 cfg（原则第四）。
- 依赖单向：sandbox/permission 被工具执行层用；不反向依赖 engine 的高层逻辑。

## 7. 验证（轻 + 真实 OS 机制）
- 文件/网络越界被内核拒 → is_error（真实跑 Seatbelt/Landlock，在临时 workspace 测写越界、连未放行**解析后 IP**）。
  - **macOS 真机验收已通过（2026-10-28，macOS 26.5.1 非沙箱终端）**：`sandbox_acceptance::seatbelt_allows_workspace_write_and_denies_parent_escape`（workspace 内写成功 + workspace 外 `../escape.txt` 被拒且不存在）。收尾踩坑与裁决见 §9。
- shell 子进程继承约束（起子进程写越界被拒）；shell 子进程拿不到 IPC fd（卡点4）。
- file worker 无网络（Linux netns / mac Seatbelt deny network 都测，卡点4）。
- taskdir/workspace 相交时启动 fail closed（四轮卡点1）；cred_denylist 路径落在 read_path 下 Linux fail closed（五轮卡点1）。
- ReadOnly 工具也过权限层：read_file 受 read_paths/cred_denylist/allowed_tools 约束（五轮卡点2）。
- 默认 workspace 在 taskdir 外：不传 workspace 的 C ABI 默认配置能起（五轮卡点3）。
- core 主体不受限（读 taskdir/写 journal 正常）；工具写 taskdir 被拒（D4）。
- 权限层 + 审批分档 + host_sandbox 三档 + 会话记忆，各断言。
- `EscapeHatchUsed` 顺序（ConfirmationDecision→EscapeHatchUsed→ToolResulted）+ resume 回放 + SCHEMA_VERSION bump（四轮卡点5）；**load 接受 v1 与 v2，v1 envelope 能回放（五轮卡点4）**。
- 平台各测各路径；既有测试不回归。真实网络只手动 dogfood。

## 8. 不做
Windows 沙箱、细粒度 syscall 过滤、profile 配置中心。一期 mac+linux 三层。

## 9. 实现踩坑与裁决记录（macOS Seatbelt，2026-10-28 真机收尾）

> 这一节把 v4 收口阶段代价最大的一个坑沉淀下来，避免后人重走。背景：施加点在 worker 内（`sandbox_init_with_parameters`，Chrome 同款私有 API），真机验收用例
> `sandbox_acceptance::seatbelt_allows_workspace_write_and_denies_parent_escape` 长期失败——workspace 内写也被 EPERM。

### 9.1 真因（一个根，两个相继的表象）

根因：**Seatbelt profile 用了 `(version 3)` SBPL，且 `syscall-unix` 轴被枚举成窄白名单。**

`(version 3)` 相对 `(version 1)` 收紧了两处语义，正好制造两个前后脚出现的故障：

1. **workspace 内写被 EPERM** —— 实际卡点是 `ShellTool::resolve_cwd` 第一行 `std::fs::canonicalize(workspace_root)`（= libc `realpath(3)`）。version 3 + 枚举 `syscall-unix` 白名单下，realpath 解析路径用到的 unix syscall 不在白名单内被拒。**关键陷阱：这类 syscall 过滤拒绝不写 Sandbox 内核日志**（`log stream --predicate 'sender=="Sandbox"'` 抓不到），极易误判为"路径没 canonicalize / symlink 不匹配"。
2. 修掉第 1 点后前进一层：**shell 子命令 `/bin/sh` 在沙箱内 dyld 加载系统库时 segfault（exit 139）**，同样是 version 3 对 dyld 的严格语义所致。

误区纠正：之前几轮判断是"profile 路径未 canonicalize（`/var`→`/private/var`）"，并加了 `real_path()`。该修**方向无害但不是主因**——真因是 profile version + syscall 轴，不是路径字符串。

### 9.2 裁决：profile 用 `(version 1)` + 不枚举 syscall/fcntl 轴

- profile 头从 `(version 3)` → **`(version 1)`**。
- `syscall-unix` / `system-fcntl` 从窄白名单枚举 → **整轴放开（不过滤）**。
- 同一套文件规则下，realpath 与 `/bin/sh` 两个故障同时消失；隔离边界不变——`(deny default)` + 显式 read/write subpath + cred denylist 照旧，workspace 外写仍被内核拒（已真机验证）。
- `real_path()`（对 read/write/cred/worker 路径 canonicalize）保留：它让 profile 规则匹配内核解析后路径，方向正确、无害。

落点：`src/tools/sandbox/macos.rs::seatbelt_profile()`，两处均有说明根因与业界依据的注释；单元测试 `file_worker_profile_denies_network_and_orders_credential_denies_last` 的 `SYS_map_with_linking_np` 断言已随之更新为断言 `(version 1)` + `(allow syscall-unix)`。

### 9.3 业界实践对照（为什么这是主流做法，不是偷懒）

- **OpenAI Codex CLI**（`codex-rs/sandboxing/seatbelt_base_policy.sbpl`）：`(version 1)`，base policy 不枚举 `syscall-unix`/`system-fcntl`，隔离靠文件/网络轴；另有独立 `seatbelt_read_only_platform_defaults.sbpl` 专管系统运行时只读 + dyld 加载。对 writable root 先 canonicalize，且明确不支持含 symlink 组件的 writable root（与我们 `/var`→`/private/var` 同源问题）。
- **Claude Code / 社区 sandbox-exec profile**：`(deny default)` 后直接放开 `process*`/`sysctl-read`/`mach*`/`file-read*`，不枚举 syscall，隔离落在 `file-write*` allowlist。
- **Chromium**（SBPL profile 源头，本实现 inspired by 它）：V2 设计文档明确权衡"兼容性风险 vs 安全风险"，不靠逐个枚举 syscall 提升隔离，而是最小化文件/mach 资源面。
- 本实现相比 Claude Code/deepseek 的"全局 allow 只 deny 写"**更严**：保留 `(deny default)` + 读写均走显式 subpath + cred denylist。改动后仍在业界主流且偏严的一档。
- （与 §8「不做：细粒度 syscall 过滤」一致——枚举 syscall 轴带来的是兼容性脆弱而非实质隔离。）

### 9.4 定位方法（给后人的可复用手段）

1. **不要只靠 Sandbox 日志**：syscall 轴过滤拒绝是静默 EPERM，内核不记。
2. 最小 C 探针施加**运行时真实 profile**，复刻 `realpath → open → fcntl → write` 链逐步打 errno，定位到具体失败 syscall/阶段。
3. 确定性二分：从 `(allow default)`（已知成功）逐步逼近真实 profile，锁定决定性变量（本次是 profile version）。
4. `sandbox-exec -f <profile>` 仅用于**本地最小复现**；产品施加点始终是 worker 内 `sandbox_init_with_parameters`，不因复现手段而改架构。
