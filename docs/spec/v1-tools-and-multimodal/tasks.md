# mako-core 结构调整 — 任务（tasks）

> 对应 requirements / design。两块：工具目录化、Message 多模态化。先搬工具（纯重构、风险低），再升级 Message。
> 验收门槛：既有 54 个测试全程不回归。

- [ ] 1. 工具目录化（纯重构，不改逻辑）
  - [ ] 1.1 `src/tool/` 更名为 `src/tools/`；`tool/mod.rs` 的 trait/registry/output/error/config 迁入 `tools/mod.rs`
  - [ ] 1.2 建 `tools/common/`：按"一命令/一族一文件"迁入——`read_file.rs`、`write_file.rs`（各独立命令各一文件）、`http.rs`（http 族一文件）
  - [ ] 1.3 建 `tools/macos/`：把 shell 迁入 `macos/shell.rs`；建 `windows/`、`linux/` 占位目录
  - [ ] 1.4 `tools/mod.rs` 一处 cfg 挂载平台模块；实现 `default_registry()`（替代 builtin_registry）
  - [ ] 1.5 检查各实现文件内无 `#[cfg]`（平台分叉只在 mod.rs）
  - [ ] 1.6 更新 `lib.rs` re-export 路径；更新 engine/CLI 对 registry 入口的调用
  - [ ] 1.7 `cargo build` + 全部既有测试通过（不回归）
  - _需求：1.1–1.7_

- [ ] 2. Message 多模态结构
  - [ ] 2.1 定义 `ContentBlock`（Text/Image）、`ImageSource`（Url/Base64）、`ImageData`（Inline/Detail）
  - [ ] 2.2 Message.content 改为 `Vec<ContentBlock>`；加便捷构造 `user_text` / `user_with_image` 等
  - [ ] 2.3 迁移 engine/taskmemo 里构造 Message 的地方到便捷构造；纯文本路径保持简洁
  - _需求：2.1–2.3、2.7_

- [ ] 3. OpenAiClient 多模态序列化
  - [ ] 3.1 单 Text 块 → 序列化为字符串 content（兼容老模型）
  - [ ] 3.2 含 Image → 序列化为 OpenAI content 数组（text + image_url）
  - [ ] 3.3 `ImageData::Detail` 发送前从 DetailBook 取出转 base64 data URL
  - [ ] 3.4 模型能力标注：不支持图片时发图返回明确 ModelError（需求 2.6）
  - _需求：2.4–2.6_

- [ ] 4. 验收测试
  - [ ] 4.1 内核不依赖具体工具：engine/taskmemo 在无平台工具目录时仍编译
  - [ ] 4.2 平台裁剪：macOS 构建只含 common + macos；grep 确认实现文件无 `#[cfg]`
  - [ ] 4.3 既有 54 测试全绿（不回归）
  - [ ] 4.4 多模态序列化：text+image_url 消息序列化出的 JSON 符合 OpenAI 格式
  - [ ] 4.5 纯文本不回归；大图入 DetailBook、journal 只存引用
  - _需求：全部_

## 顺序与里程碑

1. 任务 1 完成 = 工具归位、内核边界正、测试不回归（纯重构，先做、最稳）。
2. 任务 2–3 完成 = Message 多模态就位，可接 vision 模型。
3. 任务 4 = 验收。

完成后进 CLI spec（`mako-cli/docs/spec/mvp/`）。CLI 依赖本 spec 调整后的 core。

## 备注

- 工具不拆独立 crate，留在 core 仓的 `src/tools/` 一个目录内（common + 平台）。
- 多模态是结构层一次做对，不夹带文生图/网页/动态渲染（后续单独 spec）。
- 当前模型 `deepseek-v4-pro` 不一定吃图；core 结构先支持，用哪个 vision 模型是运行时配置，不阻塞本 spec。
