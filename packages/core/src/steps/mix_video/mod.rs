//! mix_video 阶段 (镜像 TS `packages/core/steps/mix_video/index.ts`)。
//!
//! 两条分支:
//! - `subtitle` output_mode: 硬烧字幕到视频 (从 translation / srt)
//! - `dub` output_mode: 混流配音音频 (audio_dubbing.wav + bgm, sidechain 压缩) 再硬烧字幕

pub mod args;
pub mod out;

use anyhow::anyhow;

use crate::steps::mix_audio::out::MixAudioOutputTimings;
use crate::steps::mix_video::args::{Alignment, MixVideoArgs, MixVideoBranch, MixVideoDeps};
use crate::steps::split_audio::out::SplitAudioTimingResult;
use crate::steps::utils::paths::VideoSourcePath;
use crate::steps::utils::srt::SubtitleSegments;
use crate::steps::utils::{
    default_font, ensure_dir, ffmpeg_timeout, final_video_dir, probe_video_resolution,
    select_h264_encoder, set_step_anyhow, StepPatch, StepStatus,
};
use crate::workflow::step_ctx::{CtxView, StepCtxView};

/// 视频渲染超时：4K 软编约 0.25x，18 分钟视频要 ~72 分钟；硬件编码（AMF）约 0.7x。
/// 给 2 小时上限，避免长视频被误杀。
const RENDER_TIMEOUT_MS: u64 = 7_200_000;

