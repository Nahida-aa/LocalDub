//! import 阶段: 视频导入工作区 (镜像 TS `packages/core/workflows/import/download.ts`)。
//!
//! 主流程: 判定来源 → 下载/复制 → 转码 mp4 + 抽音频 → 探测帧率 → 写状态文件。
//!
//! import 是任务目录的**创建者**, 也是 `view.json` / `input.json` 的唯一初次写入方:
//! 身份 (workflow 子树) 与 import 事实 (video/audio_source_path、frame_rate) 进
//! `view.json`, 配置进 `input.json` (两者写者与生命周期不同, 见 [`crate::state`])。
//! **不预写任何 `<step>/state.json`** —— 步骤状态文件由各步骤自己在首次运行时创建
//! (缺失即 pending)。

use std::path::PathBuf;

use anyhow::Context;
use chrono::Utc;
use tracing::{info, warn};

use crate::input::Input;
use crate::state::{write_input, write_state, VideoSource, Workflow, WorkflowState};
use crate::workflow::import::util::{
    auto_group_id_and_video_id, copy_file_to_path, download_remote_video,
    extract_audio, probe_frame_rate, run_yt_dlp_download,
};

#[derive(Debug, Clone)]
pub struct Downloaded {
    /// 实际视频源（下载/复制产物本身，可能非 mp4 容器）。
    pub video_path: String,
    pub audio_path: String,
}

/// import 期构建 step 进度清单 (镜像 TS `getSteps`)。
///
/// 顶层导入入口 (镜像 TS `importVideo`)。
pub fn import_video(input: &Input) -> anyhow::Result<(WorkflowState, Input)> {
    let args = input.workflow.clone().unwrap_or_default();
    let url = args
        .url
        .clone()
        .ok_or_else(|| anyhow::anyhow!("workflow start: 需要 workflow.url"))?;

    let auto = auto_group_id_and_video_id(&url)?;
    let group_id = auto.group_id;
    let video_id = auto.video_id;
    let source = auto.source;
    let yt_dlp_ext_args = auto.yt_dlp_ext_args;

    let video_dir = workfolder().join(&group_id).join(&video_id);
    // 从知道 video_dir 那一刻起，把 import 阶段的日志绑定到 <video_dir>/<id>.log。
    // 同步函数里 enter() 的 guard 可跨同步调用持有到函数结束；引擎阶段由外层
    // 用同名 span + instrument 包住 async 部分（见 start.rs / engine.rs）。
    // 裸 &str 走 record_str，别用 %（record_debug 会给路径加引号）。
    let video_dir_str = video_dir.to_string_lossy().into_owned();
    let span = tracing::info_span!("workflow", video_dir = video_dir_str.as_str());
    let _entered = span.enter();
    info!("[import] group={group_id} workflow={video_id} source={source:?}");
    std::fs::create_dir_all(&video_dir)
        .with_context(|| format!("创建 video_dir 失败: {video_dir:?}"))?;

    let downloaded = download_video(
        &url,
        source,
        &group_id,
        &video_id,
        &yt_dlp_ext_args,
        args.download_subtitles,
    )?;

    // 探测帧率与总时长（任务事实，回填到 input.json 供 WorkflowInput 一次性读进内存）
    let frame_rate = probe_frame_rate(&downloaded.video_path);
    let duration_ms = crate::steps::utils::probe_duration_ms(&downloaded.video_path);
    info!(
        "[import] 帧率: {}/{} 时长: {}ms",
        frame_rate.numerator, frame_rate.denominator, duration_ms
    );

    let output_mode = args.output_mode;
    let mode_str = serde_json::to_value(output_mode)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "dub".to_string());

    let state = WorkflowState {
        workflow: Workflow {
            id: video_id.clone(),
            source,
            url: url.clone(),
            title: auto.title.clone(),
            status: "queued".to_string(),
            current_step: None,
            video_dir: video_dir.to_string_lossy().into(),
            error_message: None,
            created_at: Utc::now().to_rfc3339(),
            started_at: None,
            completed_at: None,
        },
        output_mode: mode_str,
        frame_rate,
        video_source_path: Some(downloaded.video_path.clone()),
        audio_source_path: Some(downloaded.audio_path.clone()),
        // 运行事实只落 view.json（展示 + 构造 WorkflowInput 的来源），
        // input.json 仍是纯用户配置，不塞任何运行时事实。
        duration_ms: Some(duration_ms),
    };

    write_state(&video_dir_str, &state).map_err(anyhow::Error::msg)?;
    // 身份回填：input.json 与返回值里的 video_dir 都填成 import 落定的真实目录
    // （start 路径的 input 原本没有它——此前只有引擎注入这一种补法）。落盘的
    // input.json 与返回的新 Input 同源同构：读盘的 = 调用方拿到的。
    let mut input = input.clone();
    if let Some(w) = input.workflow.as_mut() {
        w.video_dir = Some(video_dir_str.clone());
    }
    write_input(&video_dir_str, &input).map_err(anyhow::Error::msg)?;
    // 导入完成的用户可见提示（原 cmd 层 import_workflow 的打印，内化到干活的函数里）
    println!("导入完成, video_dir = {video_dir_str}");
    Ok((state, input))
}

