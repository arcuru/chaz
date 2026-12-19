use super::*;
use crate::config::{BackendType, Model, ReasoningConfig};
use crate::test_support::empty_secrets;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

pub(super) fn backend(base: &str) -> Backend {
    let mut backend = Backend::new(BackendType::OpenAICompatible);
    backend.api_base = Some(base.into());
    backend.api_key = Some("test-only-token".into());
    backend.max_retries = Some(0);
    backend.models = Some(vec![Model {
        name: "test-model".into(),
        api: None,
        reasoning: None,
        price_input: None,
        price_output: None,
        price_cache_read: None,
        price_cache_write: None,
        cache_lifetime_seconds: None,
        context_window: None,
    }]);
    backend
}

pub(super) fn output() -> Vec<Value> {
    vec![
        json!({"type":"reasoning", "id":"r1", "encrypted_content":"opaque1",
            "summary":[{"type":"summary_text", "text":"Intermediate thinking"}]}),
        json!({"type":"message", "id":"m1", "role":"assistant", "status":"completed",
            "content":[{"type":"output_text", "text":"Working", "annotations":[]}]}),
        json!({"type":"function_call", "id":"fc1", "call_id":"call1", "name":"echo",
            "arguments":"{\"text\":\"first\",\"optional\":null}"}),
        json!({"type":"reasoning", "id":"r2", "summary":[], "encrypted_content":"opaque2"}),
        json!({"type":"function_call", "id":"fc2", "call_id":"call2", "name":"echo",
            "arguments":"{\"text\":\"second\",\"optional\":\"\"}"}),
    ]
}

pub(super) fn final_output() -> Vec<Value> {
    vec![
        json!({"type":"reasoning", "id":"rf", "encrypted_content":"opaque-final",
            "content":[{"type":"reasoning_text", "text":"Not a summary"}],
            "summary":[{"type":"summary_text", "text":"  First point  "},
                       {"type":"future_part", "text":"Ignored"},
                       {"type":"summary_text", "text":"Second point"}]}),
        json!({"type":"message", "id":"mf", "role":"assistant", "status":"completed",
            "content":[{"type":"output_text", "text":"Done", "annotations":[]}]}),
    ]
}

pub(super) fn response(items: Vec<Value>) -> Value {
    json!({"id":"resp1", "model":"actual-model", "status":"completed", "output":items,
        "usage":{"input_tokens":100, "output_tokens":12, "total_tokens":112,
            "input_tokens_details":{"cached_tokens":60},
            "output_tokens_details":{"reasoning_tokens":8}}})
}

fn parse(value: Value) -> Result<LLMResponse, LlmError> {
    parse_response(serde_json::from_value(value).unwrap(), "test-model", false)
}

#[test]
fn final_reply_requirement_only_admits_explicit_empty_output_text() {
    let parse_contracted =
        |value| parse_response(serde_json::from_value(value).unwrap(), "test-model", true);
    let mut items = final_output();
    items[1]["content"][0]["text"] = json!("");
    let empty = response(items.clone());
    assert!(matches!(
        parse(empty.clone()),
        Err(LlmError::EmptyResponse { .. })
    ));
    assert!(
        matches!(parse_contracted(empty.clone()), Ok(LLMResponse::Text { content, .. }) if content.is_empty())
    );

    items.push(output()[2].clone());
    assert!(
        matches!(parse_contracted(response(items)), Ok(LLMResponse::ToolCalls { content: None, tool_calls, .. }) if tool_calls[0].id == "call1")
    );

    let mut reasoning_only = empty.clone();
    reasoning_only["output"].as_array_mut().unwrap().pop();
    for missing in [response(vec![]), reasoning_only] {
        assert!(matches!(
            parse_contracted(missing),
            Err(LlmError::EmptyResponse { .. })
        ));
    }
    let mut malformed = empty.clone();
    malformed["output"][1]["content"][0]["text"] = Value::Null;
    assert!(matches!(
        parse_contracted(malformed),
        Err(LlmError::InvalidRequest { .. })
    ));
    let mut incomplete = empty.clone();
    incomplete["status"] = json!("incomplete");
    assert!(matches!(
        parse_contracted(incomplete),
        Err(LlmError::TruncatedOutput { .. })
    ));
    let mut failed = empty;
    failed["error"] = json!({"code":"invalid_api_key", "message":"denied"});
    assert!(matches!(
        parse_contracted(failed),
        Err(LlmError::AuthFailed { .. })
    ));
}

