//! tool loop 的假提供商测试：不连真实 LLM，注入脚本化响应验证完整链路。
//! 验证：① 归一化钩子被勾住 ② feedback 回传让模型改 ③ 成功即终止 ④ max_turns 兜底。

use super::*;
use std::sync::{Arc, Mutex};

/// 把一轮响应封装成 ChatCompletion（带一个 submit tool call）。
fn tool_completion(id: &str, arguments: &str) -> ChatCompletion {
    ChatCompletion {
        content: String::new(),
        finish_reason: Some("tool_calls".into()),
        tool_calls: vec![ToolCall {
            id: id.into(),
            function: ToolCallFunction {
                name: "submit".into(),
                arguments: arguments.into(),
            },
        }],
    }
}

/// 带正文的 tool call 响应（模型可同时输出 content 与 tool_calls）。
fn tool_completion_with_content(id: &str, arguments: &str, content: &str) -> ChatCompletion {
    let mut c = tool_completion(id, arguments);
    c.content = content.to_string();
    c
}

/// 脚本化 fake：按调用次数依次返回预设响应，并记录每次请求的 messages。
type SendFn<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = anyhow::Result<ChatCompletion>> + Send + 'a>
>;

fn scripted_fake(responses: Vec<ChatCompletion>) -> (
    Box<dyn for<'a> Fn(&'a Vec<ChatMessage>, &'a ChatOptions) -> SendFn<'a>>,
    Arc<Mutex<Vec<Vec<ChatMessage>>>>,
) {
    let calls = Arc::new(Mutex::new(0usize));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let calls2 = calls.clone();
    let seen2 = seen.clone();
    let move_responses = Arc::new(Mutex::new(responses));

    let fake: Box<dyn for<'a> Fn(&'a Vec<ChatMessage>, &'a ChatOptions) -> SendFn<'a>> =
        Box::new(move |messages: &Vec<ChatMessage>, _opts: &ChatOptions| {
            let i = {
                let mut c = calls2.lock().unwrap();
                let i = *c;
                *c += 1;
                i
            };
            seen2.lock().unwrap().push(messages.clone());
            let resp = move_responses.lock().unwrap().get(i).cloned();
            Box::pin(async move {
                resp.ok_or_else(|| anyhow::anyhow!("fake 响应脚本用尽 (call {i})"))
            }) as SendFn<'_>
        });
    (fake, seen)
}

fn opts() -> ChatOptions {
    ChatOptions {
        model: Some("fake".into()),
        ..Default::default()
    }
}

/// 测试用包装：新建 messages 后调 core（与生产 chat_with_tool_loop 同形）。
async fn chat_with_tool_loop_inner<F>(
    system: &str,
    user: &str,
    handler: &dyn ToolHandler,
    opts: &ChatOptions,
    max_turns: usize,
    send: F,
) -> anyhow::Result<String>
where
    F: for<'a> Fn(&'a Vec<ChatMessage>, &'a ChatOptions) -> SendFn<'a>,
{
    let mut messages = vec![ChatMessage::system(system), ChatMessage::user(user)];
    chat_with_tool_loop_core(&mut messages, handler, opts, max_turns, send).await
}

/// 测试用包装：直接跑 core，messages 由外部传入（便于观测完整上下文）。
async fn run_loop_with_fake<F>(
    messages: &mut Vec<ChatMessage>,
    handler: &dyn ToolHandler,
    opts: &ChatOptions,
    max_turns: usize,
    send: F,
) -> anyhow::Result<String>
where
    F: for<'a> Fn(&'a Vec<ChatMessage>, &'a ChatOptions) -> SendFn<'a>,
{
    chat_with_tool_loop_core(messages, handler, opts, max_turns, send).await
}

/// 测试用包装：共享外部 messages，每次 push 新 user（与生产 in_context 同形）。
async fn chat_in_context_inner<F>(
    messages: &mut Vec<ChatMessage>,
    user: &str,
    handler: &dyn ToolHandler,
    opts: &ChatOptions,
    max_turns: usize,
    send: F,
) -> anyhow::Result<String>
where
    F: for<'a> Fn(&'a Vec<ChatMessage>, &'a ChatOptions) -> SendFn<'a>,
{
    messages.push(ChatMessage::user(user));
    chat_with_tool_loop_core(messages, handler, opts, max_turns, send).await
}

