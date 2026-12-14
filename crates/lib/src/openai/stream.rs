//! Assemble Chat Completions SSE into the non-streaming decoder's wire shape.

use super::*;
use async_openai::config::Config;
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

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
    let response = reqwest::Client::new()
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
        .map_err(|e| LlmError::NetworkError {
            message: e.without_url().to_string(),
        })?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        return Err(LlmError::from_http_status(
            status,
            crate::error::provider_excerpt(&body),
        ));
    }
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|s| s.split(';').next())
        .unwrap_or_default();
    if !mime.trim().eq_ignore_ascii_case("text/event-stream") {
        return response
            .json()
            .await
            .map_err(|_| invalid("expected JSON or event stream"));
    }
    let mut done = false;
    let events = response
        .bytes_stream()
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
                Err(_) => Some(Err(LlmError::NetworkError {
                    message: "Interrupted chat stream".into(),
                })),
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
        if let Some(error) = stream_error(&chunk).or_else(|| {
            chunk
                .get("choices")?
                .as_array()?
                .iter()
                .find_map(stream_error)
        }) {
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
                if matches!(reason.as_str(), "" | "error" | "function_call") {
                    return Err(invalid("invalid finish reason"));
                }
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

fn stream_error(chunk: &Value) -> Option<LlmError> {
    chunk.get("error").filter(|value| !value.is_null())?;
    crate::error::classify_error_value(chunk)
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
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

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

    async fn mock_completion(body: ResponseTemplate) -> Result<Value, LlmError> {
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/completions"))
            .respond_with(body)
            .expect(1)
            .mount(&server)
            .await;
        let client = Client::with_config(
            OpenAIConfig::new()
                .with_api_base(server.uri())
                .with_api_key("test"),
        );
        complete(&client, request(), |_| {}).await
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
        let client = Client::with_config(
            OpenAIConfig::new()
                .with_api_base(server.uri())
                .with_api_key("test"),
        );
        let mut previews = Vec::new();
        let result = complete(&client, request(), |prose| previews.push(prose.to_owned())).await;
        assert_eq!(previews, ["partial"]);
        assert!(matches!(result, Err(LlmError::TruncatedOutput { .. })));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
