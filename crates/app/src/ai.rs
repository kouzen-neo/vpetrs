//! Background LLM AI chat worker compatible with OpenAI, Ollama, LM Studio, and Gemini and Anthropic endpoints.

use std::{
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::config::AiSection;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Debug, Clone, Serialize)]
struct ChatPayload {
    model: String,
    messages: Vec<ChatMessage>,
    temperature: f32,
    stream: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Clone, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Debug)]
pub struct AiChatTask {
    pub prompt: String,
}

#[derive(Debug)]
pub struct AiChatResult {
    pub prompt: String,
    pub reply: Result<String, String>,
}

/// Dropping the worker never blocks: its detached thread stops after the request in flight,
/// once it finds that nobody receives the reply.
pub struct AiWorker {
    tx: Sender<AiChatTask>,
    rx: Receiver<AiChatResult>,
}

impl AiWorker {
    #[must_use]
    pub fn spawn(config: AiSection) -> Self {
        let (task_tx, task_rx) = mpsc::channel::<AiChatTask>();
        let (res_tx, res_rx) = mpsc::channel::<AiChatResult>();

        thread::Builder::new()
            .name("vpet-ai".to_owned())
            .spawn(move || {
                while let Ok(task) = task_rx.recv() {
                    let outcome = execute_chat_query(&config, &task.prompt);
                    if res_tx
                        .send(AiChatResult {
                            prompt: task.prompt,
                            reply: outcome,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("failed to spawn vpet-ai worker thread");

        Self {
            tx: task_tx,
            rx: res_rx,
        }
    }

    pub fn ask(&self, prompt: impl Into<String>) -> bool {
        self.tx
            .send(AiChatTask {
                prompt: prompt.into(),
            })
            .is_ok()
    }

    pub fn poll_reply(&self) -> Option<AiChatResult> {
        self.rx.try_recv().ok()
    }
}

fn execute_chat_query(config: &AiSection, user_prompt: &str) -> Result<String, String> {
    if !config.enabled {
        return Err("AI chat is disabled in config.toml [ai]".to_owned());
    }

    let base = config.api_base.trim().trim_end_matches('/');
    if base.contains("api.anthropic.com") {
        return execute_anthropic_query(config, base, user_prompt);
    }
    let endpoint = if base.ends_with("/chat/completions") {
        base.to_owned()
    } else {
        format!("{base}/chat/completions")
    };

    let payload = ChatPayload {
        model: config.model.clone(),
        messages: vec![
            ChatMessage {
                role: "system".to_owned(),
                content: config.system_prompt.clone(),
            },
            ChatMessage {
                role: "user".to_owned(),
                content: user_prompt.to_owned(),
            },
        ],
        temperature: 0.7,
        stream: false,
    };

    let body_bytes =
        serde_json::to_vec(&payload).map_err(|e| format!("failed to encode JSON request: {e}"))?;

    let timeout = Duration::from_secs(config.timeout_secs.clamp(3, 60));
    let ureq_cfg = ureq::config::Config::builder()
        .timeout_global(Some(timeout))
        .build();
    let agent = ureq::Agent::new_with_config(ureq_cfg);

    let mut req = agent.post(&endpoint);
    req = req.header("Content-Type", "application/json");
    if !config.api_key.trim().is_empty() {
        req = req.header(
            "Authorization",
            &format!("Bearer {}", config.api_key.trim()),
        );
    }

    let mut resp = req
        .send(&body_bytes)
        .map_err(|e| format!("HTTP request to {endpoint} failed: {e}"))?;

    let raw_text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("failed to read response body: {e}"))?;

    if let Ok(parsed) = serde_json::from_str::<ChatResponse>(&raw_text)
        && let Some(first) = parsed.choices.first()
    {
        let clean = first.message.content.trim().replace('\r', "");
        if !clean.is_empty() {
            return Ok(clean);
        }
    }

    // Fallback: parse Server-Sent Events (SSE) `data: {"choices":[{"delta":{"content":"..."}}]}`
    let mut sse_acc = String::new();
    for line in raw_text.lines() {
        let trimmed = line.trim();
        if let Some(data) = trimmed.strip_prefix("data:") {
            let data = data.trim();
            if data == "[DONE]" || data.is_empty() {
                continue;
            }
            if let Ok(chunk) = serde_json::from_str::<serde_json::Value>(data)
                && let Some(c) = chunk
                    .pointer("/choices/0/delta/content")
                    .and_then(|v| v.as_str())
            {
                sse_acc.push_str(c);
            }
        }
    }

    if !sse_acc.trim().is_empty() {
        return Ok(sse_acc.trim().replace('\r', ""));
    }

    Err(format!(
        "invalid or empty LLM response: {}",
        raw_text.chars().take(200).collect::<String>()
    ))
}

/// Models whose refusals the API can retry on another model by itself.
fn has_server_fallback(model: &str) -> bool {
    [
        "claude-fable-5",
        "claude-opus-5",
        "claude-sonnet-5-5",
        "claude-sonnet-5-6",
    ]
    .iter()
    .any(|prefix| model.starts_with(prefix))
}

/// The Anthropic Messages API: `x-api-key`, a top-level system prompt and content blocks.
fn execute_anthropic_query(
    config: &AiSection,
    base: &str,
    user_prompt: &str,
) -> Result<String, String> {
    let base = base.trim_end_matches("/messages").trim_end_matches("/v1");
    let endpoint = format!("{base}/v1/messages");
    let model = config.model.trim();

    // Thinking counts against `max_tokens`, so leave room beyond the short reply.
    let mut payload = serde_json::json!({
        "model": model,
        "max_tokens": 8000,
        "system": config.system_prompt,
        "messages": [{"role": "user", "content": user_prompt}],
    });
    let fallback = has_server_fallback(model);
    if fallback {
        payload["fallbacks"] = "default".into();
    }

    let timeout = Duration::from_secs(config.timeout_secs.clamp(3, 60));
    let ureq_cfg = ureq::config::Config::builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build();
    let mut req = ureq::Agent::new_with_config(ureq_cfg)
        .post(&endpoint)
        .header("content-type", "application/json")
        .header("x-api-key", config.api_key.trim())
        .header("anthropic-version", "2023-06-01");
    if fallback {
        req = req.header("anthropic-beta", "server-side-fallback-2026-07-01");
    }
    let raw = req
        .send(payload.to_string().as_bytes())
        .map_err(|e| format!("HTTP request to {endpoint} failed: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("failed to read response body: {e}"))?;
    anthropic_reply(&raw)
}

fn anthropic_reply(raw: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid LLM response: {e}"))?;
    if let Some(message) = value.pointer("/error/message").and_then(|v| v.as_str()) {
        return Err(message.to_owned());
    }
    if value["stop_reason"] == "refusal" {
        return Err("the model declined to answer".to_owned());
    }
    let text: String = value["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect();
    let text = text.trim().replace('\r', "");
    if text.is_empty() {
        Err("empty LLM response".to_owned())
    } else {
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, time::Instant};

    use super::*;

    #[test]
    fn dropping_the_worker_does_not_wait_for_pending_requests() {
        // Accepts connections (through the backlog) but never answers them.
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let worker = AiWorker::spawn(AiSection {
            api_base: format!("http://{}/v1", server.local_addr().unwrap()),
            ..Default::default()
        });
        assert!(worker.ask("first"));
        assert!(worker.ask("second"));
        let _request = server.accept().unwrap();

        let start = Instant::now();
        drop(worker);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn anthropic_replies_skip_thinking_and_report_errors() {
        let ok = r#"{"stop_reason":"end_turn","content":[
            {"type":"thinking","thinking":""},{"type":"text","text":" Hi! "}]}"#;
        assert_eq!(anthropic_reply(ok).unwrap(), "Hi!");
        assert_eq!(
            anthropic_reply(r#"{"error":{"message":"bad key"}}"#).unwrap_err(),
            "bad key"
        );
        assert!(anthropic_reply(r#"{"stop_reason":"refusal","content":[]}"#).is_err());
    }
}
