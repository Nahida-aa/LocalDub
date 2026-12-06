# 待探索清单

> 这里记的是「值得查但还没查/还没结论」的问题。与 `docs/decisions/` 的区别：
> ADR 记录已经做出的决策与理由；这里记录开放问题、假设、以及已知但未落地的线索。
> 一旦某个问题有了结论并落地，把结论写进 ADR，并从本清单移除。

## 当前条目

| 条目 | 状态 | 一句话 |
| --- | --- | --- |
| [GPU 编码路径对比](gpu-encode-paths.md) | 待探索 | Vulkan / VAAPI / AMF 调优，哪条能让 4K 编码更快 |
| [TTS 质量信号](tts-quality-signal.md) | 已调查（结论：无） | VoxCPM 响应里有没有质量分——模型/Gradio/client 三层都没有 |
| [TTS 请求参数](tts-request-params.md) | 待探索 | 我们的 10 个位置参数 vs YouDub 的本地调用；use_prompt_text / cfg / 参考音长度 |
| [YouDub 翻译做法](youdub-translation.md) | 已调查 | 逐句翻译 + 完整 transcript + 滚动上下文 + JSON mode vs 我们的批量 tool loop |

## 约定

- 一个主题一个文件，文件名 kebab-case。
- 每条写清：**问题 / 为什么重要 / 已有证据 / 待验证的假设 / 怎么验证**。
- 不写「大概会更快」这类没有证据支撑的结论；推测要标明是推测。
