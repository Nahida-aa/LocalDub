# cli

Rust CLI 入口（`src/main.rs`），按仓库根 `input.jsonc` 的 `command` 字段或 clap 子命令派发到 `ld-core::cmd`。这是当前可靠的入口；桌面端暂不保证可用。

## 运行

命令即文档，常用命令见仓库根 [`justfile`](../../justfile)。直接调用：

```bash
cargo run -p cli -- --help              # 列出全部子命令
cargo run -p cli -- <子命令> --help      # 看某个子命令的参数
```

无子命令时读 `input.jsonc` 的 `command` 字段派发。子命令显式参数优先，缺失回退 `input.jsonc`，再回退默认值——多数操作不必改配置文件。`steps` 等嵌套配置只能靠 `input.jsonc`。

## 子命令

### workflow

```bash
cargo run -p cli -- workflow [OPTIONS]
```

| 参数 | 说明 |
| --- | --- |
| `--action <ACTION>` | `import_and_start` / `start` / `resume` / `import` / `import_and_start_by_dir` |
| `--enqueue` | 交给主服务器队列异步执行（与 action 正交；默认本地执行） |
| `--url <URL>` | 本地路径或远端 URL（`import_and_start` 用） |
| `--video-dir <VIDEO_DIR>` | 任务目录（`resume` / `start` 用） |
| `--resume-from <STEP>...` | 续跑起点集，多个起点取传递下游并集 |
| `--target-step <STEP>...` | 目标步骤集，全部达成才停 |

步骤名：`separate`、`separate_after`、`asr`、`asr_fix`、`sf_ocr_pre`、`sf_ocr`、`sf_ocr_fix`、`asr_ocr_pre`、`asr_ocr`、`asr_ocr_fix`、`translate`、`split_audio`、`tts`、`mix_audio`、`mix_video`。

`start` / `resume` 都走引擎唯一路径（真源 `workflow-store/<run_id>/logs.jsonl`）；串行与 parallel 已下线。`resume` 用新 `run_id` + `DagPlan(source_run_id)` 从源 run 复用未失效步骤。

### env

```bash
cargo run -p cli -- env [--action check|ensure] [--targets <KEY>...]
```

`ensure` 负责下载运行时二进制并校验 sha256；不传 `--targets` 时按 `input.jsonc` 推断。

### video-action / query / queue

```bash
cargo run -p cli -- video-action --action status|get_workflow_ctx|generate_meta --video-dir <DIR>
cargo run -p cli -- query --action get_group_list|list_queue
cargo run -p cli -- queue --action cancel_queue --queue-id <ID>
```

- `status`：打印 `view.json` 的 workflow 状态 + 各 step 状态
- `get_workflow_ctx`：打印 `view.json` / `input.json` / 各 `<step>/state.json` 三份状态
- `generate_meta`：从 `mix_video/zh.srt` 生成 meta（需 `steps.meta` + `llm_providers`）

### servers / check / deviceInfo / listModels

```bash
cargo run -p cli -- servers [--action status|start|stop|discovery] [--name main|voxcpm_torch_gradio] [--foreground]
cargo run -p cli -- check [--type video|asr|font] [--video-dir <DIR>]
cargo run -p cli -- deviceInfo
cargo run -p cli -- listModels
```

主服务器端口 19110（fnrpc）。`servers --action start --foreground` 让日志实时打到终端，Ctrl+C 终止；默认 detach 后台并落盘。

## 配置

`input.jsonc` 支持 JSONC 注释（行注释 / 块注释 / 尾随逗号）。字段用 snake_case。完整字段见根 [`input.schema.json`](../../input.schema.json)，示例见 [`input.example.jsonc`](../../input.example.jsonc)。

```jsonc
{
  "$schema": "./input.schema.json",
  "command": "workflow",
  "workflow": {
    "action": "resume",              // import_and_start | start | resume | import | import_and_start_by_dir
    "video_dir": "workfolder/某剧/4",
    "resume_from": ["tts"],
    "target_step": ["mix_video"],
    "output_mode": "dub",            // dub | subtitle
    "subtitle_source": "sf_ocr",     // asr | sf_ocr | asr_ocr
    "source_lang": "zh",
    "target_lang": "vi",
  },
  "llm_providers": {
    "default": {
      "base_url": "http://localhost:11434/v1",  // 可本地 Ollama，也可远端 OpenAI 兼容服务
      "default_model": "gemma4:31b-cloud",
      // "api_key": "...",                      // 不写则回退环境变量 OPENAI_API_KEY
    },
  },
  "steps": {
    "translate": {
      "enabled": true,
      "provider": "default",         // 引用 llm_providers 的 key
      // "model": "gemma4:31b-cloud",          // 不写则用 provider.default_model
    },
    "tts": {
      "runtime": "cloud",            // cloud | voxcpmtorchgradio | ggml
      "device": "cpu",
    },
  },
}
```

`steps.translate` 不再接受 `api_base` / `target_lang`（`deny_unknown_fields` 会报错）：地址在 `llm_providers` 里按名字引用，目标语言在 `workflow.target_lang`。