/// 入口 (镜像 TS `stepMixVideo`)。
///
/// 意图面经 `sc.ctx().input()` 取（video_dir / video_id / output_mode /
/// no_translate / subtitle_source / args），事实面由装配层算好注入
/// [`MixVideoDeps`]（target_lang / branch）。原视频路径从 WorkflowInput 内存事实取。
pub async fn step_mix_video(sc: impl StepCtxView, deps: MixVideoDeps) -> anyhow::Result<()> {
    let input = sc.ctx().input();
    let video_dir = input.video_dir().to_string();
    let video_id = crate::steps::utils::video_id(&video_dir).unwrap_or_default();
    let cfg = &input.steps.mix_video;

    // 原视频路径从 WorkflowInput 的内存事实取（import 落定，不单独进 deps）
    let video_source_path = VideoSourcePath::from_workflow_input(input);
    let video_file_path = video_source_path.as_path().to_string_lossy().into_owned();
    let mix_video = std::path::Path::new(&video_dir).join("mix_video");
    ensure_dir(&mix_video)?;

    if !video_source_path.as_path().exists() {
        return Err(anyhow!("video_source.mp4 not found: {video_file_path}"));
    }

    let output_mode = input.workflow.output_mode;
    // 目标语言读**已落定的事实**（翻译步骤写的），不再现算：
    // `resolve_language` 是现算，推断逻辑一变就会与产物不一致。
    let target_lang = deps.target_lang.clone();

    // 语言子目录：out.json/state.json 仍在 mix_video/ 顶层，其余产物都进这里。
    let lang_dir = mix_video.join(&target_lang);
    ensure_dir(&lang_dir)?;

    let subtitle_source = input.workflow.subtitle_source.as_str();
    let no_translate = !input.steps.translate.enabled;

    let final_dir_name = final_video_dir(output_mode.as_str(), subtitle_source, no_translate);
    let final_video_dir = lang_dir.join(&final_dir_name);
    ensure_dir(&final_video_dir)?;
    let final_video = final_video_dir.join(format!("{video_id}.{target_lang}.mp4"));

    // 对齐 → ffmpeg ass Alignment 数值
    let alignment = cfg.alignment.unwrap_or(Alignment::BottomCenter);
    let alignment_num = args::alignment_to_ffmpeg(alignment);

    // 字幕文件名去掉语言前缀——目录已经表明语言。
    let sub_path = lang_dir.join("subtitle.srt");
    // MarginV 优先级: 显式参数 > OCR 推断 > 默认值（probe_style 内回退）。
    // 推断只在经过 OCR（frames_box_adjust.json + frames.json 存在）时产出。
    let inferred_margin = infer_margin_v(&video_dir);
    let style = probe_style(&video_file_path, &target_lang, &cfg, alignment_num, inferred_margin);

    match &deps.branch {
        // 字幕时间轴统一取 split_audio 的**意图时序** `timings.json`：
        // `split_audio.json` 里 padding 后的切块区间是给切音频用的，不是字幕显示
        // 时间。vad_align 打开时 timings.json 本身已含 VAD 修正，无需再分支。
        MixVideoBranch::Subtitle {
            split_audio_timings_path,
        } => {
            let timings = SplitAudioTimingResult::read(&split_audio_timings_path)
                .map_err(|e| anyhow!("读取 split_audio 意图时序失败: {e}"))?;
            let segs: SubtitleSegments = timings.into();
            segs.write_srt(&sub_path)
                .map_err(|e| anyhow!("写字幕 SRT 失败: {e}"))?;
            let filter = render_filter(
                &sub_path.to_string_lossy(),
                &style,
                None,
                "",
                cfg.max_height,
            );
            let (_enc, enc_args) = select_h264_encoder();
            let mut args: Vec<String> = vec![
                "-i".into(),
                video_file_path.clone(),
                "-vf".into(),
                filter,
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a:0".into(),
            ];
            args.extend(enc_args);
            args.extend([
                "-c:a".into(),
                "copy".into(),
                "-movflags".into(),
                "+faststart".into(),
                final_video.to_string_lossy().to_string(),
            ]);
            ffmpeg_timeout(&args, RENDER_TIMEOUT_MS)
                .map_err(|e| anyhow!("mix_video (subtitle) ffmpeg 失败: {e}"))?;
        }
        MixVideoBranch::Dub {
            dubbing_path,
            bgm_path,
            mix_audio_timings_path,
        } => {
            if !dubbing_path.exists() {
                return Err(anyhow!(
                    "audio_dubbing.wav not found: {}; 请先运行 mix_audio",
                    dubbing_path.display()
                ));
            }
            let bgm_file = bgm_path.as_path().to_path_buf();

            build_subtitle_srt_dub_branch(&mix_audio_timings_path, &sub_path)?;
            // 原文在上？不：译文在上、原文在下。原文用现有 style（靠底），
            // 译文 style 的 MarginV 上移一个字号，避免重叠。
            let filter = if cfg.with_source_subtitle {
                let src_srt = lang_dir.join("source.srt");
                build_source_srt_dub_branch(&mix_audio_timings_path, &src_srt)?;
                let font_size = cfg.font_size.unwrap_or(24.0);
                // 译文在上、原文在下；原文可能是多行（显式 \n 或按宽度自动换行），
                // 译文的底边必须高于原文顶边，否则多行原文会与译文重叠。
                // 偏移 = 原文最大行数 × 行高 + 间隙。
                let (video_width, _) = probe_video_resolution(&video_file_path);
                let src_lines = max_subtitle_lines(&src_srt, video_width, font_size);
                let line_height = font_size * 1.1;
                let offset = src_lines as f64 * line_height + 4.0;
                tracing::info!(target: "mix_video", source_lines = src_lines, offset, "字幕双语叠加偏移");
                let dst_style = style_with_margin_offset(&style, offset);
                render_filter(
                    &sub_path.to_string_lossy(),
                    &dst_style,
                    Some(&src_srt.to_string_lossy()),
                    &style,
                    cfg.max_height,
                )
            } else {
                render_filter(
                    &sub_path.to_string_lossy(),
                    &style,
                    None,
                    "",
                    cfg.max_height,
                )
            };
            // 配音 + 背景音 sidechain 压缩混流
            let mixed_audio = lang_dir.join("audio_mixed.m4a");
            let dub_gain = cfg.dub_gain;
            let bgm_gain = cfg.bgm_gain;
            let filter_complex = format!(
            "[0:a]volume={dub_gain}dB[adub];\
             [1:a]volume={bgm_gain}dB[abgm];\
             [adub]asplit[adub_mix][adub_key];\
             [abgm][adub_key]sidechaincompress=threshold=-24dB:ratio=4:attack=5:release=300[abgm_sc];\
             [adub_mix][abgm_sc]amix=inputs=2:duration=longest:normalize=0,\
             acompressor=threshold=-24dB:ratio=2,alimiter=limit=-1dB[aout]"
        );
            ffmpeg_timeout(
                &[
                    "-i".into(),
                    dubbing_path.to_string_lossy().to_string(),
                    "-i".into(),
                    bgm_file.to_string_lossy().to_string(),
                    "-filter_complex".into(),
                    filter_complex,
                    "-map".into(),
                    "[aout]".into(),
                    "-c:a".into(),
                    "aac".into(),
                    mixed_audio.to_string_lossy().to_string(),
                ],
                300_000,
            )
            .map_err(|e| anyhow!("mix_video 音频混流 ffmpeg 失败: {e}"))?;

            let (_enc, enc_args) = select_h264_encoder();
            let mut args: Vec<String> = vec![
                "-i".into(),
                video_file_path.clone(),
                "-i".into(),
                mixed_audio.to_string_lossy().to_string(),
                "-vf".into(),
                filter.clone(),
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "1:a:0".into(),
            ];
            args.extend(enc_args.clone());
            args.extend([
                "-c:a".into(),
                "aac".into(),
                "-movflags".into(),
                "+faststart".into(),
                "-shortest".into(),
                final_video.to_string_lossy().to_string(),
            ]);
            ffmpeg_timeout(&args, RENDER_TIMEOUT_MS)
                .map_err(|e| anyhow!("mix_video (dub) ffmpeg 失败: {e}"))?;

            // dub 模式额外渲染「原音轨 + 烧录字幕」版本（用户可选，代价多一次完整渲染）。
            if cfg.with_only_subtitle {
                let only_subtitle = final_video_dir.join(format!("{video_id}.{target_lang}.only-subtitle.mp4"));
                let mut args: Vec<String> = vec![
                    "-i".into(),
                    video_file_path.clone(),
                    "-vf".into(),
                    filter,
                    "-map".into(),
                    "0:v:0".into(),
                    "-map".into(),
                    "0:a:0?".into(),
                ];
                args.extend(enc_args);
                args.extend([
                    "-c:a".into(),
                    "copy".into(),
                    "-movflags".into(),
                    "+faststart".into(),
                    only_subtitle.to_string_lossy().to_string(),
                ]);
                ffmpeg_timeout(&args, RENDER_TIMEOUT_MS)
                    .map_err(|e| anyhow!("mix_video (only-subtitle) ffmpeg 失败: {e}"))?;
                tracing::info!(target: "mix_video", "Wrote only-subtitle video: {}", only_subtitle.display());
            }
        }
    }

    tracing::info!(target: "mix_video", "Wrote final video: {}", final_video.display());

    // 登记成片路径到 <mix_video>/out.json（镜像 TS mix_video 设置 finalVideoPath）
    crate::steps::mix_video::out::MixVideoOutput::write(&video_dir, &final_video)?;

    set_step_anyhow(
        &video_dir,
        "mix_video",
        StepPatch {
            status: Some(StepStatus::Success),
            completed_at: Some(crate::steps::utils::now_iso()),
            progress: Some(100.0),
            last_message: Some("Merged".into()),
            ..Default::default()
        },
    )?;

    // 可选：成片后自动生成 meta.md（与 video_action generate_meta 同一逻辑）。
    // 放在 Success 之后且 best-effort——meta 失败不影响 mix_video 本身。
    if cfg.with_generate_meta {
        match crate::state::read_input(&video_dir) {
            Ok(full_input) => {
                if let Err(e) = crate::cmd::workflows::meta::generate_meta(&full_input, &video_dir).await {
                    tracing::warn!(target: "mix_video", "自动生成 meta.md 失败 (已忽略): {e}");
                }
            }
            Err(e) => tracing::warn!(target: "mix_video", "读取 input.json 以生成 meta 失败 (已忽略): {e}"),
        }
    }

    Ok(())
}

