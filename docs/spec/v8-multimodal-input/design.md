# mako-core v8 多模态图片输入入口 — 设计（design）

> 对应 requirements。范围只有 C ABI 输入入口；v1 的 `ImageSource` / `ContentBlock` / 带图 journal / DetailBook 去重全部复用。
> 一句话：**新增两个带图 C ABI 函数，用一个长度前缀二进制帧传图片；入口做 image_support 检查与大小上限，路径由宿主提供、不过 agent read_paths。**

## 0. 落点

- Rust 直调已有 `Engine::submit_input` / `Engine::continue_task_input`，不改。
- 新增 `src/cabi/images.rs`：图片帧解析、路径读取、上限校验、转 `ImageSource`。
- `src/cabi/funcs.rs`：新增两个入口函数 + 内部 submit/continue helper。
- `src/cabi/handles.rs`：`MakoEngine` 增加 `image_support: bool`（来自 config）。
- `include/mako_core.h`：新增函数与帧格式文档；既有签名一字不改。
- engine / taskmemo / tools：零改动。

## 1. 二进制帧（大 base64 不塞 JSON）

`images` 参数是一段小端、长度前缀的二进制，不依赖 NUL：

```
u32 count
repeat count {
  u8  kind          // 0 = path, 1 = inline base64
  u16 mime_len
  u8[mime_len] mime // UTF-8；kind=0 可为空（按扩展名推断），kind=1 必填
  u32 data_len
  u8[data_len] data // kind=0: UTF-8 路径；kind=1: 标准 base64 字节
}
```

- 解析全程做 `checked_add` / 剩余长度校验，任何截断、未知 kind、非法 UTF-8 都返回 `MAKO_ERR_INVALID_ARG`。
- `images_len == 0` 等价于纯文本；`images_len > 0` 时指针不得为 NULL。

## 2. 入口行为

```rust
fn submit_input_run(engine, goal, images_bytes, out_run) -> CabiResult<()>
fn continue_input_run(engine, goal, images_bytes, out_run) -> CabiResult<()>
```

1. 校验 handle/out 指针；解析帧得到 `Vec<ImageSource>`。
2. **image_support 门禁**：`!engine.image_support && !images.is_empty()` → `MAKO_ERR_INVALID_ARG`，message 含 `image_support`。在写 journal 之前拒绝。
3. 转 `TaskInput { goal, images }`，走既有 `submit_input` / `continue_task_input`。
4. `image_support` 由 `CabiConfig.image_support` 注入 `MakoEngine`；`mako_engine_create` / `mako_load` 都设置。

## 3. 图片上限（防 DoS）

- 单图解码后 ≤ 8 MiB；单次总量 ≤ 32 MiB；单次 ≤ 16 张。
- 常量放 `src/cabi/images.rs`。base64 先解码校验大小，路径先 `metadata.len()` 预检再读。
- 超限在入口返回 `MAKO_ERR_INVALID_ARG`，不进入 DetailBook。

## 4. 路径与权限边界（与 v4 的接缝）

- `kind=0` 路径由 **宿主/用户主动提供**，C ABI 层直接 `std::fs::read`，**不经过 v4 的 read_paths / cred_denylist**。理由：这是用户把内容交给 agent，不是 agent 自己发起 `read_file`。
- 该规则写进 C 头注释，避免后续误把输入路径塞进 agent 权限校验。
- MIME：kind=0 优先用帧里的 mime；为空则按扩展名推断（png/jpeg/webp/gif），推断失败报错。

## 5. 复用 v1

- 解析后统一产出 `ImageSource::Inline { mime, base64 }`（路径文件先 base64 编码）。
- 后续 `normalize_host_images` 把 Inline 写入 DetailBook、journal 只留 Blob；模型视图由 `run_started_message` 生成 data URL。v8 不碰这条链。

## 6. 错误面

- 所有入口错误用 `CabiError::invalid`（`MAKO_ERR_INVALID_ARG`），message 明确：帧格式、上限、image_support、路径 IO。
- 不 panic；既有 `ffi_guard` 兜底。

## 7. 验证

- 帧解析单测：单图/多图/空/截断/未知 kind/超量。
- C ABI 集成（ScriptModel）：inline + path 多图提交 → journal 是 Blob、DetailBook 有内容、模型视图含 data URL。
- image_support=false → 入口拒绝、无 run。
- 超单图/总量上限 → 入口拒绝。
- workspace 外路径可提交（证明不过 read_paths）。
- `mako_continue_task_input` 复用同一 TaskMemo。
- 既有 v3 文本入口与全部测试不回归。

## 8. 不做

- 不做音频/视频；不做 CLI 图片 UI；不重做 v1 多模态；不改 engine/taskmemo/tools。
