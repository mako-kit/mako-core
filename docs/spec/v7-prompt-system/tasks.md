# mako-core v7 提示词体系 — 任务（tasks）

> 对应 requirements / design。按依赖顺序。
> 实现状态：全部完成（2026-10-30），测试覆盖默认 / 覆盖 / 追加 / 禁用四条路径。

- [x] 1. `src/prompt/mod.rs`
  - [x] 1.1 五个 section 分开定义（身份 / 工具 / 安全 / 风格 / 推进）
  - [x] 1.2 `default_system_prompt()` 按序 join
  - [x] 1.3 `compose(base, append)`：空 base → 默认；非空 → 覆盖；追加按序
  - [x] 1.4 单测：五段存在、覆盖、追加顺序
  - _需求：1.1、1.2、2.1、2.2_

- [x] 2. EngineConfig + hydrate
  - [x] 2.1 `EngineConfig` 加 `system_prompt_append` / `disable_system_prompt`
  - [x] 2.2 `new()` 不再硬编码默认句（留空，由 prompt 模块兜底）
  - [x] 2.3 hydrate 走 `compose`；disable 时不 push system message
  - [x] 2.4 单测：空→默认、非空→覆盖、append、disable
  - _需求：1.3、3.1、3.3_

- [x] 3. 装配面
  - [x] 3.1 C ABI config 扩 `system_prompt_append` / `disable_system_prompt`，签名不变
  - [x] 3.2 CLI 加 `--system-prompt` / `--append-system-prompt` / `--no-system-prompt`
  - [x] 3.3 grep 确认 engine/CLI 无独立默认提示词
  - _需求：2.3、3.2_

- [x] 4. 验收
  - [x] 4.1 既有测试全绿（多轮 / C ABI 不回归）
  - [x] 4.2 默认 / 覆盖 / 追加 / 禁用四条路径有断言
  - _需求：全部_
