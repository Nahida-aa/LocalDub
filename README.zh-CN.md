# LocalDub

视频配音 / 字幕流水线：`import → separate → asr / sf_ocr → translate → tts → mix_audio → mix_video`。
本地工具链（ffmpeg / whisper / demucs / 关键帧 OCR）；LLM 翻译与 VoxCPM 语音克隆统一以**服务器形式**接入——服务可本地起也可远端，没有限定必须云端。

Rust workspace 承载全部业务逻辑（`ld-core`）；CLI、HTTP server、Tauri 桌面端都只是它的壳。

## 快速开始

命令即文档，完整列表见 [`justfile`](justfile)。常用：

```bash
just dev-cli                                          # 运行 Rust CLI（无参数时读仓库根 input.jsonc）
just dev-cli-workflow-start [url]                     # 导入视频 + 从头跑全量（import_and_start）
just dev-cli-workflow-import-dir [url]                # 按目录批量导入并跑
just dev-cli-workflow-resume-step <video_dir> <step>  # 单步重跑（resume_from 与 target_step 填同一步）
just run-env-check [targets...]                       # 环境检查
just run-env-ensure [targets...]                      # 环境修复 / 下载运行时
just dev-server                                       # 启动 HTTP server
just dev-desktop                                      # 启动 Tauri 桌面端（见下方 GUI 状态）
just gen-input-schema                                 # 重新生成 input.schema.json
just export-series [系列名]                            # 导出成片到 out/
```

## 组成

Rust workspace 成员（见根 `Cargo.toml`）：

| 包 | 作用 |
| --- | --- |
| `packages/core`（`ld-core`） | 步骤实现（`steps/`）、编排（`workflow/` + `integration/workflow/`）、env 检查与下载、配置模型（`input/`）、状态投影（`state/`） |
| `packages/cli`（`cli`） | CLI 入口：clap 子命令派发到 `ld_core::cmd` |
| `packages/llm`（`llm`） | OpenAI 兼容 LLM 客户端、自实现 tool loop、可选输入归一化钩子 |
| `packages/server`（`server`） | axum + fnrpc 的 HTTP 服务，与 Tauri IPC 共用同一套 RPC |
| `packages/sdk` / `packages/bridge` | fnrpc 的 TypeScript 绑定生成与前端桥 |
| `packages/app` + `packages/ui-solid` | Tauri 桌面端。前端 SolidJS + TanStack Router/Query + Tailwind。**很久未维护，暂不保证可用** |
| `fs` / `paths` / `config-rs` / `device-rs` / `time` | 文件监听、路径解析、配置、设备探测、时间工具 |

`packages/` 下还有若干历史 TS 目录（`config` / `device` / `shared` / `util` 等），不在 workspace members 内。

## GUI 状态

桌面端很久没有使用 / 维护，**暂不保证可用**。编辑器形态（类剪映）的计划见 [`todo.md`](todo.md)：Phase 1–4（后端 media 路由、前端骨架、时间轴、波形交互）均未完成；短期优先级低，维护收益有限。CLI 是当前可靠入口。

## 执行路径与状态真源

`start` 与 `resume` **只有一条执行路径**：core 直驱 aa-workflow 引擎（见 `packages/core/src/cmd/workflows/start.rs` 与 `resume_workflow.rs`）。过渡的串行 pipeline 与实验性 parallel 已下线。

| 项 | 位置 | 说明 |
| --- | --- | --- |
| **成败真源** | `<video_dir>/workflow-store/<run_id>/logs.jsonl` | append-only 事件日志；`run_state.json` 存运行元数据 |
| **引擎定义** | `integration/workflow/engine.rs::build_workflow` | 按 `(output_mode, subtitle_source)` 选 6 种 DAG，6 种组合都有独立 spec |
| **状态投影** | `<video_dir>/view.json`、各 `<step>/state.json` | 给人 / UI 看。引擎把事件流式投影到 `view.json`（`engine.rs::apply_view_event`），可丢弃可重建 |
| **resume** | 新 `run_id` + `DagPlan(source_run_id)` | 从源 run 复用未失效步骤；失效步骤真跑。依据事件日志，不读投影 |

注意区分 aa-workflow 引擎的 `ctx.state`（执行期内存，不落盘，靠 replay 重建）与盘上的 `view.json`——两者不是一回事。

## CLI 命令

Rust CLI 入口是 `packages/cli/src/main.rs`（clap 子命令），不是 TS 脚本。子命令有
`env` / `workflow` / `video_action` / `query` / `queue` / `servers` / `check` / `deviceInfo` / `listModels`。

