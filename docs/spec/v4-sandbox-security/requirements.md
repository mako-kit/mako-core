# mako-core v4 安全围栏（沙箱 + 权限 + 审批）— 需求（requirements）

> 范围：给 core 的工具执行加工业级安全围栏。三层正交：OS 沙箱 + 权限策略 + 审批分档。一期全上。
> 定调（用户拍板）：**安全是 mako 从"玩具"到"可商用工业级 agent"的分水岭，不打折。** 现状只有一道逐次 y/n 确认，agent 能跑任意 shell / 写任意路径 / 发任意网络——会闯祸，必须补。
> 上位依据：`../../../../docs/arch/mako-core架构决策-v1.md`（§2 内核边界、§3 Tool 契约）、`../../../../docs/arch/review原则.md`（§二边界、§四平台目录分、§十安全）。
> 前置：MVP / v1 / v2 / v3（C ABI）已验收。
> 实现：core 的 code agent（安全围栏在工具执行层，是 core 的活）。

## 业界参照（成熟 agent 已验证，务必吸收）

本 spec 的三层模型直接取自 codex / Claude Code 已大量验证的实践（据其官方文档整理）：

- **codex**（ChatGPT desktop / IDE / CLI）：本地命令跑在 OS 沙箱里；macOS = Apple Seatbelt（`sandbox-exec`），约束传播到进程树；默认无网络、写限 workspace；有 `external-sandbox` 档（假设调用方已沙箱、不重复）。
- **Claude Code**：**sandboxed Bash tool**——OS 级包住它跑的 shell 命令及其子进程（**不是整个 app 进程**）；macOS = Seatbelt（内置）、Linux/WSL2 = bubblewrap（要装）；文件默认可读、写限 workspace；网络 = 代理 + 域名 allowlist/denylist；默认 read-only 按需批，auto-allow 模式下 bash 自动批但**仍在沙箱边界内**。

**吸收出的五条共识（本 spec 遵守）**：
1. **沙箱边界 = 工具/命令执行层（尤其 shell 子进程），不是整个进程**（方案 A）。
2. **三层正交、都要有**：OS 沙箱（限能碰什么）+ 权限策略（限允许哪些）+ 审批（危险动作前决策）。
3. **文件 + 网络两层都要**：少网络隔离→能外传凭证；少文件隔离→能改 shell 配置提权。
4. **内核 enforce，不靠 prompt/agent 自觉**——被注入也绕不过。
5. **审批分档 ⊥ 沙箱**：自动批只是"边界内不再问"，沙箱边界不因自动批而松。

## 架构定调

