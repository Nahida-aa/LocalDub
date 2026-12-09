//! generate_meta 命令: 用 LLM 从 `mix_video/{lang}/subtitle.srt` 生成 `mix_video/{lang}/meta.{lang}.md`。
//!
//! 目标语言取 translate 落定的事实（`LangPath::from_video_dir`），不写死 zh。
//! 独立 workflow action, 必要参数 `video_dir`。数据源:
//! - 字幕: `{video_dir}/mix_video/{lang}/subtitle.srt` (SRT, 含时间戳)
//! - 视频元数据: `{video_dir}/ytdlp_info.json` (yt-dlp --dump-json, 有 title/uploader/description 等)
//!
//! LLM 输出直接写 markdown 到 `mix_video/{lang}/meta.{lang}.md`。

use std::path::Path;

use anyhow::Context;

use crate::steps::utils::ensure_dir;
use crate::steps::utils::srt::SubtitleSegments;

/// 系统提示: 让 LLM 根据带时间戳的字幕输出结构化章节摘要 (JSON)。
///
/// Rust 侧负责组装 `## title` / `## description` 的固定格式, LLM 只输出
/// `title_translation` (标题中文翻译) 和 `chapters` (时间戳 + 简短标题 + 内容摘要)。
const META_SYSTEM_PROMPT: &str = r#"你是视频章节摘要助手。根据给定的带时间戳字幕, 输出 JSON 对象:

{
  "title_translation": "标题的中文翻译(不包含作者)",
  "description_translation": "视频简介的中文翻译(保留链接/emoji/换行/===== 分隔符等排版)",
  "chapters": [
    { "time": "MM:SS", "title": "该段简短中文标题", "summary": "该段内容摘要(2-4句)" }
  ]
}

要求:
1. title_translation 把视频标题翻译成中文, 不含作者名
2. description_translation 把用户消息里的"视频简介"完整翻译成中文；URL 一律原样保留不翻译，emoji 保留，原有换行与 ===== 分隔符保留；没有简介时输出空字符串
3. chapters 按时间顺序组织, 覆盖整个视频主要内容, time 用 MM:SS 时间戳
4. 每个 chapter 的 title 是该时间段的简短概括, summary 是该段内容摘要
5. 只输出 JSON, 不要 markdown 代码块, 不要额外解释"#;

/// LLM 输出的结构化章节摘要 (解析自 JSON)。
#[derive(serde::Deserialize)]
struct MetaResult {
    title_translation: String,
    #[serde(default)]
    description_translation: String,
    chapters: Vec<MetaChapter>,
}

#[derive(serde::Deserialize)]
struct MetaChapter {
    time: String,
    title: String,
    summary: String,
}

/// 从 ytdlp_info.json 提取的元数据。
struct YtDlpInfo {
    title: String,
    uploader: String,
    upload_date: Option<String>,
    webpage_url: Option<String>,
    description: Option<String>,
}

/// 生成 `{video_dir}/mix_video/{lang}/meta.{lang}.md`。
///
/// 字幕取 translate 落定的目标语言 `{target_lang}.srt`（不写死 zh）；
/// LLM 输出结构化 (title_translation + description_translation + chapters)，
/// Rust 组装固定格式 `## title` + `## description`。
pub async fn generate_meta(input: &crate::input::Input, video_dir: &str) -> anyhow::Result<()> {
    let lang_path = crate::steps::utils::paths::translate::LangPath::from_video_dir(video_dir)
        .map_err(anyhow::Error::msg)?;
    let lang = lang_path.lang();
    let lang_dir = format!("{video_dir}/mix_video/{lang}");
    let srt_path = format!("{lang_dir}/subtitle.srt");
    let segs = SubtitleSegments::read_srt(Path::new(&srt_path))
        .with_context(|| format!("读取字幕失败 (generate_meta 需要 {srt_path})"))?;
    if segs.is_empty() {
        return Err(anyhow::anyhow!("{srt_path} 无字幕段"));
    }

    let info = read_ytdlp_info(video_dir);
    let prompt = build_meta_prompt(
        &segs,
        info.as_ref().map(|i| i.title.as_str()),
        info.as_ref().and_then(|i| i.description.as_deref()),
    );

    let meta_args = &input.steps.meta;
    let provider =
        crate::input::resolve_llm_provider(&input.llm_providers, &meta_args.provider)
            .ok_or_else(|| anyhow::anyhow!("未配置 llm provider: {}", meta_args.provider))?;
    let model = provider.resolve_model(meta_args.model.as_deref(), &meta_args.provider)?;
    let opts = llm::ChatOptions {
        model: Some(model),
        api_base: Some(provider.base_url.clone()),
        system_prompt: META_SYSTEM_PROMPT.to_string(),
        api_key: provider
            .api_key
            .clone()
            .or_else(config_rs::env::openai_api_key),
        // 不设 max_tokens：让服务端按模型上限生成，避免固定 4096 截断。
        max_tokens: None,
        temperature: Some(0.3),
        tools: None,
        tool_choice: None,
    };
    println!(
        "[generate_meta] 调用 LLM 生成 meta.{lang}.md ({} 段字幕)...",
        segs.len(),
        lang = lang
    );
    let raw = llm::chat_completions(&prompt, &opts).await?;

    // LLM 常在字符串值里直接写裸换行（尤其 description 翻译），严格 JSON 解析会
    // 报 "control character found"。先严格、失败后用 llm 的容错解析（转义裸控制
    // 字符、修复非法反斜杠、必要时救援截断），再反序列化成 MetaResult。
    let value = match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(v) => v,
        Err(_) => llm::arguments_parse::parse_arguments_json(&raw)
            .with_context(|| format!("解析 LLM 输出为 JSON 失败: {}", truncate(&raw, 200)))?,
    };
    let result: MetaResult = serde_json::from_value(value)
        .with_context(|| format!("LLM 输出 JSON 字段不合法: {}", truncate(&raw, 200)))?;

    let md = assemble_meta_md(&result, info.as_ref());

    let meta_path = format!("{lang_dir}/meta.{lang}.md");
    if let Some(parent) = Path::new(&meta_path).parent() {
        ensure_dir(parent).with_context(|| format!("创建目录失败: {parent:?}"))?;
    }
    std::fs::write(&meta_path, &md).with_context(|| format!("写入 {meta_path} 失败"))?;
    println!("已生成 {}", meta_path);
    Ok(())
}

