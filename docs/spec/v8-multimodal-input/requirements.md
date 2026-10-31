# mako-core v8 多模态图片输入入口 — 需求（薄 spec）

> 范围：把 core v1 已有的多模态能力（ImageSource/ContentBlock/TaskInput.images）**经 C ABI + 壳暴露成图片输入入口**，让 desktop/CLI 能喂图片。
> 上位依据：`../../../../docs/arch/mako-core架构决策-v1.md`。
> 前置：v1（多模态已在 taskmemo/model 落地）、v3（C ABI）。
> 实现：core code agent。

## 为什么薄

core 的多模态**底层能力 v1 已做**：`TaskInput.images`、`ImageSource`、`ContentBlock`、journal 带图、base64 不落 TaskLine、模型视图带图、`OpenAiClient.image_support`。v1 验收时跑过"带图 export/load 闭环"。
**本版本只补"输入入口"**：把图片从宿主喂进来——`submit_input`/`continue_task_input` 已接 `TaskInput`（含 images），Rust 直调（CLI）本就能用；**缺的是 C ABI 侧的图片入口**（v3 A 裁决当时只做文本，图片推迟到这里）。

## 需求

### 需求 1：C ABI 图片输入入口
1. SHALL 提供 C ABI 的带图提交入口：`mako_submit_input` / `mako_continue_task_input`，接受 goal 文本 + 图片列表。
   - **C ABI 传递形状（洞3，钉死）**：图片列表每项是"路径"或"base64 字节"。大 base64 **不内联进 config JSON**（会撑大 JSON、拖慢解析）——SHALL 用 v3 已定的长度前缀字节通道传图片数据（或传路径由 core 读）；多图用长度前缀数组。遵守 v3 C ABI 约束（opaque handle / 长度前缀 / 不依赖 NUL）。具体结构实现定，但"大 base64 不塞 JSON"是硬要求。
2. 图片传递 SHALL 走**引用或 base64**：宿主传图片路径或 base64 字节，core 侧转成 `ImageSource`（base64 落 DetailBook、不落 TaskLine，复用 v1 既有路径）。
   - **宿主喂的图片路径不过 agent 的 read_paths 权限层（洞1，与 v4 接缝，钉死）**：图片是**宿主/用户主动喂的输入**（用户明确选/粘的图），不是 agent 自己发起的 `read_file`。故读这个路径**不受 v4 的 read_paths/cred_denylist 约束**——由宿主对"喂什么图"负责（等同用户把内容交给 agent）。v4 的读收紧只管"agent 自己去读文件"，不管"宿主喂进来的输入"。这条 SHALL 写进 C 头/文档，避免 code 误把输入图片路径塞进 agent 权限校验。
   - **图片大小上限（洞2，防 DoS）**：带图入口 SHALL 有单图 + 总量字节上限（如单图 ≤ N MB、单次总量 ≤ M MB，具体值实现定但必须有）；超限**明确报错**，不无限收 base64 进内存/DetailBook。这是开图片入口后大 blob 的主要入口，必须限。
3. `image_support` SHALL 在 config 开启（v3 已有该字段）；**关闭时提交图片 SHALL 在输入入口就明确报错（洞5），不让图进 journal 才在模型调用时炸**——与 v3 "load 带图 resume 时 UnsupportedImages" 不同，v8 是输入侧，报错前移到入口。
4. **C ABI 既有函数签名不变**：新增带图入口函数，不改 v3 已放行的 `mako_submit`/`mako_continue_task`（它们仍是纯文本）。

### 需求 2：壳接入
1. desktop（React）SHALL 能选图/粘贴图 → 经 C ABI 带图入口提交。CLI 一期可不做图片入口（终端场景弱，自决）。
2. 壳只传图片（路径/base64）+ goal；多模态的 journal/模型视图处理全在 core（v1 已有），壳零业务逻辑。

### 需求 3：复用 v1，不重做
1. 不重做多模态底层——`ImageSource`/`ContentBlock`/带图 journal/模型视图/base64-not-in-TaskLine 全复用 v1。
2. 本版本边界 = "输入入口"（C ABI 带图函数 + 壳选图 UI）。

## 硬约束
- base64 不落 TaskLine（复用 v1 的 DetailBook 路径）。
- C ABI 既有签名不变，只加带图入口；大 base64 不内联 JSON、走长度前缀字节通道（洞3）。
- 壳零业务逻辑：壳只传图 + goal，不碰多模态内部处理。
- image_support 关闭时提交图片在**输入入口**明确报错（洞5）。
- 图片有大小上限，超限报错（洞2）。
- 宿主喂的图片路径不过 agent read_paths 权限层（洞1，输入 ≠ agent 读文件）。

## 验收（轻）
- [ ] C ABI 带图入口：传 goal+图 → 能提交 → journal 带图（base64 落 DetailBook 不落 TaskLine）→ 模型视图带图（image_support=true）。
- [ ] image_support=false 时提交图片 → **在输入入口**明确报错，不静默、不等到模型调用（洞5）。
- [ ] 图片超大小上限 → 入口报错，不撑爆内存/DetailBook（洞2）。
- [ ] 大 base64 走字节通道不塞 config JSON（洞3）；多图数组正确。
- [ ] 宿主喂的 workspace 外图片路径能提交（不被 v4 read_paths 拦，洞1）。
- [ ] 既有 v1 带图 export/load 闭环不回归；v3 既有文本 C ABI 函数签名不变。
- [ ] desktop 选图/粘贴 → 经 C ABI 提交（壳侧）。

## 不做
- 不重做 v1 多模态底层。
- 音频/视频等其它模态（一期只图片）。
- CLI 图片入口（终端弱，自决是否做）。