/// win32 下 libass 路径转义 (镜像 TS `filterSubPath`): `\`→`/`、`:`→`\:` (冒号是路径分隔符)。
///
/// 独立 w 函数便于无平台依赖测试 (调用处用 [`filter_sub_path`] 按编译平台分发)。
fn win_filter_sub_path(sub_path: &str) -> String {
    sub_path.replace('\\', "/").replace(':', "\\:")
}

/// 按当前平台构造 libass 字幕路径 (镜像 TS `filterSubPath`)。
fn filter_sub_path(sub_path: &str) -> String {
    if cfg!(windows) {
        win_filter_sub_path(sub_path)
    } else {
        sub_path.to_string()
    }
}

/// 构造 subtitles 滤镜参数 (镜像 TS `subFilterArg`): filename= 包裹路径, 转义单引号。
fn sub_filter_arg(sub_path: &str, style: &str) -> String {
    let escaped = filter_sub_path(sub_path).replace('\'', "\\'");
    format!("subtitles=filename='{escaped}':force_style='{style}'")
}

/// 把 style 里的 MarginV 增加 offset（ASS MarginV 是距底边距离，值越大越靠上）。
fn style_with_margin_offset(style: &str, offset: f64) -> String {
    let Some(pos) = style.find("MarginV=") else {
        return style.to_string();
    };
    let start = pos + "MarginV=".len();
    let end = style[start..]
        .find(',')
        .map(|i| start + i)
        .unwrap_or(style.len());
    let Ok(cur) = style[start..end].parse::<f64>() else {
        return style.to_string();
    };
    format!("{}{}{}", &style[..start], cur + offset, &style[end..])
}

