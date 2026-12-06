//! asr_fix 阶段 (镜像 TS `packages/core/steps/asr/asr_fix.ts`)。

use anyhow::{anyhow, Context};

use crate::steps::asr::fix_args::{AsrFixDeps, AsrFixOutput};
use crate::steps::asr::out::AsrResult;
use crate::steps::utils::paths::{asr_fix, SrtJsonPath};
use crate::steps::utils::{ensure_dir, now_iso, set_step_anyhow, StepPatch, StepStatus};
use crate::workflow::step_ctx::{CtxView, StepCtxView};

/// 合并相邻碎段：前段原文结尾无句尾标点（。！？.!?）或逗号（，,）时与下一段合并，
/// 时间取并集、文本拼接（加空格）、idx 重排为 1-based。
/// 逗号也视为分界：以逗号结尾的段不再向下合并（翻译前保持切分粒度）。
fn merge_adjacent_segments(mut segs: Vec<subtitle::SubtitleSegment>) -> Vec<subtitle::SubtitleSegment> {
    const SENTENCE_END: [char; 8] = ['。', '！', '？', '.', '!', '?', '，', ','];
    let mut out: Vec<subtitle::SubtitleSegment> = Vec::with_capacity(segs.len());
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
            prev.text.push(' ');
            prev.text.push_str(&seg.text);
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

/// 入口 (镜像 TS `stepAsrFix`)。
///
/// 意图面经 `sc.ctx().input()` 取（args / video_dir），事实面由装配层算好注入
/// [`AsrFixDeps`]（asr 产物路径 + 算好的源语言）。
pub async fn step_asr_fix(
    sc: impl StepCtxView,
    deps: AsrFixDeps,
) -> anyhow::Result<AsrFixOutput> {
    let input = sc.ctx().input();
    let video_dir = input.video_dir().to_string();
    let args = &input.steps.asr_fix;
    // asr_fix 目录平级于 video_dir (镜像 TS `join(video_dir, "asr_fix")`),
    // 与权威字幕路径 (utils::subtitle_path 的 video_dir/asr_fix) 保持一致。
    let asr_fix_dir = std::path::Path::new(&video_dir).join("asr_fix");
    let asr_file = args
        .asr_file_path
        .clone()
        .unwrap_or_else(|| deps.asr_path.as_path().to_string_lossy().to_string());
    // 源语言由装配层按三级回退算好（deps.source_lang），与目标语言无关——本步骤
    // 只用它做 LLM 提示词标签。
    let src_lang = deps.source_lang.code().to_string();

    if !std::path::Path::new(&asr_file).exists() {
        return Err(anyhow!(
            "ASR file not found: {asr_file}; run ASR step first"
        ));
    }

    let data = AsrResult::read(&asr_file)?;

    let mut segments = data
        .result
        .segments
        .into_iter()
        .filter(|s| {
            !s.text.is_empty()
                && (data.meta.audio_duration == 0 || s.start_ms < data.meta.audio_duration)
        })
        .collect::<Vec<_>>();
    if segments.is_empty() {
        return Err(anyhow!("ASR result has no segments."));
    }

    let llm_fix = args.llm_fix.llm_fix;
    if llm_fix {
        let source_lang_label = lang_label_for(&src_lang);
        let provider = input.llm(&args.llm_fix.provider)?;
        let llm_model = provider.resolve_model(args.llm_fix.model.as_deref(), &args.llm_fix.provider)?;
        let llm_api_base = provider.base_url.clone();
        let api_key = provider
            .api_key
            .clone()
            .or_else(config_rs::env::openai_api_key);
        let domain_hint = args.llm_fix.domain_hint.clone();

        if let Some(h) = &domain_hint {
            tracing::info!(target: "asr", "domainHint: {h}");
        }
        set_step_anyhow(
            &video_dir,
            "asr_fix",
            StepPatch {
                last_message: Some(format!("LLM fixing {} segments...", segments.len())),
                ..Default::default()
            },
        )?;

        let prompt = segments_to_prompt(&segments);
        tracing::info!(target: "asr",
            "LLM fixing {} segs (model={llm_model})...",
            segments.len()
        );

        let t0 = std::time::Instant::now();
        let system = build_asr_fix_system_prompt(&source_lang_label, domain_hint.as_deref());
        let opts = llm::ChatOptions {
            model: Some(llm_model),
            api_base: Some(llm_api_base),
            system_prompt: system,
            api_key,
            ..Default::default()
        };
        let fixed =
            llm::chat_completions(&prompt, &opts).await.map_err(|e| anyhow!("LLM 修正失败: {e}"))?;
        let elapsed = t0.elapsed().as_secs_f64();

        if let Some(fixed_texts) = llm::parse_lines(&fixed, segments.len()) {
            for (i, s) in segments.iter_mut().enumerate() {
                if let Some(t) = fixed_texts.get(i) {
                    s.text = t.clone();
                }
            }
            tracing::info!(target: "asr",
                "LLM fixed {} segs in {elapsed:.1}s",
                segments.len()
            );
        } else {
            tracing::info!(target: "asr", "LLM response parse failed, keeping original text");
        }
    }

    let result_text = segments
        .iter()
        .map(|s| s.text.clone())
        .collect::<Vec<_>>()
        .join(" ");
    ensure_dir(&asr_fix_dir)?;
    let srt_file = asr_fix_dir.join("asr_fix.json");
    let out = serde_json::json!({
        "result": { "text": result_text, "segments": segments },
        "meta": {
            "audio_duration": data.meta.audio_duration,
            "llm_fixed": llm_fix,
        }
    });
    let json =
        serde_json::to_string_pretty(&out).map_err(|e| anyhow!("序列化 asr_fix 结果失败: {e}"))?;
    std::fs::write(&srt_file, json).with_context(|| format!("写入 {} 失败", srt_file.display()))?;

    // 规范化字幕产物（下游 translate/split_audio/mix_video 的唯一契约）。
    let srt_segs: Vec<subtitle::SubtitleSegment> = segments
        .iter()
        .enumerate()
        .map(|(i, s)| subtitle::SubtitleSegment {
            idx: (i + 1) as u32,
            text: s.text.clone(),
            start_ms: s.start_ms,
            end_ms: s.end_ms,
        })
        .collect();
    // 翻译前合并相邻碎段：让 translate 拿到完整句子，避免跨句修饰关系被切碎。
    let srt_segs = if args.merge_adjacent_segments {
        let merged = merge_adjacent_segments(srt_segs);
        tracing::info!(target: "asr", "合并相邻段后 {} 段（原 {} 段）",
            merged.len(), segments.len());
        merged
    } else {
        srt_segs
    };
    let srt_path = asr_fix::SrtPath::new(&video_dir);
    crate::steps::utils::write_srt_json(srt_path.as_path(), &srt_segs)?;

    tracing::info!(target: "asr",
        "Written {} segs to asr_fix.json",
        segments.len()
    );

    set_step_anyhow(
        &video_dir,
        "asr_fix",
        StepPatch {
            status: Some(StepStatus::Success),
            completed_at: Some(now_iso()),
            progress: Some(100.0),
            last_message: Some(if llm_fix {
                format!("LLM fixed {} segs", segments.len())
            } else {
                "Fixed".into()
            }),
            ..Default::default()
        },
    )?;

    Ok(AsrFixOutput {
        result_path: srt_file,
        srt_path: srt_path.as_path().to_path_buf(),
    })
}

/// 语言码 -> 展示名 (镜像 TS `t(srcLang)`)。
fn lang_label_for(code: &str) -> String {
    llm::lang_label(code)
}

/// 构造 LLM 修正 prompt (镜像 TS `segmentsToPrompt`)。
fn segments_to_prompt(segments: &[crate::steps::asr::out::AsrSegment]) -> String {
    let full_text = segments
        .iter()
        .map(|s| s.text.clone())
        .collect::<Vec<_>>()
        .join(" ");
    let lines = segments
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{}: {}", i + 1, s.text))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "全文上下文（参考用，每句以空格分隔）：\n{full_text}\n\n请修正以下条目（保持行号不变）：\n{lines}"
    )
}

