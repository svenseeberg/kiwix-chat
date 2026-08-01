use std::time::Duration;

use anyhow::{Context, Result};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::json;

use super::toolcall::{hold_back, ToolCallGate};
use super::types::{ChatMessage, Role, Tool, ToolCall};

/// Client for an OpenAI-compatible chat-completions backend (llama.cpp, Ollama, …).
#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    /// Base URL including the `/v1` suffix, without a trailing slash.
    base: String,
    model: String,
}

impl LlmClient {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent("kiwix-chat")
            .build()
            .context("building LLM HTTP client")?;
        Ok(Self {
            http,
            base: normalize_base(&base_url.into()),
            model: model.into(),
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// Probe a candidate backend: return the list of model ids from `/v1/models`.
    ///
    /// Uses a short connect/read timeout so autodetection of a down server is fast.
    pub async fn probe_models(base_url: &str, timeout_secs: u64) -> Result<Vec<String>> {
        let base = normalize_base(base_url);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()?;
        let resp = http
            .get(format!("{base}/models"))
            .send()
            .await?
            .error_for_status()?;

        #[derive(Deserialize)]
        struct Models {
            data: Vec<Model>,
        }
        #[derive(Deserialize)]
        struct Model {
            id: String,
        }
        let models: Models = resp.json().await.context("parsing /v1/models response")?;
        Ok(models.data.into_iter().map(|m| m.id).collect())
    }

    /// Stream a chat completion. Assistant answer fragments are delivered via
    /// `on_token`; reasoning/thinking fragments (from `reasoning_content`,
    /// `reasoning`, `thinking` delta fields or inline `<think>…</think>` tags) are
    /// delivered via `on_reasoning`. Reasoning is display-only and is not included
    /// in the assembled message returned to the caller.
    ///
    /// Tool calls the backend fails to parse out of the model's output (llama.cpp
    /// without `--jinja`, or an unrecognized template format) are recovered from
    /// the answer text instead; see [`ToolCallGate`].
    ///
    /// Returns the fully assembled assistant message (answer text and/or tool calls).
    pub async fn stream_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[Tool],
        cancel: &mut tokio::sync::watch::Receiver<bool>,
        mut on_token: impl FnMut(&str),
        mut on_reasoning: impl FnMut(&str),
        mut on_usage: impl FnMut(u32, u32),
    ) -> Result<ChatMessage> {
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::to_value(tools)?;
            body["tool_choice"] = json!("auto");
        }

        let resp = self
            .http
            .post(format!("{}/chat/completions", self.base))
            .json(&body)
            .send()
            .await
            .context("sending chat completion request")?
            .error_for_status()
            .context("chat completion returned an error status")?;

        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut acc = ToolCallAccumulator::default();
        let mut think = ThinkSplitter::default();
        let mut gate = ToolCallGate::new(tools);
        let mut raw = RawOutput::default();

        loop {
            // Interruptible receive: either the next chunk arrives, or the caller
            // signals cancellation (which resolves even if the stream is stalled).
            let chunk = tokio::select! {
                _ = cancel.changed() => {
                    return Ok(finalize(think, gate, acc.finish(), &raw, &mut on_token, &mut on_reasoning));
                }
                maybe = stream.next() => match maybe {
                    Some(c) => c,
                    None => break,
                },
            };
            let chunk = chunk.context("reading stream chunk")?;
            buf.push_str(&String::from_utf8_lossy(&chunk));

            // SSE events are separated by newlines; process complete lines only.
            while let Some(nl) = buf.find('\n') {
                let line = buf[..nl].trim().to_string();
                buf.drain(..=nl);
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    return Ok(finalize(
                        think,
                        gate,
                        acc.finish(),
                        &raw,
                        &mut on_token,
                        &mut on_reasoning,
                    ));
                }
                let delta: StreamChunk = match serde_json::from_str(data) {
                    Ok(d) => d,
                    Err(_) => continue, // ignore keep-alives / non-JSON lines
                };
                // Usage arrives in a dedicated chunk (with empty `choices`) at the
                // end of the stream when `stream_options.include_usage` is set.
                if let Some(usage) = delta.usage {
                    on_usage(usage.prompt_tokens, usage.completion_tokens);
                }
                if let Some(choice) = delta.choices.into_iter().next() {
                    // Dedicated reasoning fields, if the backend exposes them.
                    for field in [
                        choice.delta.reasoning_content,
                        choice.delta.reasoning,
                        choice.delta.thinking,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        if !field.is_empty() {
                            raw.reasoning.push_str(&field);
                            on_reasoning(&field);
                        }
                    }
                    // Answer text may embed inline <think>…</think> reasoning.
                    if let Some(text) = choice.delta.content {
                        raw.content.push_str(&text);
                        think.feed(
                            &text,
                            &mut |t: &str| gate.feed(t, &mut on_token),
                            &mut on_reasoning,
                        );
                    }
                    for tc in choice.delta.tool_calls {
                        acc.push(tc);
                    }
                }
            }
        }
        Ok(finalize(
            think,
            gate,
            acc.finish(),
            &raw,
            &mut on_token,
            &mut on_reasoning,
        ))
    }
}

