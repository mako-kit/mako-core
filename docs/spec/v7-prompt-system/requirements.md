# mako-core v7 提示词体系 — 需求（requirements）

> 范围：把 mako 的系统提示词从"一句硬编码占位"升级为"分层、可组合、集中在 core 的提示词体系"。
> 上位依据：`../../../../docs/arch/mako-core架构决策-v1.md`、`../../../../docs/arch/review原则.md`（§二边界、§十五应用层经 api）。
> 前置：MVP–v3；与 v4 安全（提示词含安全自律，与沙箱双层）、v5 Skills（Skill 注入指令走这套）相关。
> 实现：core 的 code agent。

## 为什么是一个版本 + 为什么在 core

- **现状单薄**：core 只有一句硬编码 `"You are a helpful agent..."`（engine.rs），CLI 另有一句（config.rs），散落、占位级，配不上工业级 agent。
- **提示词是 agent 的"行为内核"**：和 ReAct 循环、工具契约同等重要——它定义 agent 的身份、何时用工具、如何确认、输出风格、安全自律、推进准则。
- **必须在 core**：构造喂模型的上下文（hydrate messages / push system message）是 core 职责。提示词散到壳 = 换壳行为就变 = 违反壳零业务逻辑。**默认提示词模板在 core，壳只能覆盖/追加（经 EngineConfig.system_prompt），不能各写各的。**

## 业界参照（吸收，据社区逆向分析改写）

- Claude Code 的系统提示词**不是一句话，是动态组装的多个 section**（角色/身份、工具使用规范、输出格式、行为准则等），分静态可缓存前缀 + 会话后缀。
- subagent 提示词更短：role + strengths + guidelines + output format。
- **吸收结论**：mako 提示词应是**分层、可组合、按场景拼**的体系，不是一个大字符串；默认一套扎实的，场景/壳/Skill 可覆盖或追加。

## 提示词体系结构（分层 section）

一套默认系统提示词 SHALL 由以下 section 组成（集中在 core 一处定义、可单独维护）：

1. **身份 / 角色**：mako 是什么 agent、在什么环境（task workspace）工作、与用户的关系。
2. **工具使用规范**：何时用工具 vs 直接回答；先动作少铺垫；一次调用的粒度；读优先于盲改；工具失败如何处理。
3. **确认 / 安全自律**：危险动作（写/shell/联网）前的自觉——与 v4 的审批/沙箱**双层**（提示词层让模型自律，内核层硬兜底）。不外传凭证、不碰 workspace 外、不做破坏性操作除非明确要求。
   - **措辞与 v4 实际边界同向、不写死具体路径（洞2）**：提示词的安全自律是"软引导"，SHALL 与 v4 的硬 enforce（write 限 workspace、read 收紧+cred_denylist、taskdir 不可写）**同方向**，不出现"提示词允许但内核拒"或反之的拧巴。提示词**用抽象措辞**（"stay inside the workspace""don't exfiltrate credentials"），**不点名具体路径**（taskdir/.ssh 等真实路径由 v4 profile 管，提示词不重复硬编码——否则 profile 改了提示词就过期）。
4. **输出 / 风格**：简洁、结论先行、按需 markdown；收敛啰嗦（对 reasoning 模型尤其）；完成时给 concise final answer。
5. **推进 / 任务准则**：围绕当前 goal 推进、不发散；用 TaskMemo 的事实、不臆造；到终态给最终答案。

## 需求

### 需求 1：集中的默认提示词模板
1. SHALL 把默认系统提示词集中在 core 一处（如 `src/prompt/` 模块或资源文件），由上述 section 组成，不再散在 engine.rs/config.rs 各写一句。**五个 section 各自可单独维护、分开定义（洞4，对齐原则十七）**：不堆成一个巨型字符串常量；拼接按序 join。
2. 默认模板 SHALL 扎实（覆盖五个 section），取代现有的一句占位。
3. CLI/desktop 的"一句默认" SHALL 收敛到用 core 的默认（壳不再自带一套独立默认；要定制走覆盖）。

### 需求 2：可组合（覆盖 + 追加）
1. SHALL 支持壳/场景**覆盖**默认（经既有 `EngineConfig.system_prompt`）或**追加**（在默认后拼接场景指令）。
2. **Skill 注入指令（v5）走这套，但 v7 只预留槽、不实现 Skill 本身（洞3）**：Skill 的 instructions 作为"追加 section"拼到默认之后，不新开通道（对齐 v5"Skills 不新增机制"）。**v5 在 v7 之后实施**，故 v7 SHALL 做出"覆盖 + 追加"的通用组合机制（追加任意一段 section 的能力），**Skill 追加是 v5 往这个机制里填的内容**；v7 不依赖 Skill 存在、不实现 Skill 解析，只保证"追加 section"这个能力就位。
3. 组合顺序 SHALL 明确：默认 section → 壳覆盖/场景追加 → Skill 追加。最终拼成一个 system message。

### 需求 3：不破坏既有契约
1. 仍经 engine 的 `EngineConfig.system_prompt` + hydrate 的 system message 路径注入；不新增上下文注入机制。**基于 v4 后的 engine（洞1）**：v7 在 v4 之后实施，hydrate/system_prompt 路径以 v4 改完后的 engine 为准（v4 动了 engine 执行/审批路径），不按 v4 前的 engine.rs 写。
2. 壳给的覆盖/追加经既有配置入口（CLI 参数/配置、C ABI config 的 system_prompt）；**C ABI 签名不变**。
3. **空/未配置 system_prompt 的语义变更（洞5，钉死——这是行为变更）**：v4 前 hydrate 是 `if !system_prompt.trim().is_empty()` 才 push（空=无 system message）。v7 后 **空/未配置 → 用 core 默认模板**（不再是"空=无 prompt"）。若宿主确实想要"完全无 system prompt"，需显式机制（如一个 sentinel 值），而非靠传空串——传空串现在表示"要默认"。实现 SHALL 明确处理这个语义翻转，并保证既有测试（传了非空 system_prompt 的）行为不变。

## 硬约束（review 卡点）
- **提示词体系在 core**：默认模板 + 组合逻辑在 core；壳只覆盖/追加，不自带独立默认。
- **安全自律 ⊥ 内核围栏**：提示词的安全 section 是"让模型自律"，不替代 v4 的沙箱/审批（那是内核硬兜底）。两层都要。
- **不改注入机制**：走既有 system_prompt + hydrate；不新开通道。

## 验收测试清单（轻）
- [ ] 默认模板含五个 section（断言关键内容存在）。
- [ ] 覆盖：壳给 system_prompt → 用壳的，不用默认。
- [ ] 追加：默认 + 场景/Skill 指令按序拼成一个 system message。
- [ ] 收敛散落：engine.rs/config.rs 不再各自硬编码独立默认（grep 确认统一到 core prompt 模块）。
- [ ] 空/未配置 system_prompt → 用 core 默认模板（洞5，行为翻转：不再是"空=无 prompt"）；传了非空 system_prompt 的既有测试行为不变。
- [ ] 追加机制就位：能在默认后追加任意一段 section（v5 的 Skill 追加将填此槽），v7 不依赖 Skill 存在（洞3）。
- [ ] 既有测试不回归；注入路径（system message）语义除"空=默认"外不变。

## 不做
- 不做 Claude 那种 110+ 动态 section 的复杂组装（一期分层模板 + 覆盖/追加即可）。
- 不做提示词 A/B 实验框架、不做 per-turn 动态重算（除 Skill 追加）。
- reasoning 模型的 thinking 处理不在此（归交互式推进/reasoning）。
