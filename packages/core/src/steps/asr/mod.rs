//! asr 阶段 (镜像 TS `packages/core/steps/asr/asr.ts`)。
//!
//! 本端口仅实现 ggml 运行时 (whisper.cpp / `whisper-vulkan`), 其余运行时
//! (pytorch / faster-whisper) 按需求暂不移植。

pub mod args;
pub mod fix;
pub mod fix_args;
pub mod out;

use crate::cmd::env::input::EnvKey;
use std::process::Command;

use anyhow::{anyhow, Context};
use config_rs::path::models::whisper_model_path;

use crate::steps::asr::args::{AsrDeps, AsrSourceAudioPath, VadModel};
use crate::steps::asr::out::*;
use crate::steps::utils::paths::asr;
use crate::steps::utils::{
    asr_dir, ensure_dir, ffmpeg, now_iso, set_step_anyhow, StepPatch, StepStatus,
};
use crate::workflow::step_ctx::{CtxView, StepCtxView};

/// 入口 (镜像 TS `stepAsr`)。
///
/// 意图面经 `sc.ctx().input()` 取（args / video_dir），事实面由装配层算好注入
/// [`AsrDeps`]（音源三选一）。
pub async fn step_asr(sc: impl StepCtxView, deps: AsrDeps) -> anyhow::Result<()> {
    let input = sc.ctx().input();
    let video_dir = input.video_dir().to_string();
    tracing::info!(target: "asr", "start");

    set_step_anyhow(
        &video_dir,
        "asr",
        StepPatch {
            last_message: Some("Transcribing...".into()),
            progress: Some(0.0),
            ..Default::default()
        },
    )?;

    let cfg = &input.steps.asr;

    // —— 解析输入音频 (镜像 TS stepAsr 的 useSeparated / mixed / gated 逻辑) ——
    // 跨步骤音源清单见 `AsrDeps`：非分离走 import 的 video_source，分离走
    // separate / separate_after 的人声（gated > mixed > vocals 按存在性仲裁）。
    let (audio_path, using_premixed): (String, bool) = match &deps.audio_path {
        AsrSourceAudioPath::Custom(p) => (p.to_string_lossy().to_string(), false),
        AsrSourceAudioPath::Raw(v) => (v.as_path().to_string_lossy().to_string(), false),
        AsrSourceAudioPath::Separated {
            vocals,
            mixed,
            gated,
        } => {
            // 优先取 separate_after 的 gate / 混音产物，都没有则退回 separate 的纯人声。
            if gated.as_path().exists() {
                (gated.as_path().to_string_lossy().to_string(), true)
            } else if mixed.as_path().exists() {
                (mixed.as_path().to_string_lossy().to_string(), true)
            } else {
                (vocals.as_path().to_string_lossy().to_string(), false)
            }
        }
    };
    if !std::path::Path::new(&audio_path).exists() {
        return Err(anyhow!(
            "ASR input not found: {audio_path}; 如果 asr.useSeparated=true, 请确保 target_3_vocals.wav 存在；如果 asr.useSeparated=false, 请确保 audio_source 存在"
        ));
    }
    if using_premixed {
        tracing::info!(target: "asr", "Using pre-mixed audio: {audio_path}");
    } else if matches!(&deps.audio_path, AsrSourceAudioPath::Separated { .. }) {
        tracing::info!(target: "asr", "No mixed audio found, using vocals-only");
    }

    let runtime = "ggml";
    tracing::info!(target: "asr", "runtime={runtime} device=vulkan");

    // —— 准备 whisper 输入 WAV (已是 .wav 则直接复用, 否则 ffmpeg 转单声道) ——
    let audio_dir = asr_dir(&video_dir);
    ensure_dir(&audio_dir)?;
    let tmp_audio: String = if audio_path.to_lowercase().ends_with(".wav") {
        tracing::info!(target: "asr", "Using existing WAV input: {audio_path}");
        audio_path.clone()
    } else {
        let wav = audio_dir.join("whisper-input.wav");
        ffmpeg(&[
            "-i".into(),
            audio_path.clone(),
            "-ac".into(),
            "1".into(),
            wav.to_string_lossy().to_string(),
        ])
        .context("ffmpeg 转换输入音频为 WAV 失败")?;
        wav.to_string_lossy().to_string()
    };

    let whisper_cli = crate::cmd::env::ensure_bin(EnvKey::WhisperBin).await.map_err(|e| {
        anyhow!(
            "whisper-vulkan 未就绪: {e}\n\
             尝试: cargo run -p cli -- env --action ensure --targets whisper_bin\n\
             (vox-lab 预编译二进制，仓库 Nahida-aa/vox-lab)"
        )
    })?;
    let model = whisper_model_path();
    if !model.exists() {
        return Err(anyhow!(
            "whisper 模型缺失: {}; 请从 huggingface.co/ggerganov/whisper.cpp 下载 ggml-large-v3-turbo.bin 放入 {}",
            model.display(),
            whisper_model_path().parent().unwrap().display()
        ));
    }

    // —— 组装 whisper-cli 参数 (镜像 TS asrWhisperCpp) ——
    // 显式源语言 → whisper `-l`；未配置交给 whisper auto 检测，检测出的语言由
    // `AsrOutput::write` 落进 `<asr>/out.json`（下游统一读那里）。
    let language = input
        .workflow
        .source_lang
        .as_ref()
        .map(|l| l.code().to_string())
        .unwrap_or_else(|| "auto".to_string());

    let mut whisper_args: Vec<String> = vec![
        "-m".into(),
        model.to_string_lossy().to_string(),
        tmp_audio.clone(),
        "-l".into(),
        language.clone(),
        "-t".into(),
        "4".into(),
        "-ojf".into(),
    ];
    if cfg.vad {
        whisper_args.push("--vad".into());
        if let Some(vm) = cfg.vad_model {
            whisper_args.push("-vm".into());
            whisper_args.push(resolve_vad_model(vm));
        }
    }
    push_opt_f64(&mut whisper_args, "vad-threshold", cfg.vad_threshold);
    push_opt_f64(&mut whisper_args, "no-speech-thold", cfg.no_speech_thold);
    push_opt_f64(&mut whisper_args, "temperature", cfg.temperature);
    if cfg.max_len > 0 {
        whisper_args.push("--max-len".into());
        whisper_args.push(cfg.max_len.to_string());
    }
    if let Some(mc) = cfg.max_context {
        whisper_args.push("--max-context".into());
        whisper_args.push(mc.to_string());
    }
    if cfg.split_on_word {
        whisper_args.push("--split-on-word".into());
    }

    tracing::info!(target: "asr",
        "whisper-vulkan -m {} {} -l {} ...",
        model.display(),
        tmp_audio,
        language
    );

    let t0 = std::time::Instant::now();
    // vox-lab release zip 把 libwhisper/libggml/libparakeet .so 与二进制同目录,
    // 需注入 LD_LIBRARY_PATH 指向该目录才能命中 (dir_layout = bin_dir/whisper-vulkan/;
    // 兼容旧平铺 = bin_dir)。镜像 demucs-tch 的 libtorch 处理。
    let mut cmd = Command::new(&whisper_cli);
    cmd.args(&whisper_args);
    #[cfg(target_os = "linux")]
    {
        let lib_dir = whisper_cli
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
        let lib_path = if existing.is_empty() {
            lib_dir.to_string_lossy().into_owned()
        } else {
            format!("{}:{}", lib_dir.display(), existing)
        };
        cmd.env("LD_LIBRARY_PATH", lib_path);
    }
    let status = cmd
        .status()
        .map_err(|e| anyhow!("spawn whisper-vulkan 失败: {e}"))?;
    let elapsed_sec = t0.elapsed().as_secs_f64();
    if !status.success() {
        return Err(anyhow!(
            "whisper-vulkan failed with exit code {:?}",
            status.code()
        ));
    }

    // —— 读取 whisper 生成的 JSON (<tmpAudio>.json) ——
    let whisper_json = format!("{tmp_audio}.json");
    if !std::path::Path::new(&whisper_json).exists() {
        return Err(anyhow!("whisper-cli did not produce {whisper_json}"));
    }
    let raw_text = std::fs::read_to_string(&whisper_json)
        .with_context(|| format!("读取 {whisper_json} 失败"))?;
    let raw: WhisperJson = serde_json::from_str(&raw_text)
        .with_context(|| format!("解析 whisper JSON 失败: {whisper_json}"))?;

    // —— 归档: 把 whisper 原始输出 (<input>.wav.json) 移动到 asr/ 下 ——
    // whisper-cli 把原始 JSON 写在输入音频旁 (separate_after/), 解析完后搬进 asr/
    // 便于与 asr.json 同目录归档/分析; 文件名保持原样 (如 target_3_vocals_mixed.wav.json)。
    if let Some(name) = std::path::Path::new(&whisper_json).file_name() {
        let dst = audio_dir.join(name);
        let src_path = std::path::Path::new(&whisper_json);
        if dst != src_path {
            let _ = std::fs::remove_file(&dst); // 跨平台安全: 先清目标再 rename
            match std::fs::rename(src_path, &dst) {
                Ok(()) => {
                    tracing::info!(target: "asr", "whisper 原始 JSON 已移到 asr/{}", name.to_string_lossy())
                }
                Err(e) => {
                    tracing::warn!(target: "asr", "移动 whisper 原始 JSON 到 asr/ 失败 (已忽略): {e}")
                }
            }
        }
    }

    let detected_language = if raw.result.language.is_empty() {
        "auto".to_string()
    } else {
        raw.result.language.clone()
    };

    // whisper.cpp `-ojf` 的 transcription 为段数组
    let transcription = raw.transcription.clone();

    let emit_words = cfg.words_output;

    let segments: Vec<AsrSegment> = transcription
        .iter()
        .map(|s| {
            let start_ms = s.offsets.from;
            let end_ms = s.offsets.to;
            let mut seg = AsrSegment {
                text: s.text.trim().to_string(),
                start_ms,
                end_ms,
                words: None,
                confidence: None,
            };
            if emit_words {
                let raw_words: Vec<AsrWord> = s
                    .tokens
                    .iter()
                    .filter(|t| {
                        let txt = t.text.trim();
                        !txt.is_empty() && !txt.starts_with('[') && t.offsets.from != 0
                    })
                    .map(|t| AsrWord {
                        word: t.text.trim().to_string(),
                        start: t.offsets.from,
                        end: t.offsets.to,
                        probability: t.p,
                    })
                    .collect();
                if !raw_words.is_empty() {
                    let offset = start_ms as i64 - raw_words[0].start as i64;
                    if offset.abs() > 500 {
                        tracing::info!(target: "asr",
                            "[ASR] VAD word timestamp shift: {} words offset by {}ms",
                            raw_words.len(),
                            offset
                        );
                    }
                    let mut shifted = raw_words;
                    for w in &mut shifted {
                        w.start = ((w.start as i64 + offset).max(0)) as u32;
                        w.end = ((w.end as i64 + offset).max(0)) as u32;
                    }
                    let probs: Vec<f64> = shifted
                        .iter()
                        .map(|w| w.probability)
                        .filter(|p| *p >= 0.0)
                        .collect();
                    if !probs.is_empty() {
                        let sum: f64 = probs.iter().sum();
                        let min = probs.iter().cloned().fold(f64::INFINITY, f64::min);
                        seg.confidence = Some(AsrConfidence {
                            avg: (sum / probs.len() as f64),
                            min,
                        });
                    }
                    seg.words = Some(shifted);
                }
            }
            seg
        })
        .collect();

    let text = segments
        .iter()
        .map(|s| s.text.clone())
        .collect::<Vec<_>>()
        .join(" ");

    let last_end_ms = segments.last().map(|s| s.end_ms).unwrap_or(0);
    let rtf = if elapsed_sec > 0.0 && last_end_ms > 0 {
        elapsed_sec / (last_end_ms as f64 / 1000.0)
    } else {
        0.0
    };

    let asr_output = AsrResult {
        result: AsrResultBody { text, segments },
        meta: AsrResultMeta {
            audio_duration: last_end_ms,
            device: "vulkan".into(),
            detected_language: Some(detected_language.clone()),
            engine: "whisper.cpp".into(),
            model: model.to_string_lossy().to_string(),
            args: serde_json::to_value(&cfg).ok(),
            input_audio: audio_path.clone(),
            rtf,
        },
    };

    // 写回 asr/asr.json（与 AsrFixDeps 共用 AsrPath::new，拼法单一来源）
    let asr_file = asr::AsrPath::new(&video_dir).as_path().to_path_buf();
    let json = serde_json::to_string_pretty(&asr_output)
        .map_err(|e| anyhow!("序列化 asr 结果失败: {e}"))?;
    std::fs::write(&asr_file, json).with_context(|| format!("写入 {} 失败", asr_file.display()))?;

    // 持久化检测到的语言到 <asr>/out.json (镜像 TS setCtx asr_language)
    AsrOutput::write(&video_dir, &detected_language)?;

    // —— 幻觉段后处理 (所有路径 shared) ——
    postprocess_hallucination(&asr_file, &audio_path)?;

    tracing::info!(target: "asr",
        "Transcribed in {:.1}s, RTF {:.3}, language {}",
        elapsed_sec, rtf, detected_language
    );

    set_step_anyhow(
        &video_dir,
        "asr",
        StepPatch {
            status: Some(StepStatus::Success),
            completed_at: Some(now_iso()),
            progress: Some(100.0),
            last_message: Some("Transcribed".into()),
            ..Default::default()
        },
    )?;

    Ok(())
}