/// Verbatim model output for one request, kept so a `--verbose` run shows exactly
/// what the backend streamed when a tool call had to be recovered from the text
/// (or was missed). `content` includes any inline `<think>` tags.
#[derive(Default)]
struct RawOutput {
    content: String,
    reasoning: String,
}

/// End of stream: release anything the splitter or the gate is still holding and
/// assemble the assistant message. `calls` are the tool calls the backend itself
/// reported; if it reported none, the gate may recover one from the answer text.
fn finalize(
    mut think: ThinkSplitter,
    mut gate: ToolCallGate,
    calls: Vec<ToolCall>,
    raw: &RawOutput,
    on_token: &mut impl FnMut(&str),
    on_reasoning: &mut impl FnMut(&str),
) -> ChatMessage {
    think.flush(&mut |t: &str| gate.feed(t, &mut *on_token), on_reasoning);
    let reported = calls.clone();
    let (content, calls) = gate.finish(calls, on_token);
    tracing::debug!(
        raw_content = %raw.content,
        raw_reasoning = %raw.reasoning,
        reported_by_backend = ?reported,
        executed = ?calls,
        "assembled assistant message"
    );
    assemble(content, calls)
}

/// Splits streamed `content` into answer text and inline `<think>…</think>`
/// reasoning. State persists across chunks, and partial tags spanning a chunk
/// boundary are held back until they can be resolved.
#[derive(Default)]
struct ThinkSplitter {
    buf: String,
    in_think: bool,
}

impl ThinkSplitter {
    fn feed(
        &mut self,
        text: &str,
        on_token: &mut impl FnMut(&str),
        on_reasoning: &mut impl FnMut(&str),
    ) {
        const OPEN: &str = "<think>";
        const CLOSE: &str = "</think>";
        self.buf.push_str(text);
        loop {
            if !self.in_think {
                if let Some(pos) = self.buf.find(OPEN) {
                    if pos > 0 {
                        let before = self.buf[..pos].to_string();
                        on_token(&before);
                    }
                    self.buf.drain(..pos + OPEN.len());
                    self.in_think = true;
                    continue;
                }
                // No open tag: emit everything except a possible partial tag tail.
                let safe = self.buf.len() - hold_back(&self.buf, OPEN);
                if safe > 0 {
                    let emit = self.buf[..safe].to_string();
                    on_token(&emit);
                    self.buf.drain(..safe);
                }
                break;
            } else if let Some(pos) = self.buf.find(CLOSE) {
                if pos > 0 {
                    on_reasoning(&self.buf[..pos].to_string());
                }
                self.buf.drain(..pos + CLOSE.len());
                self.in_think = false;
                continue;
            } else {
                let safe = self.buf.len() - hold_back(&self.buf, CLOSE);
                if safe > 0 {
                    on_reasoning(&self.buf[..safe].to_string());
                    self.buf.drain(..safe);
                }
                break;
            }
        }
    }

    /// Emit any buffered remainder at end of stream (nothing more can arrive).
    fn flush(&mut self, on_token: &mut impl FnMut(&str), on_reasoning: &mut impl FnMut(&str)) {
        if self.buf.is_empty() {
            return;
        }
        let rest = std::mem::take(&mut self.buf);
        if self.in_think {
            on_reasoning(&rest);
        } else {
            on_token(&rest);
        }
    }
}