/// 构造 asr 修正系统提示 (镜像 TS `buildAsrFixSystemPrompt`)。
fn build_asr_fix_system_prompt(lang: &str, domain_hint: Option<&str>) -> String {
    let mut prompt = "你是一个 ASR 纠错助手。修正中文转录文本中的错别字。\n\
\n\
输入包含两部分：\n\
1. \"全文上下文\" — 完整对话，帮助理解语境\n\
2. \"请修正以下条目\" — 按行号列出的待修正文本\n\
\n\
规则：\n\
1. 先参考全文上下文理解语境，再逐条修正\n\
2. 保持行号不变\n\
3. 只修改文字错误，不改标点\n\
4. 保持行数完全一致\n\
5. 不要添加解释或额外内容\n\
6. 没有错误的行保持原样\n\
7. 注意：中文 ASR 常见同音/近音字错误，根据上下文判断正确用词"
        .to_string();
    if let Some(h) = domain_hint {
        prompt.push_str(&format!("\n\n领域提示：{h}"));
    }
    let _ = lang;
    prompt
}

#[cfg(test)]
mod tests {
    use super::merge_adjacent_segments;

    fn seg(text: &str, start_ms: u32, end_ms: u32) -> subtitle::SubtitleSegment {
        subtitle::SubtitleSegment {
            idx: 0,
            text: text.to_string(),
            start_ms,
            end_ms,
        }
    }

    #[test]
    fn comma_ends_segment_no_merge() {
        let segs = vec![seg("台词上半句，", 0, 1000), seg("下半句。", 1000, 2000)];
        let out = merge_adjacent_segments(segs);
        assert_eq!(out.len(), 2, "逗号应作为分界，不与下一段合并");
        assert_eq!(out[0].text, "台词上半句，");
        assert_eq!(out[1].text, "下半句。");
        assert_eq!(out[0].idx, 1);
        assert_eq!(out[1].idx, 2);
    }

    #[test]
    fn no_punctuation_merges_until_sentence_end() {
        let segs = vec![
            seg("没有标点", 0, 1000),
            seg("继续", 1000, 2000),
            seg("结束。", 2000, 3000),
            seg("新句，", 3000, 4000),
            seg("后半。", 4000, 5000),
        ];
        let out = merge_adjacent_segments(segs);
        assert_eq!(out.len(), 3, "前三段合并到句尾；第四段以逗号分界，与第五段不合并");
        assert_eq!(out[0].text, "没有标点 继续 结束。");
        assert_eq!(out[0].start_ms, 0);
        assert_eq!(out[0].end_ms, 3000);
        assert_eq!(out[1].text, "新句，");
        assert_eq!(out[2].text, "后半。");
        for (i, s) in out.iter().enumerate() {
            assert_eq!(s.idx, (i + 1) as u32);
        }
    }
}