/// 组装 meta.md 完整内容 (title + description + 章节摘要)。
fn assemble_meta_md(result: &MetaResult, info: Option<&YtDlpInfo>) -> String {
    let uploader = info.map(|i| i.uploader.as_str()).unwrap_or("");

    let mut md = String::new();
    // title: Rust 组装固定格式
    md.push_str("## title\n\n");
    md.push_str(&format!(
        "{} - {}\n\n",
        result.title_translation.trim(),
        uploader
    ));

    // description: 元数据 (Rust) + 章节摘要 (LLM)
    md.push_str("## description\n\n");
    if let Some(info) = info {
        if !info.title.is_empty() {
            md.push_str(&format!("原视频：{}\n", info.title));
        }
        if !info.uploader.is_empty() {
            md.push_str(&format!("原作者：{}\n", info.uploader));
        }
        if let Some(d) = &info.upload_date {
            md.push_str(&format!("发布日期：{}\n", format_upload_date(d)));
        }
        if let Some(u) = &info.webpage_url {
            md.push_str(&format!("视频链接：{}\n", u));
        }
        md.push('\n');
    }
    // 视频简介译文（LLM 翻译，保留链接/emoji/排版）
    if !result.description_translation.trim().is_empty() {
        md.push_str(result.description_translation.trim());
        md.push_str("\n\n");
    }
    for c in &result.chapters {
        md.push_str(&format!("{} {}\n", c.time.trim(), c.title.trim()));
        if !c.summary.trim().is_empty() {
            md.push_str(&format!("{}\n", c.summary.trim()));
        }
        md.push('\n');
    }
    md
}

/// 截断字符串 (错误信息用)。
fn truncate(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        chars[..max].iter().collect::<String>() + "..."
    }
}

/// 读 `{video_dir}/ytdlp_info.json`, 提取元数据。文件缺失/解析失败返回 None (本地视频无)。
fn read_ytdlp_info(video_dir: &str) -> Option<YtDlpInfo> {
    let path = format!("{video_dir}/ytdlp_info.json");
    let raw = std::fs::read_to_string(&path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|s| s.to_string());
    let title = get("title").unwrap_or_default();
    let uploader = get("uploader").unwrap_or_default();
    if title.is_empty() && uploader.is_empty() {
        return None;
    }
    Some(YtDlpInfo {
        title,
        uploader,
        upload_date: get("upload_date"),
        webpage_url: get("webpage_url"),
        description: get("description"),
    })
}

/// 构造 LLM 用户 prompt: 视频标题 (供翻译) + 按时间戳排的字幕。
///
/// 文本直接用 [`SubtitleSegments`] 的 `text`：SRT 文件里没有原文/译文之分，
/// 不需要「dst 为空回退 text」那类的选择逻辑。
fn build_meta_prompt(
    segs: &SubtitleSegments,
    title: Option<&str>,
    description: Option<&str>,
) -> String {
    let mut p = String::new();
    if let Some(t) = title {
        p.push_str(&format!("视频标题：{}\n\n", t));
    }
    if let Some(d) = description.filter(|d| !d.trim().is_empty()) {
        // 简介可能很长（含章节列表/链接），截断防止把 prompt 撑爆。
        let cap = 3000;
        let body = if d.chars().count() > cap {
            let truncated: String = d.chars().take(cap).collect();
            format!("{truncated}\n…（已截断）")
        } else {
            d.to_string()
        };
        p.push_str(&format!("视频简介（请完整翻译成中文）：\n{body}\n\n"));
    }
    p.push_str("字幕内容（时间戳 文本）：\n");
    for s in segs.iter() {
        let text = s.text.trim();
        if !text.is_empty() {
            p.push_str(&format!("{} {}\n", format_ts(s.start_ms), text));
        }
    }
    p
}