`workflow` 的 action：`import_and_start` / `import_and_start_by_dir` / `start` / `resume` / `import`。

参数采用**混合回退**：子命令显式参数优先，缺失字段回退仓库根 `input.jsonc`，再回退默认值——因此多数操作不必改配置文件。`steps` 这类嵌套配置仍靠 `input.jsonc`。

## 工作流步骤

实际执行的步骤序列由 `output_mode`（`dub` / `subtitle`）与 `subtitle_source`（`asr` / `sf_ocr` / `asr_ocr`）决定，共 6 种组合；单一真源是 `packages/core/src/steps/utils/steps.rs::steps_for`。

- `dub + sf_ocr`：`separate` 与 `sf_ocr_pre` 是两个入度为 0 的根节点（都只依赖 import 落下的原视频），可并行。
- `dub + asr`：仅当 `asr.use_separated = false` 时 asr 只读原视频、可与 `separate` 并行；`true` 时必须等 `separate_after`，退化为单链。

引擎 DAG 由 aa-workflow 按依赖并发驱动，不是串行；判断并行不能只看本仓有没有 `try_join`。

## 翻译的结构化输出

翻译不用 provider 的 strict / structured output，而是**自实现 tool loop**（在 `packages/llm`）：

- `chat_with_tool_loop`：模型调 tool → 归一化 → 执行；成功即终止，失败把 feedback 作为 `role:"tool"` 回传，`max_turns` 兜底。
- **`ToolInputNormalizer`**：可选输入归一化钩子，勾在「`arguments` 字符串解析成 `Value` 之后、工具 Input 反序列化之前」。每个工具可提供自己的实现，遵守 schema 的 provider 可跳过。
- 入口容错解析（`parse_arguments_json`，参考 rig）：严格 `from_str` → 修裸控制字符 → 截断时补 `}` / `]` / 引号。保证进入钩子的一定是合法 JSON。
- `TranslationInputNormalizer`：把 agnes 等 provider 的自造结构（`{"argument":...}` / `{"arguments":...}` / `content` / 编号行 / 数组等）归一成 `{"1":"译1",...}`。
- 归一化失败时原始 `arguments` 落盘到 `<video_dir>/translate/{lang}.normalize-failures.jsonl`，便于积累随机失败的形态分布。

背景（协议事实、走过的弯路、参考库对照、未决问题）见 [ADR 0004](docs/decisions/0004-translate-tool-loop-normalization.md)。

## 外部运行时

LLM 翻译与 VoxCPM 语音克隆都以服务器形式提供，但**所有模型都可本地运行**——"服务器形式"指接入方式（HTTP），不是强制云端。

| 阶段 | 实现 | 运行方式 |
| --- | --- | --- |
| separate | demucs-burn（wgpu/Vulkan，htdemucs） | vox-lab release → `data/bin/demucs-wgpu` |
| asr | whisper-vulkan | vox-lab release |
| sf_ocr / asr_ocr | subtitle-finder 提关键帧 + subtitle-ocr 识别 | vision-lab release → `data/bin/` |
| translate | LLM（OpenAI 兼容协议） | HTTP server，可本地（如 Ollama `localhost:11434`）或远端 |
| tts | VoxCPM 语音克隆（参考音频定音色） | `cloud` / `voxcpmtorchgradio` 走 HTTP gradio server；`ggml` / `voxcpm-burn` 走本地子进程（迁移中） |
| mix_audio / mix_video / import | ffmpeg（远端源另需 yt-dlp） | 系统或随包 |

Release 二进制的三平台资产与 sha256 定义在 `packages/core/src/cmd/env/items.rs` 的 `ReleaseBinSpec`；`ld-core::cmd::env` 的 check / ensure 负责下载、校验与补执行位。benchmark / research / whisper.cpp 等已迁至 `vox-lab`，LocalDub 侧只留 release 下载或 server 调用。

## 其他 GitHub 仓库依赖

分两类：编译期 git 源（按 `rev` 固定在根 `Cargo.toml`）和运行时 release 资产（`env ensure` 从 GitHub Releases 下载）。

### 编译期依赖

