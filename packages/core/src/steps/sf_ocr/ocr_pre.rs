//! sf_ocr_pre: 关键帧策略前处理, 调 subtitle-finder (通过 env 管理) 找字幕关键帧。
//!
//! 镜像 TS `packages/core/steps/sf_ocr/ocr_pre.ts` (stepSfOcrPre)。
//! 落盘 `<video_dir>/sf_ocr_pre/`: frames/(PNG) / mask/ / timeline.txt / keyframes.json。

use crate::cmd::env::input::EnvKey;
use crate::cmd::env::ensure_bin_command;
use crate::steps::utils::paths::{sf_ocr_pre, VideoSourcePath};
use crate::steps::utils::{
    ensure_dir, now_iso, set_step_anyhow, sf_ocr_pre_dir, StepPatch, StepStatus,
};
use crate::workflow::step_ctx::{CtxView, StepCtxView};

/// `step_sf_ocr_pre` 的**全部产物清单**（作为步骤函数返回值，不写盘）。
///
/// `subtitle-finder` 把帧 / mask / 时间线 / keyframes.json 全写进 `out_dir`，
/// 其中关键帧目录是下游 `sf_ocr` 的输入。
#[derive(Debug, Clone, PartialEq, Eq, specta::Type)]
pub struct SfOcrPreOutput {
    /// subtitle-finder 的输出根目录（含 mask/ / timeline.txt / keyframes.json）。
    pub out_dir: std::path::PathBuf,
    /// 关键帧目录（下游 sf_ocr 的输入）。
    pub frames_dir: std::path::PathBuf,
}