/// 已下载的视频是否可复用：存在 + ffprobe 能读出时长（挡住半截/损坏文件）。
/// 只用于视频——音频每次都从视频重新抽取，保证与视频源一致。
fn reusable_video(path: &std::path::Path) -> bool {
    path.is_file()
        && std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
        && crate::steps::utils::probe_duration_ms(&path.to_string_lossy()) > 0
}

/// 保证 `<video_dir>/<video_id>.jpg` 有封面。
///
/// yt-dlp 的 `--write-thumbnail` 可能因平台不提供/需登录而没下到；此时用 YouTube
/// 的静态封面端点兜底（无需认证），依次试 maxresdefault → hqdefault。
/// 小于 8KB 的响应视为占位图（120x90）跳过。全程 best-effort：失败只告警。
fn ensure_thumbnail(video_id: &str, video_dir: &std::path::Path) {
    let dest = video_dir.join(format!("{video_id}.jpg"));
    if dest.exists() && std::fs::metadata(&dest).is_ok_and(|m| m.len() > 8 * 1024) {
        info!("[import] 封面已就绪: {}", dest.display());
        return;
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build();
    let Ok(client) = client else {
        warn!("[import] 封面兜底: 无法创建 HTTP client");
        return;
    };
    for name in ["maxresdefault", "hqdefault"] {
        let url = format!("https://i.ytimg.com/vi/{video_id}/{name}.jpg");
        match client.get(&url).send() {
            Ok(resp) if resp.status().is_success() => {
                match resp.bytes() {
                    Ok(bytes) if bytes.len() > 8 * 1024 => {
                        if let Err(e) = std::fs::write(&dest, &bytes) {
                            warn!("[import] 封面写入失败: {e}");
                        } else {
                            info!("[import] 封面兜底下载成功 ({name}): {}", dest.display());
                            return;
                        }
                    }
                    Ok(_) => {} // 占位图，试下一个
                    Err(e) => warn!("[import] 封面读取失败 ({name}): {e}"),
                }
            }
            Ok(resp) => warn!("[import] 封面端点 {name} 返回 {}", resp.status()),
            Err(e) => warn!("[import] 封面端点 {name} 请求失败: {e}"),
        }
    }
    warn!("[import] 封面兜底失败，未找到可用封面: {}", dest.display());
}

pub fn download_video(
    url: &str,
    source: VideoSource,
    group_id: &str,
    video_id: &str,
    yt_dlp_ext_args: &[String],
    download_subtitles: bool,
) -> anyhow::Result<Downloaded> {
    let video_dir = workfolder().join(group_id).join(video_id);
    // 输出模板固定 `{video_id}.%(ext)s` + `--merge-output-format mp4`，
    // 最终产物路径就是 `{video_dir}/{video_id}.mp4`，不需要扫描目录猜。
    let downloaded_video_path = video_dir.join(format!("{video_id}.mp4"));
    // 视频源就是下载/复制产物本身：下游全部按内容解码，不需要先转成 H.264 mp4。
    // 文件名不再是契约（步骤从 WorkflowInput 内存事实取路径）。
    let audio_path = video_dir.join("audio_source.wav");

    match source {
        VideoSource::Local | VideoSource::Remote => {
            if matches!(source, VideoSource::Local) {
                copy_file_to_path(url, downloaded_video_path.to_str().unwrap())
                    .context("复制本地视频失败")?;
            } else {
                let raw = download_remote_video(url, video_dir.to_str().unwrap())
                    .context("远程下载失败")?;
                // 远程下载产物可能已是 mp4, 仍统一转码
                if raw != downloaded_video_path.to_string_lossy() {
                    copy_file_to_path(&raw, downloaded_video_path.to_str().unwrap())
                        .context("移动远程下载产物失败")?;
                }
            }
            extract_audio(
                downloaded_video_path.to_str().unwrap(),
                audio_path.to_str().unwrap(),
            )
            .context("抽取音频失败")?;
        }
        VideoSource::Youtube | VideoSource::Bilibili => {
            // 视频已存在且 ffprobe 可解析 → 直接复用，避免额外 yt-dlp 调用
            // （覆盖「下载完但后续步骤失败、view.json 没写成」的重跑场景）。
            let reused = reusable_video(&downloaded_video_path);
            if reused {
                info!("[import] 复用已下载视频: {}", downloaded_video_path.display());
            } else {
                let mut yt_args: Vec<String> = vec![
                    "-f".into(),
                    "bestaudio[ext=m4a]+bestvideo[ext=mp4]/best[ext=mp4]/best".into(),
                    "--merge-output-format".into(),
                    "mp4".into(),
                    // 顺便下封面：统一转 jpg，落盘为 {video_dir}/{video_id}.jpg
                    "--write-thumbnail".into(),
                    "--convert-thumbnails".into(),
                    "jpg".into(),
                    "-o".into(),
                    video_dir
                        .join(format!("{video_id}.%(ext)s"))
                        .to_string_lossy()
                        .into(),
                ];
                yt_args.extend(yt_dlp_ext_args.iter().cloned());
                yt_args.push(url.to_string());

                crate::workflow::import::util::run_yt_dlp_download(&yt_args)
                    .context("yt-dlp 下载失败")?;
            }

            // 封面：yt-dlp 可能没下（平台不提供/需登录），用 ytimg 静态 URL 兜底。
            // 放在公共位置，复用已下载视频时也能补封面。
            ensure_thumbnail(video_id, &video_dir);

            // 音频总是从视频抽取（不涉及 yt-dlp；保证与当前视频源一致）。
            extract_audio(
                downloaded_video_path.to_str().unwrap(),
                audio_path.to_str().unwrap(),
            )
            .context("抽取音频失败")?;

            // 可选: 下载平台自带字幕 (官方/自动) 落盘到 download/ 供后续分析/消费。
            // 复用视频时跳过（字幕是 yt-dlp 这次下载的附带产物）。
            // best-effort: YouTube 现需 PO token, 无服务时失败仅告警, 不阻断主流程。
            if download_subtitles && !reused {
                if let Err(e) = download_youtube_subtitles(url, &video_dir, yt_dlp_ext_args) {
                    warn!("[import] 字幕下载失败 (已忽略): {e}");
                }
            }
        }
        VideoSource::Unknown => {
            return Err(anyhow::anyhow!("未知视频来源, 无法下载"));
        }
    }

    Ok(Downloaded {
        video_path: downloaded_video_path.to_string_lossy().into(),
        audio_path: audio_path.to_string_lossy().into(),
    })
}

fn workfolder() -> PathBuf {
    config_rs::path::paths::workfolder()
}

/// 下载平台自带字幕 (YouTube/Bilibili 的官方 + 自动字幕) 落盘到 `video_dir/download/`。
///
/// best-effort: YouTube 现要求 PO token, 无 bgutil 服务时 yt-dlp 会报
/// "missing subtitles because a PO token was not provided", 调用方应捕获并告警。
/// 下载产物形如 `download/{video_id}.{lang}.vtt` / `.srt` (由 yt-dlp 决定)。
fn download_youtube_subtitles(
    url: &str,
    video_dir: &std::path::Path,
    yt_dlp_ext_args: &[String],
) -> anyhow::Result<()> {
    let out_dir = video_dir.join("download");
    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("创建 {} 失败", out_dir.display()))?;

    // 复用主下载的 cookies/proxy/playlist 参数; 额外加字幕参数。
    // --write-subs: 官方字幕; --write-auto-subs: 自动生成字幕; 全部语言。
    // 不另加 --no-playlist: 沿用 yt_dlp_ext_args 里已有的 playlist 处理 (单集/整列一致)。
    let mut args: Vec<String> = vec![
        "--skip-download".into(),
        "--write-subs".into(),
        "--write-auto-subs".into(),
        "--sub-langs".into(),
        "all".into(),
        "-o".into(),
        out_dir
            .join("%(id)s.%(lang)s.%(ext)s")
            .to_string_lossy()
            .into(),
    ];
    args.extend(yt_dlp_ext_args.iter().cloned());
    args.push(url.to_string());

    info!("[import] 下载字幕: yt-dlp {:?}", args);
    run_yt_dlp_download(&args).context("yt-dlp 字幕下载失败")?;
    info!("[import] 字幕下载完成, 落盘于 {}", out_dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Input;

    #[test]
    fn import_video_local_smoke() {
        // 需要一个本地 mp4; 用 packages/tmp/smoke.mp4 (由 ffmpeg 生成)
        let smoke = concat!(env!("CARGO_MANIFEST_DIR"), "/../tmp/smoke.mp4");
        if !std::path::Path::new(smoke).exists() {
            eprintln!("跳过: 无 {smoke}");
            return;
        }
        // canonicalize 消掉路径里的字面 ".."：parse_dir_and_id 把 ".." 当目录名
        // 会解析出 group=".."，video_dir 逃出 workfolder（曾把仓库根 smoke/ 清掉）。
        let smoke = std::fs::canonicalize(smoke)
            .expect("canonicalize smoke.mp4 失败")
            .to_string_lossy()
            .into_owned();
        let input = Input {
            workflow: Some(crate::workflow::args::WorkflowArgs {
                url: Some(smoke.to_string()),
                output_mode: crate::workflow::args::OutputMode::Dub,
                subtitle_source: crate::workflow::args::SubtitleSource::Asr,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (st, imported) = import_video(&input).expect("import_video 失败");
        // 不再转码成 video_source.mp4：视频源就是复制后的产物本身。
        assert!(st
            .video_source_path
            .as_ref()
            .unwrap()
            .ends_with("smoke.mp4"));
        // 返回的 Input 已回填 video_dir（与 input.json 落盘内容一致）
        assert_eq!(
            imported
                .workflow
                .as_ref()
                .and_then(|w| w.video_dir.as_deref()),
            Some(st.workflow.video_dir.as_str())
        );
        assert!(st
            .audio_source_path
            .as_ref()
            .unwrap()
            .ends_with("audio_source.wav"));
        assert!(std::path::Path::new(st.video_source_path.as_ref().unwrap()).exists());
        assert!(std::path::Path::new(st.audio_source_path.as_ref().unwrap()).exists());
        // import 写出的状态产出物: view.json (身份+事实) + input.json (配置)
        // ——各步骤的 state.json 不预写。
        let dir = st.workflow.video_dir.as_str();
        let state_path = crate::state::state_path(dir);
        let input_path = crate::state::input_path(dir);
        assert!(
            state_path.exists(),
            "import 未写出 {}",
            state_path.display()
        );
        assert!(
            input_path.exists(),
            "import 未写出 {}",
            input_path.display()
        );
        let reread = crate::state::read_state(dir).expect("read_state 失败");
        assert_eq!(reread.workflow.id, st.workflow.id);
        let reread_input = crate::state::read_input(dir).expect("read_input 失败");
        assert_eq!(
            reread_input
                .workflow
                .as_ref()
                .and_then(|w| w.url.clone()),
            Some(smoke.to_string())
        );
        // input.json 落盘的也是回填过 video_dir 的版本
        assert_eq!(
            reread_input
                .workflow
                .as_ref()
                .and_then(|w| w.video_dir.clone()),
            Some(st.workflow.video_dir.clone())
        );
        // 清理: 删除生成的 workflow 目录
        let _ = std::fs::remove_dir_all(&st.workflow.video_dir);
        println!(
            "import 成功: group={} workflow={}",
            st.workflow.id, st.workflow.id
        );
    }
}