#[tokio::test]
async fn ordered_wire_replay_keeps_every_item_and_call_id() {
    let server = MockServer::start().await;
    let secrets = empty_secrets().await;
    let mut config = backend(&format!("{}/v1/", server.uri()));
    config.max_tokens = Some(1234);
    config.models.as_mut().unwrap()[0].reasoning =
        Some(serde_yaml::from_str("effort: xhigh\nsummary: auto").unwrap());
    let client = Responses::new(&config, &secrets);
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer test-only-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response(output())))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response(final_output())))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    let mut messages = vec![
        RuntimeMessage::System("system1".into()),
        RuntimeMessage::System("system2".into()),
        RuntimeMessage::User("question".into()),
        RuntimeMessage::Assistant("legacy answer".into()),
    ];
    let tools = vec![ToolDefinition {
        name: "echo".into(),
        description: "Echo".into(),
        parameters: json!({"type":"object", "properties":{"text":{"type":"string"}}}),
        strict: false,
    }];
    let result = client
        .chat_with_tools(&messages, &tools, "test-model", Some("opaque-key"))
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let request: Value = requests[0].body_json().unwrap();
    assert_eq!(request["instructions"], "system1\n\nsystem2");
    // Legacy history uses the easy-message string form, not a partial output item.
    assert_eq!(
        request["input"][1],
        json!({"type":"message", "role":"assistant", "content":"legacy answer"})
    );
    assert_eq!(request["model"], "test-model");
    assert_eq!(request["prompt_cache_key"], "opaque-key");
    assert_eq!(request["max_output_tokens"], 1234);
    assert_eq!(
        request["reasoning"],
        json!({"effort":"xhigh", "summary":"auto"})
    );
    assert_eq!(
        request["tools"][0],
        json!({"type":"function", "name":"echo", "description":"Echo",
        "parameters": tools[0].parameters, "strict": false})
    );
    assert_eq!(request["store"], false);
    assert_eq!(request["stream"], false);
    assert_eq!(request["include"], json!(["reasoning.encrypted_content"]));
    assert!(request.get("previous_response_id").is_none());
    let LLMResponse::ToolCalls {
        content,
        tool_calls,
        provider_extra,
        metadata,
    } = result
    else {
        panic!("expected calls")
    };
    assert_eq!(content.as_deref(), Some("Working"));
    assert_eq!(
        tool_calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["call1", "call2"]
    );
    assert_eq!(provider_extra[OUTPUT_ITEMS], json!(output()));
    let metadata = metadata.unwrap();
    assert_eq!(metadata.usage.cached_tokens, Some(60));
    assert!(
        metadata.reasoning_summary.is_none(),
        "not a terminal answer"
    );
    messages.push(RuntimeMessage::AssistantToolCalls {
        exchange_id: None,
        content,
        tool_calls,
        provider_extra,
    });
    messages.extend([
        RuntimeMessage::ToolResult {
            call_id: "call1".into(),
            content: "first result".into(),
        },
        RuntimeMessage::ToolResult {
            call_id: "call2".into(),
            content: "second result".into(),
        },
    ]);
    let next = serde_json::to_value(
        client
            .request(&messages, &tools, "test-model", Some("opaque-key"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(&next["input"].as_array().unwrap()[2..7], output());
    assert_eq!(
        next["input"][7],
        json!({"type":"function_call_output", "call_id":"call1", "output":"first result"})
    );
    assert_eq!(
        next["input"][8],
        json!({"type":"function_call_output", "call_id":"call2", "output":"second result"})
    );
    let LLMResponse::Text {
        content,
        provider_extra,
        metadata,
    } = client
        .chat_with_tools(&messages, &[], "test-model", Some("opaque-key"))
        .await
        .unwrap()
    else {
        panic!("expected text")
    };
    let metadata = metadata.unwrap();
    assert_eq!(content, "Done");
    assert_eq!(metadata.extra[OUTPUT_ITEMS], json!(final_output()));
    assert_eq!(
        metadata.reasoning_summary.as_deref(),
        Some("First point\n\nSecond point")
    );
    messages.push(RuntimeMessage::AssistantWithExtra {
        exchange_id: None,
        content: Some(content),
        provider_extra,
    });
    messages.push(RuntimeMessage::User("next question".into()));
    let resumed = client
        .request(&messages, &[], "test-model", Some("opaque-key"))
        .unwrap();
    assert_eq!(&resumed.input[9..11], final_output());
    assert_eq!(resumed.input[11]["role"], "user");
}

#[tokio::test]
async fn summaries_are_requested_by_default_but_never_fabricated_from_other_fields() {
    let server = MockServer::start().await;
    let config = backend(&server.uri());
    let client = Responses::new(&config, &empty_secrets().await);
    let mut body = response(vec![
        json!({"type":"reasoning", "encrypted_content":"opaque"}),
        json!({"type":"reasoning", "summary":[
            {"type":"summary_text", "text":" \n "},
            {"type":"summary_text", "text":null},
            {"type":"reasoning_text", "text":"not designated"}]}),
        json!({"type":"addition", "summary":[{"type":"summary_text", "text":"wrong item"}]}),
        final_output().pop().unwrap(),
    ]);
    body["reasoning_summary"] = json!("arbitrary provider extra");
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(&server)
        .await;
    let LLMResponse::Text {
        content, metadata, ..
    } = client
        .chat_with_tools(&[], &[], "test-model", None)
        .await
        .unwrap()
    else {
        panic!("expected text")
    };
    assert_eq!(content, "Done");
    assert!(metadata.unwrap().reasoning_summary.is_none());
    let requests = server.received_requests().await.unwrap();
    let request: Value = requests[0].body_json().unwrap();
    assert_eq!(request["reasoning"], json!({"summary":"auto"}));
    assert_eq!(request["stream"], false);
}

#[tokio::test]
async fn summary_opt_out_omits_only_summary() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response(final_output())))
        .expect(2)
        .mount(&server)
        .await;
    let mut config = backend(&server.uri());
    let secrets = empty_secrets().await;
    for reasoning in ["effort: low\nsummary: none", "summary: none"] {
        config.models.as_mut().unwrap()[0].reasoning =
            Some(serde_yaml::from_str(reasoning).unwrap());
        Responses::new(&config, &secrets)
            .chat_with_tools(&[], &[], "test-model", None)
            .await
            .unwrap();
    }
    let requests = server.received_requests().await.unwrap();
    let with_effort: Value = requests[0].body_json().unwrap();
    let without_effort: Value = requests[1].body_json().unwrap();
    assert_eq!(with_effort["reasoning"], json!({"effort":"low"}));
    assert!(
        without_effort.get("reasoning").is_none(),
        "{without_effort}"
    );
}