- **owner 在 core（单 agent core 的工具执行层）**：换哪个壳（cli/desktop/maker）围栏都一样硬；壳只转发审批决定。对齐"壳零业务逻辑"。
- **方案 A（沙箱边界）+ 统一 confined worker（裁决 D1，回应 code review 洞1）**：所有有副作用的工具（`shell`/`write_file`/`http`）**都通过受限子进程（confined worker）执行**，OS 沙箱（Seatbelt/Landlock）施加在 worker 子进程上。**core 主体不进沙箱、不被约束**（读 taskdir、写 journal、连模型 API 是 core 正常职责）。
  - 为什么要 worker：`write_file`/`http` 现在在 core 进程内跑（std::fs / reqwest）。Landlock 是进程/线程级不可逆约束，不能"只包一次函数调用"而不污染 core/Tokio worker；Seatbelt 包子进程。所以副作用工具必须下沉到独立子进程，才能被 OS 沙箱干净地包住、不连累 core 主体。
  - **worker 可执行文件交付（裁决 D1-worker，回应三轮洞1）**：mako-core 是**库（dylib）**，无法干净 fork 一个沙箱子进程。**core 产物 SHALL 新增一个独立可执行文件 `mako-worker`**（core crate 加一个 `[[bin]]`，与 core 同源编译、版本一致）。
    - **定位**：config 加 `worker_path`（可选）。查找顺序：config 显式 > 与 dylib/宿主同目录的 `mako-worker` > 环境变量。**找不到 SHALL fail closed**（副作用工具拒绝执行，不裸跑）。
    - **版本握手**：worker 启动时校验与 core 版本一致，不一致 fail closed。
    - **desktop 打包**：desktop 打包 SHALL 带上 `mako-worker`；验收含 desktop 冒烟（能定位并启动 worker）。
  - worker 契约：core 主体 ↔ worker 用明确的 IPC（动作输入 / 结果 / 错误 / 超时 / 取消；stdin/stdout 或等价）。worker 一启动就被 OS 沙箱约束，所有副作用工具在其中执行。
  - 作废旧说法：design 原"http 在 core 进程内、只靠权限层"的写法**作废**——http 也进 worker，IP allowlist 在 http worker 内部按解析后 IP 校验（卡点3）。
  - **worker 生命周期：约束不可变（裁决 D1-a，回应二轮洞1）**。Seatbelt/Landlock 是进程启动时固定的约束，不能在运行中的 worker 上按调用切换 policy。**worker 按 policy 启动、约束不可变；要变更 read/write/network 就重启 worker。**
  - **按工具类型分三类 worker（裁决 D1-b + 三轮洞5）**：
    - **shell worker**：网络按 `shell_allow_network` 二档（默认关）。
    - **http worker**：可联网，网络再经 http worker 内部的 IP allowlist 校验（解析后 connect 前，卡点3）。
    - **file worker**：跑 `write_file`，**永远无网络**（文件写不需要网络；三轮洞5 裁决：write_file 用独立无网络 worker，不混进 shell worker）。
    - 三类**分开启动、不共用**——同一个 worker 不能既"无网络"又"可联网"。
  - **超时/取消杀进程组（裁决 D1-c）**：杀的是 **worker 的整个进程组/会话**，不是单进程；否则 shell 的孙进程可能逃逸继续跑。
  - **worker 环境/fd 隔离（裁决 D2-new，回应二轮洞2，安全边界）**：worker 启动 SHALL——最小环境白名单（**默认不继承 `MAKO_API_KEY`/宿主凭证/配置 env**）、只保留 IPC fd、关闭其它继承 fd（防经继承的 journal/detailbook fd 或 socket 绕过路径沙箱）、新建进程组/会话。
- **平台目录分（原则第四）**：Seatbelt（macos/）、Landlock/bubblewrap（linux/），实现文件内零 `#[cfg]`，条件编译只在模块挂载处。

## 三层（一期全上）

### 第一层：OS 沙箱（限"能碰什么"，内核 enforce）

需求：
1. confined worker（§方案 A）SHALL 被包进 OS 沙箱：**macOS = Seatbelt（`sandbox-exec` / 等价）、Linux = Landlock（文件）+ 网络机制（见下）**。约束 SHALL 传播到 worker 起的子进程树。
2. **文件**：
   - **写只限 workspace_root**。**默认 write_paths 只含 workspace，不含 taskdir（裁决 D4，回应洞4）**——taskdir 是 journal/detailbook 的持久真相，工具无权写，否则能篡改恢复依据。写 workspace 外（含 taskdir）SHALL 被内核拒绝。
   - **taskdir 与 workspace 必须不相交（四轮卡点1）**：Landlock 路径规则允许式、按层级继承，"允许 workspace 写 + 再 deny 子目录 taskdir"在 Linux 做不到。故启动时 SHALL 把两者 canonicalize，**相交（一个在另一个之内）则 fail closed（拒绝启动）**。CLI 默认 `taskdir=~/.mako/task`、workspace=cwd 本就不相交，满足；desktop/C ABI 传入时同样校验。
   - **读默认收紧，不再"默认全盘可读"（四轮卡点6）**：默认 `read_paths = [workspace] + 必要只读系统目录`（默认不可读用户/凭据目录，系统运行目录只读白名单除外）；并设 **`cred_denylist` 凭据路径拒读**（`~/.ssh`/`~/.aws`/`~/.mako/mako.config.json` 等默认拒读）。理由：默认全盘可读 + 任一网络放行 = shell 读凭据→经网络外传的链。风险边界写明：**网络一旦放行，read_paths 内容即视为可能被外传**。
   - **`cred_denylist` 进权限层+OS 沙箱共用、Landlock 减法不可做（五轮卡点1）**：权限层对结构化工具（read_file）按 denylist 直接拒；但 Landlock 只能加允许规则、不能从已允许父目录减子目录，**"read_paths 放开 `$HOME` + denylist 减 `$HOME/.ssh`" 在 Linux 对 shell 做不到**。裁决：**启动时 canonicalize，任一 denylist 路径落在任一 read_paths 之下 → Linux fail closed（拒配置）**；macOS 额外 Seatbelt deny 兜底。默认 profile read_paths 不含 `$HOME`，天然满足。`cred_denylist` SHALL 进 `Profile`/`SandboxPolicy`/C ABI schema（三处齐，五轮卡点1）。
