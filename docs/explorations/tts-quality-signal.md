# TTS 质量信号：VoxCPM 响应里有没有质量分？

## 问题

能否从 VoxCPM 语音克隆的响应里直接拿到"这一段配音质量如何"的指标？
起因：想判断 `tts/wavs/0008.wav` 这一类单段配音的质量。

## 结论（2026-12-06 调查）

**没有。整条链路都不返回质量指标。**

## 证据链

### 1. 模型层（VoxCPM，已拉到最新 `300e426`）

唯一的"质量"机制是 badcase 检测（`src/voxcpm/model/voxcpm.py:488-494`）：

```python
if pred_audio_feat.shape[0] >= target_text_length * retry_badcase_ratio_threshold:  # 默认 6.0
    print("Badcase detected, audio_text_ratio=...", file=sys.stderr)
    retry_badcase_times += 1   # 换 seed 重试
```

- 信号是 `audio_text_ratio`（音频特征帧数 / 文本长度），阈值 6.0
- 只能检测"音频异常长"（幻觉出超长静音/重复），检测不了发音错误、音色不像、语气不对
- 只打到 stderr 用于重试决策，**不作为返回值暴露**
- `tts()` 最终只 yield wav（`core.py:225-265`）

### 2. Gradio 服务层

`app.py:549`：`outputs=[audio_output, seed_value]` —— 只有音频和 seed，没有质量字段。

### 3. cloud client（vox-lab/packages/voxcpm-cloud）

`cloud.rs:82-88` 只取 `PredictionOutput::File`（音频），连 seed 都丢了。
`TtsResult` 只有 `samples` / `sample_rate` / `gen_time_sec`（后者是客户端自己计的耗时）。

### 4. LocalDub 的 tts.json

只有 `status` / `tts_duration_ms` / 文本 / 时间轴，没有质量字段。

## 如果真的要质量评估

两条路，都不在现有响应里：

1. **客户端信号分析**（快、可靠、无需改模型）：响度(LUFS)/真峰值/静音比例/
   语速异常/加速比（`tts_duration_ms` vs slot 时长）/与相邻段的偏离。
   实测 0008：0.96s、6 个汉字 → ~375 字/分钟，明显偏快（正常 200-250），
   疑似被 `mix_audio` 的 `max_speed=1.65` 压缩过。
2. **ASR 回译**：把 wav 用 whisper 转回文字，与期望文本算 CER，检测念错/漏字。
   依赖 ASR 模型，成本高。

## 相关路径

- VoxCPM 源码：`/home/aa/repos/ai_ls/vox-lab/submodule/VoxCPM`（2026-12-06 更新到 `300e426`）
- badcase 检测：`src/voxcpm/model/voxcpm.py:488-494`
- Gradio 输出：`app.py:549`
- cloud client：`packages/voxcpm-cloud/src/cloud.rs:33-37, 82-88`
- 样本：`workfolder/Artem_Kirsanov/q7seckj1hwM/tts/wavs/0008.wav`
