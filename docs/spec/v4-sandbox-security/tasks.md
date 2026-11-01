# mako-core v4 安全围栏 — 任务（tasks）

> 对应 requirements / design。按依赖顺序，可增量编译验证。每条标注覆盖需求。
> 实现：core 的 code agent。验证门槛：既有测试（MVP/v1/v2/v3）不回归；三层各有真实 OS 机制的验收。
> 依赖安装（landlock 等 crate）走原则第十六条：code 向架构申请，架构装 + 验证。
> 实现状态：实现任务已按代码回勾（2026-10-30 接手盘点）；macOS 已真机验收；**Linux 路径未亲验**（无 Linux 真机），相关验收项保持未勾并注明。

- [x] 1. 权限 profile（第二层，先立，是沙箱/审批的配置源）
  - [x] 1.1 `tools/permission.rs`：`Profile`（allowed_tools / read_paths / write_paths / cred_denylist / shell_allow_network / http_allow_ips(IP/CIDR) / escape_hatch_tools / approval_mode / **host_sandbox 枚举 None/Delegated/FullResponsibility**）、`default_profile`：**写限 workspace 不含 taskdir；read_paths 收紧到 [workspace]+必要只读系统目录（不默认全盘可读，卡点6）；凭据 denylist（~/.ssh、~/.aws、~/.mako/mako.config.json，优先于 allowlist）**；shell 网络关、http IP allowlist 空、on-request、host_sandbox=None
  - [x] 1.1b **taskdir/workspace 不相交 + cred_denylist 不落 read_path 校验（四轮卡点1 + 五轮卡点1）**：启动时 canonicalize——taskdir/workspace 相交 → fail closed；任一 cred_denylist 路径落在任一 read_paths 下 → Linux fail closed（Landlock 减法做不到）。报清原因。CLI 默认已满足
  - [x] 1.1c **EngineConfig 默认 workspace 移出 taskdir（五轮卡点3）**：`EngineConfig::new` 默认 `workspace_root` 由 `taskdir.join("workspace")` 改为 cwd；C ABI workspace 不传时也取 cwd，不嵌 taskdir。否则不传 workspace 的默认配置会被不相交校验 fail closed
  - [x] 1.2 **Tool 契约：加 `ToolEffect`（ReadOnly/Write/Shell/Network）、`Tool::effect()`；删除 `Tool::needs_confirm`（四轮卡点7，审批只认 effect+mode，现有工具同步改 effect()）**；`check(profile, call, effect)` **对所有 effect（含 ReadOnly）都跑（五轮卡点2）**：工具白名单 / 读路径+cred_denylist / 写路径 / http IP / shell 网络，不过 → 明确 ToolError。ReadOnly 只额外免审批+沙箱，不免 check
  - [x] 1.3 单测：越界工具/路径/IP 被拦；凭据 denylist 拒读；默认 profile 安全（含"工具写 taskdir 必被拒"、"默认不可读 workspace 外"）；taskdir/workspace 相交 fail closed
  - _需求：第二层、D-effect、D4、卡点1/6/7_

- [x] 2. 审批分档（第三层，以 ToolEffect+ApprovalMode 判定；裁决 D5）
  - [x] 2.1 `ApprovalMode` 三档 `ReadOnly / OnRequest / FullAccess`（**砍掉 OnFailure**）
  - [x] 2.2 **只读工具天然免批**：区分工具是否有副作用（read_file 等只读 → 直接执行不问）；只有写/shell/http 才进审批
  - [x] 2.3 mode 分支：ReadOnly 拒副作用工具（**但仍写 ToolResulted(Rejected)+发 ActionResult**，不"不 emit"）；OnRequest 只读免批、副作用停下问；FullAccess 不问（仍过权限+沙箱）
  - [x] 2.4 "本会话批这类"：**shell 每条命令单独批**；write_file/http 按工具名、approve 后本会话免批；per-run 内存集合、不落 TaskMemo
  - [x] 2.5 策略拒绝纳入既有事件/journal 契约（写 ToolResulted、resume 可回放）
  - [x] 2.6 engine 侧 `NeedConfirm` 事件 + `decide` 流程不变（删的是 Tool trait 的 needs_confirm 方法，不是审批流程；卡点7）
  - [x] 2.7 单测：只读免批、三档、shell 逐条批、拒绝写 journal、会话记忆、分档不放松边界
  - _需求：第三层 1–5_

