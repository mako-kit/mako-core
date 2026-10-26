# mako-core 结构调整 — 需求（requirements）

> 范围：core 的一次结构调整，两件事——(1) 工具实现从内核旁搬进独立的 `tools/` 目录并按平台分层；(2) Message 升级为多模态结构。
> 为什么现在做：这两处是架构问题，趁 MVP、代码未铺开时一次做对，避免后期返工。不夹带其它功能。
> 上位依据：`../../../../docs/arch/mako-core架构决策-v1.md`（§1 内核边界、§3 能力接入）。
> 前置：MVP 已验收通过（TaskMemo 三件 + 真实模型闭环）。

## 目标

1. 内核（engine + taskmemo）只认 `Tool` trait，不认任何具体工具实现——边界回到架构 §1。
2. 工具实现按"跨平台 / 平台专属"分目录，编译期按平台裁剪，工具代码本身零条件编译。
3. Message 从纯文本升级为多模态结构（文本 + 图片），早期一次做对；模型端对接 OpenAI 兼容的图片输入格式。

## 明确不做

不新增工具、不接 MCP/Skills、不做文生图/网页/动态渲染（后续单独）、不拆独立 crate（工具留在 core 仓内一个目录）。

---

## 需求 1：工具目录化与平台分层

**用户故事**：作为架构，我要求具体工具实现离开内核、按平台分目录，使内核保持设备无关、平台差异收敛在工具层。

验收标准：
1. 内核模块（engine、taskmemo）SHALL 不引用任何具体工具实现，只依赖 `Tool` trait 与 `ToolRegistry`。
2. 工具实现 SHALL 位于 `mako-core/src/tools/` 下：`mod.rs`（Tool trait + ToolRegistry）、`common/`（跨平台）、`macos/` `windows/` `linux/`（平台专属）。
3. 跨平台工具（读文件、写文件、http_request）SHALL 位于 `common/`。
4. 平台专属工具（shell 等）SHALL 位于对应平台目录。
5. 条件编译 SHALL 只允许出现在 `tools/mod.rs`（负责平台模块挂载 + 平台工具注册）；**其它所有工具实现文件内 SHALL NOT 出现 `#[cfg]`**。
6. 宿主组装默认工具集的入口（`default_registry`）SHALL 返回 common 工具 + 当前平台工具。MVP 只注册 macOS 的 shell；Windows/Linux **仅占位、不注册 shell**（等做到该平台再加），不得在未实现平台 register 导致编译失败。
7. 调整后 `cargo build` 在 macOS SHALL 只编入 common + macos 工具，且全部既有测试仍通过。
8. 工具文件粒度 SHALL 为"一独立命令一文件 / 一命令族一文件"：`common/read_file.rs`、`common/write_file.rs`、`common/http.rs`（http 族）。

## 需求 2：多模态输入入口与存储（端到端，非仅结构）

**用户故事**：作为用户，我要能在提交任务时带图片，让 agent 看图干活，且图片在崩溃恢复/跨端交接后不丢。

> 背景：仅把 `Message.content` 改成块序列不够——图片必须有从宿主进入 run、落 journal、恢复还原的完整通路（review P0）。

> 统一术语：图片用单一 `ImageSource`（`Url` / `Inline{mime,base64}` / `Blob{mime,detail}`），不再有 StoredImage/ImageData（见 design §2）。

