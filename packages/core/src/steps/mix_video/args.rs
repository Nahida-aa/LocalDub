use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::steps::utils::paths::{mix_audio, separate_after, split_audio, translate};
use crate::workflow::args::OutputMode;

/// 字幕对齐位置 (镜像 TS `packages/core/steps/mix_video/args.ts` alignmentList)
///
/// 顺序即 ffmpeg ass `Alignment` 数值 (1..9), 见 [`alignment_to_ffmpeg`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "kebab-case")]
pub enum Alignment {
    BottomLeft,
    #[default]
    BottomCenter,
    BottomRight,
    MiddleLeft,
    Center,
    MiddleRight,
    TopLeft,
    TopCenter,
    TopRight,
}

/// 对齐位置 → ffmpeg ass `Alignment` 数值 (1..9)
pub fn alignment_to_ffmpeg(alignment: Alignment) -> u8 {
    match alignment {
        Alignment::BottomLeft => 1,
        Alignment::BottomCenter => 2,
        Alignment::BottomRight => 3,
        Alignment::MiddleLeft => 4,
        Alignment::Center => 5,
        Alignment::MiddleRight => 6,
        Alignment::TopLeft => 7,
        Alignment::TopCenter => 8,
        Alignment::TopRight => 9,
    }
}

/// mix_video 阶段参数 (镜像 TS `packages/core/steps/mix_video/args.ts` MixVideoArgsSchema)
///
/// 枚举/字符串默认值 TS 在写入 state.json 前已落定 (zod `.prefault({})` / `.default(...)`),
/// 这里只需处理「对象存在但字段缺」: 字段级 `#[serde(default…)]` 兜底即可。
///
/// 注意: `#[serde(default = "fn")]` 仅在字段级反序列化时生效; 当父结构用
/// `#[serde(default)]` 整体缺省时会调用 Rust `Default`, 故这里手写 `impl Default`
/// 以保证两种路径下默认值一致 (与 `input::steps::Asr` 同款处理)。
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub struct MixVideoArgs {
    /// 字幕字号, 不填则自动: 竖屏 12(zh)/9(其他) ← 横屏 24(zh)/18(其他)
    ///
    /// 镜像 TS `z.number()` (允许小数, 与 ASS `FontSize` 一致)。
    #[serde(default)]
    pub font_size: Option<f64>,
    /// 垂直边距(像素), 不填则自动: 竖屏 70 / 横屏 5
    ///
    /// 镜像 TS `z.number().min(0)` (允许小数)。
    #[serde(default)]
    pub margin_v: Option<f64>,
    /// 对齐位置; 默认 bottom-center
    #[serde(default)]
    pub alignment: Option<Alignment>,
    /// 描边/阴影的粗细（像素）; 默认 1。
    ///
    /// libass 的阴影位图从描边位图复制，所以这个值同时决定描边和阴影的粗细。
    /// 命名强调它管的是"粗细"，与 `shadow_offset`（位置偏移）区分。
    #[serde(default = "default_shadow_outline")]
    pub shadow_outline: f64,
    /// 阴影向右下的偏移量（像素）; 默认 0（关闭）。
    ///
    /// libass 的 Shadow 偏移方向固定右下、无法调向；黄色字幕配右下黑阴影
    /// 会显得歪且刺眼，故默认关闭。需要立体感请增大 `shadow_outline`（均匀描边）。
    #[serde(default = "default_shadow_offset")]
    pub shadow_offset: f64,
    /// ASS 字幕字体名 (须系统已安装), 默认 Noto Sans CJK SC
    #[serde(default)]
    pub font: Option<String>,
    /// 字幕主色。默认黄色。
    ///
    /// 两种写法：ASS 原生 `&HAABBGGRR`（如 `&H0000FFFF` = 黄），或 6 位 RGB hex
    /// （如 `FFFF00` / `#FFFF00` = 黄，内部转成 ASS 的 BGR 顺序）。
    #[serde(default)]
    pub font_color: Option<String>,
    /// 调试使用: 外部 srt 路径
    #[serde(default)]
    pub srt_path: Option<String>,
    /// 调试使用: 外部 bgm 路径
    #[serde(default)]
    pub bgm_path: Option<String>,
    /// 背景音乐增益(dB), 0=不变, 负值=衰减; 默认 -6
    #[serde(default = "default_bgm_gain")]
    pub bgm_gain: f64,
    /// 配音增益(dB), 补偿合成语音偏小的听感差; 默认 3
    #[serde(default = "default_dub_gain")]
    pub dub_gain: f64,
    /// dub 模式下额外渲染一个「原音轨 + 烧录字幕」版本（默认 false）。
    /// 输出 `<final_dir>/<video_id>.only-subtitle.mp4`，代价是多一次完整视频渲染。
    #[serde(default)]
    pub with_only_subtitle: bool,
    /// 输出视频最大高度（像素），默认 1080；0 = 不限制。
    /// 4K 输入在 iGPU 上编码极慢（780M VCN 4K ~0.43x），降到 1080p 可显著提速。
    #[serde(default = "default_max_height")]
    pub max_height: u32,
    /// 烧录原文文本字幕（默认 false）。开启后译文在上、原文在下，两条同时烧进视频。
    /// 原文取 mix_audio/timings.json 的 source text，时序与译文一致。
    #[serde(default)]
    pub with_source_subtitle: bool,
    /// mix_video 成功后自动生成 `mix_video/{lang}/meta.{lang}.md`（默认 false）。
    /// 复用 `video_action generate_meta` 的逻辑（LLM 按字幕生成标题译文+章节摘要+简介译文）。
    /// best-effort：失败只告警，不影响 mix_video 步骤成功状态。
    #[serde(default)]
    pub with_generate_meta: bool,
}