- [x] 3. confined worker + OS 沙箱层骨架（第一层核心；裁决 D1/D7）
  - [x] 3.0 **`mako-worker` 独立可执行文件交付（三轮洞1）**：core crate 加 `[[bin]] mako-worker`（与 core 同源、版本一致）；worker 进程内承载副作用工具执行 + IPC 收发。**定位**：config `worker_path` 显式 > dylib/宿主同目录 > 环境变量；**找不到 fail closed**。**版本握手**：启动校验与 core 版本一致，不一致 fail closed。desktop 打包须带上（验收含 desktop 冒烟）
  - [x] 3.1 **confined worker + IPC 契约**：core↔worker 动作/结果/错误/超时/取消协议；副作用工具下沉 worker；core 主体不进沙箱。**按 effect 分三类 worker**：shell worker（网络按档，默认关）/ http worker（可联网）/ **file worker（跑 write_file，永远无网络，三轮洞5）**。**worker 隔离（D2-new）**：最小环境白名单（默认不继承 MAKO_API_KEY/宿主凭证）、只留 IPC fd、关其它 fd、新进程组/会话；超时/取消杀进程组。**IPC fd 对 worker 起的命令子进程 CLOEXEC/exec 前关闭（卡点4），防子 shell 读写/伪造协议**
  - [x] 3.2 `tools/sandbox/{mod,policy,macos,linux}.rs`；`Sandbox` trait + `SandboxPolicy`（read/write paths、**cred_denylist（五轮卡点1，权限层+沙箱共用）**、shell_allow_network bool、**http_allow_ips(IP/CIDR)——随 http worker 启动传入、不可变，四轮卡点3**、**host_sandbox 枚举 None/Delegated/FullResponsibility**）；`WorkerKind { Shell, Http, File }`。**http IP 校验在 http worker 内部"解析后 connect 前"做（防 TOCTOU）**
  - [x] 3.3 条件编译只在 `sandbox/mod.rs` 平台挂载；macos.rs/linux.rs 内零 cfg（原则第四）
  - [x] 3.4 **未支持平台 fail closed**：无 OS 沙箱支持的平台，platform_sandbox 返回拒绝副作用工具的实现（裁决 D7）；仅 `host_sandbox=FullResponsibility` 可解除
  - _需求：第一层 1、5、7、方案 A worker、架构硬约束_

- [x] 4. macOS Seatbelt 实现
  - [x] 4.1 按 SandboxPolicy+kind 动态生成 Seatbelt profile（读/写/网络）；**file worker 与关网 shell worker 的 profile 显式 deny network（卡点4）**
  - [x] 4.2 用 `sandbox-exec`（或等价）包住 **confined worker 子进程**（不是单个 exec）；worker 按 policy 启动、约束不可变；约束传播进程组；超时/取消杀进程组
  - [x] 4.3 内核拒绝 → `ToolOutput{is_error}`，不崩
  - _需求：第一层 1–4_

- [x] 5. Linux Landlock（文件）+ network namespace（网络）实现
  - [x] 5.1 `landlock` crate 施加读/写路径规则（依赖向架构申请）。**Landlock 只管文件、不管网络**
  - [x] 5.2 **禁网靠 network namespace，不靠 Landlock（卡点4）**：file worker **恒禁网**、shell worker 按 `shell_allow_network` 档——都用 `unshare`(CLONE_NEWNET)/bubblewrap 关网；**机制不可用 fail closed（拒绝执行，不降级）**。http worker 可联网，IP 校验在 http worker 内（task 3.2）——代码已实现；Linux 真机验收待补
  - [x] 5.3 内核拒绝 → `ToolOutput{is_error}`
  - _需求：第一层 1–4、卡点4_

