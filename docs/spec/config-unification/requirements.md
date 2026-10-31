# 配置统一（全系壳一份配置文件）— 需求 + 设计（薄 spec）

> 跨壳约定，不是 core 版本（core 不改）。放 core 仓作三壳单一依据。
> 上位依据：`../../../../docs/arch/review原则.md` 第十四条（配置统一）、第十条（安全密钥）。
> 范围：agent / CLI / desktop 三壳读同一份配置文件 + 环境变量占位。目标——用户配一份文件就能 chat。

## 为什么

现状分叉：CLI 走命令行参数、desktop 走 `MAKO_*` 环境变量，都没有配置文件；且 workspace 一个概念多个名（CLI `workspace` / desktop `WORKSPACE_ROOT` / core `workspace_root`）。用户要"一份配置 + 环境变量就能用"，需补统一配置文件。

## 约定（三壳一致实现，这是单一事实源）

### 1. 文件
- 路径：`~/.mako/mako.config.json`（mac/linux 同路径；跨平台时各取等价用户配置目录，字段/格式不变）。
- 格式：JSON（mako 全程 JSON，不引 YAML）。
- 文件不存在不是错误：按"内置默认 + 环境变量"继续。

### 2. Schema（字段）
```jsonc
{
  "base_url": "https://your-endpoint/v1",   // 模型端点，到 /v1
  "model": "your-model",                      // 模型名
  "api_key": "${MAKO_API_KEY}",               // 敏感：用 ${ENV} 占位，不落明文
  "taskdir": "~/.mako/task",                  // 可选；本地落点
  "workspace": "/path/to/workspace"           // 可选；统一叫 workspace（不叫 workspace_root）
}
```
- 所有字段可选；缺失走内置默认。
- `api_key` **只接受 `${ENV_VAR}` 占位或留空**；SHALL NOT 接受明文密钥写入（若检测到疑似明文密钥，壳可警告，但至少不鼓励）。

### 3. `${ENV}` 占位解析
- 任意字段值形如 `${VAR_NAME}` → 解析时从环境变量 `VAR_NAME` 取值替换。
- `api_key` 典型写 `${MAKO_API_KEY}`；解析后仍缺 → 按"缺 key"报错（CLI/desktop 既有行为）。
- 占位是"配置文件引用 env"，不是独立优先级层。

### 4. 优先级（高 → 低）
1. 命令行参数（仅 CLI 有此层；desktop 无）
2. 配置文件（`${ENV}` 占位展开后的值）
3. 内置默认（base_url `https://api.openai.com/v1`、model `gpt-4o-mini`、taskdir/workspace 各壳既有默认）

### 5. 命名统一（对齐原则第一条 + 第十四条）
- 模型契约字段三壳同名：`base_url` / `model` / `api_key`。
- workspace 概念**全系一个名 `workspace`**：壳的配置字段、env 名、对外文档一律 `workspace`，不再 `workspace_root`/`WORKSPACE_ROOT`。（core 内部 `EngineConfig.workspace_root` 属 core 实现细节，可不动；但壳暴露给用户的名统一 `workspace`。）
- env 名建议统一：`MAKO_BASE_URL` / `MAKO_MODEL` / `MAKO_API_KEY` / `MAKO_TASKDIR` / `MAKO_WORKSPACE`（desktop 的 `MAKO_WORKSPACE_ROOT` → `MAKO_WORKSPACE`）。

### 6. 解析落点
- 读文件 + 占位展开 + 优先级合并，全在**壳**（CLI config.rs / desktop config.js）。
- core 的 `EngineConfig` / `OpenAiClient` 只接最终值，**不改 core**。

## 不做
- 不做配置热重载、多 profile、配置加密。MVP 就一份文件 + env 占位。
- 不改 core（解析在壳）。

## 验收（各壳自测）
- [ ] 无配置文件：按默认 + env 跑通（现状不回归）。
- [ ] 有配置文件：读 `~/.mako/mako.config.json`，字段生效。
- [ ] `${MAKO_API_KEY}` 占位：从 env 取 key，文件无明文；缺 env 则报缺 key。
- [ ] 优先级：CLI 命令行参数覆盖配置文件覆盖默认。
- [ ] workspace 命名：壳暴露面统一 `workspace`（无 `workspace_root` 残留）。
- [ ] 安全：api_key 不出现在配置文件明文、不进日志/渲染进程。

## 落地分工
- **CLI**：config.rs 加"读配置文件 + 占位 + 并入现有参数>env>默认"；`--workspace` 名不变（已是 workspace）。
- **desktop**：config.js 加"读配置文件 + 占位"；`MAKO_WORKSPACE_ROOT` → `MAKO_WORKSPACE`，字段 `workspace_root` → `workspace`（对 core 传参时再映射到 core 的 workspace_root，属壳内部）。
- **core**：不改。
- 方向：**desktop 为对齐源**（desktop 先落定格式/命名，CLI 对齐 desktop）。
