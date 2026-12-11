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

/// 按句尾标点把含多句的长段切成一句一段。
///
/// 标点保留在前一句末尾；时间按各句的可见字符数比例分配（起止仍落在原段区间内）；
/// idx 重排为 1-based。只有一句的段原样保留。
fn split_on_sentence_end(segs: Vec<subtitle::SubtitleSegment>) -> Vec<subtitle::SubtitleSegment> {
    const SENTENCE_END: [char; 6] = ['。', '！', '？', '.', '!', '?'];
    let mut out: Vec<subtitle::SubtitleSegment> = Vec::with_capacity(segs.len());
    for seg in segs {
        let parts = split_into_sentences(&seg.text, &SENTENCE_END);
        if parts.len() <= 1 {
            out.push(seg);
            continue;
        }
        let total_chars: usize = parts.iter().map(|p| p.chars().count()).sum();
        let duration = seg.end_ms.saturating_sub(seg.start_ms);
        let mut cursor = seg.start_ms;
        for (i, part) in parts.iter().enumerate() {
            let chars = part.chars().count() as u32;
            let end = if i + 1 == parts.len() {
                seg.end_ms
            } else {
                cursor + duration * chars / total_chars.max(1) as u32
            };
            out.push(subtitle::SubtitleSegment {
                idx: 0, // 末尾统一重排
                text: part.clone(),
                start_ms: cursor,
                end_ms: end,
            });
            cursor = end;
        }
    }
    for (i, seg) in out.iter_mut().enumerate() {
        seg.idx = (i + 1) as u32;
    }
    out
}

/// 按标点切文本，标点归前一句。
///
/// 连续标点（如 `...` / `。！`）归到刚切出的那一段，不单独产生 `"."` 这种
/// 只有标点的垃圾段——否则 `'and...'` 会被切成 `'and.'` + `'.'` + `'.'`。
fn split_into_sentences(text: &str, ends: &[char]) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        current.push(ch);
        if ends.contains(&ch) {
            let has_content = current
                .chars()
                .any(|c| !ends.contains(&c) && !c.is_whitespace());
            if has_content {
                parts.push(current.trim().to_string());
                current.clear();
            } else if let Some(last) = parts.last_mut() {
                // 前一段刚切出，当前只有标点 → 连续标点，并回上一段保留原文。
                last.push(ch);
                current.clear();
            }
        }
    }
    let has_content = current
        .chars()
        .any(|c| !ends.contains(&c) && !c.is_whitespace());
    if has_content {
        parts.push(current.trim().to_string());
    }
    parts
}