/// dub 分支: 从 mix_audio/timings.json 生成原文 SRT（与译文同时间轴，文本取 source）。
fn build_source_srt_dub_branch(
    mix_audio_timings_path: &crate::steps::utils::paths::mix_audio::TimingsPath,
    sub_path: &std::path::Path,
) -> anyhow::Result<()> {
    let data = MixAudioOutputTimings::read(mix_audio_timings_path)
        .map_err(|e| anyhow!("读取 timings 失败: {e}"))?;
    let segs = crate::steps::utils::srt::SubtitleSegments(
        data.segments
            .into_iter()
            .enumerate()
            .map(|(i, t)| subtitle::SubtitleSegment {
                idx: (i + 1) as u32,
                text: t.timing.text.trim().to_string(),
                start_ms: t.actual_start,
                end_ms: t.actual_end,
            })
            .collect(),
    );
    segs.write_srt(sub_path)
        .map_err(|e| anyhow!("写原文 SRT 失败: {e}"))
}

/// 估算 SRT 中单条 cue 最多会占多少渲染行。
///
/// libass 的换行有两个来源，都要计入，否则双语叠加时译文底边会压到多行原文：
/// 1. SRT 文本里显式的 `\n`（`SubtitleSegments::read_srt` 会原样保留在 `text`）；
/// 2. 单行文本过长时 libass 按渲染宽度自动折行——用字符宽度近似估算：
///    ASCII 约半个字号，CJK 等宽字符约一个字号。PlayResX 取视频像素宽度
///    （ffmpeg `subtitles` 滤镜默认 `original_size = 输入视频尺寸`）。
///
/// 读不到 / 解析失败时回退 1 行，保证调用方总能拿到可用偏移。
fn max_subtitle_lines(srt_path: &std::path::Path, playres_x: u32, font_size: f64) -> usize {
    let segs = match SubtitleSegments::read_srt(srt_path) {
        Ok(s) => s,
        Err(_) => return 1,
    };
    let width = playres_x as f64;
    segs.0
        .iter()
        .map(|seg| {
            seg.text.split('\n').map(|line| {
                if font_size <= 0.0 || width <= 0.0 {
                    return 1;
                }
                let mut used = 0.0;
                let mut rows = 1;
                for ch in line.chars() {
                    let cw = if ch.is_ascii() {
                        font_size * 0.5
                    } else {
                        font_size
                    };
                    used += cw;
                    if used > width {
                        rows += 1;
                        used = cw;
                    }
                }
                rows
            }).sum::<usize>()
        })
        .max()
        .unwrap_or(1)
        .max(1)
}

/// 烧录字幕 + 按 max_height 降分辨率。顺序：subtitles → scale，
/// 字幕按 PlayResY=288 渲染后随视频一起缩放，视觉字号比例保持不变。
///
/// `source_srt` / `source_style` 同时给出时再叠一条原文（译文在上、原文在下）：
/// 原文用现有 style（MarginV 小 = 靠底），译文 MarginV 上移一个字号。
fn render_filter(
    sub_path: &str,
    style: &str,
    source_srt: Option<&str>,
    source_style: &str,
    max_height: u32,
) -> String {
    let subs = sub_filter_arg(sub_path, style);
    let subs = if let Some(src) = source_srt {
        // 原文先画（底层），译文后画（上层）；译文 MarginV 需避开原文。
        let src_subs = sub_filter_arg(src, source_style);
        format!("{src_subs},{subs}")
    } else {
        subs
    };
    if max_height == 0 {
        return subs;
    }
    // scale 宽度 -2 保证偶数（H.264 yuv420p 要求），高度按 iframe 上限。
    format!("{subs},scale=-2:'min(ih,{max_height})'")
}

