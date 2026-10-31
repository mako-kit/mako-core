# mako-core v7 提示词体系 — 设计（design）

> 对应 requirements。读薄，只给骨架。
> 一句话：**默认提示词集中在 `src/prompt/`，由五个 section 分开定义、按序拼接；`EngineConfig` 负责“默认 / 覆盖 / 追加 / 显式禁用”四种组合；hydrate 只 push 一条 system message。壳不再自带默认。**

## 1. 落点

```
src/prompt/mod.rs     # 五个 section + default_system_prompt() + compose()
src/engine.rs         # 只调用 compose，不再硬编码默认句
src/bin/mako.rs       # 可选 --system-prompt / --append-system-prompt
src/cabi/funcs.rs     # config JSON 扩 append/disable 字段，函数签名不变
```

五个 section 分开定义（原则十七）：

```rust
pub const IDENTITY: &str = "...";
pub const TOOL_USE: &str = "...";
pub const SAFETY: &str = "...";
pub const STYLE: &str = "...";
pub const PROGRESS: &str = "...";

pub fn default_system_prompt() -> String; // 五段按序 "\n\n" join
pub fn compose(base: &str, append: &[String]) -> String;
```

- `SAFETY` 用抽象措辞（stay inside the workspace / don't exfiltrate credentials），不点名 taskdir、`.ssh` 等真实路径；硬边界仍由 v4 profile 管。
- `compose`：`base.trim().is_empty()` → 用默认模板；否则用 `base`；再按序追加非空 `append` section。

## 2. EngineConfig 语义（行为变更，钉死）

保留 `system_prompt: String` 字段（不破坏 Rust 既有调用），新增：

```rust
pub system_prompt_append: Vec<String>,
pub disable_system_prompt: bool,
```

hydrate 规则：

| 配置 | 结果 |
|---|---|
| `disable_system_prompt = true` | 不 push system message（显式“无提示词”逃生口） |
| `system_prompt` 空/未配置 | 用 `default_system_prompt()` |
| `system_prompt` 非空 | 覆盖默认 |
| `system_prompt_append` 非空 | 在 base 后按序追加 |

组合顺序：默认 section → 壳覆盖（替换默认）→ 追加 section（场景 / v5 Skill）。最终仍是一条 system message，注入路径不变。

## 3. C ABI / CLI

- C ABI：`mako_engine_create` 的 config JSON 新增可选 `system_prompt_append: [string]`、`disable_system_prompt: bool`；既有 `system_prompt` 字段语义不变（非空覆盖）。函数签名、错误码不变。
- CLI：新增 `--system-prompt <text>`、`--append-system-prompt <text>`（可重复）、`--no-system-prompt`；映射到同一 EngineConfig 字段。

## 4. 验证（轻）

- `prompt` 单测：默认含五个 section 标志；override 不出现默认身份句；append 顺序稳定。
- engine 单测：空配置 → system message 为默认；非空 → 覆盖；append → 默认 + 追加；disable → 无 system message。
- grep 门禁：`engine.rs` / `bin/mako.rs` 不再出现独立默认提示词常量。
- 既有测试不回归（多轮 hydrate 仍按 system 后接历史）。

## 5. 不做

- 不做 110+ 动态 section、A/B、per-turn 重算。
- 不引入新的上下文注入通道；仍走 system message。
- v5 Skill 只填 `system_prompt_append` 槽，v7 不解析 Skill。