#[test]
fn usage_hit_zero_missing_and_malformed_are_distinct() {
    for (details, expected) in [
        (json!({"cached_tokens":60}), Some(60)),
        (json!({"cached_tokens":0}), Some(0)),
        (json!({}), None),
        (Value::Null, None),
        (json!({"cached_tokens":null}), None),
        (json!({"cached_tokens":"0"}), None),
        (json!({"cached_tokens":-1}), None),
        (json!({"cached_tokens":4294967296u64}), None),
        (json!({"cached_tokens":1.5}), None),
    ] {
        let mut value = response(final_output());
        value["usage"]["input_tokens_details"] = details;
        let LLMResponse::Text {
            metadata: Some(metadata),
            ..
        } = parse(value).unwrap()
        else {
            panic!("metadata missing")
        };
        assert_eq!(metadata.usage.prompt_tokens, 100);
        assert_eq!(metadata.usage.cached_tokens, expected);
        assert_eq!(metadata.usage.reasoning_tokens, Some(8));
    }
    for usage in [
        Value::Null,
        json!("invalid"),
        json!({"input_tokens":"invalid"}),
    ] {
        let mut value = response(final_output());
        value["usage"] = usage;
        let LLMResponse::Text {
            metadata: Some(metadata),
            ..
        } = parse(value).unwrap()
        else {
            panic!("metadata missing")
        };
        assert_eq!(metadata.usage.cached_tokens, None);
    }
}

