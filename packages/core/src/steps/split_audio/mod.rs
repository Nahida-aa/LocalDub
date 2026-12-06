//! split_audio: 按字幕/翻译时间轴把音频切块, 供 tts 逐段合成。
//!
//! 镜像 TS `packages/core/steps/06_split_audio/split_audio.ts`。
//! - 权威字幕文件 (asr_fix / sf_ocr / asr_ocr 按 subtitle_source) 取时间轴
//! - translate.enabled 时译文来自 {lang}.json, 否则退回原文
//! - padSegments 加前后 padding 得到切块时序 -> split_audio.json
//! - 意图时序 (未 padding) -> timings.json
//! - 仅 dub 模式有 vocals 时切 wav 块; subtitle 模式只产出时序文件
//! - 可选 vadAlign 用静音检测前移每段起点

pub mod args;
pub mod out;
pub mod pad_segment;
pub mod util;
pub mod vad_align;

use std::fs;
use std::path::Path;

use crate::steps::split_audio::out::{
    SplitAudioOutput, SplitAudioResult, SplitAudioSegment, SplitAudioTimingResult,
};
use crate::steps::split_audio::pad_segment::{pad_segments, SegmentBounds};
use crate::steps::translate::out::{TranslateResult, TranslateSegment};
use crate::steps::utils::{
    ensure_dir, now_iso, probe_duration_ms, set_step_anyhow, split_audio_path,
    split_audio_timings_path, StepPatch, StepStatus,
};
use crate::utils::file_ops::write_json_pretty;
use crate::workflow::args::OutputMode;
use crate::workflow::step_ctx::{CtxView, StepCtxView};

pub use args::SplitAudioArgs;

/// SplitAudioTiming 实现 SegmentBounds (pad_segments 用 start/end)。
impl SegmentBounds for TranslateSegment {
    fn start_ms(&self) -> u32 {
        self.start_ms
    }
    fn end_ms(&self) -> u32 {
        self.end_ms
    }
}

/// 拼接两段文本：中间插空格，避免英文边界粘连。
fn join_text(dst: &mut String, next: &str) {
    if dst.is_empty() {
        dst.push_str(next);
    } else {
        dst.push(' ');
        dst.push_str(next);
    }
}

/// 合并相邻段：前段原文结尾无句尾标点（。！？.!?）时与下一段合并。
/// 逗号等句内标点不阻止合并；时间取并集、文本拼接、idx 重排为 1-based。
fn merge_adjacent_segments(mut segs: Vec<TranslateSegment>) -> Vec<TranslateSegment> {
    const SENTENCE_END: [char; 6] = ['。', '！', '？', '.', '!', '?'];
    let mut out: Vec<TranslateSegment> = Vec::with_capacity(segs.len());
    for seg in segs.drain(..) {
        let can_merge = out.last().is_some_and(|prev| {
            !prev
                .text
                .trim_end()
                .chars()
                .next_back()
                .is_some_and(|c| SENTENCE_END.contains(&c))
                && seg.start_ms >= prev.start_ms
        });
        if can_merge {
            let prev = out.last_mut().expect("checked above");
            join_text(&mut prev.text, &seg.text);
            if !seg.dst.is_empty() {
                join_text(&mut prev.dst, &seg.dst);
            }
            prev.end_ms = prev.end_ms.max(seg.end_ms);
        } else {
            out.push(seg);
        }
    }
    for (i, seg) in out.iter_mut().enumerate() {
        seg.idx = (i + 1) as u32;
    }
    out
}

