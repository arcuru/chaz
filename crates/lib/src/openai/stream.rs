//! Assemble Chat Completions SSE into the non-streaming decoder's wire shape.

use super::*;
use async_openai::config::Config;
use eventsource_stream::{EventStreamError, Eventsource};
use futures::{Stream, StreamExt};
use reqwest_openai as http;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

pub(super) async fn complete(
    client: &Client<OpenAIConfig>,
    request: ChatRequest<'_>,
    preview: impl FnMut(&str),
) -> Result<Value, LlmError> {
    #[derive(Serialize)]
    struct StreamRequest<'a> {
        #[serde(flatten)]
        chat: ChatRequest<'a>,
        stream: bool,
        stream_options: StreamOptions,
    }

    #[derive(Serialize)]
    struct StreamOptions {
        include_usage: bool,
    }

    // The SDK's SSE helper detaches its reader, hides [DONE] and discards
    // JSON from servers that ignore stream=true. Own the same response for
    // both formats, so dropping the future cancels the read without replay.
    let config = client.config();
    let response = http::Client::builder()
        .redirect(http::redirect::Policy::none())
        .retry(http::retry::never())
        .build()
        .map_err(network_error)?
        .post(config.url("/chat/completions"))
        .headers(config.headers())
        .query(&config.query())
        .json(&StreamRequest {
            chat: request,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
        })
        .send()
        .await
        .map_err(network_error)?;
    let status = response.status();
    let retry_after = response
        .headers()
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|secs| *secs > 0.0 && *secs <= 60.0)
        .map(Duration::from_secs_f64);
    let sse = response
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"));
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        return Err(response_too_large());
    }
    // Count raw body bytes before parsing, including SSE comments, metadata,
    // and partial events. Do not buffer an unbounded provider error either.
    let mut remaining = MAX_RESPONSE_BYTES;
    let mut body = Box::pin(response.bytes_stream().map(move |chunk| {
        let bytes = chunk.map_err(network_error)?;
        remaining = remaining
            .checked_sub(bytes.len())
            .ok_or_else(response_too_large)?;
        Ok::<_, LlmError>(bytes)
    }));
    if !status.is_success() || !sse {
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            bytes.extend_from_slice(&chunk?);
        }
        let json = serde_json::from_slice::<Value>(&bytes);
        if !status.is_success() {
            // OpenAI can report exhausted quota with HTTP 429 and a symbolic
            // error code. It must not be retried as ordinary rate limiting.
            if let Some(error @ LlmError::InsufficientCredits { .. }) =
                json.as_ref().ok().and_then(stream_error)
            {
                return Err(error);
            }
            // Diagnostics enter session history. Never excerpt a raw body:
            // even an HTTP failure can contain a partial completion.
            let message = json
                .as_ref()
                .ok()
                .and_then(|body| body.pointer("/error/message"))
                .and_then(Value::as_str)
                .map(crate::error::provider_excerpt)
                .unwrap_or_else(|| status.to_string());
            return Err(LlmError::from_http_status_with_retry_after(
                status.as_u16(),
                message,
                retry_after,
            ));
        }
        let value = json.map_err(|_| invalid("expected JSON or event stream"))?;
        if let Some(error) = completion_error(&value) {
            return Err(error);
        }
        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if let Some(reason) = choice.get("finish_reason").filter(|value| !value.is_null()) {
                    check_finish_reason(reason.as_str().unwrap_or_default())?;
                }
            }
        }
        return Ok(value);
    }
    // eventsource-stream 0.2 slices a leading UTF-8 BOM at byte 1 (which
    // panics). Consume the optional BOM here, even if split across chunks,
    // and prime its parser with a blank line so it never takes that branch.
    const BOM: &[u8] = b"\xef\xbb\xbf";
    let mut matched_bom = Some(0);
    let body = body.map(move |chunk| {
        let mut bytes = chunk?;
        if let Some(matched) = matched_bom.take() {
            let suffix = &BOM[matched..];
            if bytes.starts_with(suffix) {
                bytes = bytes.slice(suffix.len()..);
            } else if suffix.starts_with(&bytes) {
                matched_bom = Some(matched + bytes.len());
                bytes = bytes.slice(..0);
            } else if matched != 0 {
                bytes = [&BOM[..matched], bytes.as_ref()].concat().into();
            }
        }
        Ok(bytes)
    });
    let mut done = false;
    let events = futures::stream::iter([Ok(b"\n".as_slice().into())])
        .chain(body)
        .eventsource()
        .take_while(|event| {
            done = event.as_ref().is_ok_and(|event| event.data == "[DONE]");
            std::future::ready(!done)
        })
        .filter_map(|event| {
            std::future::ready(match event {
                Ok(event) if event.event == "keepalive" => None,
                Ok(event) => {
                    Some(serde_json::from_str(&event.data).map_err(|_| invalid("malformed event")))
                }
                Err(EventStreamError::Transport(error)) => Some(Err(error)),
                Err(_) => Some(Err(invalid("malformed event stream"))),
            })
        });
    let value = assemble(Box::pin(events), preview).await?;
    if !done {
        return Err(LlmError::TruncatedOutput {
            reason: "missing chat stream terminator".into(),
        });
    }
    Ok(value)
}