#[tokio::test]
async fn native_usage_presence_preserves_telemetry_estimates_and_reported_zero() {
    use crate::session::usage::{CallObservation, persist_call, telemetry_at_snapshot};

    for items in [final_output(), output()] {
        for (usage, prompt_reported, completion_reported) in [
            (Value::Null, false, false),
            (json!({}), false, false),
            (json!({"input_tokens": 0, "output_tokens": 0}), true, true),
            (json!({"input_tokens": 0}), true, false),
            (json!({"output_tokens": 0}), false, true),
            (
                json!({"input_tokens": "invalid", "output_tokens": -1}),
                false,
                false,
            ),
            (
                json!({"input_tokens": 4294967296u64, "output_tokens": 1.5}),
                false,
                false,
            ),
        ] {
            let mut value = response(items.clone());
            value["usage"] = usage;
            value["chaz_usage_fields"] = json!({"prompt": true, "completion": true});
            let parsed = parse(value).unwrap();
            let mut call = CallObservation {
                model_sequence: 0,
                timestamp: chrono::Utc::now(),
                requested_model: "test-model".into(),
                request_budget_tokens: None,
                input_tokens: 23,
                output_tokens: None,
                prices: None,
                metadata: None,
                responded: false,
            };
            call.response(&parsed);
            let output_estimate = call.output_tokens.unwrap();
            assert!(output_estimate > 0);
            let (_instance, _user, db) = crate::session::test_helpers::test_session_db().await;
            persist_call(&db, "native-call", None, "test-agent", call)
                .await
                .unwrap();
            let snapshot = db.snapshot().await.unwrap();
            let telemetry = telemetry_at_snapshot(&db, &snapshot, &[]).await.unwrap();
            assert_eq!(telemetry.totals.calls, 1);
            assert_eq!(
                telemetry.totals.coverage.prompt_reported,
                u32::from(prompt_reported)
            );
            assert_eq!(
                telemetry.totals.coverage.completion_reported,
                u32::from(completion_reported)
            );
            assert_eq!(
                telemetry.totals.estimated.prompt_tokens,
                if prompt_reported { 0 } else { 23 }
            );
            assert_eq!(
                telemetry.totals.estimated.completion_tokens,
                if completion_reported {
                    0
                } else {
                    output_estimate
                }
            );
        }
    }
}

#[test]
fn refusals_errors_truncation_and_malformed_calls() {
    let refusal = json!({"type":"message", "role":"assistant", "content":[{"type":"refusal", "refusal":"Cannot help"}]});
    let LLMResponse::Text {
        content,
        provider_extra,
        ..
    } = parse(response(vec![refusal.clone()])).unwrap()
    else {
        panic!("expected refusal")
    };
    assert_eq!(content, "Cannot help");
    assert_eq!(provider_extra[OUTPUT_ITEMS], json!([refusal]));
    let mut opaque = final_output();
    opaque.insert(
        1,
        json!({"type":"provider_extension", "state":{"opaque":"kept"}}),
    );
    let LLMResponse::Text { provider_extra, .. } = parse(response(opaque.clone())).unwrap() else {
        panic!("text response")
    };
    assert_eq!(provider_extra[OUTPUT_ITEMS], json!(opaque));
    assert!(matches!(
        parse(
            json!({"status":"failed", "error":{"code":"rate_limit_exceeded", "message":"slow down"}})
        ),
        Err(LlmError::RateLimited { .. })
    ));
    assert!(matches!(
        parse(json!({"status":"incomplete", "incomplete_details":{"reason":"max_output_tokens"}})),
        Err(LlmError::TruncatedOutput { .. })
    ));
    assert!(parse(json!({"status":"queued"})).is_err());
    assert!(matches!(
        parse(response(vec![])),
        Err(LlmError::EmptyResponse { .. })
    ));
    for field in ["arguments", "call_id", "name"] {
        let mut call = output()[2].clone();
        call.as_object_mut().unwrap().remove(field);
        assert!(parse(response(vec![call])).is_err(), "missing {field}");
    }
}

#[test]
fn argument_shape_exception_is_limited_to_contracted_finish_strings() {
    let parse_contracted =
        |value| parse_response(serde_json::from_value(value).unwrap(), "test-model", true);
    let mut call = output()[2].clone();
    for arguments in ["[1]", "{"] {
        call["arguments"] = arguments.into();
        call["name"] = "echo".into();
        assert!(parse_contracted(response(vec![call.clone()])).is_err());
        call["name"] = "finish".into();
        assert!(parse(response(vec![call.clone()])).is_err());
    }
    for field in ["arguments", "call_id", "name"] {
        let mut call = call.clone();
        call[field] = Value::Null;
        assert!(parse_contracted(response(vec![call])).is_err(), "{field}");
    }
}