/// 只并首项模式：每段按句尾标点切成 items，第一项并入前一段，其余各自成段。
///
/// 目的：修正 Whisper 把句子开头切到新段的边界错位，同时**不做其他合并**——
/// 避免"前段无标点就一路合并"产出几十秒甚至上百秒的超长段。
/// 时间按各 item 的字符数比例分配；第一项并入前段时延长前段的 end_ms。
fn merge_first_only(segs: Vec<subtitle::SubtitleSegment>) -> Vec<subtitle::SubtitleSegment> {
    const SENTENCE_END: [char; 6] = ['。', '！', '？', '.', '!', '?'];
    let mut out: Vec<subtitle::SubtitleSegment> = Vec::with_capacity(segs.len());
    for seg in segs {
        let parts = split_into_sentences(&seg.text, &SENTENCE_END);
        if parts.is_empty() {
            continue;
        }
        // 只有一段且无切分（parts<=1）时没有"被切走的半句"，原样保留、不合并——
        // 否则无标点的连续段仍会被首项一路并成超长段。
        if parts.len() <= 1 {
            out.push(seg);
            continue;
        }
        let total_chars: usize = parts.iter().map(|p| p.chars().count()).sum::<usize>().max(1);
        let duration = seg.end_ms.saturating_sub(seg.start_ms);
        let mut cursor = seg.start_ms;

        for (i, part) in parts.iter().enumerate() {
            let chars = part.chars().count() as u32;
            let end = if i + 1 == parts.len() {
                seg.end_ms
            } else {
                cursor + duration * chars / total_chars as u32
            };
            if i == 0 {
                if let Some(prev) = out.last_mut() {
                    // 第一项并入前段：文本拼接，时间取并集。
                    prev.text.push(' ');
                    prev.text.push_str(part);
                    prev.end_ms = prev.end_ms.max(end);
                } else {
                    out.push(subtitle::SubtitleSegment {
                        idx: 0,
                        text: part.clone(),
                        start_ms: cursor,
                        end_ms: end,
                    });
                }
            } else {
                out.push(subtitle::SubtitleSegment {
                    idx: 0,
                    text: part.clone(),
                    start_ms: cursor,
                    end_ms: end,
                });
            }
            cursor = end;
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
    // 翻译前处理：按 merge_mode 决定是否合并相邻碎段。
    let srt_segs = match args.merge_mode {
        crate::steps::asr::fix_args::MergeMode::Off => srt_segs,
        crate::steps::asr::fix_args::MergeMode::All => {
            let merged = merge_adjacent_segments(srt_segs);
            tracing::info!(target: "asr", "全合并后 {} 段（原 {} 段）",
                merged.len(), segments.len());
            merged
        }
        crate::steps::asr::fix_args::MergeMode::FirstOnly => {
            let merged = merge_first_only(srt_segs);
            tracing::info!(target: "asr", "首项合并后 {} 段（原 {} 段）",
                merged.len(), segments.len());
            // first_only 已按标点切好并合并首项，不再做后续切分。
            merged
        }
    };
    // all / off 模式下仍按句尾标点切分：把 Whisper 合并到一段里的多句话拆成一句一段。
    let srt_segs = if args.merge_mode != crate::steps::asr::fix_args::MergeMode::FirstOnly
        && args.split_on_sentence_end
    {
        let before = srt_segs.len();
        let split = split_on_sentence_end(srt_segs);
        tracing::info!(target: "asr", "按句号切分后 {} 段（切分前 {} 段）",
            split.len(), before);
        split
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
    let mut prompt = format!(
        "你是一个 ASR 纠错助手。修正{lang}转录文本中的错别字，并给语义完整的句子补上句尾标点。\n\
\n\
输入包含两部分：\n\
1. \"全文上下文\" — 完整对话，帮助理解语境\n\
2. \"请修正以下条目\" — 按行号列出的待修正文本\n\
\n\
规则：\n\
1. 先参考全文上下文理解语境，再逐条修正\n\
2. 保持行号不变，行数完全一致，不合并也不拆分行\n\
3. 修正错别字；{PUNCTUATION_RULE}\n\
4. 只输出修正后的文本，不要解释、编号或额外内容\n\
5. 没有错误的行保持原样（包括标点）\n\
6. 注意：中文 ASR 常见同音/近音字错误，根据上下文判断正确用词。英文注意专有名词与缩写。"
    );
    if let Some(h) = domain_hint {
        prompt.push_str(&format!("\n\n领域提示：{h}"));
    }
    prompt
}

/// 标点规则：完整句补句尾标点，半句不补。合并逻辑靠这个信号区分句子边界。
const PUNCTUATION_RULE: &str = "给语义完整的句子补上句尾标点（中文 。！？ / 英文 .!?）；\
如果这一行是未说完的半句（以连词或介词结尾，如 and/but/because/if/when/that/which/in/of/to，\
或中文的 因为/如果/虽然/但是/的/地/得/和/与），不要补标点。";

#[cfg(test)]
mod tests {
    use super::{
        build_asr_fix_system_prompt, merge_adjacent_segments, merge_first_only,
        split_on_sentence_end,
    };
    use crate::steps::asr::fix_args::MergeMode;

    fn seg(text: &str, start_ms: u32, end_ms: u32) -> subtitle::SubtitleSegment {
        subtitle::SubtitleSegment {
            idx: 0,
            text: text.to_string(),
            start_ms,
            end_ms,
        }
    }

    #[test]
    fn merge_mode_accepts_bool_and_strings() {
        let a: MergeMode = serde_json::from_str("false").unwrap();
        assert_eq!(a, MergeMode::Off);
        let a: MergeMode = serde_json::from_str("true").unwrap();
        assert_eq!(a, MergeMode::All);
        let a: MergeMode = serde_json::from_str(r#""off""#).unwrap();
        assert_eq!(a, MergeMode::Off);
        let a: MergeMode = serde_json::from_str(r#""first_only""#).unwrap();
        assert_eq!(a, MergeMode::FirstOnly);
        assert!(serde_json::from_str::<MergeMode>(r#""nope""#).is_err());
    }

    #[test]
    fn merge_first_only_keeps_segments_short() {
        // 19 个无标点段（模拟 102 秒超长段的来源）：first_only 不应把它们合并成一段。
        let segs: Vec<_> = (0..19)
            .map(|i| seg(&format!("fragment {}", i), i * 5000, (i + 1) * 5000))
            .collect();
        let out = merge_first_only(segs);
        assert_eq!(out.len(), 19, "每段最多贡献一次首项合并，不应堆成一段");
        assert!(out.iter().all(|s| s.end_ms - s.start_ms <= 10000));

        // 段内多句：第一句并前段，其余各自成段。
        let segs = vec![
            seg("上一句。", 0, 1000),
            seg("首句并前段。第二句独立。第三句独立。", 1000, 4000),
        ];
        let out = merge_first_only(segs);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].text, "上一句。 首句并前段。");
        assert_eq!(out[1].text, "第二句独立。");
        assert_eq!(out[2].text, "第三句独立。");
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

    #[test]
    fn fix_prompt_asks_for_sentence_end_punctuation_and_uses_lang() {
        let prompt = build_asr_fix_system_prompt("英语", None);
        assert!(prompt.contains("英语转录文本"), "语言标签应进入提示词");
        assert!(prompt.contains("语义完整的句子补上句尾标点"));
        assert!(prompt.contains("半句"), "应明确半句不补标点");
        assert!(prompt.contains("不合并也不拆分行"), "行数必须与时间轴绑定");
        let with_hint = build_asr_fix_system_prompt("英语", Some("AI 编程"));
        assert!(with_hint.contains("AI 编程"));
    }

    #[test]
    fn split_multiple_sentences_with_time_proportional() {
        // 一段含三句 → 切成三段；时间按字符数比例分配，首尾覆盖原区间。
        let segs = vec![seg("第一句。第二句话！第三句？", 1000, 4000)];
        let out = split_on_sentence_end(segs);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].text, "第一句。");
        assert_eq!(out[1].text, "第二句话！");
        assert_eq!(out[2].text, "第三句？");
        assert_eq!(out[0].start_ms, 1000);
        assert_eq!(out[2].end_ms, 4000);
        assert!(out[0].end_ms > out[0].start_ms);
        assert!(out[1].start_ms >= out[0].end_ms);
        assert!(out[2].start_ms >= out[1].end_ms);
        for (i, s) in out.iter().enumerate() {
            assert_eq!(s.idx, (i + 1) as u32);
        }
    }

    #[test]
    fn split_ellipsis_does_not_produce_period_only_segments() {
        // 真实案例：'Bolt, Clay, Cardus, and...' 被切成三个 "." 段。
        let segs = vec![seg("Bolt, Clay, Cardus, and...", 148400, 150040)];
        let out = split_on_sentence_end(segs);
        assert_eq!(out.len(), 1, "连续省略号不应产生垃圾段");
        assert_eq!(out[0].text, "Bolt, Clay, Cardus, and...");
    }

    #[test]
    fn split_keeps_single_sentence_and_english_periods() {
        // 无多句时不拆；英文句号同样算分界；空白不产生空段。
        let segs = vec![
            seg("只有一句。", 0, 1000),
            seg("First one.  Second two.", 2000, 4000),
            seg("无标点", 5000, 6000),
        ];
        let out = split_on_sentence_end(segs);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].text, "只有一句。");
        assert_eq!(out[1].text, "First one.");
        assert_eq!(out[2].text, "Second two.");
        assert_eq!(out[3].text, "无标点");
    }
}
