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

## 需求 2：Message 多模态化

**用户故事**：作为开发者，我要让模型消息能携带图片，使 agent 具备图片识别能力，且结构为后续多模态产出留好位置。

验收标准：
1. Message 的 content SHALL 从纯 `String` 升级为内容块序列，每块为文本或图片（可扩展其它模态）。
2. 图片块 SHALL 支持 OpenAI 兼容的 `image_url`（含 base64 data URL 与远程 URL 两种）。
3. 纯文本消息 SHALL 保持简洁构造方式（不因多模态而让纯文本用例变繁琐）。
4. `OpenAiClient` SHALL 把多模态 Message 序列化为 OpenAI 兼容 chat/completions 的 content 数组格式。
5. 大图片原文 SHALL 可进 DetailBook（content-addressed），Message/journal 侧按引用处理，避免原文灌入 TaskLine。
6. WHEN 配置的模型不支持图片 THEN 发送图片 SHALL 产生清晰的错误或降级，不静默失败。
7. 结构升级 SHALL 不破坏既有纯文本闭环与全部既有测试。

---

## 验收测试清单

- [ ] 内核不依赖具体工具：删除/替换某平台工具目录后，engine/taskmemo 仍编译。
- [ ] 平台裁剪：macOS 构建只含 common + macos；工具实现文件内无 `#[cfg]`。
- [ ] 既有测试全绿（54 个不回归）。
- [ ] 多模态序列化：构造一条 text + image_url 消息，序列化出的 JSON 符合 OpenAI chat/completions content 数组格式。
- [ ] 纯文本不回归：既有纯文本 Message 构造与闭环不变。
- [ ] 大图入 DetailBook：图片原文按 content-addressed 存储，journal 只存引用。
