# mako-core 结构调整 — 设计（design）

> 对应 requirements。两件事：工具目录化 + Message 多模态化。读薄，只给骨架。

## 1. 工具目录结构

```
mako-core/src/
  engine.rs            内核：只用 Tool trait / ToolRegistry
  taskmemo/            内核：状态模型
  tools/
    mod.rs             Tool trait、ToolOutput、ToolError、ToolConfig、ToolRegistry、default_registry()
    common/            跨平台工具
      mod.rs
      read_file.rs     read_file（单命令，一文件）
      write_file.rs    write_file（单命令，一文件）
      http.rs          http 族（get/post/… 同族，一文件）
      # websocket.rs   （将来）websocket 族
    macos/             平台专属
      mod.rs
      shell.rs         shell（平台专属）
    windows/           （占位，后续）
    linux/             （占位，后续）
```

**工具文件粒度（用户定）**：一个独立命令 = 一个文件；同一族相关命令 = 一个文件。
- 独立命令各自成文件：`read_file.rs`、`write_file.rs`。
- 命令族合一个文件：网络按协议族分 —— http 族（get/post 等）一个 `http.rs`，websocket 族一个 `websocket.rs`。
- 判准：加一个新命令 = 加一个文件（或并入其所属族文件），不散、不挤。

（原 `src/tool/` 整个改名为 `src/tools/`，`builtin/fs.rs` 拆成 `common/read_file.rs` + `common/write_file.rs`，`builtin/http.rs`→`common/http.rs`，`builtin/shell.rs`→`macos/shell.rs`。不再有 `tool/` 与 `tools/` 两个目录。）

### 平台挂载——唯一一处条件编译

`tools/mod.rs`：
```rust
pub mod common;                       // 跨平台，恒挂

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "linux")]
pub mod linux;

/// 按当前平台组装默认工具集：common + 本平台专属
pub fn default_registry(config: &ToolConfig) -> Result<ToolRegistry, ToolError> {
    let mut r = ToolRegistry::new();
    r.register(common::fs::ReadFileTool::new(config.clone()))?;
    r.register(common::fs::WriteFileTool::new(config.clone()))?;
    r.register(common::http::HttpRequestTool::new(config.clone())?)?;
    #[cfg(target_os = "macos")]
    r.register(macos::shell::ShellTool::new(config.clone()))?;
    #[cfg(target_os = "windows")]
    r.register(windows::shell::ShellTool::new(config.clone()))?;
    #[cfg(target_os = "linux")]
    r.register(linux::shell::ShellTool::new(config.clone()))?;
    Ok(r)
}
```

**原则**：`shell.rs` 等实现文件内**零 `#[cfg]`**——它只会在对应平台编译，不必自我判断。平台分叉只在 `mod.rs` 的 mod 挂载 + `default_registry` 的 register 这两处收敛。

Tool trait / ToolRegistry / ToolOutput / ToolError / ToolConfig 定义不变，只是从 `tool/mod.rs` 迁到 `tools/mod.rs`。`lib.rs` 的 re-export 路径相应更新。engine 对工具的依赖本来就只是 trait，迁移后无需改逻辑。

## 2. Message 多模态化

### 现状
`Message.content` 是 `Option<String>` / `String`，`OpenAiClient` 直接当字符串发。

### 升级后
```rust
/// 一条消息的内容：块序列（文本 / 图片 / 后续可扩展）
pub enum ContentBlock {
    Text(String),
    Image(ImageSource),
}

pub enum ImageSource {
    /// 远程 URL
    Url(String),
    /// 内联图片：base64 data URL（mime + 数据）；大图可改存 DetailBook 后用引用
    Base64 { mime: String, data_ref: ImageData },
}

pub enum ImageData {
    Inline(String),        // base64 字符串
    Detail(DetailRef),     // 大图存 DetailBook，这里只放引用（需求 2.5）
}

pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,   // 纯文本 = 单个 Text 块
    pub tool_call_id: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}
```

### 便捷构造（需求 2.3：纯文本不变繁琐）
```rust
impl Message {
    pub fn user_text(s: impl Into<String>) -> Self { /* content = [Text] */ }
    pub fn user_with_image(text: impl Into<String>, img: ImageSource) -> Self { /* [Text, Image] */ }
}
```

### 序列化（OpenAiClient，需求 2.4）
- content 只有一个 Text 块 → 可序列化为 OpenAI 的字符串 content（省事、兼容老模型）。
- 含图片 → 序列化为 OpenAI content 数组：`[{type:"text",text}, {type:"image_url",image_url:{url}}]`。
- `ImageData::Detail` 发送前从 DetailBook 取出、转成 base64 data URL。

### 不支持图片的模型（需求 2.6）
`ModelClient` 增一个能力声明（如 `supports_images() -> bool`，或由配置标注）；含图片消息发给不支持的模型时，返回明确 `ModelError`，不静默丢图。MVP 可先在 `OpenAiClient` 用配置项标注。

## 3. 迁移影响面

- engine：不改逻辑（只依赖 trait）；若内部构造 Message 用了旧字符串 content，改用 `Message::*_text` 便捷构造。
- taskmemo：journal 里若直接存过 message 文本，适配为块序列；大图走 DetailRef（已有能力）。
- lib.rs：re-export 路径更新（tool→tools、builtin→common/平台）。
- 测试：既有 54 个全绿为验收门槛；新增多模态序列化与平台裁剪测试。

## 4. 不做

MCP/Skills、文生图/网页/动态渲染、独立 crate、Windows/Linux 的 shell 实现（目录占位即可，mac 优先）。
