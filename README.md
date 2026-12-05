# LocalDub

Video dubbing / subtitle pipeline: `import → separate → asr / sf_ocr → translate → tts → mix_audio → mix_video`.
Local toolchain (ffmpeg / whisper / demucs / keyframe OCR); LLM translation and VoxCPM voice cloning are both integrated **as servers** — the server can run locally or remotely, cloud is not required.

A Rust workspace holds all business logic (`ld-core`); the CLI, HTTP server, and Tauri desktop app are just shells around it.

[中文文档](README.zh-CN.md)

## Quick start

Commands are documentation; the full list is in [`justfile`](justfile). Common ones:

```bash
just dev-cli                                          # Run the Rust CLI (reads repo-root input.jsonc with no args)
just dev-cli-workflow-start [url]                     # Import a video and run the full pipeline (import_and_start)
just dev-cli-workflow-import-dir [url]                # Batch-import a directory and run each video
just dev-cli-workflow-resume-step <video_dir> <step>  # Re-run a single step (same value for resume_from and target_step)
just run-env-check [targets...]                       # Check the environment
just run-env-ensure [targets...]                      # Repair the environment / download runtimes
just dev-server                                       # Start the HTTP server
just dev-desktop                                      # Start the Tauri desktop app (see GUI status below)
just gen-input-schema                                 # Regenerate input.schema.json
just export-series <series>                           # Export finished videos to out/
```

## Components

Rust workspace members (see root `Cargo.toml`):

| Package | Role |
| --- | --- |
| `packages/core` (`ld-core`) | Step implementations (`steps/`), orchestration (`workflow/` + `integration/workflow/`), env checks and downloads, config model (`input/`), state projection (`state/`) |
| `packages/cli` (`cli`) | CLI entry point: clap subcommands dispatched to `ld_core::cmd` |
| `packages/llm` (`llm`) | OpenAI-compatible LLM client, self-implemented tool loop, optional input-normalizer hook |
| `packages/server` (`server`) | axum + fnrpc HTTP service, sharing the same RPC routes as Tauri IPC |
| `packages/sdk` / `packages/bridge` | fnrpc TypeScript binding generation and frontend bridge |
| `packages/app` + `packages/ui-solid` | Tauri desktop app. SolidJS + TanStack Router/Query + Tailwind frontend. **Long unmaintained; not guaranteed to work** |
| `fs` / `paths` / `config-rs` / `device-rs` / `time` | File watching, path resolution, config, device probing, time utilities |

`packages/` also contains several legacy TS directories (`config` / `device` / `shared` / `util`, etc.) that are not workspace members.

## GUI status

The desktop app has not been used or maintained for a long time and is **not guaranteed to work**. The editor-style (CapCut-like) plan is in [`todo.md`](todo.md): phases 1–4 (backend media routes, frontend skeleton, timeline, waveform interaction) are all unfinished. Short-term priority is low. The CLI is the reliable entry point.

## Execution path and source of truth

`start` and `resume` have **a single execution path**: core drives the aa-workflow engine directly (see `packages/core/src/cmd/workflows/start.rs` and `resume_workflow.rs`). The transitional serial pipeline and experimental parallel path have been removed.

| Item | Location | Notes |
| --- | --- | --- |
| **Source of truth** | `<video_dir>/workflow-store/<run_id>/logs.jsonl` | Append-only event log; `run_state.json` holds run metadata |
| **Engine definition** | `integration/workflow/engine.rs::build_workflow` | Picks one of 6 DAGs by `(output_mode, subtitle_source)`; all 6 combinations have their own spec |
| **State projection** | `<video_dir>/view.json`, each `<step>/state.json` | For humans / UI. The engine streams event projections into `view.json` (`engine.rs::apply_view_event`); disposable and rebuildable |
| **Resume** | New `run_id` + `DagPlan(source_run_id)` | Reuses non-invalidated steps from the source run; invalidated steps really run. Based on the event log, not the projection |

Note that the aa-workflow engine's `ctx.state` (in-memory during execution, not persisted, rebuilt by replay) is a different thing from the on-disk `view.json`.

## CLI commands

The Rust CLI entry is `packages/cli/src/main.rs` (clap subcommands), not a TS script. Subcommands are
`env` / `workflow` / `video-action` / `query` / `queue` / `servers` / `check` / `deviceInfo` / `listModels`.