3. **网络（裁决 D2/D3，分 worker 定；网络禁用靠 network namespace，不靠 Landlock，四轮卡点4）**：
   - **shell worker 网络"全关/全开二档"**（`shell_allow_network` bool），**不做 IP allowlist**（一期太重）。默认**关**。关网在 Linux 用 **network namespace（`unshare` CLONE_NEWNET / bubblewrap）**，不是 Landlock（Landlock 不管网络）；**机制不可用 fail closed（拒绝执行 shell，不降级裸跑）**。
   - **file worker 永远无网络**：同样用 network namespace 恒禁网（mac 用 Seatbelt profile deny network）；机制不可用 fail closed。
   - **http worker 的 IP allowlist 在 http worker 内做（裁决 D3 + 四轮卡点3，防 TOCTOU）**：`http_allow_ips` 作为**不可变**配置随 http worker 启动传入；校验在 **worker 内、每次连接"解析后 IP、connect 前"**做（防 DNS rebinding）；core 侧预检只作软报错、不作安全边界。**一期直接禁 redirect**（收到 3xx 当失败，不自动跟；逐跳重校验留后续）；只允 `http/https`；**默认拒私网/loopback/link-local/metadata**（127/10/192.168/172.16/169.254 等）。
   - **IPC fd 不泄漏给子进程（四轮卡点4）**：worker↔core 的 IPC fd SHALL 对 worker 起的命令子进程 `CLOEXEC`/exec 前关闭，否则 shell 子进程能读写/伪造协议。
4. 内核/策略拒绝的操作 SHALL 转成工具的 `ToolOutput{is_error}`（带清楚原因），不崩溃、不静默。
5. **宿主责任声明用 `host_sandbox` 三值枚举（裁决 D-deleg，回应三轮洞3，取代旧 delegated bool）**：
   - `None`（默认）：core 自己施加 OS 沙箱。
   - `Delegated`：宿主已整体沙箱——core 不重复 OS 沙箱层，但副作用工具**仍经 worker 执行**（环境/fd 隔离、进程组照做）；权限+审批层仍生效；**未支持平台仍 fail closed**。
   - `FullResponsibility`：宿主对副作用**负全责**（显式、可审计）——唯一能在未支持平台放行副作用工具的档；默认绝不启用；SHALL 进 journal 审计（见下 §逃生口审计）。