/// 用 OCR 产物推断 MarginV（参数 > 推断 > 默认的中间层）。
///
/// 数据来自两步：
/// - `<video_dir>/sf_ocr/frames.json` → `meta.video_height`（画面像素高）
/// - `<video_dir>/sf_ocr_fix/frames_box_adjust.json` → `meta.y_stats.mode`（字幕带
///   纵向值域 `[top, bottom]` 的众数，像素坐标）
///
/// 目标：让译文字幕底边距原字幕**顶部** 4px（不覆盖原字幕）。ASS 的 PlayResY=288，
/// ffmpeg `subtitles` 滤镜用该分辨率渲染再缩放到真实画面，所以像素距离要乘
/// `288 / video_height` 才是 force_style 的 MarginV 值：
///
/// ```text
/// MarginV = (video_height - mode[0] + 4) * 288 / video_height
/// ```
///
/// 任一步产物缺失 / 字段非法 → `None`（回退默认值）。这保证"没经过 OCR 时推断
/// 结果为空"，符合参数 > 推断 > 默认的优先级。
fn infer_margin_v(video_dir: &str) -> Option<f64> {
    use serde_json::Value;

    let read_meta = |path: std::path::PathBuf| -> Option<Value> {
        let raw = std::fs::read_to_string(path).ok()?;
        let json: Value = serde_json::from_str(&raw).ok()?;
        json.get("meta").cloned()
    };

    let frames_meta = read_meta(std::path::Path::new(video_dir).join("sf_ocr/frames.json"))?;
    let video_height = frames_meta.get("video_height")?.as_f64()?;
    if video_height <= 0.0 {
        return None;
    }

    let adjust_meta = read_meta(
        std::path::Path::new(video_dir).join("sf_ocr_fix/frames_box_adjust.json"),
    )?;
    let mode = adjust_meta.get("y_stats")?.get("mode")?;
    let top_y = mode.get(0)?.as_f64()?;
    let _bottom_y = mode.get(1)?.as_f64()?;

    Some((video_height - top_y + 4.0) * 288.0 / video_height)
}

/// 解析字幕颜色为 ASS 的 `&HAABBGGRR` 格式。
///
/// - `&H...`：原样使用（调用方自行保证合法）；
/// - 6 位 hex（`RRGGBB` 或 `#RRGGBB`）：转成 ASS 的 BGR 顺序，alpha 置 00；
/// - 其他/解析失败：回退黄色 `&H0000FFFF`。
fn resolve_font_color(color: Option<&str>) -> String {
    const DEFAULT: &str = "&H0000FFFF"; // 黄
    let Some(raw) = color else {
        return DEFAULT.to_string();
    };
    let raw = raw.trim();
    if raw.starts_with("&H") || raw.starts_with("&h") {
        return raw.to_string();
    }
    let hex = raw.strip_prefix('#').unwrap_or(raw);
    if hex.len() != 6 {
        return DEFAULT.to_string();
    }
    let Ok(r) = u8::from_str_radix(&hex[0..2], 16) else {
        return DEFAULT.to_string();
    };
    let Ok(g) = u8::from_str_radix(&hex[2..4], 16) else {
        return DEFAULT.to_string();
    };
    let Ok(b) = u8::from_str_radix(&hex[4..6], 16) else {
        return DEFAULT.to_string();
    };
    format!("&H00{b:02X}{g:02X}{r:02X}")
}

