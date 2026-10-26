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

`tools/mod.rs`（**唯一允许 `#[cfg]` 的文件**）：
```rust
pub mod common;                       // 跨平台，恒挂

#[cfg(target_os = "macos")]
pub mod macos;
// windows / linux：本次仅目录占位，不挂载、不注册 shell（未实现，挂了会编译失败）

/// 按当前平台组装默认工具集：common + 本平台专属
/// 工具路径按"一命令一文件"：common::read_file::ReadFileTool 等
pub fn default_registry(config: &ToolConfig) -> Result<ToolRegistry, ToolError> {
    let mut r = ToolRegistry::new();
    r.register(common::read_file::ReadFileTool::new(config.clone()))?;
    r.register(common::write_file::WriteFileTool::new(config.clone()))?;
    r.register(common::http::HttpRequestTool::new(config.clone())?)?;
    #[cfg(target_os = "macos")]
    r.register(macos::shell::ShellTool::new(config.clone()))?;
    // MVP 只注册 macOS shell；windows/linux 的 shell 等做到该平台时再加，
    // 现在不 register，保证非 macOS 也能编译通过。
    Ok(r)
}
```

**原则**（修正 review P1）：
- **条件编译只出现在本文件**（平台 mod 挂载 + 平台工具 register 两处）；其余工具实现文件内**零 `#[cfg]`**——只在对应平台编译，不必自我判断。
- Windows/Linux 本次**只建占位目录、不挂载、不注册**，避免注册未实现工具导致编译失败。
- 工具路径按"一命令一文件"：`common::read_file::ReadFileTool`、`common::write_file::WriteFileTool`、`common::http::HttpRequestTool`。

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

/// 一张图片的唯一表示，贯穿宿主输入 / journal / 模型视图（修 review：不再有 UserImage/StoredImage 四层近似类型）
pub enum ImageSource {
    /// 远程 URL，原样保留
    Url(String),
    /// 内联裸 base64（不含 data: 前缀）。只允许出现在宿主输入 / 运行时视图；
    /// append journal 前必须归一化为 Blob
    Inline { mime: String, base64: String },
    /// DetailBook 引用（含 mime，便于恢复后重建 data URL）。journal 里的图片只能是 Url 或 Blob
    Blob { mime: String, detail: DetailRef },
}

pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,   // 纯文本 = 单个 Text 块
    pub tool_call_id: Option<String>,
    pub tool_calls: Vec<ToolCall>,
}
```

### 便捷构造（需求 2.1/2.3：纯文本不变繁琐）
```rust
impl Message {
    pub fn user_text(s: impl Into<String>) -> Self;                  // [Text]
    pub fn user_with_content(blocks: Vec<ContentBlock>) -> Self;     // 通用（多图/混排）
}
```
命名澄清：`ImageSource::Inline` = 不含 `data:` 前缀的裸 base64（只出现在输入/运行时）；`Blob` = DetailBook 引用；`Url` = 远程地址。

### 序列化（OpenAiClient，需求 3.1）
- content 只有一个 Text 块 → 序列化为 OpenAI 字符串 content（兼容老模型）。
- 含图片 → OpenAI content 数组：`[{type:"text",text}, {type:"image_url",image_url:{url}}]`。
- **图片只允许 user 消息**；system/assistant/tool 带图 → 明确错误。

### 能力协商（需求 3.4）
`ModelClient::supports_images() -> bool` 默认 `false`；`OpenAiClient` 经 **`with_image_support(bool)`** 显式开启。向不支持的模型发图 → 返回 `ModelError::UnsupportedImages`，不降级、不静默丢图。fake/纯文本模型不受影响。

## 2.5 图片端到端通路（review P0：核心补充，否则图片进不了 run）

仅改 Message 结构不够。图片要走完"进来 → 落账 → 恢复 → 发出"全程。**只用一个 `ImageSource` 类型贯穿**，不同阶段靠"允许哪些变体"约束，而非造新类型：

```
宿主 submit_input(TaskInput{goal, images: Vec<ImageSource>})
  → Engine 归一化：Inline → put 进 DetailBook（DetailKind::Image）变成 Blob{mime,detail}；Url 原样保留
  → append RunStarted{ goal, images: Vec<ImageSource> }（#[serde(default)] 兼容旧 journal）
     // 不变量：journal 里的图片只能是 Url 或 Blob，绝不含 Inline（base64 不落 TaskLine）
  → hydrate()：从 RunStarted 还原用户消息 = [Text(goal), Image(每张 ImageSource)]
  → 调 chat() 前：Engine 把 Blob 解引用为 data URL（DetailBook 取 + mime 拼 data:）；Url 原样
  → OpenAiClient 只做序列化（不碰 DetailBook）