/// 把可选 f64 参数以 `--kebab`state数值等于默认值时也追加, 与 TS 行为一致)。
fn push_opt_f64(args: &mut Vec<String>, flag: &str, v: f64) {
    args.push(format!("--{flag}"));
    args.push(v.to_string());
}

/// 解析 VAD 模型实际文件路径 (镜像 TS `resolveVadModel` 的候选逻辑, 简化版)。
fn resolve_vad_model(vm: VadModel) -> String {
    let candidates: &[&str] = match vm {
        VadModel::SileroV5 => &["silero-v5.1.2", "silero-vad-v5"],
        VadModel::SileroV6 => &["silero-v6.2.0", "silero-vad-v6"],
    };
    let search_dirs = [
        dirs_home().join(".cache").join("pywhispercpp"),
        config_rs::root::repo_root()
            .join("submodule")
            .join("whisper.cpp")
            .join("models"),
    ];
    for dir in &search_dirs {
        for c in candidates {
            let p = dir.join(format!("ggml-{c}.bin"));
            if p.exists() {
                return p.to_string_lossy().to_string();
            }
            // fallback: 允许版本化文件名
            if let Ok(entries) = std::fs::read_dir(dir) {
                for e in entries.flatten() {
                    let fname = e.file_name().to_string_lossy().to_string();
                    if fname.starts_with("ggml-")
                        && fname.ends_with(".bin")
                        && (fname.contains(c) || fname.contains(&c.split('.').next().unwrap_or("")))
                    {
                        return e.path().to_string_lossy().to_string();
                    }
                }
            }
        }
    }
    // 回退: 直接给出首选候选路径 (运行时 whisper 会报缺失)
    search_dirs[1]
        .join(format!("ggml-{}.bin", candidates[0]))
        .to_string_lossy()
        .to_string()
}

