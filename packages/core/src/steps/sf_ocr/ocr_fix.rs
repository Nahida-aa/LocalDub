//! sf_ocr_fix: 消费 sf_ocr 的 frames.json, 调 subtitle-ocr-post 统合管线 (adjust-box →
//! filter-box → merge → adjust-segment → filter-segment), 再叠加可选 LLM 修正, 写出最终字幕段。
//!
//! 镜像 TS `packages/core/steps/sf_ocr/ocr_fix.ts` (stepSfOcrFix)。
//!
//! 注意: LLM 修正通过 `llm` crate 的 `chat_completions` + `ocr_llm_fix` 实现 (`llmFix=true` 时),
//! 失败时 warn 并保留原文 (不中断 step)。

use crate::cmd::env::input::EnvKey;
use crate::cmd::env::ensure_bin;
use crate::steps::sf_ocr::fix_args::{SfOcrFixDeps, SfOcrFixOutput};
use crate::steps::utils::paths::{sf_ocr_fix, SrtJsonPath};
use crate::steps::utils::{now_iso, set_step_anyhow, StepPatch, StepStatus};
use crate::workflow::step_ctx::{CtxView, StepCtxView};
use std::process::Command;

/// 入口 (镜像 TS `stepSfOcrFix`)。
///
/// 意图面经 `sc.ctx().input()` 取（args / video_dir），事实面由装配层算好注入
/// [`SfOcrFixDeps`]（frames.json + 算好的 source_lang）。
pub async fn step_sf_ocr_fix(
    sc: impl StepCtxView,
    deps: SfOcrFixDeps,
) -> anyhow::Result<SfOcrFixOutput> {
    let input = sc.ctx().input();
    let video_dir = input.video_dir().to_string();
    tracing::info!(target: "sf_ocr_fix", "start");

    let frames_file = deps.frames_path.as_path();
    if !frames_file.exists() {
        return Err(anyhow::anyhow!(
            "frames.json not found: {}; run sf_ocr first",
            frames_file.display()
        ));
    }
    // 画面高度由 `subtitle-ocr-post` 自己从 frames.json 的 meta.video_height 读
    // (v0.1.1 起 subtitle-ocr 识别侧写入), 这里不再传 --video-height, 也不再为拿
    // 分辨率去碰 video_source_path。
    let out_dir = sf_ocr_fix::OutDir::new(&video_dir);
    std::fs::create_dir_all(out_dir.as_path())
        .map_err(|e| anyhow::anyhow!("创建 {} 失败: {}", out_dir.as_path().display(), e))?;

    let args = &input.steps.sf_ocr_fix;

    let bin = ensure_bin(EnvKey::SubtitleOcrPostBin).await.map_err(|e| {
        anyhow::anyhow!(
            "{e}\n若下载失败, 请手动执行: cargo run -p cli -- env --action ensure --targets subtitle_ocr_post_bin"
        )
    })?;

    let post_args = vec![
        "--frames".to_string(),
        frames_file.to_string_lossy().into_owned(),
        "--out".to_string(),
        out_dir.as_path().to_string_lossy().into_owned(),
        "--threshold".to_string(),
        args.adjusted_confidence_threshold.to_string(),
        "--stop-at".to_string(),
        "filter-segment".to_string(),
    ];
    tracing::info!(target: "sf_ocr_fix", "subtitle-ocr-post {}", post_args.join(" "));
    let status = Command::new(&bin)
        .args(&post_args)
        .status()
        .map_err(|e| anyhow::anyhow!("spawn subtitle-ocr-post 失败: {e}"))?;
    if !status.success() {
        return Err(anyhow::anyhow!(
            "subtitle-ocr-post failed with exit code {:?}",
            status.code()
        ));
    }

    let filter_file = sf_ocr_fix::FilterPath::new(&video_dir);
    let filtered: serde_json::Value = {
        let raw = std::fs::read_to_string(filter_file.as_path())
            .map_err(|e| anyhow::anyhow!("读取 {} 失败: {}", filter_file.as_path().display(), e))?;
        serde_json::from_str(&raw)
            .map_err(|e| anyhow::anyhow!("解析 {} 失败: {}", filter_file.as_path().display(), e))?
    };
    let segments = filtered
        .get("result")
        .and_then(|r| r.get("segments"))
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    tracing::info!(target: "sf_ocr_fix",
        "subtitle-ocr-post → {} segments (filtered)",
        segments.len()
    );

    // === LLM 修正 (最后一层修复) ===
    let llm_fix_file = sf_ocr_fix::LlmFixPath::new(&video_dir);
    let mut final_segments = segments.clone();
    if args.llm_fix.llm_fix {
        let src_texts: Vec<String> = segments
            .iter()
            .filter_map(|s| s.get("text").and_then(|t| t.as_str()).map(String::from))
            .collect();
        // 源语言走统一的解析（`<asr>/out.json` > 配置 source_lang > 兜底空串）。
        // 不在这里内联回退链——否则与 `src_language` 各算各的，容易分叉。
        let lang_label = llm::lang_label(deps.source_lang.code());
        let provider = input.llm(&args.llm_fix.provider)?;
        let api_key = provider
            .api_key
            .clone()
            .or_else(config_rs::env::openai_api_key);
        let model = provider.resolve_model(args.llm_fix.model.as_deref(), &args.llm_fix.provider)?;
        tracing::info!(target: "sf_ocr_fix",
            "sf_ocr_fix: LLM 修正 {} segs (model={})",
            src_texts.len(),
            model
        );
        match llm::ocr_llm_fix(&src_texts, &lang_label, &args.llm_fix, &model, &provider.base_url, api_key.as_deref()).await {
            Ok(fixed) => {
                // 逐段回填修正文本 (保持原段结构/时间戳)
                for (seg, text) in final_segments.iter_mut().zip(fixed.into_iter()) {
                    if let Some(obj) = seg.as_object_mut() {
                        obj.insert("text".to_string(), serde_json::Value::String(text));
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "sf_ocr_fix", "sf_ocr_fix LLM 修正失败, 保留原文: {e}");
            }
        }
    }
    if args.llm_fix.llm_fix {
        let texts: Vec<String> = final_segments
            .iter()
            .filter_map(|s| s.get("text").and_then(|t| t.as_str()).map(String::from))
            .collect();
        let out = serde_json::json!({
            "result": {
                "text": texts.join(" "),
                "segments": final_segments,
            }
        });
        let s = serde_json::to_string_pretty(&out)
            .map_err(|e| anyhow::anyhow!("序列化 llm_fix 结果失败: {e}"))?;
        std::fs::write(llm_fix_file.as_path(), s).map_err(|e| {
            anyhow::anyhow!("写入 {} 失败: {}", llm_fix_file.as_path().display(), e)
        })?;
    }

    // 规范化字幕产物（下游 translate/split_audio/mix_video 的唯一契约）——
    // llmFix 与否已由上面消化，这里统一落最终结果。
    let mut srt_segs: Vec<subtitle::SubtitleSegment> = final_segments
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            Some(subtitle::SubtitleSegment {
                idx: (i + 1) as u32,
                text: s.get("text")?.as_str()?.to_string(),
                start_ms: s.get("start_ms")?.as_u64()? as u32,
                end_ms: s.get("end_ms")?.as_u64()? as u32,
            })
        })
        .collect();
    // filter_map 可能跳过非法段，idx 重排为连续 1-based。
    for (i, seg) in srt_segs.iter_mut().enumerate() {
        seg.idx = (i + 1) as u32;
    }
    crate::steps::utils::write_srt_json(sf_ocr_fix::SrtPath::new(&video_dir).as_path(), &srt_segs)?;

    set_step_anyhow(
        &video_dir,
        "sf_ocr_fix",
        StepPatch {
            status: Some(StepStatus::Success),
            completed_at: Some(now_iso()),
            progress: Some(100.0),
            last_message: if args.llm_fix.llm_fix {
                Some(format!("LLM fixed {} segs", segments.len()))
            } else {
                Some(format!("Merged {} segs", segments.len()))
            },
            ..Default::default()
        },
    )?;
    tracing::info!(target: "sf_ocr_fix", "done");
    Ok(SfOcrFixOutput {
        out_dir: out_dir.as_path().to_path_buf(),
        llm_fix_path: args
            .llm_fix
            .llm_fix
            .then(|| llm_fix_file.as_path().to_path_buf()),
        srt_path: sf_ocr_fix::SrtPath::new(&video_dir).as_path().to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steps::sf_ocr::fix_args::OcrFixArgs;
    use serde_json::json;

    fn input_at(input: serde_json::Value) -> crate::input::Input {
        serde_json::from_value(input).unwrap()
    }

    #[tokio::test]
    async fn args_defaults() {
        let input = input_at(json!({"steps": {"sf_ocr_fix": {}}}));
        let cfg = OcrFixArgs::from_input(&input);
        assert_eq!(cfg.adjusted_confidence_threshold, 0.45);
        assert!(!cfg.llm_fix.llm_fix);
    }

    #[tokio::test]
    async fn args_snake_case_and_llm_fix() {
        let input = input_at(json!({"steps": {"sf_ocr_fix": {
            "adjusted_confidence_threshold": 0.6, "llm_fix": true
        }}}));
        let cfg = OcrFixArgs::from_input(&input);
        assert_eq!(cfg.adjusted_confidence_threshold, 0.6);
        assert!(cfg.llm_fix.llm_fix);
    }

    #[tokio::test]
    async fn missing_frames_errors() {
        let dir = std::env::temp_dir()
            .join(format!("ld_sffix_{}", std::process::id()))
            .to_string_lossy()
            .to_string();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input: crate::input::Input = serde_json::from_value(json!({
            "workflow": {"video_dir": dir}
        }))
        .unwrap();
        let wfi = crate::input::workflow_input_for_test(input, "/test/video.mp4", "/test/audio.wav", time::FrameRate::FPS_30, 1000);
        let deps = SfOcrFixDeps::from_input(&wfi);
        let res = step_sf_ocr_fix(
            crate::workflow::step_ctx::MyStepCtx::new("sf_ocr_fix", wfi),
            deps,
        ).await;
        assert!(res.is_err());
        assert!(
            res.unwrap_err().to_string().contains("run sf_ocr first"),
            "应提示先跑 sf_ocr"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