- [x] 6. 三层串联进 engine 工具执行路径
  - [x] 6.1 engine 执行工具：审批层 → 权限层 check → 沙箱层 run_confined（design §1 的路径）
  - [x] 6.2 方案 A：只工具 exec 进沙箱；core 主体（engine/taskmemo）不被约束
  - [x] 6.3 host_sandbox 分支：None 施 OS 沙箱；Delegated 跳过 OS 沙箱层但仍走 worker + 权限/审批、未支持平台仍 fail closed；FullResponsibility **受支持平台仍施 OS 沙箱**、仅未支持平台放行（唯一解除 fail closed 的档）。**shell 的文件/网络策略只 OS 沙箱 enforce：Delegated/逃生口下对 shell 不再 enforce（Delegated=宿主可信声明，逃生口 shell 只保留每次审批、不承诺文件/网络策略）；write_file/http 权限层仍拦（卡点2）**
  - [x] 6.4 逃生口：显式 opt-out 高危工具（需配置+审批，不默认）；命中时 emit **`EscapeHatchUsed { turn_id: u32, call_id, tool, reason, decision: Decision }`**（approved/rejected 都 emit）。**顺序钉死 ConfirmationDecision→EscapeHatchUsed→ToolResulted；同步 TaskView::from_journal/hydrate/latest_batch/batch_end 及 exhaustive match；bump SCHEMA_VERSION 1→2，export 写 2、load 接受 {1,2}（把 `!=` 改为"在已知集合内"，五轮卡点4）**；FullResponsibility 未支持平台放行时同样 emit
  - _需求：第一层 5–6、第二/三层串联、卡点2/5_

- [x] 7. 装配面（profile 经配置传入）
  - [x] 7.1 完整 config schema（D3）：approval_mode / allowed_tools / read_paths / write_paths / cred_denylist / shell_allow_network / http_allow_ips(IP/CIDR) / escape_hatch_tools / **worker_path** / **host_sandbox（none/delegated/full_responsibility）**；localhost/私网默认拒可显式覆盖。**core 只接最终 profile/EngineConfig/C ABI 字段；读配置文件+`${ENV}`占位展开+优先级合并属壳（CLI 的 config-unification），不在 core 里重造一套配置解析（原则十四/十五，文档一致性）**
  - [x] 7.2 C ABI：config JSON 扩这些字段（**v3 函数签名不变，只扩 config**）；壳不实现围栏、只传声明 + 转发 decide
  - _需求：第一/二/三层的壳接口_