Workflow actions: `import_and_start` / `import_and_start_by_dir` / `start` / `resume` / `import`.

Parameters use **mixed fallback**: explicit subcommand arguments win, missing fields fall back to repo-root `input.jsonc`, then to defaults — so most operations need no config edits. Nested config like `steps` still comes from `input.jsonc`.

## Workflow steps

The actual step sequence is determined by `output_mode` (`dub` / `subtitle`) and `subtitle_source` (`asr` / `sf_ocr` / `asr_ocr`), 6 combinations in total; the single source of truth is `packages/core/src/steps/utils/steps.rs::steps_for`.

- `dub + sf_ocr`: `separate` and `sf_ocr_pre` are two root nodes (indegree 0, both depend only on the imported source video) and can run in parallel.
- `dub + asr`: only when `asr.use_separated = false` does asr read the original video and run in parallel with `separate`; when `true` it must wait for `separate_after`, degenerating into a single chain.

The engine DAG is driven concurrently by aa-workflow based on dependencies, not serially; don't judge parallelism by searching this repo for `try_join`.

## Structured output for translation

Translation does not use provider strict / structured output. Instead it uses a **self-implemented tool loop** (in `packages/llm`):

- `chat_with_tool_loop`: model calls tool → normalize → execute; success terminates immediately, failure feeds feedback back as `role:"tool"`, `max_turns` as a backstop.
- **`ToolInputNormalizer`**: an optional input-normalization hook, placed after the `arguments` string is parsed into a `Value` and before the tool's Input is deserialized. Each tool can supply its own implementation; providers that follow the schema can skip it.
- Tolerant entry parsing (`parse_arguments_json`, modeled on rig): strict `from_str` → fix bare control characters → close `}` / `]` / quotes on truncation. Guarantees the `Value` entering the hook is valid JSON.
- `TranslationInputNormalizer`: normalizes provider-specific shapes from agnes and others (`{"argument":...}` / `{"arguments":...}` / `content` / numbered lines / arrays) into `{"1":"translation1",...}`.
- On normalization failure, the raw `arguments` are persisted to `<video_dir>/translate/{lang}.normalize-failures.jsonl` so failure-shape distributions can be accumulated.

Background (protocol facts, dead ends, reference-library comparison, open questions) is in [ADR 0004](docs/decisions/0004-translate-tool-loop-normalization.md).

## External runtimes

LLM translation and VoxCPM voice cloning are both provided as servers, but **all models can run locally** — "server" describes the integration style (HTTP), not a cloud requirement.

| Stage | Implementation | How it runs |
| --- | --- | --- |
| separate | demucs-burn (wgpu/Vulkan, htdemucs) | vox-lab release → `data/bin/demucs-wgpu` |
| asr | whisper-vulkan | vox-lab release |
| sf_ocr / asr_ocr | subtitle-finder for keyframes + subtitle-ocr for recognition | vision-lab release → `data/bin/` |
| translate | LLM (OpenAI-compatible protocol) | HTTP server, local (e.g. Ollama `localhost:11434`) or remote |
| tts | VoxCPM voice cloning (timbre set by reference audio) | `cloud` / `voxcpmtorchgradio` via HTTP gradio server; `ggml` / `voxcpm-burn` via local subprocess (migration in progress) |
| mix_audio / mix_video / import | ffmpeg (yt-dlp also needed for remote sources) | System or bundled |

Release assets (three platforms + sha256) are defined as `ReleaseBinSpec` in `packages/core/src/cmd/env/items.rs`; `ld-core::cmd::env` check / ensure handles download, verification, and setting the executable bit. benchmark / research / whisper.cpp have moved to `vox-lab`; LocalDub only keeps release downloads or server calls.

## Other GitHub repository dependencies

Two kinds: compile-time git sources (pinned by `rev` in root `Cargo.toml`) and runtime release assets (`env ensure` downloads them from GitHub Releases).

### Compile-time dependencies