验收标准：
1. Message 的 content SHALL 从纯 `String` 升级为内容块序列 `Vec<ContentBlock>`，每块为文本或图片（可扩展）。纯文本 = 单个文本块。
2. SHALL 提供带图片的用户输入入口 `TaskInput { goal, images: Vec<ImageSource> }` + `submit_input`；保留 `submit(String)` 作纯文本便捷入口。**宿主输入的 images SHALL 只允许 `Url | Inline`**——`Blob` 是 Engine 归一化后的内部/journal 表示，不接受宿主直接传入（避免引用新 taskdir 不存在的 key）。
3. `RunStarted` 事件 SHALL 携带用户图片 `images: Vec<ImageSource>`；对旧 journal SHALL 用 `#[serde(default)]` 兼容。
4. `submit_input` SHALL 在 append `RunStarted` 前归一化：`Inline` → 写入 DetailBook（content-addressed，`DetailKind::Image`）变为 `Blob`，`Url` 原样。**journal 里的图片 SHALL 只含 `Url | Blob`，永不含 `Inline`（base64 不落 TaskLine）。**
5. `DetailKind` SHALL 新增 `Image`；`Blob{mime, detail}` SHALL 随带 MIME，以便恢复后重建 `data:{mime};base64,...`；`Blob.detail.kind` SHALL 为 `Image`。
6. `hydrate()` SHALL 从 journal 还原用户图片；`submit_input → kill/resume → export/load` 的多模态往返 SHALL 不丢图。
7. 图片 SHALL 只允许出现在 `user` 消息；`system`/`assistant`/`tool` 带图片 SHALL 返回清晰错误。
8. 加载 journal 时：WHEN `RunStarted.images` 含 `Inline`（违反不变量）或含当前 DetailBook 不存在的 `Blob` THEN SHALL 明确报错，不静默发空图。

## 需求 3：多模态序列化与模型能力

**用户故事**：作为开发者，我要内核把带图消息按 OpenAI 格式发出，且对不支持图片的模型明确报错、不静默丢图。

验收标准：
1. `OpenAiClient` SHALL 把多模态 Message 序列化为 OpenAI 兼容 content 数组（`[{type:text},{type:image_url}]`）；单文本块可序列化为字符串 content（兼容老模型）。
2. **`ImageSource::Blob` 的解引用 SHALL 由 Engine 在调用 `chat()` 前完成**（从 DetailBook 取出转 data URL，`Url` 原样）；`ModelClient`/`OpenAiClient` SHALL NOT 持有 DetailBook 或 taskdir。
3. 不变量：传给 `ModelClient` 的 Message SHALL NOT 残留 `Blob`/未解析 `DetailRef`；违反 SHALL 返回明确错误。
4. `ModelClient::supports_images()` SHALL 默认 `false`；`OpenAiClient` 经显式配置开启。WHEN 向不支持图片的模型发图 THEN SHALL 返回专门错误变体（如 `UnsupportedImages`），不降级、不静默丢图。
5. 升级 SHALL 不破坏既有纯文本闭环与全部既有测试。

---

## 边界债（本次标注，是否现在处理由架构定；延期不得默认合理）

- `src/bin/mako.rs` 是**临时验收宿主，不是产品 CLI**；产品 CLI 后续在 `mako-cli` 独立实现。任务 1 的"更新调用"针对的是验收宿主，不把它当产品壳扩展。
- `EngineConfig` 携带 `workspace_root`/`tool_timeout`/`max_output_bytes` 并创建 workspace，属宿主/工具配置向内核渗透。工具目录化后 SHALL 把 `ToolConfig` 组装决策向宿主靠拢；Engine 不应同时管具体工具配置与 workspace 生命周期。本次是否重构由架构定，延期则明确记为边界债。

## 验收测试清单

- [ ] 内核不依赖具体工具：`engine`/`taskmemo` 不 import `tools::common::*`/`tools::macos::*` 具体实现 —— 由 CI `rg` 检查 + review 门禁保证（非 Rust 断言、非临时脚本）。
- [ ] 平台工具集：macOS `default_registry()` 含且仅含 read_file/write_file/http_request/shell（工具名断言）。
- [ ] 既有 54 测试全绿（不回归）。
- [ ] 多模态序列化：text+image_url 消息序列化 JSON 符合 OpenAI 格式；Base64 data URL 与远程 URL 两路都覆盖。
- [ ] 纯文本不回归：既有纯文本构造与闭环不变。
- [ ] 图片入 DetailBook + journal 只存引用；`DetailKind::Image` + MIME 随引用保存。
- [ ] 端到端：带图 `submit_input → kill/resume → export/load` 后不丢图。
- [ ] 能力错误：向不支持图片的模型发图返回 `UnsupportedImages`，纯文本模型与 fake 不受影响。
- [ ] DetailRef 解析归属：传入 `ModelClient` 的 Message 无未解析 DetailRef。