6. **逃生口（裁决 D6，回应洞6，契约化）**：对沙箱跑不了的工具提供显式 opt-out——**config 显式字段、限定具体工具、默认关、每次仍需审批、进 journal 可审计**。SHALL NOT 靠实现者临场决定；SHALL NOT 同时绕过权限层（逃生口只豁免 OS 沙箱，权限+审批照旧）。
   - **逃生口审计事件（裁决 D-escape-audit，回应三轮洞4；契约对齐四轮卡点5）**：命中逃生口工具时 SHALL emit 一等审计事件 **`EscapeHatchUsed`**（进 `TaskEvent`，走既有 journal + envelope，与 `ToolResulted` 同级别、可 resume 回放）。
     - 字段沿用现有约定：`turn_id: u32`、`call_id`、`tool`、`reason`、`decision: Decision`（用现有枚举，不用自由字符串）。
     - **事件顺序钉死** `ConfirmationDecision → EscapeHatchUsed → ToolResulted`（拒绝路径同序），否则 `batch_end`/`hydrate` 会误截断。
     - 新增变体 SHALL 同步 `TaskView::from_journal`/`hydrate`/`latest_batch`/`batch_end` 及 exhaustive match。
     - **Envelope SHALL bump `SCHEMA_VERSION`（1→2）**：v4 envelope 不向后兼容旧 core，靠版本号显式表达，不"既不 bump 也不声明"。
     - 审批通过/被拒都 emit；`host_sandbox=FullResponsibility` 未支持平台放行时同样 emit（reason 标宿主负全责）。
7. **未支持平台 fail closed（裁决 D7，回应洞7）**：在无 OS 沙箱支持的平台，副作用工具 SHALL **拒绝执行（fail closed）**，不无围栏裸跑。Linux 一期若无 shell 工具，验收范围写明"Linux 验 write_file/http 沙箱；shell 待 Linux shell 工具"。
8. **安全优先级（裁决 D-prio，回应二轮洞5，写死）**：从高到低 `fail closed > 逃生口每次审批 > host_sandbox`——
   - **fail closed（未支持平台）最高**：即使 `host_sandbox=Delegated`，未支持 OS 沙箱的平台仍 fail closed；**只有 `host_sandbox=FullResponsibility`（宿主显式负全责、可审计）才解除该底线**。`FullResponsibility` **在受支持平台仍加 OS 沙箱层**（只解除"未支持平台 fail closed"，不等于全平台跳过 OS 沙箱；要跳过用 `Delegated`）。
   - **逃生口每次审批 覆盖 full-access 不问**：逃生口是高危工具，即便处于 full-access 档也 SHALL 每次停下审批。
   - **Delegated 仍走 worker**：`host_sandbox=Delegated` 只豁免"OS 沙箱层"，副作用工具**仍经 confined worker 执行**，不在 core 进程内跑；权限+审批照旧。
   - **shell 的文件/网络策略只有 OS 沙箱能 enforce（四轮卡点2）**：权限层无法静态判断任意 shell 命令行会写哪/连哪，故 `read_paths`/`write_paths`/`shell_allow_network` 对 shell 的硬约束**只来自 OS 沙箱层**。由此：
     - `Delegated` 跳过 OS 沙箱后，这些策略对 shell 不再由 core enforce——`Delegated` 语义钉死为**"宿主声明已提供不弱于 mako 的沙箱"的可信声明（core 无法验证）**，选它即接受"shell 文件/网络边界由宿主负责"。
     - **逃生口 shell** 明确**不承诺 mako 的文件/网络策略**：只保留"每次审批"，一次通过后可能越界写/联网，这是逃生口固有代价，审批界面/文档 SHALL 讲清。
     - **write_file/http 不受此断点影响**（它们参数即目标，权限层能精确校验）；断点是 shell 独有。
9. **Tool 契约：`ToolEffect` 取代 `needs_confirm`（裁决 D-effect，回应二轮洞6 + 四轮卡点7）**：`Tool` trait SHALL 加稳定效果分类 `ToolEffect`（`ReadOnly / Write / Shell / Network`）。engine 据 `ToolEffect` 决定：免批（ReadOnly）/ 审批（有副作用）/ 沙箱路由（Shell→shell worker、Write→file worker、Network→http worker）。
   - **`Tool::needs_confirm` SHALL 从 Tool trait 删除**：v4 审批**只以 `ToolEffect + ApprovalMode` 为准**，不保留 `needs_confirm` 并行判定，否则工具能用 `needs_confirm=false` 绕过审批（两个真相源，卡点7）。现有工具实现同步改为 `effect()`。这是 Tool 公共契约改动。
   - 注意：删的是 **Tool trait 的 `needs_confirm` 方法**；engine 侧的 `NeedConfirm` 事件 + `decide` 审批流程**保留不变**。

