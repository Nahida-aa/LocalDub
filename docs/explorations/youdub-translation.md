# YouDub 的翻译做法（前处理 + 调用）

## 问题

YouDub 桌面端是怎么翻译的？不是只看翻译后处理，要看前处理和 LLM 调用方式。
起因：我们的翻译走 tool loop + 批量 50 句，想知道别人的做法有什么可借鉴的。

## YouDub 的做法

代码：`backend/app/server/llm.py:422-545`（`_translation_system_prompt` + `translate_transcript`）

### 前处理

系统提示里塞**完整源文 Transcript 做全局上下文**：

```
You are an expert video subtitle translator. Translate spoken lines from English (en) into Chinese (zh).
Complete full source transcript for context:
["sentence 1", "sentence 2", ... 全部句子]
Task rules:
- 每轮用户给一句 JSON {"en": "..."}
- 只返回一个 JSON 对象 {"zh": "..."}
- 保持自然语气、专有名词、数字、术语在全片一致
- 不省略、不总结、不输出解释/markdown
- 目标 zh 时追加中文标点规则（CHINESE_SUBTITLE_PUNCTUATION_RULES）
```

### 调用方式

**逐句翻译**，不是批量：

- 每轮 user 只给一句：`{"en": "..."}`
- **rolling context**：messages 里带最近 30 组问答（60 条消息），保证术语一致
- `json_mode=True`：用 provider 的 `response_format={"type":"json_object"}`，**不是 tool loop**
- 每句独立 checkpoint：`translation-progress/<hash>/000001.json`，可断点续跑
- 失败整句重试 3 次（0.25s/0.5s 退避），仍失败则明确报错（不静默跳过）
- 解析：取 `<target_lang>` 键；若无但只有一个键，取那个值；非字符串/空则报错

## 对照我们

| 维度 | 我们（LocalDub） | YouDub |
|---|---|---|
| 粒度 | 批量 50 句/批（`BATCH_SIZE=50`） | 逐句 |
| 结构化输出 | tool loop（submit tool + 归一化钩子） | JSON mode（response_format） |
| 全局上下文 | preprocess（summary/hotwords/corrections 注入 system） | 完整 transcript 塞 system |
| 滚动上下文 | 无（每批独立） | 最近 30 组问答 |
| 断点续跑 | partial 文件（按批） | 每句 checkpoint |
| 重试 | tool loop 内 feedback 回传纠正 | 整句重试 3 次 |
| 失败处理 | 归一化失败可重试，耗尽写 partial 标 error | 整句报错中断 |

### 术语一致性

指同一个专有名词/术语在全片被译成同一说法。例如 "generative modeling" 在第 10 句译"生成建模"、
第 80 句译"生成式模型"、第 150 句译"生成式建模"——批量独立翻译、无全局词汇表时容易发生。
- YouDub 靠"完整 transcript + 滚动上下文"减少这个问题
- 我们靠 preprocess（hotwords/corrections）做类似的事

## 待探索

1. 我们的 preprocess 是否真的保证了术语一致？（需要看实际 hotwords/corrections 内容与效果）
2. 逐句 + rolling context vs 批量 + preprocess，哪个在长视频上更稳？
3. JSON mode 能否替代我们的 tool loop？（我们选 tool loop 是因为 agnes provider 不守 JSON schema；
   YouDub 的 provider 可能是支持 JSON mode 的）

## 相关路径

- YouDub：`/home/aa/repos/auto_ls/learn_ls/YouDub-Desktop/backend/app/server/llm.py:422-545`
- 我们：`packages/core/src/steps/translate/`（tool loop 在 `packages/llm/src/lib.rs`）