fn dirs_home() -> std::path::PathBuf {
    std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// 幻觉段后处理:
/// 1. 过滤 start_ms >= 音频时长 或 end_ms <= 0 的段
/// 2. 末尾段 RMS 过低则判为幻觉剔除
fn postprocess_hallucination(asr_file: &std::path::Path, audio_path: &str) -> anyhow::Result<()> {
    let raw = std::fs::read_to_string(asr_file)
        .with_context(|| format!("读取 {} 失败", asr_file.display()))?;
    let mut data: AsrResult =
        serde_json::from_str(&raw).with_context(|| format!("解析 {} 失败", asr_file.display()))?;

    let duration_ms = data.meta.audio_duration;
    if duration_ms > 0 && !data.result.segments.is_empty() {
        let before = data.result.segments.len();
        data.result
            .segments
            .retain(|u| u.start_ms < duration_ms && u.end_ms > 0);
        if data.result.segments.len() < before {
            let removed = before - data.result.segments.len();
            tracing::info!(target: "asr",
                "Removed {removed} hallucinated segment(s) (start >= {duration_ms}ms or end <= 0ms)"
            );
        }
    }

    // 末尾段 RMS 能量检测
    if let Some(last) = data.result.segments.last().cloned() {
        if std::path::Path::new(audio_path).exists() {
            let rms = segment_rms(audio_path, last.start_ms, last.end_ms);
            tracing::info!(target: "asr", "Last segment RMS: {rms:.5}");
            if rms > 0.0 && rms < 0.005 {
                if let Some(removed) = data.result.segments.pop() {
                    tracing::info!(target: "asr",
                        "Removed low-energy hallucinated segment \"{}\" (RMS={:.5})",
                        &removed.text.chars().take(30).collect::<String>(),
                        rms
                    );
                }
            }
        }
    }

    let json =
        serde_json::to_string_pretty(&data).map_err(|e| anyhow!("序列化 asr 结果失败: {e}"))?;
    std::fs::write(asr_file, json).with_context(|| format!("写回 {} 失败", asr_file.display()))?;
    Ok(())
}

/// 取某时间区间的 RMS 能量 (linear), 通过 ffmpeg astats 解析 (镜像 TS `segmentRms`)。
///
/// 返回 linear RMS; 解析失败返回 0。
fn segment_rms(audio_path: &str, start_ms: u32, end_ms: u32) -> f64 {
    let args = [
        "-y".to_string(),
        "-i".to_string(),
        audio_path.to_string(),
        "-ss".to_string(),
        (start_ms as f64 / 1000.0).to_string(),
        "-to".to_string(),
        (end_ms as f64 / 1000.0).to_string(),
        "-af".to_string(),
        "astats=metadata=1:reset=1,ametadata=print:key=lavfi.astats.Overall.RMS_level:file=-"
            .to_string(),
        "-f".to_string(),
        "null".to_string(),
        "-".to_string(),
    ];
    let bin = ffmpeg_bin();
    let out = Command::new(&bin).args(&args).output();
    let Ok(out) = out else {
        return 0.0;
    };
    if !out.status.success() {
        return 0.0;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    // 解析 `lavfi.astats.Overall.RMS_level=<dB>` (无 regex 依赖)
    if let Some(pos) = stderr.find("lavfi.astats.Overall.RMS_level=") {
        let rest = &stderr[pos + "lavfi.astats.Overall.RMS_level=".len()..];
        let token = rest
            .split(|c: char| !(c.is_ascii_digit() || c == '-' || c == '.'))
            .next()
            .unwrap_or("");
        if let Ok(db) = token.parse::<f64>() {
            // dB -> linear: 10^(dB/20)
            return 10f64.powf(db / 20.0);
        }
    }
    0.0
}

fn ffmpeg_bin() -> String {
    // 复用 utils::ffmpeg 的查找逻辑: 优先 PATH 中的 ffmpeg
    std::env::var("FFMPEG_BIN")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "ffmpeg".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steps::asr::args::AsrArgs;
    use crate::steps::asr::fix_args::AsrFixArgs;
    use serde_json::json;

    /// 铺一个独立任务目录（同进程测试并行，共享目录会互相踩），返回 `(dir, input)`。
    fn test_input(input: serde_json::Value) -> (String, crate::input::Input) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir()
            .join(format!(
                "ld_asr_test_{}_{}",
                std::process::id(),
                SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ))
            .to_string_lossy()
            .to_string();
        let input = crate::state::write_fixture(
            &dir,
            json!({
                "workflow": {"id":"t","video_dir":dir,"url":"http://e","source":"remote",
                         "status":"running","created_at":"2024-01-01T00:00:00Z"},
                "input": input,
                "output_mode": "dub"
            }),
        );
        (dir, input)
    }

    #[tokio::test]
    async fn asr_args_defaults() {
        let a = AsrArgs::default();
        assert!(!a.use_separated);
        assert_eq!(a.vad_threshold, 0.5);
        assert_eq!(a.no_speech_thold, 0.6);
        assert_eq!(a.temperature, 0.0);
        assert!(!a.vad);
        assert_eq!(a.max_context, None, "默认不传 -mc，沿用 whisper.cpp 默认 -1");
    }

    #[test]
    fn asr_max_context_parses_from_input() {
        let a: AsrArgs = serde_json::from_value(json!({"max_context": 0})).unwrap();
        assert_eq!(a.max_context, Some(0));
        let a: AsrArgs = serde_json::from_value(json!({"max_context": null})).unwrap();
        assert_eq!(a.max_context, None);
        let a: AsrArgs = serde_json::from_value(json!({})).unwrap();
        assert_eq!(a.max_context, None);
    }

    #[tokio::test]
    async fn asr_fix_args_defaults() {
        let a = AsrFixArgs::default();
        assert!(!a.llm_fix.llm_fix);
    }

    #[tokio::test]
    async fn step_asr_missing_input_errors() {
        // use_separated=false 且 video_source 不存在 → 报错 (不静默跳过)
        let (_dir, input) = test_input(json!({"steps": {"asr": {"use_separated": false}}}));
        let wfi = crate::input::workflow_input_for_test(input, "/test/video.mp4", "/test/audio.wav", time::FrameRate::FPS_30, 1000);
        let deps = AsrDeps::from_input(&wfi);
        let r = step_asr(crate::workflow::step_ctx::MyStepCtx::new("asr", wfi), deps).await;
        assert!(r.is_err(), "video source 缺失应报错");
        assert!(r.unwrap_err().to_string().contains("ASR input not found"));
    }

    #[test]
    fn asr_input_resolves_audio_source_by_cfg() {
        // 镜像 TS asr.ts:30: vocalAudioPath 仅在 useSeparated=true 时覆盖 separate 人声;
        // useSeparated=false 时忽略它、走 import 的 video_source。
        // 音源是「多选一」的纯声明，不触达磁盘，故不需要真实目录。
        let (dir, _input) = test_input(json!({}));
        let deps_of = |steps: serde_json::Value| -> AsrDeps {
            let input: crate::input::Input = serde_json::from_value(json!({
                "workflow": {"video_dir": dir},
                "steps": {"asr": steps}
            }))
            .unwrap();
            AsrDeps::from_input(&crate::input::workflow_input_for_test(input, "/test/video.mp4", "/test/audio.wav", time::FrameRate::FPS_30, 1000))
        };

        match deps_of(json!({"use_separated": true, "vocal_audio_path": "/custom/vocals.wav"})).audio_path {
            AsrSourceAudioPath::Custom(p) => {
                assert_eq!(p, std::path::PathBuf::from("/custom/vocals.wav"))
            }
            other => panic!("use_separated+custom 应产出 Custom, 实际 {other:?}"),
        }

        match deps_of(json!({"use_separated": true})).audio_path {
            AsrSourceAudioPath::Separated { .. } => {}
            other => panic!("use_separated 应产出 Separated, 实际 {other:?}"),
        }

        // use_separated=false → 从 WorkflowInput 内存事实取路径（夹具值）
        match deps_of(json!({"use_separated": false})).audio_path {
            AsrSourceAudioPath::Raw(p) => {
                assert_eq!(p.as_path(), std::path::Path::new("/test/video.mp4"))
            }
            other => panic!("useSeparated=false 应产出 Raw, 实际 {other:?}"),
        }
    }
}