fn default_max_height() -> u32 {
    1080
}

impl Default for MixVideoArgs {
    fn default() -> Self {
        Self {
            font_size: None,
            margin_v: None,
            alignment: None,
            shadow_outline: default_shadow_outline(),
            shadow_offset: default_shadow_offset(),
            font: None,
            font_color: None,
            srt_path: None,
            bgm_path: None,
            bgm_gain: default_bgm_gain(),
            dub_gain: default_dub_gain(),
            with_only_subtitle: false,
            max_height: default_max_height(),
            with_source_subtitle: false,
            with_generate_meta: false,
        }
    }
}

impl MixVideoArgs {
    /// 从输入契约取本步参数：`input.steps.mix_video`。
    pub fn from_input(input: &crate::input::Input) -> Self {
        input.steps.mix_video.clone()
    }
}

fn default_shadow_outline() -> f64 {
    1.0
}

fn default_shadow_offset() -> f64 {
    0.0
}

fn default_bgm_gain() -> f64 {
    -6.0
}

fn default_dub_gain() -> f64 {
    3.0
}

/// dub 分支的背景音来源。
///
/// | 变体 | 谁用 |
/// | --- | --- |
/// | [`Separate`](Self::Separate) | 默认：`separate_after/target_bgm.wav`（demucs 分离产物） |
/// | [`Custom`](Self::Custom) | `mix_video.bgmPath` 调试覆盖指定的任意路径 |
#[derive(Debug, Clone)]
pub enum BgmPath {
    Separate(separate_after::TargetBgmPath),
    Custom(PathBuf),
}

impl BgmPath {
    pub fn as_path(&self) -> &std::path::Path {
        match self {
            Self::Separate(p) => p.as_path(),
            Self::Custom(p) => p.as_path(),
        }
    }
}

/// mix_video 的两条分支**各自需要的路径**。
///
/// 与 `AsrDeps` 的 `AsrSourceAudioPath` 同款：分支不同 → 读集不同，用枚举表达，
/// 让 step 体的 `match` 是穷尽的。共享部分（身份 / 语言 / 参数）在
/// [`MixVideoDeps`] 与 `sc.ctx().input()` 里，不放进枚举——否则两条分支各存一份、
/// 还要写访问器。
#[derive(Debug, Clone)]
pub enum MixVideoBranch {
    Dub {
        mix_audio_timings_path: mix_audio::TimingsPath,
        dubbing_path: mix_audio::DubbingPath,
        bgm_path: BgmPath,
    },
    Subtitle {
        split_audio_timings_path: split_audio::TimingsPath,
    },
}

/// Phase 1 事实面：`step_mix_video` 的显式依赖清单（由装配层算好后注入）。
///
/// - `target_lang`：translate 步骤写入 `<translate>/out.json` 的落定语言；
/// - `branch`：按 `output_mode` 二选一的产物读集（Dub 要配音轨 + BGM +
///   mix_audio 对齐时序；Subtitle 只要 split_audio 意图时序）。
///
/// 原视频路径（import 产出）由步骤体从 `video_dir` 约定拼出，不进 deps。
/// 意图面（`video_dir` / `video_id` / `output_mode` / `no_translate` /
/// `subtitle_source` / `args`）走 `sc.ctx().input()`，不进 deps。
#[derive(Debug, Clone)]
pub struct MixVideoDeps {
    /// translate 步骤写入 `<translate>/out.json` 的落定语言。
    pub target_lang: String,
    /// 分支专属的读集（各变体注释标明生产者）。
    pub branch: MixVideoBranch,
}

impl MixVideoDeps {
    /// 装配层构造：分支由 `output_mode` 决定，读 `input.workflow` / `input.steps`
    /// 算好；路径全部交给 `paths` 里各类型的构造函数，本函数不自己拼字符串。
    pub fn from_input(input: &crate::input::WorkflowInput) -> anyhow::Result<Self> {
        let video_dir = input.video_dir();
        let branch = match input.workflow.output_mode {
            OutputMode::Dub => {
                let bgm_path = match &input.steps.mix_video.bgm_path {
                    Some(p) => BgmPath::Custom(PathBuf::from(p)),
                    None => BgmPath::Separate(separate_after::TargetBgmPath::new(video_dir)),
                };
                MixVideoBranch::Dub {
                    mix_audio_timings_path: mix_audio::TimingsPath::new(video_dir),
                    dubbing_path: mix_audio::DubbingPath::new(video_dir),
                    bgm_path,
                }
            }
            OutputMode::Subtitle => MixVideoBranch::Subtitle {
                split_audio_timings_path: split_audio::TimingsPath::new(video_dir),
            },
        };
        Ok(Self {
            target_lang: translate::LangPath::from_video_dir(video_dir)?
                .lang()
                .to_string(),
            branch,
        })
    }
}