```

关键类型/入口（一个类型贯穿，修 review 的四层近似类型）：
```rust
pub struct TaskInput { pub goal: String, pub images: Vec<ImageSource> }  // goal 非空；images 只允许 Url|Inline

impl Engine {
    pub async fn submit(&self, goal: String) -> ...;              // 纯文本便捷入口（保留）
    pub async fn submit_input(&self, input: TaskInput) -> ...;    // 带图入口；归一化后 append
}
```

不变量与归属（一个类型，按阶段收紧允许的变体）：
- **宿主输入（TaskInput.images）**：只允许 `Url | Inline`。**不接受宿主直接传 `Blob`**——`Blob` 引用的 key 可能在新 taskdir 的 DetailBook 里不存在；"存成引用"是 Engine 的职责，不是宿主的。
- **journal（RunStarted.images）**：只能 `Url | Blob`——Inline 在 append 前已归一化为 Blob（入 DetailBook）。**base64 永不落 TaskLine。**
- **模型视图（传 ModelClient 前）**：Engine 把 Blob 解引用成 data URL（Url 原样）；传给 `chat()` 的 Message 不得残留 Blob/DetailRef，违反即错误。ModelClient 不持有 DetailBook/taskdir。
- `DetailKind` 增 `Image`；`Blob.detail.kind` 必须为 `Image`；mime 随 `Blob` 保存，恢复后可重建 `data:{mime};base64,...`。
- `submit_input` 要求 goal 非空（有图也要有文字指令）。
- **Inline 构造/序列化约束**：`Inline.base64` 为裸 base64（不含 `data:` 前缀），构造/序列化时校验、避免拼出双重 data URL。
- **加载健壮性**：load journal 时 `RunStarted.images` 若含 `Inline`（违反不变量）或含 DetailBook 不存在的 `Blob` → 明确报错，不静默发空图。

## 2.6 多模态最终裁决（一次钉死所有口径，后续不再回合）

> 本节闭合实现侧提出的全部 P0/P1/P2。实现以本节为准；本节未覆盖的细节，code 按合理默认自行决定，不再回合问架构。

### 类型归属（P1-1，B2 裁决已修正）
纠正上一版错误（Message 进 taskmemo 会与现状 `taskmemo::taskline use model::ToolCall` 形成双向依赖，且 §2.1 已定 Message 是运行时视图、不是持久状态）。最终归属按"底层数据契约沉底、运行时视图留 model、依赖全单向"：

- **底层数据契约 → `taskmemo`**：`DetailRef`（本就在 detailbook）、`ImageSource`、`ContentBlock`，以及**从 `model` 迁过来的 `ToolCall`**。它们是纯数据、不依赖 model。
- **运行时视图 → `model`**：`Message { content: Vec<ContentBlock>, tool_calls: Vec<ToolCall> }` 留在 `model`，仍是 per-run 视图（符合 §2.1）。
- **依赖方向**：`engine → model → taskmemo`，全单向。迁 `ToolCall` 到 taskmemo 正是为了断掉现状 `taskmemo → model` 的反向依赖。
- 不新建 `contract`/`types` 模块（避免多一层、符合不碎片化）；taskmemo 既拥有持久状态，也承载这些底层契约类型。

### `ImageSource::validate()`（P0-2）
`ImageSource` 提供 `validate() -> Result<(), ImageError>`，在 `submit_input` 入口与序列化前调用：
- `Url`：只允许 `http://` / `https://`；**拒绝空串与 `data:` 开头**（防 base64 借 Url 混入 journal）。
- `Inline`：`base64` 必须裸标准 base64（不含 `data:` 前缀）；`mime` 非空且不含 `;base64`。
- `Blob`：`detail.kind` 必须 `Image`。
- 失败返回明确变体（见下错误面）。