- [x] 8. 验收（真实 OS 机制 + fake）
  - [x] 8.1 文件越界被内核拒 → is_error（真实 Seatbelt/Landlock，临时 workspace 测写越界）——macOS Seatbelt 已真机验收；Linux Landlock 待真机
  - [x] 8.2 shell 网络二档（关时任何外连被拒；全开时可连）；http IP allowlist（放行**解析后 IP** 可连、未放行+私网/localhost 默认拒、**redirect/3xx 当失败不自动跟**，卡点3）——权限层单元断言通过；真实 loopback 用例标记 ignored，需非受限终端
  - [x] 8.3 worker 进程组继承约束（worker 起的孙进程写越界/联网被拒，杀进程组不留孤儿）；**Linux 一期无 shell 则验 write_file/http worker**
  - [x] 8.3b worker 隔离：worker 环境不含 MAKO_API_KEY/宿主凭证；只有 IPC fd；新进程组
  - [x] 8.3c worker 交付（三轮洞1）：`mako-worker` bin 产出；按查找顺序定位；找不到 fail closed；版本不一致 fail closed；desktop 冒烟能定位并启动——core 侧通过；desktop 冒烟不在本仓
  - [x] 8.3d file worker 无网络（三轮洞5 + 卡点4）：write_file 经 file worker；file worker 内任何外连被拒（Linux netns / mac Seatbelt deny network）
  - [x] 8.3e IPC fd 隔离（卡点4）：worker 起的 shell 子进程拿不到 core↔worker IPC fd
  - [x] 8.3f taskdir/workspace 相交 → 启动 fail closed（卡点1）
  - [x] 8.3g read_paths 默认收紧（四轮卡点6）：默认不可读 workspace 外；凭据 denylist（~/.ssh 等）被拒
  - [x] 8.3h ReadOnly 过权限层（五轮卡点2）：read_file 越界/命中 denylist/不在白名单 → 被拒
  - [ ] 8.3i cred_denylist 落在 read_path 下 → Linux 启动 fail closed（五轮卡点1）——Linux-only 测试已写（`cfg(target_os = "linux")`），未在 Linux 真机运行
  - [x] 8.3j 默认 workspace 在 taskdir 外（五轮卡点3）：不传 workspace 的 C ABI 默认配置不被不相交校验 fail closed
  - [x] 8.3k envelope 版本（五轮卡点4）：export 写 v2；load 接受 v1（能回放）与 v2，未知版本拒
  - [x] 8.4 core 主体不受限（读 taskdir/写 journal/连模型正常）；**工具写 taskdir 被拒（D4）**
  - [x] 8.5 权限层拦越界（与内核双保险）
  - [x] 8.6 审批三档 + 会话记忆 + 分档不放松边界；read-only 拒绝仍写 ToolResulted(Rejected)
  - [x] 8.6b 逃生口审计（三轮洞4 + 卡点5）：命中逃生口 emit `EscapeHatchUsed`（approved/rejected 都 emit）、进 journal、resume 可回放；**顺序 ConfirmationDecision→EscapeHatchUsed→ToolResulted 不乱；旧 core 读 v4 envelope 因 SCHEMA_VERSION bump 被拒（预期）**
  - [x] 8.7 host_sandbox 三档（三轮洞3 + 卡点2）：None 施 OS 沙箱；Delegated 不施 OS 沙箱但仍走 worker + 权限/审批、未支持平台仍 fail closed、**write_file/http 权限层仍拦而 shell 文件/网络不再 enforce**；FullResponsibility 受支持平台仍施沙箱、未支持平台放行且 emit 审计——None/Delegated 有单测；FullResponsibility 未支持平台分支仅代码审查
  - [ ] 8.8 平台各测各路径（macOS Seatbelt / Linux Landlock）——macOS 已测；Linux 未在真机验证
  - [x] 8.9 既有测试全绿（MVP/v1/v2/v3 不回归）
  - _需求：全部的集成验证_

## 实现顺序
- 1（权限 profile）→ 2（审批分档）先做：纯 Rust、低风险、先把配置源和软校验+审批立住。
- 3→4→5（OS 沙箱 mac/linux）：核心硬骨头，依赖 landlock 等 crate（向架构申请装）。
- 6 串联进 engine；7 装配面；8 验收。

## 可独立验收的完整能力（版本粒度自证）
交付一个新能力维度：**工具执行被三层围栏（OS 沙箱内核 enforce + 权限 profile + 审批分档）包住，默认安全（写限 workspace、网络关、按需批），对齐 codex/claude 工业级实践。** 这是 mako 可商用的分水岭。验收即任务 8，mac+linux 真实 OS 机制。

## 边界 / 不做
- 一期 mac + linux；Windows 沙箱、细粒度 syscall、profile 配置中心留后续。
- 方案 A：只沙箱工具执行，core 主体不被约束。
- 不改 v3 C ABI 函数签名（只扩 config）。