### 第二层：权限策略（限"允许调哪些 / 到哪"，最小权限）

需求：
1. SHALL 定义**权限 profile**：文件规则（读/写 allowlist 路径 + cred_denylist）+ 网络规则（http 的 IP/CIDR allowlist、shell 网络档）+ 工具白名单（哪些工具可用）。
2. per-engine / per-run 绑一个 profile；未指定走一个**安全默认 profile**（写限 workspace、读收紧、网络关、内置工具可用）。
3. profile SHALL 在工具执行前校验（路径/IP/工具名），与第一层 OS 沙箱**双保险**（策略层先拦明显越界，内核层兜底）。**所有 effect 都过权限层，含 ReadOnly（五轮卡点2）**——read_file 必须受 read_paths/cred_denylist/allowed_tools 约束，ReadOnly 只额外免审批+沙箱，不免权限校验。
4. profile 配置经装配面传入（壳/宿主声明），core 不从不可信来源读 profile。

### 第三层：审批分档（危险动作前决策，以 ToolEffect+ApprovalMode 判定，取代 Tool::needs_confirm）

**核心原则（裁决，回应用户"只读免批"+ 洞5）：只读工具天然免批，只有有副作用的工具（写/shell/http）才进审批。** 只读(read_file 等不改状态、不联网的)一律直接执行、不问——这是业界标准（claude auto-allow echo/cat），也是用户明确要求（"现在什么命令都审批太烦，只读的不用批"）。

需求：
1. SHALL 提供**审批模式三档**（砍掉语义不清的 `OnFailure`，裁决 D5）：
   - `read-only`：只跑只读工具；有副作用的工具一律拒（不执行）。
   - `on-request`（默认）：只读免批直接跑；**有副作用的工具**停下来问（走 engine 现有 `NeedConfirm` 流程）。
   - `full-access`：不问（仍过权限+沙箱层）；需用户显式选、绝不默认。
2. **"本会话批这类"的类别与粒度（裁决 D5）**：
   - 只读工具：永远免批，不进此机制。
   - **shell：每条命令单独批**，不能"批一次 shell 放行所有后续命令"（命令不同风险不同，安全上不可接受）。
   - 其它副作用工具（write_file/http）：类别 = 工具名；approve 后本会话内该工具免批。
   - 生命周期：per-run 内存集合，**不落 TaskMemo**（会话策略非任务事实）。
3. **策略拒绝纳入既有事件/journal 契约（裁决 D5，回应洞5）**：read-only 拒绝一个副作用工具时，**仍写 `ToolResulted`（Rejected 结果）、仍发 `ActionResult`**，让模型收到"被拒"、状态机/journal 不断、resume 可回放。**不得"不 emit、不写"**。
4. 审批判定全在 core；壳只转发 approve/reject（现有契约不变）。
5. **分档 ⊥ 沙箱**：自动批/免批只免"问"，不放松第一/二层边界。full-access 也过权限+沙箱。

## 硬约束（review 卡点）

- **内核 enforce**：安全不靠 prompt、不靠 agent 自觉；OS 沙箱是硬底线。
- **方案 A 边界**：core 主体不被沙箱限；只沙箱工具执行（shell 子进程等）。
- **文件+网络都要**：两层缺一不可。
- **平台目录分**：Seatbelt/Landlock 分 macos/linux 目录，实现内零 cfg。
- **默认安全**：默认 profile = 写限 workspace + 网络关 + on-request 审批；绝不默认 full-access。
- **壳零业务逻辑**：围栏在 core；壳只转发审批决定、传 profile 声明。
- **许可**：引入的沙箱 crate（landlock 等）许可须宽松；装依赖走原则第十六条（code 向架构申请）。

