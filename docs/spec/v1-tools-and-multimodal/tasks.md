# mako-core v1 结构调整 — 任务（tasks）

> 对应 requirements / design。已吸收 code review 的 P0（多模态端到端）+ P1（工具目录矛盾）。
> 一个事务：工具目录化 + 多模态，全做。实现顺序：先纯重构（任务 1，可先开工），再多模态（任务 2–4，依赖 P0 设计，已在 spec 补全）。
> 验收门槛：既有 54 测试不回归。

- [x] 1. 工具目录化（纯重构，风险低，可先开工）
  - [x] 1.1 `src/tool/` 更名 `src/tools/`；trait/registry/output/error/config 迁入 `tools/mod.rs`（消除 tool/tools 重复）
  - [x] 1.2 `tools/common/`：`read_file.rs`、`write_file.rs`（各独立命令一文件）、`http.rs`（http 族一文件）
  - [x] 1.3 `tools/macos/shell.rs`；`windows/`、`linux/` 仅建占位目录（放 `.gitkeep` 使其进 Git），不挂载、不注册
  - [x] 1.4 `tools/mod.rs` 实现 `default_registry()`：注册 common + macOS shell；**条件编译只在本文件**
  - [x] 1.5 工具实现文件内零 `#[cfg]`（`#[cfg(test)]` 与测试内 cfg **豁免**此规则）；条件编译只在 `tools/mod.rs`
  - [x] 1.6 迁移面全量更新：`lib.rs` **删除平台专属 ShellTool 的 re-export**（避免非 macOS 需 cfg 或编译失败）；更新验收宿主 `src/bin/mako.rs` 的 registry 调用；更新 `tests/` 中对 `builtin_registry`→`default_registry` 的调用与 `TaskEvent::RunStarted` 字面量；`tests/cli_crash_recovery.rs` 的 shell gate 从 `#[cfg(unix)]` 改 `#[cfg(target_os = "macos")]`
  - [x] 1.7 `cargo build`（macOS 只编 common+macos）+ 既有 54 测试不回归
  - _需求：1.1–1.8_

- [x] 2. 多模态输入入口与存储（review P0，最大缺口）
  - [x] 2.1 `DetailKind` 增 `Image`；定义 `ImageSource`（Url / Inline{mime,base64} / Blob{mime,detail}）、`TaskInput { goal, images: Vec<ImageSource> }`（一个类型贯穿，不造 UserImage/StoredImage）
  - [x] 2.2 `Engine::submit_input(TaskInput)`：goal 非空；**宿主 images 只接受 Url|Inline（传 Blob 报错）**；归一化 Inline→put DetailBook(Image)→Blob、Url 原样；保留 `submit(String)`
  - [x] 2.3 `RunStarted` 增 `images: Vec<ImageSource>`，`#[serde(default)]` 兼容旧 journal；**不变量：journal 图片只含 Url|Blob，base64 永不落 TaskLine**
  - [x] 2.4 `hydrate()` 从 RunStarted 还原用户图片；加载时 images 含 Inline 或不存在的 Blob → 明确报错，不静默发空图
  - [x] 2.5 **export/load 带图闭环（P0-1）**：`export_taskmemo`/`collect_journal_refs` 同时收 `RunStarted.images` 的 `Blob.detail`（按 key 去重）；load 校验 RunStarted 的 Blob 存在且 `kind==Image`、拒绝 Inline；`validate_manifest` 覆盖 RunStarted refs
  - [x] 2.6 `ImageSource::validate()`（P0-2）：Url 只 http(s)、拒 data:/空；Inline 裸 base64、mime 非空无 `;base64`；Blob.kind==Image。入口 submit_input + 序列化前调用
  - [x] 2.7 校验落点：图片合法性在 `resume()` 后以 `Event::Error` 报出；`load_taskmemo` 只做结构校验。错误变体按 design §2.6 定义
  - [x] 2.8 端到端测试：带图 `submit_input → kill/resume → export/load` 不丢图；`RunStarted` JSON 不含 base64/Inline；golden JSON 锁 `ImageSource` serde 外形
  - _需求：2.1–2.7_