/// 毫秒 → `MM:SS` (如 81200 → 01:21)。
fn format_ts(ms: u32) -> String {
    let total = ms / 1000;
    let mm = total / 60;
    let ss = total % 60;
    format!("{mm:02}:{ss:02}")
}

/// yt-dlp upload_date (如 "20260819") → "2026-08-19"; 非法原样返回。
fn format_upload_date(d: &str) -> String {
    let b = d.as_bytes();
    if b.len() == 8 && b.iter().all(|c| c.is_ascii_digit()) {
        format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8])
    } else {
        d.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subtitle::SubtitleSegment;

    #[test]
    fn format_ts_variants() {
        assert_eq!(format_ts(0), "00:00");
        assert_eq!(format_ts(60_000), "01:00");
        assert_eq!(format_ts(81_200), "01:21");
        assert_eq!(format_ts(773_000), "12:53");
    }

    #[test]
    fn format_upload_date_variants() {
        assert_eq!(format_upload_date("20260819"), "2026-08-19");
        assert_eq!(format_upload_date("unknown"), "unknown");
    }

    #[test]
    fn build_meta_prompt_includes_title_and_subtitles() {
        let segs = SubtitleSegments(vec![SubtitleSegment {
            idx: 1,
            text: "你知道 TypeScript 是什么样的".to_string(),
            start_ms: 160,
            end_ms: 4900,
        }]);
        let p = build_meta_prompt(
            &segs,
            Some("I tried Compiled Typescript"),
            Some("Head to https://example.com for 10% off"),
        );
        assert!(p.contains("视频标题：I tried Compiled Typescript"));
        assert!(p.contains("视频简介（请完整翻译成中文）："));
        assert!(p.contains("Head to https://example.com for 10% off"));
        assert!(p.contains("00:00 你知道 TypeScript 是什么样的"));
    }

    #[test]
    fn parses_llm_json_with_literal_newlines_in_strings() {
        // LLM 常在 description_translation 里直接写裸换行，严格 JSON 会失败。
        let raw = r#"{
  "title_translation": "我通关了PVZ混合袋... 简直疯狂",
  "description_translation": "击败这个Roguelike模组太有趣了！希望大家喜欢 :)
- 音乐:
* Color Your Night - Persona 3 Reload
* Sunny Driftwood Shore - Mario & Luigi Dream Tea",
  "chapters": [{"time": "00:00", "title": "开场", "summary": "介绍。"}]
}"#;
        let value = match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(v) => v,
            Err(_) => llm::arguments_parse::parse_arguments_json(raw).unwrap(),
        };
        let result: MetaResult = serde_json::from_value(value).unwrap();
        assert!(result.description_translation.contains("- 音乐:"));
        assert!(result.description_translation.contains("Color Your Night"));
    }

    #[test]
    fn build_meta_prompt_truncates_long_description() {
        let segs = SubtitleSegments(vec![SubtitleSegment {
            idx: 1,
            text: "字幕".to_string(),
            start_ms: 0,
            end_ms: 1000,
        }]);
        let long = "x".repeat(3100);
        let p = build_meta_prompt(&segs, None, Some(&long));
        assert!(p.contains("已截断"));
        assert!(p.matches('x').count() <= 3000);
    }

    #[test]
    fn assemble_meta_md_uses_llm_translation_and_info() {
        let result = MetaResult {
            title_translation: "我尝试了编译型 TypeScript".to_string(),
            description_translation: "前往 https://example.com 享受 10% 折扣".to_string(),
            chapters: vec![MetaChapter {
                time: "00:00".to_string(),
                title: "TypeScript 的本质".to_string(),
                summary: "介绍 TypeScript 作为转译语言。".to_string(),
            }],
        };
        let info = YtDlpInfo {
            title: "I tried Compiled Typescript".to_string(),
            uploader: "The PrimeTime".to_string(),
            upload_date: Some("20260819".to_string()),
            webpage_url: Some("https://youtu.be/2g63UXaynaA".to_string()),
            description: None,
        };
        let md = assemble_meta_md(&result, Some(&info));
        assert!(md.contains("## title"));
        assert!(md.contains("我尝试了编译型 TypeScript - The PrimeTime"));
        assert!(md.contains("## description"));
        assert!(md.contains("原视频：I tried Compiled Typescript"));
        assert!(md.contains("原作者：The PrimeTime"));
        assert!(md.contains("发布日期：2026-08-19"));
        assert!(md.contains("前往 https://example.com 享受 10% 折扣"));
        assert!(md.contains("00:00 TypeScript 的本质"));
        assert!(md.contains("介绍 TypeScript 作为转译语言。"));
    }

    #[test]
    fn assemble_meta_md_without_info() {
        let result = MetaResult {
            title_translation: "标题".to_string(),
            description_translation: String::new(),
            chapters: vec![],
        };
        let md = assemble_meta_md(&result, None);
        assert!(md.contains("## title"));
        assert!(md.contains("标题 - ")); // uploader 为空
        assert!(!md.contains("原视频："));
    }
}