| 仓库 | 用到的 crate | 用途 |
| --- | --- | --- |
| [`aa-workflow`](https://github.com/Nahida-aa/aa-workflow) | `aa_workflow_core`、`aa_workflow_middlewares` | 耐久执行引擎（TanStack Workflow core engine 层的 Rust 对刻），内核「代码即 DAG」；start / resume 唯一执行路径 |
| [`fnrpc`](https://github.com/Nahida-aa/fnrpc) | `fnrpc`、`fnrpc-axum`、`fnrpc-tauri` | RPC 框架，HTTP server 与 Tauri IPC 共用同一套路由 |
| [`vision-lab`](https://github.com/Nahida-aa/vision-lab) | `ocr_types`、`subtitle_ocr_post`、`subtitle_ocr_types`、`subtitle` | OCR 类型与后处理 |
| [`vox-lab`](https://github.com/Nahida-aa/vox-lab) | `voxcpm-cloud` | VoxCPM 语音克隆的 HTTP gradio 客户端 |
| [`aa-pacer`](https://github.com/Nahida-aa/aa-pacer) | `aa_pacer` | 限流 / 重试（`Retryer`），从本仓迁出后独立维护 |

第三方 git 依赖只有 [`specta`](https://github.com/specta-rs/specta)（类型绑定生成），固定在同一 commit 以对齐 tauri-specta 的行为。

### 运行时软依赖（GitHub Releases）

| 仓库 | 下载的二进制 | 用途 |
| --- | --- | --- |
| [`vision-lab`](https://github.com/Nahida-aa/vision-lab) | `subtitle-finder`、`subtitle-ocr`、`subtitle-ocr-post` | 关键帧提取 + 字幕识别 + 后处理 |
| [`vox-lab`](https://github.com/Nahida-aa/vox-lab) | `demucs-burn-{tch,wgpu}`、`demucs-wgpu`、`whisper-vulkan`；`demucs-tch-{cpu,cuda}` 尚未发布 | 音频分离 + ASR |

资产清单（三平台 + sha256）在 `packages/core/src/cmd/env/items.rs` 的 `ReleaseBinSpec`，版本校验与下载由 `ld-core::cmd::env` 的 check / ensure 负责。模型侧另依赖 [`OpenBMB/VoxCPM`](https://github.com/OpenBMB/VoxCPM) 的权重与源码（`data/models/voxcpm2/`）。

本机若另有这些仓库的源码 clone，构建与运行都不读它们——只认 `Cargo.toml` 的 `rev` 与 release tag。

## 配置

- `input.jsonc` — 实际生效的配置（仓库根，支持注释）；CLI 显式参数可覆盖其中字段。
- `input.example.jsonc` — 模板示例。
- `input.schema.json` — `$schema`，由 `just gen-input-schema` 生成。
- `<video_dir>/input.json` — 任务目录内的落盘配置；`resume` 会先 `setCtx` 把当前 input 写回它。

## 开发规约与验证

- 类型检查：`cargo check --workspace --tests`、`bun tsc`
- 日志用 tracing；任务日志按 `[时间] [LEVEL] target: msg` 落进 `<video_dir>/<id>.log`
- 实验 / 临时产物写 `packages/tmp/` 或 `tmp/`，不用系统 `/tmp`
- 完整开发规约见 [`AGENTS.md`](AGENTS.md)；skill 加载规约见同文件顶部

## 文档索引

- [`AGENTS.md`](AGENTS.md) — 开发规约、目录约定、Known limits
- [`docs/architecture.md`](docs/architecture.md) — 流水线 DAG 图与 workspace 表（注意：其「编排」章节仍描述已下线的三种执行路径，以本 README 为准）
- [`docs/workflow/`](docs/workflow/) — 引擎交接（HANDOVER）、集成计划、Phase 2 方案、调研
- [`docs/decisions/`](docs/decisions/README.md) — 架构决策记录；0002（OCR 修正输出格式）与 0004（翻译 tool loop）状态为 open
- [`docs/gpu-status.md`](docs/gpu-status.md)、[`docs/webgpu-oom.md`](docs/webgpu-oom.md) — GPU 兼容性与 WebGPU 故障
- `.agents/` — 硬件兼容性、模型设备策略、ASR 幻觉循环修复、Windows 路径坑等
- [`todo.md`](todo.md) — GUI 开发计划与遗留待办

## 已知限制

- GUI 不保证可用（见上）。
- 并行步骤的进度条、tracing 日志与子进程 stderr 共享终端且无协调，输出会互相穿插（`.agents/memory/concurrent-progress-logs.md`）。
- 硬件兼容性与模型设备分配见 `.agents/hardware.local.md` / `.agents/model-strategy.md`；OOM、Whisper 幻觉循环、VAD 时间戳偏移等见 `AGENTS.md` 的 Known limits。
- 部分历史文档（如 `docs/architecture.md` 的编排章节、`packages/cli/readme.md`）滞后于 Rust 实现，涉及执行路径与 CLI 用法时以源码和本 README 为准。