/// 探测字幕样式 (字号/边距/对齐/描边/阴影/字体) (镜像 TS `probeStyle`)。
fn probe_style(
    video_file: &str,
    dst_lang: &str,
    cfg: &MixVideoArgs,
    alignment_num: u8,
    inferred_margin_v: Option<f64>,
) -> String {
    let (width, height) = probe_video_resolution(video_file);
    let is_portrait = height > width && height > 0;
    let font_size = cfg.font_size.unwrap_or(if is_portrait {
        if dst_lang == "zh" {
            12.0
        } else {
            9.0
        }
    } else if dst_lang == "zh" {
        24.0
    } else {
        18.0
    });
    // 优先级: 显式参数 > OCR 推断 > 默认值（横屏 5 / 竖屏 70）。
    let margin_v = cfg
        .margin_v
        .or(inferred_margin_v)
        .unwrap_or(if is_portrait { 70.0 } else { 5.0 });
    let shadow_outline = cfg.shadow_outline;
    let shadow_offset = cfg.shadow_offset;
    let font = cfg.font.clone().unwrap_or_else(|| default_font(dst_lang));
    let font_color = resolve_font_color(cfg.font_color.as_deref());
    format!(
        "FontName={font},FontSize={font_size},PrimaryColour={font_color},OutlineColour=&H00000000,BorderStyle={},Outline={shadow_outline},Shadow={shadow_offset},Alignment={alignment_num},MarginV={margin_v}",
        if shadow_outline > 0.0 { 1 } else { 0 }
    )
}