/// 入口 (镜像 TS `stepSplitAudio`)。
/// 本步骤耗时在 0~2s, 对于流程中的步骤来说没有必要考虑 如何设计成 与 某些步骤并行
///
/// 意图面经 `sc.ctx().input()` 取（args / video_dir / is_dub），事实面由装配层
/// 算好注入 [`SplitAudioDeps`]（audio_path / translate_path / source_lang）。
pub async fn step_split_audio(
    sc: impl StepCtxView,
    deps: args::SplitAudioDeps,
) -> anyhow::Result<SplitAudioOutput> {
    let input = sc.ctx().input();
    let video_dir = input.video_dir().to_string();
    tracing::info!(target: "split_audio", "start");

    let args = &input.steps.split_audio;
    let audio_path = &deps.audio_path;
    let translate_path = &deps.translate_path;

    // 字幕时间轴 + 文本：**统一来自 translate 的产物**（translate 恒执行；
    // enabled=false 时 dst=原文直通）。焦点文件不再是下游输入。
    //
    // 目标语言读**已落定的事实**（翻译步骤写的），不现算；
    // 源语言独立解析（它有自己的三级回退，与目标语言无关）。
    let trans = TranslateResult::read(&translate_path).map_err(|e| {
        anyhow::anyhow!("{e}; 请先运行 translate（或从该步骤 continue 以重新生成）")
    })?;
    if trans.segments.is_empty() {
        return Err(anyhow::anyhow!("translation 无 segments"));
    }

    // 切块源：已在装配层 `SplitAudioDeps::from_input` 内按优先级解析
    // （vocalsFilePath 覆盖 → 人声 stem → 原始音频），此处不再手拼。
    // NB: 旧逻辑曾支持 `sourceFilePath` 调试覆盖，但它被 vocals 检查遮蔽，
    // 实际只对「无 vocals + vad_align」窄路径生效且与 `vocalsFilePath` 概念混淆，
    // 已从 `SplitAudioArgs` 移除（自定义切块源走 `vocalsFilePath`）。
    let source_audio = audio_path.as_path().to_string_lossy().into_owned();

    // 是否 dub 流程由 **output_mode 输入契约**决定（从 `sc.ctx().input()` 取），
    // 不再靠「源文件是否碰巧存在」推断——后者把「有没有 separate 产物」
    // 当成了流程模式，是个副作用推断（subtitle 模式若残留了旧的 vocals stem，
    // 就会误判成 dub）。
    let is_dub = input.workflow.output_mode == OutputMode::Dub;

    // 意图时序 =  translate 的 segments **原样搬运**。
    //
    // `SplitAudioTiming` 已是 `TranslateSegment` 的别名，所以这里不需要任何转换
    // ——此前的 30 行逐字段 `seg.get(..).unwrap_or(0)` 就是手写一个 serde，
    // 还把坏字段静默吞成 0。现在解析只在 `TranslateResult::read` 一处，
    // 字段缺失/类型不对在那里就会失败。
    let mut segments: Vec<TranslateSegment> = trans.segments.clone();

    // 开头合并相邻碎段：翻译只负责逐段翻译，ASR 在语义断点切出的碎段在这里合并。
    if args.merge_adjacent_segments {
        segments = merge_adjacent_segments(segments);
        tracing::info!(target: "split_audio", "合并相邻段后 {} 段（原 {} 段）",
            segments.len(), trans.segments.len());
    }

    // padSegments 得到真实切块时序
    let bounds = pad_segments(&segments, args.start_pad_ms, args.end_pad_ms);
    let mut split_segments: Vec<SplitAudioSegment> = segments
        .iter()
        .zip(bounds.iter())
        .map(|(t, (s, e))| SplitAudioSegment {
            timing: t.clone(),
            split_start_ms: *s,
            split_end_ms: *e,
        })
        .collect();

    let total_ms = probe_duration_ms(&source_audio);

    let split_audio_dir = Path::new(&video_dir).join("split_audio");
    let vocals_segment_dir = split_audio_dir.join("vocals");
    ensure_dir(&vocals_segment_dir)?;
    ensure_dir(&split_audio_dir)?;

    // dub 模式才切人声块; subtitle 模式跳过, 只产出时序文件。
    if is_dub {
        cut_vocal_segments(
            &vocals_segment_dir,
            translate_path.as_path(),
            &split_segments,
            &source_audio,
            total_ms,
        )?;
    }

    // VAD alignment (可选)：原地修正 split_segments 与 segments 的时序。
    // 是否实际修正由内部决定，这里不需要它的返回值——
    // 最终态在下方统一各写一次盘（corrected 与否内容一致，省掉一次冗余写盘）。
    if args.vad_align {
        vad_align::apply_vad_align(
            &mut split_segments,
            &mut segments,
            &source_audio,
            total_ms,
            &vocals_segment_dir.to_string_lossy(),
            is_dub,
        );
    }

    // split_audio.json：总是写最终（可能经 VAD 修正）的切块时序。
    let split_result = SplitAudioResult {
        segments: split_segments.clone(),
    };
    let split_path = split_audio_path(&video_dir);
    write_json_pretty(&split_path, &split_result)?;

    // timings.json：意图时序（同样可能被 VAD 修正），总是写。
    let timing_result = SplitAudioTimingResult {
        segments: segments.clone(),
    };
    let timings_path = split_audio_timings_path(&video_dir);
    write_json_pretty(&timings_path, &timing_result)?;

    set_step_anyhow(
        &video_dir,
        "split_audio",
        StepPatch {
            status: Some(StepStatus::Success),
            completed_at: Some(now_iso()),
            progress: Some(100.0),
            last_message: Some("Split".to_string()),
            ..Default::default()
        },
    )?;
    tracing::info!(target: "split_audio", "done");
    Ok(SplitAudioOutput {
        result_path: split_path,
        timings_path,
        vocals_dir: is_dub.then_some(vocals_segment_dir),
    })
}

