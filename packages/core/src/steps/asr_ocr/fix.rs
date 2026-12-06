//! asr_ocr_fix: Fuse ASR + OCR (mirrors TS `stepAsrOcrFix`).
//!
//! Pipeline (in-process using `subtitle-ocr-post`):
//!   1. (Optional) Resample: collect candidate timestamps, extract frames, OCR via subtitle-ocr bin, merge
//!   2. adjust-box → filter-box → merge → adjust-segment → filter-segment
//!   3. ASR boundary alignment (step 6)
//!   4. fixOverlap + final dedup (step 7)
//!   5. Optional LLM fix (step 8)

use crate::cmd::env::input::EnvKey;
use crate::cmd::env::ensure_bin;
use crate::steps::asr_ocr::fix_args::{AsrOcrFixArgs, AsrOcrFixDeps, AsrOcrFixOutput};
use crate::steps::asr_ocr::pre_out::AsrSplitResult;
use crate::steps::utils::paths::{asr_ocr_fix, SrtJsonPath};
use crate::steps::utils::{
    asr_ocr_fix_dir, now_iso, probe_video_resolution, set_step_anyhow, StepPatch, StepStatus,
};
use crate::workflow::step_ctx::{CtxView, StepCtxView};
use anyhow::Result;
// 字幕 OCR 产物/管线类型（FrameResult / OcrSegment / OcrFramesResult / compute_box_* /
// edit_distance）已迁到 subtitle-ocr-types；纯字幕领域 SubtitleSegment 的权威来源是
// subtitle crate。注意：asr_ocr::pre 另有本地 SubtitleSegment（ASR 域），与本处 OCR 域
// 的不是同一类型，不要混用。
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use subtitle::SubtitleSegment;
use subtitle_ocr_post::{
    merge_frames, ocr_frames_adjust_box, ocr_frames_filter_box, ocr_segment_adjust,
    ocr_segment_filter_with_meta, BoxAdjustedArgs, MergeFramesArgs, OcrSegmentAdjustArgs,
    OcrSegmentWithAdjust,
};
use subtitle_ocr_types::{
    compute_box_x_stats, compute_box_y_stats, edit_distance, FrameResult, OcrFramesResult,
    OcrSegment,
};
use tracing::info;
mod merge_util;
use merge_util::fix_overlap;

/// Helper: read JSON file.
fn read_json_file<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let raw = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw)?)
}

/// Helper: write JSON file (pretty).
fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let json = serde_json::to_string_pretty(value)?;
    fs::write(path, json)?;
    Ok(())
}

