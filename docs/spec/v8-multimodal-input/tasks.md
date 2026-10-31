# mako-core v8 多模态图片输入入口 — 任务（tasks）

> 对应 requirements / design。按依赖顺序，可增量编译验证。

- [x] 1. 图片帧与上限
  - [x] 1.1 新建 `src/cabi/images.rs`：小端长度前缀帧解析（path / inline base64）
  - [x] 1.2 单图 ≤ 8 MiB、总量 ≤ 32 MiB、≤ 16 张；超限 `MAKO_ERR_INVALID_ARG`
  - [x] 1.3 路径读取 + MIME 推断；宿主输入路径不过 read_paths
  - [x] 1.4 帧解析单测：空/单图/多图/截断/未知 kind/超量
  - _需求：1.1、1.2（洞1/2/3）_

- [x] 2. C ABI 入口
  - [x] 2.1 `MakoEngine` 增加 `image_support`，create/load 从 config 注入
  - [x] 2.2 `mako_submit_input` / `mako_continue_task_input`，既有签名不变
  - [x] 2.3 image_support=false 且带图 → 入口拒绝，不写 journal
  - [x] 2.4 `include/mako_core.h` 补函数、帧格式、上限、read_paths 边界说明
  - _需求：1.1、1.3、1.4（洞5）_

- [x] 3. 验收
  - [x] 3.1 C ABI：inline + path 多图 → journal Blob、DetailBook 有内容、模型视图含 data URL
  - [x] 3.2 image_support=false 拒绝；超限拒绝；workspace 外路径可提交
  - [x] 3.3 continue_task_input 复用同一 TaskMemo
  - [x] 3.4 既有 v3 文本 C ABI 与全量测试不回归
  - _需求：全部验收_