#[tokio::test]
async fn http_errors_keep_endpoint_and_do_not_fall_back_to_chat() {
    let server = MockServer::start().await;
    let client = Responses::new(&backend(&server.uri()), &empty_secrets().await);
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0.25")
                .set_body_json(json!({"error":{"message":"provider says wait"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let error = client
        .chat_with_tools(&[], &[], "test-model", None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.status(), Some(429));
    assert!(error.to_string().contains("provider says wait"));
    assert_eq!(
        error.retry_after(),
        Some(std::time::Duration::from_millis(250))
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/responses");
}

#[tokio::test]
async fn scoped_identity_reuses_persisted_roots_and_isolates_callers_sessions_connections() {
    let (_instance, mut user) = crate::test_support::fresh_eidetica().await;
    let key = user.get_default_key().unwrap();
    let database = user
        .create_database(eidetica::crdt::Doc::new(), &key)
        .await
        .unwrap();
    let secrets = SecretStore::new(database.clone()).await;
    let config = backend("http://localhost/v1");
    let first = secrets.session_cache_key("session-root-1", "caller-1", &config);
    assert_eq!(first.len(), 64);
    assert_ne!(
        first,
        secrets.session_cache_key("session-root-1", "caller-2", &config)
    );
    assert_eq!(
        first,
        SecretStore::new(database)
            .await
            .session_cache_key("session-root-1", "caller-1", &config)
    );
    assert_ne!(
        first,
        secrets.session_cache_key("session-root-2", "caller-1", &config)
    );
    assert_ne!(
        first,
        empty_secrets()
            .await
            .session_cache_key("session-root-1", "caller-1", &config)
    );
    let mut other = config.clone();
    other.api_base = Some("http://localhost/other".into());
    assert_ne!(
        first,
        secrets.session_cache_key("session-root-1", "caller-1", &other)
    );
    other = config.clone();
    other.api_key_ref = Some("other-credential".into());
    assert_ne!(
        first,
        secrets.session_cache_key("session-root-1", "caller-1", &other)
    );
    other = config.clone();
    other.api_key = Some("another-test-token".into());
    assert_ne!(
        first,
        secrets.session_cache_key("session-root-1", "caller-1", &other)
    );
    assert!(!first.contains("session-root"));
}

#[tokio::test]
async fn unsupported_reasoning_and_corrupt_replay_fail_before_http() {
    let server = MockServer::start().await;
    let mut config = backend(&server.uri());
    config.models.as_mut().unwrap()[0].reasoning = Some(ReasoningConfig {
        effort: Some(ReasoningEffort::Max),
        format: None,
        summary: None,
    });
    let client = Responses::new(&config, &empty_secrets().await);
    assert!(matches!(
        client.chat_with_tools(&[], &[], "test-model", None).await,
        Err(LlmError::Configuration { .. })
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    config.models.as_mut().unwrap()[0].reasoning = None;
    let client = Responses::new(&config, &empty_secrets().await);
    let messages = [RuntimeMessage::AssistantWithExtra {
        exchange_id: None,
        content: None,
        provider_extra: Map::from_iter([(OUTPUT_ITEMS.into(), json!("corrupt"))]),
    }];
    assert!(client.request(&messages, &[], "test-model", None).is_err());
}

#[tokio::test]
async fn later_system_turns_keep_their_position() {
    let client = Responses::new(&backend("http://localhost/v1"), &empty_secrets().await);
    let messages = [
        RuntimeMessage::System("initial".into()),
        RuntimeMessage::User("question".into()),
        RuntimeMessage::System("later policy".into()),
        RuntimeMessage::Assistant("answer".into()),
    ];
    let request = client.request(&messages, &[], "test-model", None).unwrap();
    assert_eq!(request.instructions, "initial");
    assert_eq!(
        request
            .input
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["user", "system", "assistant"]
    );
    assert_eq!(request.input[1]["content"][0]["text"], "later policy");
}