- [x] 3. Message 多模态结构（含 B2 类型归属落地）
  - [x] 3.0 类型归属（B2）：`ToolCall` 从 `model` 迁到 `taskmemo`；`ImageSource`/`ContentBlock` 放 `taskmemo`；`Message` 留 `model`。确保依赖 `engine → model → taskmemo` 单向（断掉现状 `taskmemo → model::ToolCall`）
  - [x] 3.1 `ContentBlock`(Text/Image(ImageSource))；Message.content 改 `Vec<ContentBlock>`
  - [x] 3.2 便捷构造 `user_text` / `user_with_content`
  - [x] 3.3 迁移既有 Message 构造到便捷构造；纯文本路径保持简洁、不回归
  - [x] 3.4 图片只允许 user 消息；其它 role 带图返回明确错误
  - _需求：2.1、3.5_

- [x] 4. 序列化 + Engine 侧解引用 + 能力协商
  - [x] 4.1 OpenAiClient：单 Text→字符串 content；含图→content 数组（text + image_url）
  - [x] 4.2 **Engine 在调 chat() 前把 `ImageSource::Blob` 解引用为 data URL**（Url 原样）；ModelClient 不持有 DetailBook
  - [x] 4.3 不变量：传入 ModelClient 的 Message 无未解析 DetailRef，违反返回明确错误
  - [x] 4.4 `supports_images()` 默认 false；`OpenAiClient` 配置开启；发图给不支持模型返回 `UnsupportedImages`
  - _需求：3.1–3.4_

- [x] 5. 验收（去掉脆弱门槛，用稳定断言；5.1 的 CI rg 门禁未配置）
  - [ ] 5.1 内核边界：`engine`/`taskmemo` 不 import `tools::common::*`/`tools::macos::*` 具体实现 —— 由 **CI `rg` 检查 + review 门禁**保证（Rust 测试无法稳定断言"不 import"；不写临时脚本、不拆 crate）——review 门禁已执行；仓库无 CI，`rg` 门禁未自动化
  - [x] 5.2 平台工具集：macOS `default_registry()` 含且仅含 read_file/write_file/http_request/shell（工具名断言）
  - [x] 5.3 既有 54 测试全绿（不回归）
  - [x] 5.4 多模态序列化：text+image_url JSON 符合 OpenAI 格式；base64 与远程 URL 两路覆盖
  - [x] 5.5 纯文本不回归；图片入 DetailBook + journal 只存引用 + MIME 随引用保存；`Blob.detail.kind == Image`
  - [x] 5.6 端到端：带图 submit_input→kill/resume→export/load 不丢图；`RunStarted` JSON 不出现 base64/Inline
  - [x] 5.7 能力错误：发图给不支持模型返回 UnsupportedImages，fake/纯文本不受影响
  - [x] 5.8 健壮性：宿主传 Blob 被拒；加载含 Inline/不存在 Blob 的 journal 报错；Inline 不拼出双重 data URL
  - _需求：全部_

## 实现顺序与开工判断

- 任务 1：**可先开工**（P1 矛盾已在 spec 修正）。纯重构、最稳，完成即提交固化。
- 任务 2–4：按 P0 补全后的 spec 做（图片入口 → Message 结构 → 序列化/解引用）。
- 任务 5：验收。整个作为一个事务交付。

## 架构已定的若干点（回应 review 第二轮）

- 图片类型：**一个 `ImageSource` 贯穿**（Url/Inline/Blob），不造 UserImage/StoredImage。阶段靠变体约束：**宿主输入只 Url|Inline、journal 只 Url|Blob、模型视图只 Url**。
- requirements 术语已与 design 对齐（StoredImage/ImageData → ImageSource::Blob）。
- 加载健壮性：journal 含 Inline 或不存在的 Blob → 报错不静默。
- `submit_input` 要求 goal 非空；宿主传 Blob 被拒。
- `OpenAiClient` 开图能力 API 名：`with_image_support(bool)`。
- `TaskView` 本次**不暴露**用户图片（只做执行态摘要；图片引用在 journal，宿主需要再加）。
- win/linux 占位目录放 `.gitkeep` 进 Git。

## 边界债（见 design §4）

- `src/bin/mako.rs` 为临时验收宿主，本 v1 不扩展成产品 CLI。
- `EngineConfig` 的工具/workspace 配置渗透：**本次接受延期**，工具目录化后单独清理，明确记录为边界债、不默认合理。

## 备注

- 工具不拆独立 crate，留 core 仓 `src/tools/`。
- 一个事务，不拆 v1.1/v2——多模态缺的是 spec 完整性（已补），不是架构难调。
- 当前模型 `deepseek-v4-pro` 不一定吃图；结构先支持，vision 模型是运行时配置，不阻塞本 spec。