## 验收测试清单（fake / 真实 OS 机制，轻验证）

- [ ] 文件越界被拒：工具试图写 workspace 外 → 内核拒绝 → `ToolOutput{is_error}`，不崩。
- [ ] 网络默认关：http worker 在空 IP allowlist 时连外网 → 被拒；redirect（3xx）被当失败不自动跟（卡点3）。
- [ ] http IP allowlist：放行的**解析后 IP** 能连、未放行的被拒；校验在 worker 内解析后连接前做。
- [ ] read_paths 默认收紧：默认不可读 workspace 外；凭据路径（~/.ssh 等）即便在 allowlist 覆盖内也被 denylist 拒（四轮卡点6）。
- [ ] ReadOnly 过权限层：read_file 受 read_paths/cred_denylist/allowed_tools 约束（五轮卡点2）。
- [ ] cred_denylist 落在 read_path 下 → Linux 启动 fail closed（五轮卡点1）。
- [ ] 默认 workspace 在 taskdir 外：不传 workspace 的 C ABI 默认配置能起（五轮卡点3）。
- [ ] envelope 版本：load 接受 v1 与 v2，旧 v1 能回放；export 写 v2（五轮卡点4）。
- [ ] taskdir/workspace 相交 → 启动 fail closed（四轮卡点1）。
- [ ] IPC fd 不泄漏：worker 起的 shell 子进程拿不到 core↔worker 的 IPC fd（卡点4）。
- [ ] Delegated 语义：跳过 OS 沙箱后 write_file/http 权限层仍拦；shell 文件/网络不再由 core enforce（卡点2，验证文档/审批界面有讲清，不假装 enforce）。
- [ ] shell 子进程继承沙箱：shell 起的子进程写 workspace 外也被拒（约束传播进程树）。
- [ ] worker 交付：`mako-worker` 独立 bin 产出；按查找顺序能定位；**找不到 fail closed（副作用工具拒绝执行）**；版本不一致 fail closed。
- [ ] file worker 无网络：write_file 经 file worker 执行；file worker 内任何外连被拒（与写文件无关）。
- [ ] worker 隔离：worker 环境不含 MAKO_API_KEY/宿主凭证；只有 IPC fd；新进程组；超时/取消杀进程组不留孤儿。
- [ ] core 主体不受限：core 正常读 taskdir / 写 journal / 连模型 API 不被沙箱挡。
- [ ] 权限 profile：越界路径/IP/工具在策略层被拦（与内核双保险）。
- [ ] 审批分档：read-only 下写/联网动作被挡；on-request 下危险动作停下问；"本会话批这类"生效且不落 TaskMemo；read-only 拒绝仍写 ToolResulted(Rejected)+发 ActionResult。
- [ ] 逃生口审计：命中逃生口 → emit `EscapeHatchUsed`（approved/rejected 都 emit）；进 journal、可 resume 回放。
- [ ] host_sandbox 三档：None 施 OS 沙箱；Delegated 不施 OS 沙箱但仍走 worker + 权限/审批，未支持平台仍 fail closed；FullResponsibility 未支持平台放行且 emit 审计事件。
- [ ] 平台：macOS Seatbelt 生效；Linux Landlock/bubblewrap 生效（各平台测各自路径）。
- [ ] 既有测试不回归（MVP/v1/v2/v3）。

## 不做（一期边界）
- Windows 沙箱（codex/claude 也在计划中；一期先 mac + linux，Windows 留后续）。
- 细粒度 syscall 过滤（超出 Landlock/Seatbelt 的路径+网络模型那部分）。
- 审批策略的持久化配置中心（profile 先走装配传入，不做 UI/配置管理）。
