# TTS 请求参数：我们 vs YouDub

## 问题

VoxCPM 语音克隆请求带哪些参数、我们怎么选的、YouDub 桌面端怎么选的。
起因：调查 `0008.wav` 的配音质量时，想确认参数层面是否有可优化空间。

## VoxCPM Gradio `/generate` 的参数（10 个位置参数）

定义于 `voxcpm-cloud/src/cloud.rs:64-78`：

| # | 参数 | 我们的值 | 含义 |
|---|---|---|---|
| 1 | `text` | 每段译文 | 要合成的文本 |
| 2 | `control_instruction` | `""` | 语气/风格控制 |
| 3 | `ref_wav` | 参考音频文件 | 音色来源 |
| 4 | `use_prompt_text` | **`false`** | 是否启用文本引导 |
| 5 | `prompt_text` | `Some(item_text)`（被忽略） | 参考音频转写 |
| 6 | `cfg_value` | **2.0** 硬编码 | guidance scale |
| 7 | `do_normalize` | `false` | 文本归一化 |
| 8 | `denoise` | `false` | 参考音频降噪 |
| 9 | `dit_steps` | **10** 硬编码 | 扩散步数 |
| 10 | `user_id` | `""` | 用户标识 |

### 关于 `use_prompt_text=false`

VoxCPM `app.py:382-383`：
```python
actual_prompt_text = prompt_text_value.strip() if use_prompt_text else ""
```
所以 `use_prompt_text=false` 时参数 5 的 `prompt_text` **被完全忽略**。
这不是 bug（代码行为明确），而是我们主动选择了 isolated 克隆模式：
只靠 `ref_wav` 定音色，不做 `prompt_wav_path`+`prompt_text` 的文本对齐引导。
**但这个选择没有写在代码注释里，容易误以为 prompt_text 生效了。**

`cfg_value=2.0` / `dit_steps=10` 都是硬编码，没有配置入口，也没有出处说明。

## 我们的参考音频策略

`packages/core/src/steps/tts/mod.rs:300-325`：
- `ref_audio_x2=true` 且参考音频 < 2500ms 时，把参考音拼两遍再送 TTS。
- 这是短参考音的稳定性 hack（VoxCPM 老做法）。

## YouDub 桌面端（对比）

YouDub **不走 gradio HTTP**，直接本地调 `voxcpm_pytorch`（`backend/app/v1/tts_process.py:86-93`）：

```python
model.generate(
    text=clip["text"],
    **prompt,                       # 二选一（见下）
    max_len=1024,
    normalize=False, denoise=False,
    retry_badcase=False,
)
```

| 维度 | 我们 | YouDub |
|---|---|---|
| 接口 | gradio 老接口（10 位置参数） | VoxCPM2 新 API（`prompt_wav_path`+`prompt_text` 或 `reference_wav_path`） |
| 参考音频 | 整段（短则 x2 翻倍） | 截前 15 秒（`_REFERENCE_SECONDS=15`）；长音频用 isolated `reference_wav_path` |
| 文本引导 | 关闭（use_prompt_text=false） | 短参考音用 `prompt_wav_path`+`prompt_text` 配对（有文本引导） |
| badcase 重试 | gradio 未暴露 | 显式 `retry_badcase=False` |
| max_len | 默认 | 1024 patches |

## 待探索

1. **把 `use_prompt_text` 改成 `true` 会不会提升克隆质量？**
   理论上有文本对齐引导会更准，但我们的 `prompt_text=item_text`（当前段译文）
   和参考音频的原始语言/内容可能不匹配——需要确认 VoxCPM 要求 prompt_text 是
   *参考音频的转写* 还是 *要合成的文本*。源码 `app.py:382` 把它当参考音频转写用。
2. **`cfg_value=2.0` / `dit_steps=10` 是否最优？**
   YouDub 没暴露 cfg（用模型默认），dit_steps 也没传。需要做对比实验。
3. **参考音要不要截断到 15 秒？**
   YouDub 的 15 秒上限可能避免长参考音里的无关内容干扰克隆。

## 相关路径

- 我们的调用：`packages/core/src/steps/tts/mod.rs:74-76, 300-325, 348-350`
- cloud client：`vox-lab/packages/voxcpm-cloud/src/cloud.rs:64-78`
- VoxCPM 服务端：`submodule/VoxCPM/app.py:374-383`（参数映射）、`296-339`（生成模式）
- YouDub：`/home/aa/repos/auto_ls/learn_ls/YouDub-Desktop/backend/app/v1/tts_process.py:17-19, 73-95`