/// Ensure the base URL ends with `/v1` and has no trailing slash.
fn normalize_base(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

fn assemble(content: String, tool_calls: Vec<ToolCall>) -> ChatMessage {
    ChatMessage {
        role: Role::Assistant,
        content: (!content.is_empty()).then_some(content),
        tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
        tool_call_id: None,
    }
}

/// Reassembles streamed tool-call fragments keyed by their `index`.
#[derive(Default)]
struct ToolCallAccumulator {
    calls: Vec<ToolCall>,
}

impl ToolCallAccumulator {
    fn push(&mut self, delta: ToolCallDelta) {
        let idx = delta.index.unwrap_or(0);
        while self.calls.len() <= idx {
            self.calls.push(ToolCall::default());
        }
        let call = &mut self.calls[idx];
        if let Some(id) = delta.id {
            call.id = id;
        }
        if let Some(kind) = delta.kind {
            call.kind = kind;
        }
        if let Some(f) = delta.function {
            if let Some(name) = f.name {
                call.function.name.push_str(&name);
            }
            if let Some(args) = f.arguments {
                call.function.arguments.push_str(&args);
            }
        }
    }

    fn finish(self) -> Vec<ToolCall> {
        self.calls
            .into_iter()
            .filter(|c| !c.function.name.is_empty())
            .map(|mut c| {
                if c.kind.is_empty() {
                    c.kind = "function".to_string();
                }
                c
            })
            .collect()
    }
}

// --- Streaming response wire types (delta form) ---

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    #[serde(default)]
    usage: Option<Usage>,
}

/// Token accounting reported by the backend (present in the final stream chunk).
#[derive(Deserialize, Clone, Copy)]
struct Usage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
}

#[derive(Deserialize)]
struct StreamChoice {
    delta: Delta,
}

#[derive(Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    /// Reasoning trace (llama.cpp `--jinja`, DeepSeek-style).
    #[serde(default)]
    reasoning_content: Option<String>,
    /// Reasoning trace (some OpenAI-compatible servers).
    #[serde(default)]
    reasoning: Option<String>,
    /// Reasoning trace (Ollama).
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCallDelta>,
}

#[derive(Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Serve `body` once as an SSE response and return the backend base URL.
    fn serve_once(body: String) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // Consume the whole request, so the client is not reset before it reads.
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if sock.read(&mut byte).unwrap() == 0 {
                    return;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let len: usize = head
                .split("content-length:")
                .nth(1)
                .and_then(|r| r.split("\r\n").next())
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut sink = vec![0u8; len];
            sock.read_exact(&mut sink).unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });
        format!("http://{addr}")
    }

    /// Build an SSE stream whose deltas carry `chunks` as answer content.
    fn sse(chunks: &[&str]) -> String {
        let mut body = String::new();
        for c in chunks {
            let chunk = json!({ "choices": [{ "delta": { "content": c } }] });
            body.push_str(&format!("data: {chunk}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        body
    }

    /// Stream one completion from a stub backend advertising a `calculate` tool.
    async fn stream(body: String) -> (ChatMessage, String) {
        let base = serve_once(body);
        let client = LlmClient::new(base, "stub").unwrap();
        let tools = vec![Tool::function(
            "calculate",
            "",
            json!({
                "type": "object",
                "properties": { "expression": { "type": "string" } },
                "required": ["expression"]
            }),
        )];
        // Keep the sender alive: a dropped one resolves `changed()` immediately.
        let (_keep, mut cancel) = tokio::sync::watch::channel(false);
        let mut shown = String::new();
        let msg = client
            .stream_chat(
                &[ChatMessage::user("hi")],
                &tools,
                &mut cancel,
                |t| shown.push_str(t),
                |_| {},
                |_, _| {},
            )
            .await
            .unwrap();
        (msg, shown)
    }

    #[tokio::test]
    async fn recovers_a_tool_call_the_backend_left_in_the_text() {
        let (msg, shown) = stream(sse(&[
            "{\"name\": \"calcul",
            "ate\", \"arguments\": {\"expression\": \"1 + 3\"}}",
        ]))
        .await;
        let calls = msg.tool_calls.expect("tool call recovered from text");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "calculate");
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);
        assert_eq!(msg.content, None);
        assert_eq!(shown, "", "the call must not be displayed as an answer");
    }

    #[tokio::test]
    async fn recovers_a_tool_call_the_backend_reduced_to_its_arguments() {
        // llama.cpp --jinja with a tool format it does not recognise streams only
        // the arguments; the schema identifies the tool they belong to.
        let (msg, shown) = stream(sse(&["{\"expression\":", " \"1 + 3\"}"])).await;
        let calls = msg.tool_calls.expect("tool call recovered from arguments");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "calculate");
        assert_eq!(calls[0].function.arguments, r#"{"expression":"1 + 3"}"#);
        assert_eq!(msg.content, None);
        assert_eq!(shown, "");
    }

    #[tokio::test]
    async fn streams_a_plain_answer_with_reasoning_stripped() {
        let (msg, shown) = stream(sse(&["<think>hmm</think>", "1 + 3 ", "is 4."])).await;
        assert!(msg.tool_calls.is_none());
        assert_eq!(msg.content.as_deref(), Some("1 + 3 is 4."));
        assert_eq!(shown, "1 + 3 is 4.");
    }
}