### 阶段变体（唯一真相表）
| 阶段 | 允许变体 | 违反处理 |
|---|---|---|
| 宿主输入 `TaskInput.images` | `Url` \| `Inline` | 传 `Blob` → `ImageError::BlobNotAcceptedFromHost` |
| journal `RunStarted.images` | `Url` \| `Blob` | 含 `Inline` → load 时 `LoadError::InlineInJournal` |
| 模型视图（传 `ModelClient`） | `Url`（data URL 或远程） | 残留 `Inline`/`Blob` → OpenAiClient 返回 `ModelError::UnresolvedImage`（P1-2） |

### export / load 带图闭环（P0-1，必须补）
- `export_taskmemo()` 与 `collect_journal_refs()` **除 `ToolResulted.detail` 外，同时收集 `RunStarted.images` 的 `Blob.detail`**，按 key 去重入 manifest/blobs。
- `validate_manifest()` 仍要求 manifest 与 journal 全部 refs（含 RunStarted 的 Blob）精确相等。
- load 时对 `RunStarted.images`：`Blob` 做 manifest/DetailBook 存在性 + `kind==Image` 校验；含 `Inline` 直接拒绝。
- 新增 envelope 测试：带图 export→load 后 DetailBook 有图、RunStarted 仍只 `Url|Blob`、图不丢。

### 校验落点与错误面（P1-6）
- 图片合法性校验在 **`resume()` 启动后以 `Event::Error` 报出**（不在 `Engine::load` 同步阶段）；`load_taskmemo` 只做 envelope/manifest 结构校验。
- 错误变体：`ImageError::{BlobNotAcceptedFromHost, EmptyGoal, BadUrl, BadInlineBase64, NonImageBlobKind}`；`LoadError::{InlineInJournal, MissingImageBlob}`；`ModelError::{UnsupportedImages, UnresolvedImage}`。测试按变体断言，不按字符串。

### serde 外形（P2，锁定）
- `RunStarted.images`：`#[serde(default, skip_serializing_if = "Vec::is_empty")]`——纯文本 journal 形状不变、向后兼容旧数据。
- 加一条 golden JSON 测试锁定 `ImageSource` 的 serde 外形（Url/Inline/Blob 的 tag 与字段名）。

### 其余 P2（给默认，不回合）
- `Message.content` 多个 Text 块：序列化为 content 数组保留多项（不拼接）。仅 tool_calls 的 assistant → content 为 `null`。
- 归一化"先 put 再 append"中途失败留下无引用 blob：**允许孤儿 blob，内容寻址下无害，v2 GC 处理**。
- 本期 CLI 无图片入口；带图 dogfood 另写 Rust 示例，不扩产品壳。

## 3. 迁移影响面

- engine：工具侧不改逻辑（只依赖 trait）；多模态侧新增 `submit_input`、`RunStarted` 带图、`hydrate` 还原、调 chat 前解引用、export/load 收 RunStarted 图。Message 构造改便捷构造。
- taskmemo：`DetailKind` 加 `Image`；`RunStarted` 加 `images: Vec<ImageSource>`（`#[serde(default, skip_serializing_if)]`）；`ImageSource`/`ContentBlock`/`Message` 归此模块。
- lib.rs：re-export 路径更新（tool→tools、builtin→common/平台）。
- 测试：既有 54 个全绿为验收门槛；新增多模态端到端（submit_input→kill/resume→export/load 不丢图）、序列化、能力错误、平台工具名断言。

## 4. 边界债（review 指出，标注；是否本次处理由架构定）

- `src/bin/mako.rs` = 临时验收宿主，非产品 CLI；任务 1 的"更新调用"针对验收宿主，不当产品壳扩展。
- `EngineConfig` 带 workspace/tool 配置并创建 workspace = 宿主/工具配置向内核渗透。工具目录化后 ToolConfig 组装应向宿主靠拢；本次是否重构待架构定，延期记为边界债，不默认合理。

## 5. 不做

MCP/Skills、文生图/网页/动态渲染、独立 crate、Windows/Linux 的 shell 实现（目录占位，mac 优先）。