/// 入口 (镜像 TS `stepSfOcrPre`)。
///
/// **入口步骤**：只依赖 import 产出的原视频（无上游步骤产物）与工作流输入，
/// 故无 `deps` 参数——与 `separate` 同款。视频路径从 WorkflowInput 的内存事实取。
pub async fn step_sf_ocr_pre(sc: impl StepCtxView) -> anyhow::Result<SfOcrPreOutput> {
    let video_dir = sc.ctx().input().video_dir().to_string();
    tracing::info!(target: "sf_ocr_pre", "start");

    set_step_anyhow(
        &video_dir,
        "sf_ocr_pre",
        StepPatch {
            last_message: Some("查找字幕关键帧...".into()),
            progress: Some(0.0),
            ..Default::default()
        },
    )?;

    let video_source = VideoSourcePath::from_workflow_input(sc.ctx().input());
    let video_path = video_source.as_path();
    if !video_path.exists() {
        return Err(anyhow::anyhow!(
            "OCR input not found: {}",
            video_path.display()
        ));
    }

    let mut cmd = ensure_bin_command(EnvKey::SubtitleFinderBin).await.map_err(|e| {
        anyhow::anyhow!(
            "{e}\n若下载失败, 请手动执行: cargo run -p cli -- env --action ensure --targets subtitle_finder_bin"
        )
    })?;

    let out_dir = sf_ocr_pre_dir(&video_dir);
    ensure_dir(&out_dir)?;

    tracing::info!(target: "sf_ocr_pre", "subtitle-finder {} --out {}", video_path.display(), out_dir.display());

    cmd.arg(&video_path).arg("--out").arg(&out_dir);

    let status = cmd
        .status()
        .map_err(|e| anyhow::anyhow!("spawn subtitle-finder 失败: {e}"))?;
    if !status.success() {
        return Err(anyhow::anyhow!(
            "subtitle-finder failed with exit code {:?}",
            status.code()
        ));
    }

    let frame_dir = sf_ocr_pre::KeyframesDir::new(&video_dir);
    if !frame_dir.as_path().exists() {
        return Err(anyhow::anyhow!(
            "sf-cli 未产出关键帧目录: {}",
            frame_dir.as_path().display()
        ));
    }
    let kf_json = out_dir.join("keyframes.json");
    let keyframes: serde_json::Value = if kf_json.exists() {
        let raw = std::fs::read_to_string(&kf_json)
            .map_err(|e| anyhow::anyhow!("读取 {} 失败: {}", kf_json.display(), e))?;
        serde_json::from_str(&raw)
            .map_err(|e| anyhow::anyhow!("解析 {} 失败: {}", kf_json.display(), e))?
    } else {
        serde_json::Value::Array(vec![])
    };
    let n = keyframes.as_array().map(|a| a.len()).unwrap_or(0);
    tracing::info!(target: "sf_ocr_pre",
        "[sf_ocr_pre] {n} keyframes -> {}",
        out_dir.display()
    );

    set_step_anyhow(
        &video_dir,
        "sf_ocr_pre",
        StepPatch {
            status: Some(StepStatus::Success),
            completed_at: Some(now_iso()),
            progress: Some(100.0),
            last_message: Some(format!("找到 {n} 个关键帧")),
            ..Default::default()
        },
    )?;
    tracing::info!(target: "sf_ocr_pre", "done");
    Ok(SfOcrPreOutput {
        out_dir: out_dir.clone(),
        frames_dir: frame_dir.as_path().to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 夹具：显式给出视频源路径（步骤从 WorkflowInput 内存事实取它）。
    fn sc_at(dir: &str, video_path: &str) -> crate::workflow::step_ctx::MyStepCtx {
        let input: crate::input::Input = serde_json::from_value(serde_json::json!({
            "workflow": {"video_dir": dir}
        }))
        .unwrap();
        crate::workflow::step_ctx::MyStepCtx::new(
            "sf_ocr_pre",
            crate::input::workflow_input_for_test(input, video_path, "/test/audio.wav", time::FrameRate::FPS_30, 1000),
        )
    }

    #[tokio::test]
    async fn missing_video_errors_before_bin() {
        let dir = std::env::temp_dir()
            .join(format!("ld_sfpre_{}", std::process::id()))
            .to_string_lossy()
            .to_string();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 夹具视频路径不存在（import 没跑过）
        let res = step_sf_ocr_pre(sc_at(&dir, "/test/video.mp4")).await;
        assert!(res.is_err());
        assert!(
            res.unwrap_err().to_string().contains("OCR input not found"),
            "应报视频缺失"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_bin_reports_unbuilt() {
        // 放一个真实存在的视频文件, 让 video 检查通过, 触发二进制缺失报错。
        // 预置 data/bin 一个"假" subtitle-finder + 版本戳, 让 check 通过 (避免触发真实下载),
        // 随后 spawn 在假视频上失败 → 报 subtitle-finder failed。
        //
        // 注意: env ensure 的落盘目录是真实 data/bin/subtitle-finder/ (dir_layout,
        // bin_dir 无 env 覆盖), 故测试先备份现场、结束后恢复, 避免破坏真实二进制。
        let dir = std::env::temp_dir()
            .join(format!("ld_sfpre_bin_{}", std::process::id()))
            .to_string_lossy()
            .to_string();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = std::path::Path::new(&dir).join("source.mp4");
        std::fs::write(&video, b"fake").unwrap();

        // 备份现场: subtitle-finder 是 dir_layout spec, 落点在 data/bin/subtitle-finder/。
        // 该测试先备份、结束后恢复, 避免破坏真实下载的二进制 (bin_dir 无 env 覆盖)。
        let bin_dir = config_rs::path::models::bin_dir();
        let spec_dir = bin_dir.join("subtitle-finder");
        std::fs::create_dir_all(&spec_dir).unwrap();
        let bin_path = spec_dir.join("subtitle-finder");
        let stamp_path = spec_dir.join(".subtitle_finder.version.json");
        let backup_bin = std::fs::read(&bin_path).ok();
        let backup_stamp = std::fs::read(&stamp_path).ok();
        let had_bin = bin_path.exists();
        let had_stamp = stamp_path.exists();

        // 预置假二进制 + 版本戳, 使 check 通过而无需网络
        std::fs::write(&bin_path, b"#!/bin/sh\nexit 1\n").unwrap();
        // 版本戳须与 SUBTITLE_FINDER spec 一致 (v0.1.1), 否则 check 判为过期触发真下载。
        let stamp = serde_json::json!({
            "tag": "subtitle-finder-v0.1.1",
            "sha256": "0faa4f3475773be3cd665051046f441648b99c78b6bc047f780ccf2ac72c58c9",
            "downloaded_at": "2026-11-21T00:00:00Z",
        });
        std::fs::write(&stamp_path, serde_json::to_string_pretty(&stamp).unwrap()).unwrap();

        let res = step_sf_ocr_pre(sc_at(&dir, video.to_str().unwrap())).await;

        // 清理假二进制, 恢复现场
        let _ = std::fs::remove_file(&bin_path);
        let _ = std::fs::remove_file(&stamp_path);
        if had_bin {
            if let Some(bytes) = backup_bin {
                std::fs::write(&bin_path, bytes).unwrap();
            }
        }
        if had_stamp {
            if let Some(bytes) = backup_stamp {
                std::fs::write(&stamp_path, bytes).unwrap();
            }
        }

        assert!(res.is_err());
        let msg = res.unwrap_err().to_string();
        // 二进制就绪但视频非法 → subtitle-finder 运行失败
        assert!(
            msg.contains("subtitle-finder"),
            "应提示 subtitle-finder 运行失败, 实际: {msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