#[tokio::test]
async fn normalizer_applied_and_success_terminates() {
    // 第 1 轮模型返回 agnes 自造结构，归一化器应解出 {"1":..,"2":..} 并成功终止。
    let (fake, seen) = scripted_fake(vec![tool_completion(
        "c1",
        r#"{"arguments":"{\"1\":\"译1\",\"2\":\"译2\"}"}"#,
    )]);
    let handler = TranslationToolHandler::new(2, "zh");
    let out = chat_with_tool_loop_inner("sys", "1. 原文1\n2. 原文2", &handler, &opts(), 3, &fake)
        .await
        .unwrap();
    assert_eq!(out, r#"{"1":"译1","2":"译2"}"#);
    // 只发了 1 轮（成功即终止）。
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn feedback_flows_back_and_model_recovers() {
    // 第 1 轮缺字段（归一化失败）→ feedback 回传 → 第 2 轮正确 → 终止。
    let (fake, seen) = scripted_fake(vec![
        tool_completion("c1", r#"{"foo":"只有一句"}"#), // 归一化失败
        tool_completion("c2", r#"{"1":"译1","2":"译2"}"#), // 修正
    ]);
    let handler = TranslationToolHandler::new(2, "zh");
    let out = chat_with_tool_loop_inner("sys", "1. 原文1\n2. 原文2", &handler, &opts(), 3, &fake)
        .await
        .unwrap();
    assert_eq!(out, r#"{"1":"译1","2":"译2"}"#);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "应发两轮");
    // 第 2 轮请求里应包含上一轮的 tool result（feedback），且带 tool_call_id。
    let round2 = &seen[1];
    let tool_results: Vec<_> = round2.iter().filter(|m| m.role == "tool").collect();
    assert_eq!(tool_results.len(), 1);
    assert_eq!(tool_results[0].tool_call_id.as_deref(), Some("c1"));
    assert!(tool_results[0].content.as_deref().unwrap_or("").contains("无法解析译文"));
    // 也应有 assistant(tool_calls) 消息。
    assert!(round2.iter().any(|m| m.role == "assistant" && m.tool_calls.is_some()));
}

#[tokio::test]
async fn bad_quality_is_refed_back_in_same_context() {
    // 目标 en：第 2 句译文全中文 → 质量不合格，同上下文反馈重翻；
    // 第 2 轮给合格译文后收敛。不应另起循环。
    let (fake, seen) = scripted_fake(vec![
        tool_completion("c1", r#"{"1":"Good morning","2":"你好世界"}"#),
        tool_completion("c2", r#"{"2":"Hello world"}"#),
    ]);
    let handler = TranslationToolHandler::new(2, "en");
    let out = chat_with_tool_loop_inner("sys", "1. 原文1\n2. 原文2", &handler, &opts(), 4, &fake)
        .await
        .unwrap();
    assert_eq!(out, r#"{"1":"Good morning","2":"Hello world"}"#);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "不合格句应在同一上下文内重翻，发 2 轮");
    // 第 2 轮应含 feedback（提示补第 2 句）
    let round2 = &seen[1];
    assert!(round2.iter().any(|m| {
        m.role == "user"
            && m.content.as_deref().unwrap_or("").contains("2")
    }), "第 2 轮应有指向句 2 的反馈");
}

#[tokio::test]
async fn multiple_loops_share_one_context_each_with_own_user_prompt() {
    // 两次 tool loop 共享 messages：第 2 次会带上第 1 次的 user/tool_calls/results，
    // 且每次都push自己的新 user 消息（当前批）。
    let (fake, seen) = scripted_fake(vec![
        tool_completion("c1", r#"{"1":"译1","2":"译2"}"#),
        tool_completion("c2", r#"{"1":"译3","2":"译4"}"#),
    ]);
    let mut messages = vec![ChatMessage::system("sys")];
    let out1 = chat_in_context_inner(
        &mut messages, "batch1", &TranslationToolHandler::new(2, "zh"), &opts(), 3, &fake,
    ).await.unwrap();
    let out2 = chat_in_context_inner(
        &mut messages, "batch2", &TranslationToolHandler::new(2, "zh"), &opts(), 3, &fake,
    ).await.unwrap();
    assert_eq!(out1, r#"{"1":"译1","2":"译2"}"#);
    assert_eq!(out2, r#"{"1":"译3","2":"译4"}"#);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    // 第 2 次请求里应含第 1 次的 user("batch1") + tool 交互，以及本次的 user("batch2")。
    let round2 = &seen[1];
    assert!(round2.iter().any(|m| m.role == "user" && m.content.as_deref() == Some("batch1")));
    assert!(round2.iter().any(|m| m.role == "user" && m.content.as_deref() == Some("batch2")));
    assert!(round2.iter().any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("c1")));
}

#[tokio::test]
async fn every_ai_and_tool_response_enters_context() {
    // 第 1 轮：带正文 + tool call，但只给 1 句（n=2 → 缺第 2 句，继续）。
    // 第 2 轮：补齐。结束后 messages 里应保留第 1 轮的 AI 响应和工具响应。
    let (fake, _) = scripted_fake(vec![
        tool_completion_with_content("c1", r#"{"1":"译1"}"#, "思考中"),
        tool_completion("c2", r#"{"2":"译2"}"#),
    ]);
    let mut messages = vec![ChatMessage::system("sys"), ChatMessage::user("1. 原文1\n2. 原文2")];
    let handler = TranslationToolHandler::new(2, "zh");
    let out = run_loop_with_fake(&mut messages, &handler, &opts(), 4, &fake).await.unwrap();
    assert_eq!(out, r#"{"1":"译1","2":"译2"}"#);

    // assistant 消息同时带完整 tool_calls（name/arguments/id）和正文
    assert!(messages.iter().any(|m| {
        m.role == "assistant"
            && m.tool_calls.is_some()
            && m.content.as_deref() == Some("思考中")
    }), "AI 响应（正文+tool_calls）应进上下文");
    // 每条 tool result 带完整 call id
    assert!(messages.iter().any(|m| {
        m.role == "tool" && m.tool_call_id.as_deref() == Some("c1")
    }), "工具响应应进上下文");
}

#[tokio::test]
async fn pure_text_response_enters_context() {
    // 模型直接回正文（无 tool call）= 最终答复；返回前正文也要留在 messages 里。
    let text = ChatCompletion {
        content: "直接答复".into(),
        finish_reason: Some("stop".into()),
        tool_calls: vec![],
    };
    let (fake, _) = scripted_fake(vec![text]);
    let mut messages = vec![ChatMessage::system("sys"), ChatMessage::user("hi")];
    let handler = TranslationToolHandler::new(2, "zh");
    let out = run_loop_with_fake(&mut messages, &handler, &opts(), 3, &fake).await.unwrap();
    assert_eq!(out, "直接答复");
    assert!(messages.iter().any(|m| {
        m.role == "assistant" && m.content.as_deref() == Some("直接答复")
    }), "纯正文 AI 响应也应进上下文");
}

#[tokio::test]
async fn max_turns_budget_is_enforced() {
    // 每轮都失败 → max_turns 用尽 → 报错。
    let responses: Vec<_> = (0..3)
        .map(|i| tool_completion(&format!("c{i}"), r#"{"bad":"x"}"#))
        .collect();
    let (fake, seen) = scripted_fake(responses);
    let handler = TranslationToolHandler::new(2, "zh");
    let err = chat_with_tool_loop_inner("sys", "1. 原文1\n2. 原文2", &handler, &opts(), 3, &fake)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("max_turns"));
    assert_eq!(seen.lock().unwrap().len(), 3, "应发 3 轮后停止");
}

#[tokio::test]
async fn no_normalizer_passes_raw_through() {
    // 没有归一化钩子的工具：raw 原样传给 handle。
    struct EchoHandler;
    impl ToolHandler for EchoHandler {
        fn name(&self) -> &str { "echo" }
        fn description(&self) -> &str { "echo input" }
        fn schema(&self) -> serde_json::Value { serde_json::json!({"type":"object"}) }
        fn handle(&self, input: &serde_json::Value) -> Result<String, String> {
            Ok(format!("got:{}", input.as_object().unwrap().len()))
        }
    }
    let (fake, _) = scripted_fake(vec![tool_completion("c1", r#"{"a":1,"b":2}"#)]);
    let out = chat_with_tool_loop_inner("sys", "hi", &EchoHandler, &opts(), 3, &fake)
        .await
        .unwrap();
    assert_eq!(out, "got:2"); // raw 原样（2 个 key）传给 handle
}