#[derive(Deserialize)]
struct Chunk {
    choices: Vec<Choice>,
    #[serde(flatten)]
    metadata: Map<String, Value>,
}

#[derive(Deserialize)]
struct Choice {
    index: u64,
    delta: Option<Delta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Delta {
    role: Option<String>,
    content: Option<String>,
    tool_calls: Option<Vec<ToolDelta>>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Deserialize)]
struct ToolDelta {
    index: u64,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct Tool {
    id: String,
    function: bool,
    name: String,
    arguments: Option<String>,
}

impl Tool {
    fn push(&mut self, delta: ToolDelta) -> Result<(), LlmError> {
        if let Some(kind) = delta.kind {
            if kind != "function" {
                return Err(invalid("unsupported tool call type"));
            }
            self.function = true;
        }
        self.id.push_str(delta.id.as_deref().unwrap_or_default());
        if let Some(function) = delta.function {
            self.name
                .push_str(function.name.as_deref().unwrap_or_default());
            if let Some(arguments) = function.arguments {
                self.arguments.get_or_insert_default().push_str(&arguments);
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Value, LlmError> {
        if !self.function || self.id.trim().is_empty() || self.name.trim().is_empty() {
            return Err(invalid("incomplete tool call"));
        }
        let arguments = self
            .arguments
            .ok_or_else(|| invalid("missing tool arguments"))?;
        // Some providers explicitly send an empty string for zero arguments.
        // Every nonempty string must still be a complete JSON object.
        if !arguments.is_empty() && serde_json::from_str::<Map<String, Value>>(&arguments).is_err()
        {
            return Err(invalid("tool arguments must be a complete JSON object"));
        }
        Ok(json!({
            "id": self.id,
            "type": "function",
            "function": {"name": self.name, "arguments": arguments},
        }))
    }
}

async fn assemble(
    mut chunks: impl Stream<Item = Result<Value, LlmError>> + Unpin,
    mut preview: impl FnMut(&str),
) -> Result<Value, LlmError> {
    let mut metadata = Map::new();
    let mut message = Map::new();
    let mut content = None::<String>;
    let mut tools = BTreeMap::<u64, Tool>::new();
    let mut finish_reason = None;

    // Continue through the terminal usage chunk and fail even on errors after
    // finish_reason, before accepting the final completion.
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
        if let Some(error) = completion_error(&chunk) {
            return Err(error);
        }
        let Chunk {
            choices,
            metadata: fields,
        } = Chunk::deserialize(chunk).map_err(|_| invalid("malformed chunk"))?;
        // A usage-only frame can carry nulls for metadata set earlier.
        metadata.extend(fields.into_iter().filter(|(_, value)| !value.is_null()));
        for choice in choices {
            if choice.index != 0 || finish_reason.is_some() {
                return Err(invalid("unexpected choice"));
            }
            if let Some(reason) = choice.finish_reason {
                check_finish_reason(&reason)?;
                // The shared decoder handles output limits for bounded prose.
                // Tool calls still require a non-truncated finish below.
                finish_reason = Some(reason);
            } else if choice.delta.is_none() {
                return Err(invalid("missing delta"));
            }
            if let Some(delta) = choice.delta {
                if delta.role.is_some_and(|role| role != "assistant") {
                    return Err(invalid("unexpected delta role"));
                }
                if delta
                    .extra
                    .get("function_call")
                    .is_some_and(|v| !v.is_null())
                {
                    return Err(invalid("legacy function calls are unsupported"));
                }
                for tool in delta.tool_calls.into_iter().flatten() {
                    tools.entry(tool.index).or_default().push(tool)?;
                }
                for (key, value) in delta.extra {
                    merge_extra(&mut message, key, value);
                }
                if let Some(piece) = delta.content {
                    let prose = content.get_or_insert_default();
                    if !piece.is_empty() {
                        prose.push_str(&piece);
                        preview(prose);
                    }
                }
            }
        }
    }

    let finish_reason = finish_reason.ok_or_else(|| LlmError::TruncatedOutput {
        reason: "chat stream ended before finish_reason".into(),
    })?;
    if tools.is_empty() && finish_reason == "tool_calls" {
        return Err(invalid("missing tool calls"));
    }
    if !tools.is_empty() && !matches!(finish_reason.as_str(), "stop" | "tool_calls") {
        return Err(LlmError::TruncatedOutput {
            reason: finish_reason,
        });
    }
    if !tools.is_empty() {
        let mut ids = HashSet::new();
        let calls = tools
            .into_iter()
            .enumerate()
            .map(|(expected, (index, tool))| {
                if index != expected as u64 || !ids.insert(tool.id.clone()) {
                    return Err(invalid("missing tool index or duplicate tool id"));
                }
                tool.finish()
            })
            .collect::<Result<Vec<_>, _>>()?;
        message.insert("tool_calls".into(), Value::Array(calls));
    }
    if let Some(content) = content {
        message.insert("content".into(), Value::String(content));
    }
    message.insert("role".into(), Value::String("assistant".into()));
    metadata.insert("object".into(), Value::String("chat.completion".into()));
    metadata.insert(
        "choices".into(),
        json!([{"index": 0, "message": message, "finish_reason": finish_reason}]),
    );
    Ok(Value::Object(metadata))
}

fn invalid(detail: &str) -> LlmError {
    LlmError::InvalidRequest {
        message: format!("Invalid chat stream: {detail}"),
    }
}

fn response_too_large() -> LlmError {
    invalid("response exceeds 8 MiB")
}

fn network_error(error: http::Error) -> LlmError {
    if error.is_timeout() {
        LlmError::Timeout
    } else {
        LlmError::NetworkError {
            message: error.without_url().to_string(),
        }
    }
}

fn check_finish_reason(reason: &str) -> Result<(), LlmError> {
    if matches!(reason, "stop" | "length" | "tool_calls") {
        Ok(())
    } else {
        Err(invalid("invalid finish reason"))
    }
}

fn completion_error(value: &Value) -> Option<LlmError> {
    stream_error(value).or_else(|| {
        value
            .get("choices")?
            .as_array()?
            .iter()
            .find_map(stream_error)
    })
}

fn stream_error(chunk: &Value) -> Option<LlmError> {
    let error = chunk.get("error").filter(|value| !value.is_null())?;
    // The shared classifier may excerpt its input for an unrecognized error.
    // Don't let sibling draft or tool deltas enter a persisted diagnostic.
    crate::error::classify_error_value(&json!({"error": error}))
}

fn merge_extra(extra: &mut Map<String, Value>, key: String, value: Value) {
    if value.is_null() {
        return;
    }
    let is_reasoning_details = key == "reasoning_details";
    let entry = extra.entry(key).or_insert_with(|| {
        if is_reasoning_details && value.is_array() {
            Value::Array(Vec::new())
        } else {
            Value::Null
        }
    });
    match (entry, value) {
        (Value::String(full), Value::String(part)) => full.push_str(&part),
        (Value::Array(full), Value::Array(parts)) if is_reasoning_details => {
            for part in parts {
                merge_reasoning_detail(full, part);
            }
        }
        (Value::Array(full), Value::Array(mut parts)) => full.append(&mut parts),
        (entry, value) => *entry = value,
    }
}

fn merge_reasoning_detail(details: &mut Vec<Value>, part: Value) {
    // OpenRouter can split one reasoning block into several deltas. Its
    // index identifies the block; the other envelope fields can repeat.
    if let Some(index) = part.get("index").and_then(Value::as_u64)
        && let Some(existing) = details.iter_mut().find(|detail| {
            detail.get("index").and_then(Value::as_u64) == Some(index)
                && detail.get("type") == part.get("type")
        })
        && let (Some(full), Value::Object(fields)) = (existing.as_object_mut(), &part)
    {
        for (key, value) in fields {
            if matches!(key.as_str(), "text" | "summary" | "data" | "signature") {
                merge_extra(full, key.clone(), value.clone());
            } else if !value.is_null() {
                full.insert(key.clone(), value.clone());
            }
        }
    } else {
        details.push(part);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream::iter;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        time::timeout,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn chunk(delta: Value, finish: Option<&str>) -> Value {
        json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    }

    #[tokio::test]
    async fn aggregates_prose_tools_reasoning_and_usage() {
        let mut first = chunk(
            json!({
                "role": "assistant", "content": "Let me ", "reasoning_content": "hidden ",
                "reasoning_details": [{"index": 0, "type": "reasoning.encrypted", "data": "opa"}],
                "tool_calls": [{"index": 1, "id": "call_b", "type": "function",
                    "function": {"name": "second", "arguments": "{}"}}],
                "annotations": [{"id": 1}]
            }),
            None,
        );
        first["id"] = json!("completion");
        first["model"] = json!("actual-model");
        first["provider"] = json!("actual-provider");
        let mut previews = Vec::new();
        let value = assemble(
            iter([
                Ok(first),
                Ok(chunk(
                    json!({
                        "reasoning_content": "reasoning", "annotations": [{"id": 2}],
                        "reasoning_details": [{"index": 0, "type": "reasoning.encrypted", "data": "que"}],
                        "tool_calls": [{"index": 0, "id": "call_", "type": "function",
                            "function": {"name": "fir", "arguments": "{\"x\":"}}]
                    }),
                    None,
                )),
                Ok(chunk(
                    json!({"content": "check.", "tool_calls": [{"index": 0, "id": "a",
                        "function": {"name": "st", "arguments": "1}"}}]}),
                    None,
                )),
                Ok(chunk(json!({}), Some("tool_calls"))),
                Ok(json!({"choices": [], "provider": null, "is_byok": true,
                    "usage": {"completion_tokens": 7, "cost": 0.02,
                              "completion_tokens_details": {"reasoning_tokens": 3}}})),
            ]),
            |prose| previews.push(prose.to_owned()),
        )
        .await
        .unwrap();
        let response = ChatResponse::deserialize(value).unwrap();
        let choice = &response.choices[0];
        assert_eq!(previews, ["Let me ", "Let me check."]);
        assert_eq!(choice.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(
            choice.message.content.clone().unwrap().into_text(),
            "Let me check."
        );
        assert_eq!(
            choice.message.extra["reasoning_content"],
            "hidden reasoning"
        );
        assert_eq!(
            choice.message.extra["reasoning_details"][0]["data"],
            "opaque"
        );
        assert_eq!(
            choice.message.extra["reasoning_details"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            choice.message.extra["annotations"],
            json!([{"id": 1}, {"id": 2}])
        );
        let calls = choice.message.tool_calls.as_ref().unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|call| call.id.as_str())
                .collect::<Vec<_>>(),
            ["call_a", "call_b"]
        );
        assert_eq!(calls[0].function.name, "first");
        assert_eq!(calls[0].function.arguments, r#"{"x":1}"#);
        assert_eq!(response.id.as_deref(), Some("completion"));
        assert_eq!(response.model.as_deref(), Some("actual-model"));
        assert_eq!(response.provider.as_deref(), Some("actual-provider"));
        assert_eq!(response.extra["is_byok"], true);
        let usage = response.usage.unwrap();
        assert_eq!(usage.completion_tokens, Some(7));
        assert_eq!(usage.cost, Some(0.02));
        assert_eq!(
            usage.completion_tokens_details.unwrap().reasoning_tokens,
            Some(3)
        );
    }

    #[tokio::test]
    async fn rejects_interruption_and_incomplete_tools() {
        let mut previews = Vec::new();
        let result = assemble(
            iter([Ok(chunk(json!({"content": "partial"}), None))]),
            |prose| {
                previews.push(prose.to_owned());
            },
        )
        .await;
        assert_eq!(previews, ["partial"]);
        assert!(matches!(result, Err(LlmError::TruncatedOutput { .. })));

        for arguments in [json!("{"), json!("null"), json!("[]"), Value::Null] {
            let tool = json!({"tool_calls": [{"index": 0, "id": "a", "type": "function",
                "function": {"name": "f", "arguments": arguments}}]});
            let result = assemble(iter([Ok(chunk(tool, Some("tool_calls")))]), |_| {}).await;
            assert!(
                matches!(result, Err(LlmError::InvalidRequest { .. })),
                "{arguments}"
            );
        }
        let result = assemble(iter([Ok(chunk(json!({}), Some("tool_calls")))]), |_| {}).await;
        assert!(matches!(result, Err(LlmError::InvalidRequest { .. })));
        let result = assemble(
            iter([Ok(chunk(
                json!({"content": "partial", "tool_calls": [{"index": 0, "id": "a",
                    "type": "function", "function": {"name": "f", "arguments": ""}}]}),
                Some("length"),
            ))]),
            |_| {},
        )
        .await;
        assert!(matches!(result, Err(LlmError::TruncatedOutput { .. })));
    }

    #[tokio::test]
    async fn rejects_late_transport_provider_and_chunk_errors() {
        let end = chunk(json!({"content": "not final"}), Some("stop"));
        let transport_error = LlmError::NetworkError {
            message: "connection lost".into(),
        };
        let result = assemble(iter([Ok(end.clone()), Err(transport_error)]), |_| {}).await;
        assert!(matches!(result, Err(LlmError::NetworkError { .. })));

        let provider_error = json!({"message": "busy", "code": 429});
        for error in [
            json!({"error": provider_error}),
            json!({"choices": [{"error": provider_error}]}),
        ] {
            let result = assemble(iter([Ok(end.clone()), Ok(error)]), |_| {}).await;
            assert!(matches!(result, Err(LlmError::RateLimited { .. })));
        }
        let result = assemble(
            iter([Ok(chunk(json!({"content": 42}), Some("stop")))]),
            |_| {},
        )
        .await;
        assert!(matches!(result, Err(LlmError::InvalidRequest { .. })));
    }

    fn request() -> ChatRequest<'static> {
        ChatRequest {
            model: "test",
            messages: vec![],
            tools: None,
            reasoning: None,
            reasoning_effort: None,
            usage: UsageOpts { include: true },
            max_completion_tokens: None,
            max_tokens: None,
        }
    }

    fn client(api_base: String) -> Client<OpenAIConfig> {
        Client::with_config(
            OpenAIConfig::new()
                .with_api_base(api_base)
                .with_api_key("test"),
        )
    }

    async fn mock_completion(body: ResponseTemplate) -> Result<Value, LlmError> {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(body)
            .expect(1)
            .mount(&server)
            .await;
        complete(&client(server.uri()), request(), |_| {}).await
    }

    #[tokio::test]
    async fn completed_sse_matches_json_for_length_limited_prose_and_zero_argument_calls() {
        for (reason, message, delta) in [
            (
                "length",
                json!({"content": "partial prose"}),
                json!({"content": "partial prose"}),
            ),
            (
                "tool_calls",
                json!({"tool_calls": [{"id": "a", "type": "function",
                "function": {"name": "get_time", "arguments": ""}}]}),
                json!({"tool_calls": [{"index": 0, "id": "a", "type": "function",
                "function": {"name": "get_time", "arguments": ""}}]}),
            ),
        ] {
            let mut message = message;
            message["role"] = json!("assistant");
            let expected = mock_completion(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"index": 0, "message": message, "finish_reason": reason}]
            })))
            .await
            .unwrap();
            let frames = format!(
                "data: {}\n\ndata: {}\n\n",
                chunk(delta, None),
                chunk(json!({}), Some(reason))
            );
            let response =
                |frames| ResponseTemplate::new(200).set_body_raw(frames, "text/event-stream");
            let actual = mock_completion(response(format!("{frames}data: [DONE]\n\n")))
                .await
                .unwrap();
            assert_eq!(actual["choices"], expected["choices"]);
            ChatResponse::deserialize(actual).unwrap();
            assert!(matches!(mock_completion(response(frames)).await,
                Err(LlmError::TruncatedOutput { reason }) if reason == "missing chat stream terminator"));
        }
    }

    #[tokio::test]
    async fn rejects_unknown_finish_reasons_in_sse_and_json() {
        for reason in ["", "content_filter", "function_call", "error", "unknown"] {
            let frames = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                chunk(json!({"content": "not a final answer"}), Some(reason))
            );
            for response in [
                ResponseTemplate::new(200).set_body_raw(frames, "text/event-stream"),
                ResponseTemplate::new(200).set_body_json(json!({"choices": [{"index": 0,
                    "message": {"role": "assistant", "content": "not a final answer"},
                    "finish_reason": reason}]})),
            ] {
                assert!(matches!(mock_completion(response).await,
                    Err(LlmError::InvalidRequest { message }) if message.ends_with("invalid finish reason")));
            }
        }
    }

    #[tokio::test]
    async fn does_not_follow_redirects_or_retry_rate_limits() {
        let server = MockServer::start().await;
        Mock::given(matchers::path("/target"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(matchers::path("/chat/completions"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", "/target"))
            .expect(1)
            .mount(&server)
            .await;
        let result = complete(&client(server.uri()), request(), |_| {}).await;
        assert!(matches!(result, Err(LlmError::InvalidRequest { .. })));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        let result =
            mock_completion(ResponseTemplate::new(429).insert_header("retry-after", "2")).await;
        assert!(
            matches!(result, Err(LlmError::RateLimited { retry_after_duration: Some(delay), .. })
            if delay == Duration::from_secs(2))
        );
    }

    #[tokio::test]
    async fn http_errors_do_not_expose_partial_prose() {
        let partial = chunk(json!({"content": "private draft"}), None);
        for response in [
            ResponseTemplate::new(503).set_body_json(&partial),
            ResponseTemplate::new(503)
                .set_body_raw(format!("data: {partial}\n\n"), "text/event-stream"),
        ] {
            let error = mock_completion(response).await.unwrap_err();
            assert!(matches!(error, LlmError::ServerError { status: 503, .. }));
            assert!(!error.to_string().contains("private draft"));
        }
    }

    #[tokio::test]
    async fn classifies_quota_errors_across_response_formats() {
        let error = json!({"error": {"code": "insufficient_quota", "message": "no credits"}});
        for response in [
            ResponseTemplate::new(429).set_body_json(&error),
            ResponseTemplate::new(402),
            ResponseTemplate::new(200).set_body_json(&error),
            ResponseTemplate::new(200).set_body_raw(
                format!("data: {error}\n\ndata: [DONE]\n\n"),
                "text/event-stream",
            ),
        ] {
            assert!(matches!(
                mock_completion(response).await,
                Err(LlmError::InsufficientCredits { .. })
            ));
        }
    }

    async fn listen() -> (TcpListener, Client<OpenAIConfig>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = client(format!("http://{}", listener.local_addr().unwrap()));
        (listener, client)
    }

    async fn accept_request(listener: TcpListener) -> BufReader<TcpStream> {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut content_length = None;
        loop {
            let mut line = String::new();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = Some(length.trim().parse().unwrap());
            }
        }
        socket
            .read_exact(&mut vec![0; content_length.unwrap()])
            .await
            .unwrap();
        socket
    }

    #[tokio::test]
    async fn limits_chunked_bodies_for_sse_json_and_http_errors() {
        for (status, mime, line) in [
            ("200 OK", "text/event-stream", ": padding ignored by SSE\n"),
            ("200 OK", "application/json", " "),
            ("429 Too Many Requests", "application/json", " "),
        ] {
            let (listener, client) = listen().await;
            let send = async {
                let mut socket = accept_request(listener).await;
                socket.write_all(format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nTransfer-Encoding: chunked\r\n\r\n"
                ).as_bytes()).await.unwrap();
                let padding = line.repeat(8192 / line.len());
                let frame = format!("{:x}\r\n{padding}\r\n", padding.len());
                for _ in 0..=(MAX_RESPONSE_BYTES / padding.len()) {
                    if socket.write_all(frame.as_bytes()).await.is_err() {
                        return;
                    }
                }
                let _ = socket.write_all(b"0\r\n\r\n").await;
            };
            let (result, ()) = timeout(TEST_TIMEOUT, async {
                tokio::join!(complete(&client, request(), |_| {}), send)
            })
            .await
            .unwrap();
            assert!(
                matches!(result, Err(LlmError::InvalidRequest { message })
                if message.ends_with("response exceeds 8 MiB")),
                "{status} {mime}"
            );
        }
    }

    #[tokio::test]
    async fn preserves_network_errors_while_reading_any_response_body() {
        for (status, mime) in [
            ("200 OK", "text/event-stream"),
            ("200 OK", "application/json"),
            ("429 Too Many Requests", "application/json"),
        ] {
            let (listener, client) = listen().await;
            let send = async {
                let mut socket = accept_request(listener).await;
                socket.write_all(format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: 200\r\n\r\n "
                ).as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            };
            let (result, ()) = timeout(TEST_TIMEOUT, async {
                tokio::join!(complete(&client, request(), |_| {}), send)
            })
            .await
            .unwrap();
            assert!(
                matches!(result, Err(LlmError::NetworkError { .. })),
                "{status} {mime}"
            );
        }
    }

    #[tokio::test]
    async fn done_returns_usage_without_waiting_for_http_eof() {
        let (listener, client) = listen().await;
        let send = async {
            let mut socket = accept_request(listener).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n\xef\r\n").await.unwrap();
            let frames = format!(
                "data: {}\n\ndata: {{\"choices\":[],\"usage\":{{\"completion_tokens\":4}}}}\n\ndata: [DONE]\n\n",
                chunk(json!({"content": "done"}), Some("stop")),
            );
            socket
                .write_all(format!("{:x}\r\n", frames.len() + 2).as_bytes())
                .await
                .unwrap();
            socket.write_all(b"\xbb\xbf").await.unwrap();
            socket.write_all(frames.as_bytes()).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
            socket // Keep the HTTP body open; only [DONE] terminates completion.
        };
        let (result, _socket) = timeout(TEST_TIMEOUT, async {
            tokio::join!(complete(&client, request(), |_| {}), send)
        })
        .await
        .unwrap();
        let value = result.unwrap();
        assert_eq!(value["choices"][0]["message"]["content"], "done");
        assert_eq!(value["usage"]["completion_tokens"], 4);
    }

    #[tokio::test]
    async fn malformed_events_do_not_commit_or_expose_partial_prose() {
        for bad in [
            "{",
            r#"{"error":{},"choices":[{"delta":{"content":"private draft"}}]}"#,
        ] {
            let frames = format!(
                "data: {}\n\ndata: {bad}\n\ndata: [DONE]\n\n",
                chunk(json!({"content":"private draft"}), Some("stop"))
            );
            let result = mock_completion(
                ResponseTemplate::new(200).set_body_raw(frames, "text/event-stream"),
            )
            .await;
            assert!(
                matches!(result, Err(LlmError::InvalidRequest { message }) if !message.contains("private draft"))
            );
        }
    }

    #[tokio::test]
    async fn sends_one_streaming_request() {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .and(matchers::body_json(json!({"model": "test", "messages": [],
                "stream": true, "stream_options": {"include_usage": true}, "usage": {"include": true}})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n",
                "data: [DONE]\n\n",
            ), "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(server.uri());
        let mut previews = Vec::new();
        let result = complete(&client, request(), |prose| previews.push(prose.to_owned())).await;
        assert_eq!(previews, ["partial"]);
        assert!(matches!(result, Err(LlmError::TruncatedOutput { .. })));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