| Repository | Crates used | Purpose |
| --- | --- | --- |
| [`aa-workflow`](https://github.com/Nahida-aa/aa-workflow) | `aa_workflow_core`, `aa_workflow_middlewares` | Durable execution engine (Rust counterpart of TanStack Workflow core engine), "code is DAG" at its core; the only execution path for start / resume |
| [`fnrpc`](https://github.com/Nahida-aa/fnrpc) | `fnrpc`, `fnrpc-axum`, `fnrpc-tauri` | RPC framework; HTTP server and Tauri IPC share the same routes |
| [`vision-lab`](https://github.com/Nahida-aa/vision-lab) | `ocr_types`, `subtitle_ocr_post`, `subtitle_ocr_types`, `subtitle` | OCR types and post-processing |
| [`vox-lab`](https://github.com/Nahida-aa/vox-lab) | `voxcpm-cloud` | HTTP gradio client for VoxCPM voice cloning |
| [`aa-pacer`](https://github.com/Nahida-aa/aa-pacer) | `aa_pacer` | Rate limiting / retry (`Retryer`), extracted from this repo |

The only third-party git dependency is [`specta`](https://github.com/specta-rs/specta) (type binding generation), pinned to one commit to stay in sync with tauri-specta behavior.

### Runtime soft dependencies (GitHub Releases)

| Repository | Binaries downloaded | Purpose |
| --- | --- | --- |
| [`vision-lab`](https://github.com/Nahida-aa/vision-lab) | `subtitle-finder`, `subtitle-ocr`, `subtitle-ocr-post` | Keyframe extraction + subtitle recognition + post-processing |
| [`vox-lab`](https://github.com/Nahida-aa/vox-lab) | `demucs-burn-{tch,wgpu}`, `demucs-wgpu`, `whisper-vulkan`; `demucs-tch-{cpu,cuda}` not released yet | Audio separation + ASR |

The asset manifest (three platforms + sha256) is in `ReleaseBinSpec` in `packages/core/src/cmd/env/items.rs`; version checking and download are handled by `ld-core::cmd::env` check / ensure. On the model side it also depends on [`OpenBMB/VoxCPM`](https://github.com/OpenBMB/VoxCPM) weights and source (`data/models/voxcpm2/`).

Local source clones of these repositories are not read by builds or runtime — only the `rev` in `Cargo.toml` and the release tags matter.

## Configuration

- `input.jsonc` — the effective config (repo root, supports comments); explicit CLI arguments can override its fields.
- `input.example.jsonc` — template example.
- `input.schema.json` — `$schema`, generated by `just gen-input-schema`.
- `<video_dir>/input.json` — persisted config inside a task directory; `resume` first `setCtx`s the current input back into it.

## Development conventions and verification

- Type checks: `cargo check --workspace --tests`, `bun tsc`
- Logging uses tracing; task logs go to `<video_dir>/<id>.log` as `[time] [LEVEL] target: msg`
- Experiments / temporary artifacts go in `packages/tmp/` or `tmp/`, not system `/tmp`
- Full development conventions are in [`AGENTS.md`](AGENTS.md); skill-loading rules are at the top of that file

## Documentation index

- [`AGENTS.md`](AGENTS.md) — development conventions, directory layout, known limits
- [`docs/architecture.md`](docs/architecture.md) — pipeline DAG diagrams and workspace table (note: its "Orchestration" section still describes the three removed execution paths; prefer this README)
- [`docs/workflow/`](docs/workflow/) — engine handover (HANDOVER), integration plan, Phase 2 plan, research
- [`docs/decisions/`](docs/decisions/README.md) — architecture decision records; 0002 (OCR fix output format) and 0004 (translation tool loop) are open
- [`docs/gpu-status.md`](docs/gpu-status.md), [`docs/webgpu-oom.md`](docs/webgpu-oom.md) — GPU compatibility and WebGPU failures
- `.agents/` — hardware compatibility, model device strategy, ASR hallucination-loop fix, Windows path pitfalls, etc.
- [`todo.md`](todo.md) — GUI development plan and remaining TODOs

## Known limitations

- GUI is not guaranteed to work (see above).
- Parallel steps' progress bars, tracing logs, and child-process stderr share a terminal with no coordination, so output interleaves (`.agents/memory/concurrent-progress-logs.md`).
- Hardware compatibility and model device allocation are in `.agents/hardware.local.md` / `.agents/model-strategy.md`; OOM, Whisper hallucination loops, VAD timestamp offsets, etc. are in `AGENTS.md` under Known limits.
- Some historical documents (e.g. the orchestration section of `docs/architecture.md` and `packages/cli/readme.md`) lag behind the Rust implementation; for execution paths and CLI usage, the source and this README are authoritative.