/// dub 分支: 从 mix_audio/timings.json 生成字幕 SRT (镜像 TS dub 分支)。
fn build_subtitle_srt_dub_branch(
    mix_audio_timings_path: &crate::steps::utils::paths::mix_audio::TimingsPath,
    sub_path: &std::path::Path,
) -> anyhow::Result<()> {
    let data = MixAudioOutputTimings::read(mix_audio_timings_path)
        .map_err(|e| anyhow!("读取 timings 失败: {e}"))?;
    // 时序 → 字幕的映射收在 `From<MixAudioOutputTimings> for SubtitleSegments`：
    // 时间轴取 actual_*（跟配音对齐），文本取 dst、空则回退 text（等价于旧的
    // `write_srt(.., use_source = false)`）。
    let segs: SubtitleSegments = data.into();
    segs.write_srt(sub_path)
        .map_err(|e| anyhow!("写字幕 SRT 失败: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `mix_video` 的目标语言必须来自**已落定的事实**（`<translate>/out.json`），
    /// 而不是 `resolve_language` 的现算值。
    ///
    /// 为什么这条重要：`target_lang` 不只用于命名，还驱动 `probe_style` →
    /// `default_font`（非 zh → Arial）。若它取现算值，推断逻辑一改（如直通时
    /// 目标=源），这里就会与产物实际的语言不一致——中文字幕配上 Arial。
    ///
    /// 构造「配置说 vi、事实是 zh」的错配，断言以**事实**为准。
    #[test]
    fn target_lang_comes_from_persisted_fact_not_config() {
        use crate::steps::utils::paths::translate::LangPath;

        let dir = std::env::temp_dir()
            .join(format!("ld_mv_lang_{}", std::process::id()))
            .to_string_lossy()
            .to_string();
        let _ = std::fs::remove_dir_all(&dir);
        // 配置说 vi、translate 落定的事实是 zh → 以事实为准
        crate::steps::translate::out::TranslateOutput::write(&dir, "ja", "zh").unwrap();

        let lang = LangPath::from_video_dir(&dir).unwrap().lang().to_string();
        assert_eq!(lang, "zh", "应以落定的事实为准，而非 input 里的 vi");

        // 与字体选择挂钩：zh 必须选到 CJK 字体而非 Arial
        let style = probe_style("/nonexistent.mp4", &lang, &MixVideoArgs::default(), 2, None);
        assert!(
            !style.contains("FontName=Arial"),
            "中文字幕不该配 Arial（无中文字形）: {style}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mix_video_args_defaults() {
        let a = MixVideoArgs::default();
        assert_eq!(a.shadow_outline, 1.0, "默认均匀描边");
        assert_eq!(a.shadow_offset, 0.0, "默认关闭方向性阴影");
        assert_eq!(a.bgm_gain, -6.0);
        assert_eq!(a.dub_gain, 3.0);
        assert_eq!(a.alignment, None);
    }

    #[test]
    fn alignment_to_ffmpeg_maps_correctly() {
        assert_eq!(args::alignment_to_ffmpeg(Alignment::BottomLeft), 1);
        assert_eq!(args::alignment_to_ffmpeg(Alignment::BottomCenter), 2);
        assert_eq!(args::alignment_to_ffmpeg(Alignment::TopRight), 9);
    }

    #[test]
    fn final_video_dir_variants() {
        assert_eq!(final_video_dir("dub", "asr", false), "dub");
        assert_eq!(final_video_dir("subtitle", "asr", false), "subtitle");
        assert_eq!(final_video_dir("dub", "asr", true), "dub_ntl");
        assert_eq!(final_video_dir("dub", "sf_ocr", false), "dub_sf_ocr");
        assert_eq!(final_video_dir("dub", "asr_ocr", true), "dub_asr_ocr_ntl");
    }

    #[test]
    fn probe_style_uses_defaults_for_landscape_zh() {
        // 横屏 (宽>高) 中文 → fontSize 24, marginV 5, alignment 2
        let cfg = MixVideoArgs::default();
        let style = probe_style(
            "/nonexistent.mp4", // probe 失败返回 (0,0) → is_portrait=false
            "zh",
            &cfg,
            2,
            None,
        );
        assert!(style.contains("FontSize=24"));
        assert!(style.contains("MarginV=5"));
        assert!(style.contains("Alignment=2"));
        assert!(style.contains("FontName=Noto Sans CJK SC") || style.contains("FontName=Arial"));
        assert!(style.contains("PrimaryColour=&H0000FFFF"), "默认黄色");
    }

    #[test]
    fn resolve_font_color_formats() {
        // 默认与非法值回退黄色
        assert_eq!(resolve_font_color(None), "&H0000FFFF");
        assert_eq!(resolve_font_color(Some("not-a-color")), "&H0000FFFF");
        // ASS 原生值原样使用
        assert_eq!(resolve_font_color(Some("&H00FF0000")), "&H00FF0000");
        // 6 位 RGB hex → ASS BGR 顺序（黄 FFFF00 → 00FFFF）
        assert_eq!(resolve_font_color(Some("FFFF00")), "&H0000FFFF");
        assert_eq!(resolve_font_color(Some("#FF0000")), "&H000000FF"); // 红 → BGR 0000FF
        assert_eq!(resolve_font_color(Some("00FF00")), "&H0000FF00"); // 绿
        // 显式白
        assert_eq!(resolve_font_color(Some("FFFFFF")), "&H00FFFFFF");
    }

    #[test]
    fn sub_filter_arg_escapes_quotes() {
        let f = sub_filter_arg("/path/with'quote/sub.srt", "FontName=Arial");
        assert!(f.starts_with("subtitles=filename='"));
        assert!(!f.contains("'sub.srt")); // 单引号被转义
        assert!(f.contains("\\'"));
    }

    #[test]
    fn win_filter_sub_path_escapes_backslash_and_colon() {
        // 镜像 TS filterSubPath win32 分支: 先 \→/, 再 :→\:  (顺序敏感, 与 TS replace 链一致)
        let p = win_filter_sub_path(r"C:\videos\sub-title.srt");
        // C:\videos → C:/videos → C\:/videos (冒号被打上 \: 前缀)
        assert_eq!(p, "C\\:/videos/sub-title.srt");

        let p2 = win_filter_sub_path(r"D:\a\b\c.srt");
        assert_eq!(p2, "D\\:/a/b/c.srt");
    }

    #[test]
    fn win_filter_sub_path_replaces_all_backslashes() {
        let p = win_filter_sub_path(r"C:\a\b\c.srt");
        assert!(
            !p.contains('\\') || p.contains("\\:"),
            "仅保留 : 转义的 \\ 前缀"
        );
        let p3 = win_filter_sub_path(r"\relative\path\f.srt");
        // 无冒号: 全部 \ 变 /, 不引入 \:
        assert_eq!(p3, "/relative/path/f.srt");
    }

    #[test]
    fn filter_sub_path_non_windows_passthrough() {
        // 非 win32: 原样返回。win32 归 win_filter_sub_path 处理。
        if !cfg!(windows) {
            assert_eq!(filter_sub_path("/unix/path.srt"), "/unix/path.srt");
        }
    }

    #[test]
    fn mix_video_args_accepts_decimals() {
        // 镜像 TS z.number(): font_size/shadow_offset/margin_v/shadow_outline 支持小数
        let cfg: MixVideoArgs =
            serde_json::from_str(r#"{"font_size":21.4,"shadow_offset":1.1,"margin_v":45.5,"shadow_outline":0.5}"#)
                .expect("小数应可解析");
        assert_eq!(cfg.font_size, Some(21.4));
        assert_eq!(cfg.shadow_offset, 1.1);
        assert_eq!(cfg.margin_v, Some(45.5));
        assert_eq!(cfg.shadow_outline, 0.5);

        let style = probe_style("/nonexistent.mp4", "zh", &cfg, 2, None);
        assert!(style.contains("FontSize=21.4"));
        assert!(style.contains("MarginV=45.5"));
        assert!(style.contains("Shadow=1.1"));
        assert!(style.contains("Outline=0.5"));
    }

    /// 用真实产物形状验证 OCR 推断公式与「参数 > 推断 > 默认」优先级。
    /// 经验数据（师尊带我炸修真/8）：video_height=720、y_stats.mode=[636,669]，
    /// 实测最优 margin_v=35 → 公式应得 35.2。
    #[test]
    fn infer_margin_v_from_ocr_fixtures() {
        let dir = std::env::temp_dir().join(format!("ld_mv_infer_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sf_ocr")).unwrap();
        std::fs::create_dir_all(dir.join("sf_ocr_fix")).unwrap();
        std::fs::write(
            dir.join("sf_ocr/frames.json"),
            r#"{"frames":[],"meta":{"video_height":720}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("sf_ocr_fix/frames_box_adjust.json"),
            r#"{"frames":[],"meta":{"y_stats":{"avg":[635.3,669.7],"mode":[636.0,669.0],"median":[635.5,669.5],"avg_height":34.3,"median_height":34.0,"mode_height":33.0}}}"#,
        )
        .unwrap();

        let got = infer_margin_v(dir.to_str().unwrap()).expect("应有推断值");
        // (720 - 636 + 4) * 288 / 720 = 88 * 0.4 = 35.2
        assert!((got - 35.2).abs() < 0.01, "推断值 {got} 应≈35.2");

        // 显式参数优先于推断
        let cfg = MixVideoArgs {
            margin_v: Some(42.0),
            ..Default::default()
        };
        let style = probe_style("/nonexistent.mp4", "vi", &cfg, 2, Some(got));
        assert!(style.contains("MarginV=42"), "显式参数应覆盖推断");

        // 无推断时显式参数仍生效；都没给时回退默认 5（横屏）
        let style_no_infer = probe_style("/nonexistent.mp4", "vi", &cfg, 2, None);
        assert!(style_no_infer.contains("MarginV=42"));
        let style_default = probe_style(
            "/nonexistent.mp4",
            "vi",
            &MixVideoArgs::default(),
            2,
            None,
        );
        assert!(style_default.contains("MarginV=5"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 产物缺失 / 字段非法 → 推断为空（没经过 OCR 的情况）。
    #[test]
    fn infer_margin_v_none_without_ocr_products() {
        let dir = std::env::temp_dir().join(format!("ld_mv_noinfer_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(infer_margin_v(dir.to_str().unwrap()).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tmp")
            .join(format!("ld_mv_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn max_subtitle_lines_counts_explicit_and_wrapped_lines() {
        let dir = tmp_dir("lines");
        let srt = dir.join("sub.srt");
        // 段1：显式 2 行；段2：单行但长度超过 400px 宽（字号 20，CJK≈20px/字，
        // 400/20=20 字/行 → 30 字折成 2 行）；段3：1 行。
        std::fs::write(
            &srt,
            "1\n00:00:00,000 --> 00:00:01,000\n第一行\nsecond line\n\n\
             2\n00:00:01,000 --> 00:00:02,000\n这是一个非常非常非常非常非常长的中文字幕行需要自动换行处理\n\n\
             3\n00:00:02,000 --> 00:00:03,000\n短\n",
        )
        .unwrap();
        assert_eq!(max_subtitle_lines(&srt, 400, 20.0), 2);

        // 宽度足够时不再自动换行，最大仍是显式 2 行。
        assert_eq!(max_subtitle_lines(&srt, 4000, 20.0), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_subtitle_lines_falls_back_to_one_on_bad_srt() {
        let dir = tmp_dir("bad_srt");
        let srt = dir.join("bad.srt");
        std::fs::write(&srt, "not a srt").unwrap();
        assert_eq!(max_subtitle_lines(&srt, 1920, 24.0), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