/// dub 模式切块：把人声按 `split_segments` 切到 `vocals_segment_dir`。
///
/// - 若翻译产物比已切出的块更新（重跑翻译），清空旧块重切，避免 stale 块。
/// - 无效段（起点 ≥ 终点）写 44 字节空 wav 头占位，不报错，让下游自行跳过。
///
/// `source_audio` 是实际要切的音频（dub 模式下即 vocals stem，
/// 见 `step_split_audio` 的 `is_dub` 推导）。`total_ms` 仅用于把末尾段
/// 截断到音频实际长度内。
fn cut_vocal_segments(
    vocals_segment_dir: &Path,
    translation_file: &Path,
    split_segments: &[SplitAudioSegment],
    source_audio: &str,
    total_ms: u64,
) -> anyhow::Result<()> {
    // 若翻译文件比已切出的块更新 (重跑翻译), 清空旧块重新切
    let has_seg = fs::read_dir(vocals_segment_dir)
        .ok()
        .map(|d| {
            d.filter_map(|e| e.ok())
                .any(|e| e.path().extension().map(|x| x == "wav").unwrap_or(false))
        })
        .unwrap_or(false);
    if has_seg && translation_file.exists() {
        let trans_mtime = fs::metadata(translation_file)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        // 任意旧块的最新 mtime
        let oldest_seg_is_newer = fs::read_dir(vocals_segment_dir)
            .ok()
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().map(|x| x == "wav").unwrap_or(false))
                    .filter_map(|e| fs::metadata(e.path()).ok().and_then(|m| m.modified().ok()))
                    .all(|m| m < trans_mtime)
            })
            .unwrap_or(false);
        if oldest_seg_is_newer {
            let _ = fs::remove_dir_all(vocals_segment_dir);
            ensure_dir(vocals_segment_dir)?;
        }
    }

    for (i, seg) in split_segments.iter().enumerate() {
        let idx = format!("{:04}", i + 1);
        let out_path = vocals_segment_dir.join(format!("{idx}.wav"));
        let out_path = out_path.to_string_lossy().into_owned();
        let start_ms = seg.split_start_ms;
        let end_ms = seg.split_end_ms;
        if start_ms >= end_ms {
            // 无效段: 写 44 字节空 wav 头占位
            fs::write(&out_path, vec![0u8; 44]).ok();
            tracing::info!("#{} invalid ({} >= {}), empty wav", i + 1, start_ms, end_ms);
            continue;
        }
        let start = start_ms as u64;
        let end = total_ms.min(end_ms as u64);
        if end <= start {
            fs::write(&out_path, vec![0u8; 44]).ok();
            continue;
        }
        util::cut_audio_range(source_audio, start, end, &out_path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input_of(input: serde_json::Value) -> crate::input::Input {
        serde_json::from_value(input).unwrap()
    }

    #[test]
    fn field_defaults_when_absent() {
        let input = input_of(json!({"steps": {"split_audio": {}}}));
        let cfg = SplitAudioArgs::from_input(&input);
        assert!(!cfg.vad_align);
        assert_eq!(cfg.start_pad_ms, 100);
        assert_eq!(cfg.end_pad_ms, 300);
        assert!(cfg.vocals_file_path.is_none());
    }

    #[test]
    fn read_config_parses_snake_case_fields() {
        let input = input_of(json!({"steps": {"split_audio": {
            "vad_align": true,
            "start_pad_ms": 150,
            "end_pad_ms": 400,
            "vocals_file_path": "/v.wav"
        }}}));
        let cfg = SplitAudioArgs::from_input(&input);
        assert!(cfg.vad_align);
        assert_eq!(cfg.start_pad_ms, 150);
        assert_eq!(cfg.end_pad_ms, 400);
        assert_eq!(cfg.vocals_file_path.as_deref(), Some("/v.wav"));
    }
}