/// Step 6: ASR boundary alignment result.
#[derive(Debug, Clone, Deserialize, Serialize)]
struct AsrOcrMergedResult {
    audio_info: AudioInfo,
    #[serde(rename = "_engine")]
    engine: String,
    #[serde(rename = "_fusion_params")]
    fusion_params: serde_json::Value,
    result: AsrOcrMergedBody,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
struct AudioInfo {
    duration: u64,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
struct AsrOcrMergedBody {
    text: String,
    segments: Vec<OcrSegment>,
}

/// Step 7: Fused result.
#[derive(Debug, Clone, Deserialize, Serialize)]
struct AsrOcrFusedResult {
    #[serde(rename = "_engine")]
    engine: String,
    #[serde(rename = "_fusion_params")]
    fusion_params: serde_json::Value,
    result: AsrOcrFusedBody,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
struct AsrOcrFusedBody {
    text: String,
    segments: Vec<OcrSegment>,
}

/// Step 1 (optional): Resample - extract additional frames at isolated high-confidence frames.
async fn maybe_resample(
    video_path: &str,
    ocr_frames: &OcrFramesResult,
    out_dir: &Path,
    args: &AsrOcrFixArgs,
) -> Result<(OcrFramesResult, bool)> {
    // bool = 是否实际执行了重采样（决定了 ocr_frames.json / resampled_frames/ 是否产出）
    if !args.is_resample {
        return Ok((ocr_frames.clone(), false));
    }

    // Collect candidate timestamps (from resample.ts logic)
    let frames = &ocr_frames.frames;
    const RESAMPLE_CONF_THRESH: f64 = 0.6;
    const RESAMPLE_STEP_MS: u64 = 100;
    const RESAMPLE_RANGE_MS: u64 = 500;

    let has_nearby_same_text = |raw_frames: &[FrameResult], i: usize, f: &FrameResult| -> bool {
        raw_frames.iter().enumerate().any(|(j, other)| {
            j != i
                && other.text == f.text
                && (other.timestamp as i64 - f.timestamp as i64).abs() <= RESAMPLE_RANGE_MS as i64
        })
    };

    let mut candidate_ts = HashSet::new();
    for (i, f) in frames.iter().enumerate() {
        if f.text.is_empty() || f.text_confidence < RESAMPLE_CONF_THRESH {
            continue;
        }
        if has_nearby_same_text(frames, i, f) {
            continue;
        }
        // In ±RESAMPLE_RANGE_MS, step by RESAMPLE_STEP_MS
        let start = f.timestamp.saturating_sub(RESAMPLE_RANGE_MS);
        let end = f.timestamp + RESAMPLE_RANGE_MS;
        let mut t = start;
        while t <= end {
            candidate_ts.insert(t);
            t += RESAMPLE_STEP_MS;
        }
    }

    let existing_ts: HashSet<u64> = frames.iter().map(|f| f.timestamp).collect();
    let mut new_ts: Vec<u64> = candidate_ts
        .into_iter()
        .filter(|t| !existing_ts.contains(t))
        .collect();
    if new_ts.is_empty() {
        info!(target: "asr_ocr", "Resample: no new candidates");
        return Ok((ocr_frames.clone(), false));
    }
    new_ts.sort_unstable();

    // Extract frames to resampled_frames/
    let resample_dir = out_dir.join("resampled_frames");
    fs::create_dir_all(&resample_dir)?;

    let mut extract_count = 0;
    for ms in &new_ts {
        let frame_path = resample_dir.join(format!("{:07}.jpg", ms));
        let ffmpeg_args = vec![
            "-ss".into(),
            format!("{:.3}", *ms as f64 / 1000.0),
            "-i".into(),
            video_path.to_string(),
            "-frames:v".into(),
            "1".into(),
            "-qscale:v".into(),
            "2".into(),
            frame_path.to_string_lossy().into_owned(),
        ];
        if crate::steps::utils::ffmpeg(&ffmpeg_args).is_ok() {
            extract_count += 1;
        }
    }
    info!(target: "asr_ocr", "Resample: extracted {} frames", extract_count);

    if extract_count == 0 {
        return Ok((ocr_frames.clone(), false));
    }

    // OCR the resampled frames using subtitle-ocr bin
    let bin = ensure_bin(EnvKey::SubtitleOcrBin).await.map_err(|e| {
        anyhow::anyhow!(
            "{e}\nIf download fails, run: cargo run -p cli -- env --action ensure --targets subtitle_ocr_bin"
        )
    })?;

    let resample_out = out_dir.join("resampled_frames.json");
    let mut cmd = Command::new(&bin);
    cmd.arg("--dir").arg(&resample_dir);
    cmd.arg("--out").arg(&resample_out);
    cmd.arg("--text-confidence-threshold").arg("0.45");
    let status = cmd.status()?;
    if !status.success() {
        return Err(anyhow::anyhow!("resample subtitle-ocr failed"));
    }

    let resampled_data: OcrFramesResult = read_json_file(&resample_out)?;
    let mut merged_frames = frames.clone();
    merged_frames.extend(resampled_data.frames);
    merged_frames.sort_by_key(|f| f.timestamp);

    // Write merged frames to out_dir/ocr_frames.json
    let merged = OcrFramesResult {
        frames: merged_frames,
        meta: ocr_frames.meta.clone(),
    };
    write_json_file(&out_dir.join("ocr_frames.json"), &merged)?;

    Ok((merged, true))
}

/// Final dedup: adjacent same text within 2000ms → merge.
fn final_dedup(segs: Vec<OcrSegment>) -> Vec<OcrSegment> {
    let mut merged: Vec<OcrSegment> = Vec::new();
    for s in segs {
        if let Some(prev) = merged.last_mut() {
            if prev.base.text.trim() == s.base.text.trim()
                && s.base.start_ms.saturating_sub(prev.base.end_ms) <= 2000
            {
                prev.base.end_ms = s.base.end_ms;
                prev.text_confidence = (prev.text_confidence + s.text_confidence) / 2.0;
                continue;
            }
        }
        merged.push(s);
    }
    merged
}

/// Entry point (mirrors TS `stepAsrOcrFix`).
///
/// 意图面经 `sc.ctx().input()` 取（args / video_dir / max_advance_ms），事实面由装配层
/// 算好注入 [`AsrOcrFixDeps`]（两条上游产物 + 算好的 source_lang）。
pub async fn step_asr_ocr_fix(
    sc: impl StepCtxView,
    deps: AsrOcrFixDeps,
) -> Result<AsrOcrFixOutput> {
    let input = sc.ctx().input();
    let video_dir = input.video_dir().to_string();
    info!(target: "asr_ocr", "step_asr_ocr_fix: start");

    set_step_anyhow(
        &video_dir,
        "asr_ocr_fix",
        StepPatch {
            last_message: Some("Fusing ASR + OCR...".into()),
            progress: Some(0.0),
            ..Default::default()
        },
    )?;

    let args = &input.steps.asr_ocr_fix;
    let out_dir = asr_ocr_fix_dir(&video_dir);
    fs::create_dir_all(&out_dir)?;

    if !deps.asr_ocr_pre_asr_split_path.as_path().exists() {
        return Err(anyhow::anyhow!(
            "asr_split.json not found, run asr_ocr_pre first"
        ));
    }
    if !deps.ocr_frames_path.as_path().exists() {
        return Err(anyhow::anyhow!("frames.json not found, run asr_ocr first"));
    }

    let asr_split_data: AsrSplitResult =
        AsrSplitResult::read(deps.asr_ocr_pre_asr_split_path.as_path())?;
    let ocr_frames_data: OcrFramesResult = read_json_file(deps.ocr_frames_path.as_path())?;

    // 原始 ASR 段数由 asr_ocr_pre 顺手记进了 split 的 meta，无需回读 `asr/asr.json`。
    let asr_raw_len = asr_split_data.meta.original_segments_count;
    let asr_segs = asr_split_data.result.segments.clone();

    // Step 1: Optional resample
    let (ocr_frames, did_resample) =
        maybe_resample(&input.video_source_path, &ocr_frames_data, &out_dir, &args).await?;
    let frames = &ocr_frames.frames;

    // --- Pipeline: adjust-box → filter-box → merge → adjust-segment → filter-segment ---
    // 1. adjust-box
    let y_stats = compute_box_y_stats(frames);
    let x_stats = compute_box_x_stats(frames);
    let box_args = BoxAdjustedArgs {
        box_adjusted_threshold: Some(args.ocr_fix.box_adjusted_threshold as f32),
    };
    let adjust_result = ocr_frames_adjust_box(frames, &y_stats, &x_stats, &box_args);
    write_json_file(&out_dir.join("frames_box_adjust.json"), &adjust_result)?;

    // 2. filter-box
    let filtered = ocr_frames_filter_box(&adjust_result.frames);
    write_json_file(&out_dir.join("frames_box_filter.json"), &filtered)?;

    // 3. merge
    let merge_args = MergeFramesArgs {
        is_merge_substring: Some(args.ocr_fix.is_merge_substring),
        dedup_edit_distance: Some(args.ocr_fix.dedup_edit_distance),
        // 断段三参数不透传，走库内默认（两帧 6000 / 系数 4.0 / 多帧硬上限 5000）。
        ..MergeFramesArgs::default()
    };
    let merged = merge_frames(&filtered.frames, &merge_args);
    write_json_file(&out_dir.join("frames_merged.json"), &merged)?;

    // 4. adjust-segment
    // 高度优先读 frames.json 的 meta.video_height (识别侧 v0.1.1+ 写入, 与 y_range
    // 同坐标系)。仅老产物 (v0.1.0-) 缺该字段 → None, 回退 ffprobe 视频。
    // (sf_ocr_fix 走 CLI 二进制, 由 post 自己读; 这里是 in-process 调库函数, 必须自己给。)
    let video_height = match ocr_frames.meta.video_height {
        Some(h) => h,
        None => probe_video_resolution(&input.video_source_path).1,
    };
    let y_stats2 = compute_box_y_stats(&filtered.frames);
    let seg_args = OcrSegmentAdjustArgs {
        iso_threshold_ms: Some(args.ocr_fix.iso_threshold_ms as u64),
        adjust_y_weight: Some(args.ocr_fix.adjust_y_weight as f32),
        adjust_iso_weight: Some(args.ocr_fix.adjust_iso_weight as f32),
        adjust_y_factor: Some(args.ocr_fix.adjust_y_factor as f32),
    };
    let seg_adjust: Vec<OcrSegmentWithAdjust> = ocr_segment_adjust(
        &merged.segments,
        &filtered.frames,
        &y_stats2,
        video_height as f32,
        &seg_args,
    );
    write_json_file(&out_dir.join("segment_adjust.json"), &seg_adjust)?;

    // 5. filter-segment
    let seg_filter = ocr_segment_filter_with_meta(
        &seg_adjust,
        args.ocr_fix.adjusted_confidence_threshold as f32,
    );
    write_json_file(&out_dir.join("segment_filter.json"), &seg_filter)?;

    // === Step 6: ASR boundary alignment ===
    // For each OCR segment, find best overlapping ASR segment, use ASR's start/end as new boundaries
    let asr_ocr_segs: Vec<OcrSegment> = seg_filter
        .result
        .segments
        .iter()
        .map(|seg| {
            // 仅在文本匹配 (edit_distance ≤ 2, 与 fixOverlap 同款门槛) 时, 才把 OCR 段
            // 边界吸附到 ASR 边界; 文本不匹配则保留 OCR 自身时间, 避免把不同字幕段
            // 一并塌缩到同一个 ASR 段的时间范围。
            let mut best_asr: Option<&SubtitleSegment> = None;
            let mut best_overlap = 0;
            for asr in &asr_segs {
                if edit_distance(&seg.base.base.text, &asr.text) > 2 {
                    continue;
                }
                let overlap = if seg.base.base.start_ms == seg.base.base.end_ms {
                    if seg.base.base.start_ms >= asr.start_ms
                        && seg.base.base.start_ms <= asr.end_ms
                    {
                        1
                    } else {
                        0
                    }
                } else {
                    let ov = seg
                        .base
                        .base
                        .end_ms
                        .min(asr.end_ms)
                        .saturating_sub(seg.base.base.start_ms.max(asr.start_ms));
                    if ov > 0 {
                        ov
                    } else {
                        0
                    }
                };
                if overlap > best_overlap {
                    best_overlap = overlap;
                    best_asr = Some(asr);
                }
            }
            let mut s = seg.clone();
            if let Some(a) = best_asr {
                s.base.base.start_ms = a.start_ms;
                s.base.base.end_ms = a.end_ms;
            }
            // Convert OcrSegmentWithAdjust -> OcrSegment
            OcrSegment {
                base: s.base.base.clone(),
                y_range: s.base.y_range,
                text_confidence: s.base.text_confidence,
                frame_count: s.base.frame_count,
                frames: s.base.frames.clone(),
            }
        })
        .collect();

    let asr_ocr_text = asr_ocr_segs
        .iter()
        .map(|s| s.base.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let merged_result = AsrOcrMergedResult {
        audio_info: AudioInfo {
            duration: asr_ocr_segs
                .last()
                .map(|s| s.base.end_ms as u64)
                .unwrap_or(0),
        },
        engine: "asr_ocr".into(),
        fusion_params: serde_json::json!({
            "strategy": "end2fps",
            "ocrCalls": asr_ocr_segs.len(),
            "asrSegs": asr_raw_len,
            "asrSplits": asr_segs.len(),
        }),
        result: AsrOcrMergedBody {
            text: asr_ocr_text,
            segments: asr_ocr_segs.clone(),
        },
    };
    write_json_file(&out_dir.join("asr_ocr_merged.json"), &merged_result)?;

    // === Step 7: fixOverlap + final dedup ===
    let max_advance_ms = input.steps.mix_audio.max_advance_ms as u32;
    // Convert OcrSegmentWithAdjust to OcrSegment for fix_overlap
    let ocr_segs_for_fix: Vec<OcrSegment> = seg_filter
        .result
        .segments
        .iter()
        .map(|s| OcrSegment {
            base: s.base.base.clone(),
            y_range: s.base.y_range,
            text_confidence: s.base.text_confidence,
            frame_count: s.base.frame_count,
            frames: s.base.frames.clone(),
        })
        .collect();
    let fix = fix_overlap(&asr_ocr_segs, frames, &ocr_segs_for_fix, max_advance_ms);
    let deduped = final_dedup(fix);

    let fix_text = deduped
        .iter()
        .map(|s| s.base.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let fused_result = AsrOcrFusedResult {
        engine: "asr_ocr".into(),
        fusion_params: serde_json::json!({
            "strategy": "end2fps",
            "maxAdvanceMs": max_advance_ms,
            "ocrCalls": seg_filter.meta.segment_count,
            "asrSegs": asr_raw_len,
            "asrSplits": asr_segs.len(),
            "fixSegs": deduped.len(),
        }),
        result: AsrOcrFusedBody {
            text: fix_text,
            segments: deduped,
        },
    };
    write_json_file(&out_dir.join("asr_ocr_fused.json"), &fused_result)?;

    // === Step 8 (optional): LLM fix ===
    let mut final_segments = fused_result.result.segments.clone();
    let mut llm_fix_written = false;
    if args.ocr_fix.llm_fix.llm_fix {
        let src_texts: Vec<String> = final_segments.iter().map(|s| s.base.text.clone()).collect();
        // 源语言走统一的解析（`<asr>/out.json` > 配置 source_lang > 兜底空串）。
        // 不在这里内联回退链——否则与 `src_language` 各算各的，容易分叉。
        let lang_label = llm::lang_label(deps.source_lang.code());
        let provider = input.llm(&args.ocr_fix.llm_fix.provider)?;
        let api_key = provider
            .api_key
            .clone()
            .or_else(config_rs::env::openai_api_key);
        let model = provider.resolve_model(args.ocr_fix.llm_fix.model.as_deref(), &args.ocr_fix.llm_fix.provider)?;
        info!(target: "asr_ocr",
            "asr_ocr_fix: LLM fix {} segs (model={})", src_texts.len(), model
        );
        match llm::ocr_llm_fix(&src_texts, &lang_label, &args.ocr_fix.llm_fix, &model, &provider.base_url, api_key.as_deref()).await {
            Ok(fixed) => {
                for (seg, text) in final_segments.iter_mut().zip(fixed) {
                    seg.base.text = text;
                }
                let llm_text = final_segments
                    .iter()
                    .map(|s| s.base.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let llm_result = serde_json::json!({
                    "result": {
                        "text": llm_text,
                        "segments": final_segments,
                    }
                });
                write_json_file(&out_dir.join("asr_ocr_fused_llm_fix.json"), &llm_result)?;
                llm_fix_written = true;
            }
            Err(e) => {
                tracing::warn!(target: "asr_ocr", "asr_ocr_fix LLM fix failed, keeping original: {e}");
            }
        }
    }

    // 规范化字幕产物（下游 translate/split_audio/mix_video 的唯一契约）——
    // llmFix 与否已由上面消化，这里统一落最终结果。
    let srt_segs: Vec<subtitle::SubtitleSegment> =
        final_segments.iter().map(|s| s.base.clone()).collect();
    crate::steps::utils::write_srt_json(
        asr_ocr_fix::SrtPath::new(&video_dir).as_path(),
        &srt_segs,
    )?;

    info!(target: "asr_ocr",
        "filter-segment done (threshold={}) → {} ASR → {} split → {} merged, {} fused",
        args.ocr_fix.adjusted_confidence_threshold,
        asr_raw_len,
        asr_segs.len(),
        asr_ocr_segs.len(),
        fused_result.result.segments.len()
    );

    set_step_anyhow(
        &video_dir,
        "asr_ocr_fix",
        StepPatch {
            status: Some(StepStatus::Success),
            completed_at: Some(now_iso()),
            progress: Some(100.0),
            ..Default::default()
        },
    )?;
    info!(target: "asr_ocr", "done");
    Ok(AsrOcrFixOutput {
        frames_box_adjust_path: out_dir.join("frames_box_adjust.json"),
        frames_box_filter_path: out_dir.join("frames_box_filter.json"),
        frames_merged_path: out_dir.join("frames_merged.json"),
        segment_adjust_path: out_dir.join("segment_adjust.json"),
        segment_filter_path: out_dir.join("segment_filter.json"),
        ocr_frames_path: did_resample.then(|| out_dir.join("ocr_frames.json")),
        resampled_frames_dir: did_resample.then(|| out_dir.join("resampled_frames")),
        asr_ocr_merged_path: out_dir.join("asr_ocr_merged.json"),
        asr_ocr_fused_path: out_dir.join("asr_ocr_fused.json"),
        asr_ocr_fused_llm_fix_path: llm_fix_written
            .then(|| out_dir.join("asr_ocr_fused_llm_fix.json")),
        srt_path: asr_ocr_fix::SrtPath::new(&video_dir).as_path().to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_overlap_adjusts_boundary() {
        // raw frame "世界" at 950 is closer to cur ("世界") than prev ("你好")
        // so boundary should move from 900 to 950
        let asr_segs = vec![
            OcrSegment {
                base: SubtitleSegment {
                    idx: 1,
                    text: "你好".into(),
                    start_ms: 0,
                    end_ms: 1000,
                },
                y_range: None,
                text_confidence: 0.9,
                frame_count: None,
                frames: None,
            },
            OcrSegment {
                base: SubtitleSegment {
                    idx: 1,
                    text: "世界".into(),
                    start_ms: 900,
                    end_ms: 2000,
                },
                y_range: None,
                text_confidence: 0.9,
                frame_count: None,
                frames: None,
            },
        ];
        let raw_frames = vec![FrameResult {
            text: "世界".into(),
            text_confidence: 0.9,
            boxes: vec![],
            x_range: [0., 0.],
            y_range: [0., 0.],
            timestamp: 950,
        }];
        let ocr_segs = vec![
            OcrSegment {
                base: SubtitleSegment {
                    idx: 1,
                    text: "你好".into(),
                    start_ms: 0,
                    end_ms: 1000,
                },
                y_range: None,
                text_confidence: 0.9,
                frame_count: None,
                frames: None,
            },
            OcrSegment {
                base: SubtitleSegment {
                    idx: 1,
                    text: "世界".into(),
                    start_ms: 950,
                    end_ms: 2000,
                },
                y_range: None,
                text_confidence: 0.9,
                frame_count: None,
                frames: None,
            },
        ];
        let fix = fix_overlap(&asr_segs, &raw_frames, &ocr_segs, 500);
        assert_eq!(fix[0].base.end_ms, 950);
        assert_eq!(fix[1].base.start_ms, 950);
    }

    #[test]
    fn final_dedup_merges_adjacent_same_text() {
        let segs = vec![
            OcrSegment {
                base: SubtitleSegment {
                    idx: 1,
                    text: "hello".into(),
                    start_ms: 0,
                    end_ms: 1000,
                },
                y_range: None,
                text_confidence: 0.9,
                frame_count: None,
                frames: None,
            },
            OcrSegment {
                base: SubtitleSegment {
                    idx: 1,
                    text: "hello".into(),
                    start_ms: 1500,
                    end_ms: 2000,
                },
                y_range: None,
                text_confidence: 0.8,
                frame_count: None,
                frames: None,
            },
        ];
        let out = final_dedup(segs);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].base.end_ms, 2000);
    }

    #[test]
    fn asr_align_only_snaps_on_text_match() {
        // 三个 OCR 段文本各不相同; 仅 "我再找别人托个梦" 与 ASR "我在找别人托个梦"
        // 匹配 (edit_distance=1), 其余不匹配的段必须保留自身时间, 不能塌缩到 ASR 时间。
        let asr_segs = vec![SubtitleSegment {
            idx: 1,
            text: "我在找别人托个梦".into(),
            start_ms: 42040,
            end_ms: 60690,
        }];
        let segs = vec![
            OcrSegmentWithAdjust {
                base: OcrSegment {
                    base: SubtitleSegment {
                        idx: 1,
                        text: "哦".into(),
                        start_ms: 42040,
                        end_ms: 42190,
                    },
                    y_range: None,
                    text_confidence: 0.99,
                    frame_count: Some(2),
                    frames: None,
                },
                adjusted_confidence: None,
                y_penalty: None,
                iso_penalty: None,
            },
            OcrSegmentWithAdjust {
                base: OcrSegment {
                    base: SubtitleSegment {
                        idx: 1,
                        text: "姐".into(),
                        start_ms: 58190,
                        end_ms: 58690,
                    },
                    y_range: None,
                    text_confidence: 0.99,
                    frame_count: Some(2),
                    frames: None,
                },
                adjusted_confidence: None,
                y_penalty: None,
                iso_penalty: None,
            },
            OcrSegmentWithAdjust {
                base: OcrSegment {
                    base: SubtitleSegment {
                        idx: 1,
                        text: "我再找别人托个梦".into(),
                        start_ms: 59690,
                        end_ms: 60690,
                    },
                    y_range: None,
                    text_confidence: 0.99,
                    frame_count: Some(3),
                    frames: None,
                },
                adjusted_confidence: None,
                y_penalty: None,
                iso_penalty: None,
            },
        ];
        let asr_ocr_segs: Vec<OcrSegment> = segs
            .iter()
            .map(|seg| {
                let mut best_asr: Option<&SubtitleSegment> = None;
                let mut best_overlap = 0;
                for asr in &asr_segs {
                    if edit_distance(&seg.base.base.text, &asr.text) > 2 {
                        continue;
                    }
                    let ov = seg
                        .base
                        .base
                        .end_ms
                        .min(asr.end_ms)
                        .saturating_sub(seg.base.base.start_ms.max(asr.start_ms));
                    if ov > 0 && ov > best_overlap {
                        best_overlap = ov;
                        best_asr = Some(asr);
                    }
                }
                let mut s = seg.clone();
                if let Some(a) = best_asr {
                    s.base.base.start_ms = a.start_ms;
                    s.base.base.end_ms = a.end_ms;
                }
                OcrSegment {
                    base: s.base.base.clone(),
                    y_range: s.base.y_range,
                    text_confidence: s.base.text_confidence,
                    frame_count: s.base.frame_count,
                    frames: s.base.frames.clone(),
                }
            })
            .collect();

        // "哦"、"姐" 不匹配, 保留自身时间
        assert_eq!(asr_ocr_segs[0].base.start_ms, 42040);
        assert_eq!(asr_ocr_segs[0].base.end_ms, 42190);
        assert_eq!(asr_ocr_segs[1].base.start_ms, 58190);
        assert_eq!(asr_ocr_segs[1].base.end_ms, 58690);
        // "我再找别人托个梦" 匹配, 吸附到 ASR 边界
        assert_eq!(asr_ocr_segs[2].base.start_ms, 42040);
        assert_eq!(asr_ocr_segs[2].base.end_ms, 60690);
    }
}
