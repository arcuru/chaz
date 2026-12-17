//! Unit tests for the MCP server module.
//!
//! Extracted from `server.rs` to keep the production module readable;
//! still compiled as the `tests` submodule (module path unchanged).

use super::*;
use crate::mcp::test_support::start_initialized;
use crate::tool::ToolError;

// ================================================================
// classify_mcp_error
// ================================================================

#[test]
fn test_classify_http_error_is_network() {
    let err = classify_mcp_error("MCP 'srv' HTTP error: connection refused".to_string());
    assert!(matches!(err, ToolError::Network(_)));
}

#[test]
fn test_classify_http_body_error_is_network() {
    let err = classify_mcp_error("MCP 'srv' HTTP body error: premature eof".to_string());
    assert!(matches!(err, ToolError::Network(_)));
}

#[test]
fn test_classify_closed_stdout_is_network() {
    // Subprocess died — conceptually a network/transport failure for our purposes.
    let err = classify_mcp_error("MCP server 'srv' closed stdout".to_string());
    assert!(matches!(err, ToolError::Network(_)));
}

#[test]
fn test_classify_write_error_is_network() {
    let err = classify_mcp_error("MCP 'srv' write error: Broken pipe".to_string());
    assert!(matches!(err, ToolError::Network(_)));
}

#[test]
fn test_classify_tool_returned_error_is_execution() {
    // Application-level tool failures stay as Execution.
    let err = classify_mcp_error("file not found".to_string());
    assert!(matches!(err, ToolError::Execution(_)));
}

#[test]
fn test_classify_protocol_error_is_execution() {
    // JSON-RPC protocol errors aren't transport-level.
    let err = classify_mcp_error("MCP 'srv' error: Method not found".to_string());
    assert!(matches!(err, ToolError::Execution(_)));
}

// ================================================================
// extract_text_content
// ================================================================

#[test]
fn test_extract_text_single_item() {
    let result = json!({
        "content": [{"type": "text", "text": "hello world"}]
    });
    assert_eq!(extract_text_content(&result), "hello world");
}

#[test]
fn test_extract_text_multiple_items() {
    let result = json!({
        "content": [
            {"type": "text", "text": "line 1"},
            {"type": "text", "text": "line 2"}
        ]
    });
    assert_eq!(extract_text_content(&result), "line 1\nline 2");
}

#[test]
fn test_extract_text_no_content_field() {
    let result = json!({"something": "else"});
    assert_eq!(extract_text_content(&result), "");
}

#[test]
fn test_extract_text_empty_content_array() {
    let result = json!({"content": []});
    assert_eq!(extract_text_content(&result), "");
}

#[test]
fn test_extract_text_content_not_array() {
    let result = json!({"content": "just a string"});
    assert_eq!(extract_text_content(&result), "");
}

#[test]
fn test_extract_text_skips_non_text_types() {
    let result = json!({
        "content": [
            {"type": "image", "data": "base64..."},
            {"type": "text", "text": "the text part"}
        ]
    });
    assert_eq!(extract_text_content(&result), "the text part");
}

#[test]
fn test_extract_text_missing_text_field() {
    // type is "text" but the "text" field is missing
    let result = json!({
        "content": [{"type": "text"}]
    });
    assert_eq!(extract_text_content(&result), "");
}

// ================================================================
// Tool metadata & McpTool::descriptor()
// ================================================================

/// Build an McpServer with fake HTTP transport for metadata testing.
/// The HTTP transport won't be called — we just need the metadata map.
fn make_test_server(name: &str) -> McpServer {
    McpServer {
        name: name.to_string(),
        transport: Transport::new_http("http://unused"),
        closed: AtomicBool::new(false),
        next_id: AtomicU64::new(1),
        default_policy: None,
        tools_changed: AtomicBool::new(false),
        dispatch: Mutex::new(()),
        tool_metadata: RwLock::new(HashMap::new()),
        capabilities: RwLock::new(McpServerCapabilities::default()),
    }
}

#[test]
fn test_mcp_tool_descriptor_from_metadata() {
    let server = make_test_server("srv");
    server.tool_metadata.write().unwrap().insert(
        "my_tool".to_string(),
        McpToolMetadata {
            revision: 0,
            description: "Does things".to_string(),
            input_schema: json!({"type": "object", "properties": {"x": {"type": "string"}}}),
            annotations: None,
        },
    );
    let server = Arc::new(server);
    let tool = McpTool {
        pinned: None,
        server: server.clone(),
        raw_name: "my_tool".to_string(),
        namespaced_name: "srv__my_tool".to_string(),
    };
    let desc = tool.descriptor();
    assert_eq!(desc.name, "srv__my_tool");
    assert_eq!(desc.description, "Does things");
    assert_eq!(
        desc.parameters,
        json!({"type": "object", "properties": {"x": {"type": "string"}}})
    );
}

#[test]
fn test_mcp_tool_descriptor_missing_metadata() {
    // Tool exists in registry but metadata was removed (e.g., server removed the tool)
    let server = Arc::new(make_test_server("srv"));
    let tool = McpTool {
        pinned: None,
        server: server.clone(),
        raw_name: "gone_tool".to_string(),
        namespaced_name: "srv__gone_tool".to_string(),
    };

    let desc = tool.descriptor();
    assert_eq!(desc.name, "srv__gone_tool");
    assert_eq!(desc.description, "");
    assert_eq!(desc.parameters, json!({"type": "object", "properties": {}}));
}

#[test]
fn test_mcp_tool_descriptor_updates_after_metadata_change() {
    let server = make_test_server("srv");
    server.tool_metadata.write().unwrap().insert(
        "evolving".to_string(),
        McpToolMetadata {
            revision: 0,
            description: "v1".to_string(),
            input_schema: json!({"type": "object", "properties": {}}),
            annotations: None,
        },
    );
    let server = Arc::new(server);
    let tool = McpTool {
        pinned: None,
        server: server.clone(),
        raw_name: "evolving".to_string(),
        namespaced_name: "srv__evolving".to_string(),
    };

    assert_eq!(tool.descriptor().description, "v1");

    // Simulate metadata update (as refresh_tools would do)
    server.tool_metadata.write().unwrap().insert(
            "evolving".to_string(),
            McpToolMetadata {
                revision: 0,
                description: "v2 with new params".to_string(),
                input_schema: json!({"type": "object", "properties": {"new_param": {"type": "number"}}}),
                annotations: None,
            },
        );

    let desc = tool.descriptor();
    assert_eq!(desc.description, "v2 with new params");
    assert!(desc.parameters["properties"]["new_param"].is_object());
}

#[test]
fn test_mcp_tool_default_policy_no_override() {
    let server = Arc::new(make_test_server("srv"));
    let tool = McpTool {
        pinned: None,
        server,
        raw_name: "t".to_string(),
        namespaced_name: "srv__t".to_string(),
    };
    let policy = tool.default_policy();
    assert_eq!(policy.risk, RiskLevel::Medium);
    assert_eq!(policy.approval, ApprovalRequirement::UnlessAutoApproved);
    assert_eq!(policy.timeout, Some(60));
}

#[test]
fn test_mcp_tool_default_policy_with_server_override() {
    let mut server = make_test_server("srv");
    server.default_policy = Some(
        ToolPolicy {
            risk: RiskLevel::High,
            approval: ApprovalRequirement::Always,
            timeout: Some(10),
            sensitive_params: vec!["secret".to_string()],
            rate_limit: Some(5),
            grants: Default::default(),
        }
        .into(),
    );
    let server = Arc::new(server);
    let tool = McpTool {
        pinned: None,
        server,
        raw_name: "t".to_string(),
        namespaced_name: "srv__t".to_string(),
    };
    let policy = tool.default_policy();
    assert_eq!(policy.risk, RiskLevel::High);
    assert_eq!(policy.timeout, Some(10));
    assert_eq!(policy.sensitive_params, vec!["secret"]);
    assert_eq!(policy.rate_limit, Some(5));
}

#[test]
fn test_tools_changed_flag_default_false() {
    let server = make_test_server("srv");
    assert!(!server.tools_changed.load(Ordering::Relaxed));
}

// ================================================================
// Tool annotations → default_policy
// ================================================================

/// Helper: insert a tool with annotations and return its wrapper.
fn tool_with_annotations(
    server_name: &str,
    raw_name: &str,
    ann: McpToolAnnotations,
) -> (Arc<McpServer>, McpTool) {
    let server = make_test_server(server_name);
    server.tool_metadata.write().unwrap().insert(
        raw_name.to_string(),
        McpToolMetadata {
            revision: 0,
            description: String::new(),
            input_schema: json!({"type": "object", "properties": {}}),
            annotations: Some(ann),
        },
    );
    let server = Arc::new(server);
    let tool = McpTool {
        pinned: None,
        server: server.clone(),
        raw_name: raw_name.to_string(),
        namespaced_name: format!("{server_name}__{raw_name}"),
    };
    (server, tool)
}

#[test]
fn annotations_from_json_parses_all_four_hints() {
    let v = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false,
    });
    let ann = McpToolAnnotations::from_json(&v).expect("should parse");
    assert_eq!(ann.read_only_hint, Some(true));
    assert_eq!(ann.destructive_hint, Some(false));
    assert_eq!(ann.idempotent_hint, Some(true));
    assert_eq!(ann.open_world_hint, Some(false));
}

#[test]
fn annotations_from_json_treats_missing_fields_as_none() {
    let v = json!({"readOnlyHint": true}); // only one set
    let ann = McpToolAnnotations::from_json(&v).expect("should parse");
    assert_eq!(ann.read_only_hint, Some(true));
    assert_eq!(ann.destructive_hint, None);
    assert_eq!(ann.idempotent_hint, None);
    assert_eq!(ann.open_world_hint, None);
}

#[test]
fn annotations_from_json_returns_none_for_non_object() {
    assert!(McpToolAnnotations::from_json(&json!(null)).is_none());
    assert!(McpToolAnnotations::from_json(&json!("string")).is_none());
    assert!(McpToolAnnotations::from_json(&json!([1, 2, 3])).is_none());
}

#[test]
fn read_only_hint_maps_to_low_never() {
    let (_, tool) = tool_with_annotations(
        "srv",
        "list",
        McpToolAnnotations {
            read_only_hint: Some(true),
            ..Default::default()
        },
    );
    let p = tool.default_policy();
    assert_eq!(p.risk, RiskLevel::Low);
    assert_eq!(p.approval, ApprovalRequirement::Never);
}

#[test]
fn destructive_hint_maps_to_high_always() {
    let (_, tool) = tool_with_annotations(
        "srv",
        "drop_table",
        McpToolAnnotations {
            destructive_hint: Some(true),
            ..Default::default()
        },
    );
    let p = tool.default_policy();
    assert_eq!(p.risk, RiskLevel::High);
    assert_eq!(p.approval, ApprovalRequirement::Always);
}

#[test]
fn destructive_hint_wins_over_read_only_hint_if_both_set() {
    // Misconfigured server claims both — conservative choice is to
    // require approval (treat as destructive).
    let (_, tool) = tool_with_annotations(
        "srv",
        "weird",
        McpToolAnnotations {
            read_only_hint: Some(true),
            destructive_hint: Some(true),
            ..Default::default()
        },
    );
    let p = tool.default_policy();
    assert_eq!(p.risk, RiskLevel::High);
    assert_eq!(p.approval, ApprovalRequirement::Always);
}

#[test]
fn no_useful_hints_falls_back_to_medium() {
    // Annotations present but only carry idempotent/openWorld — neither
    // currently maps to a risk tier; expect chaz's default.
    let (_, tool) = tool_with_annotations(
        "srv",
        "unknown",
        McpToolAnnotations {
            idempotent_hint: Some(true),
            open_world_hint: Some(true),
            ..Default::default()
        },
    );
    let p = tool.default_policy();
    assert_eq!(p.risk, RiskLevel::Medium);
    assert_eq!(p.approval, ApprovalRequirement::UnlessAutoApproved);
}

#[test]
fn server_yaml_policy_overrides_annotations() {
    // destructiveHint would derive High+Always, but the yaml-pinned
    // policy is Low+Never — yaml wins.
    let mut server = make_test_server("srv");
    server.default_policy = Some(
        ToolPolicy {
            risk: RiskLevel::Low,
            approval: ApprovalRequirement::Never,
            timeout: Some(30),
            sensitive_params: Vec::new(),
            rate_limit: None,
            grants: Default::default(),
        }
        .into(),
    );
    server.tool_metadata.write().unwrap().insert(
        "drop_table".to_string(),
        McpToolMetadata {
            revision: 0,
            description: String::new(),
            input_schema: json!({"type": "object", "properties": {}}),
            annotations: Some(McpToolAnnotations {
                destructive_hint: Some(true),
                ..Default::default()
            }),
        },
    );
    let server = Arc::new(server);
    let tool = McpTool {
        pinned: None,
        server,
        raw_name: "drop_table".to_string(),
        namespaced_name: "srv__drop_table".to_string(),
    };
    let p = tool.default_policy();
    assert_eq!(p.risk, RiskLevel::Low);
    assert_eq!(p.approval, ApprovalRequirement::Never);
    assert_eq!(p.timeout, Some(30));
}

// ================================================================
// Output truncation
// ================================================================

#[test]
fn test_max_output_bytes_constant() {
    // Sanity check — should be 100 KB
    assert_eq!(MAX_OUTPUT_BYTES, 100 * 1024);
}

#[test]
fn test_call_tool_is_error_true_with_text() {
    // Simulate the result that call_tool receives when isError is set
    let result = json!({
        "isError": true,
        "content": [{"type": "text", "text": "something broke"}]
    });
    assert_eq!(result.get("isError").and_then(|e| e.as_bool()), Some(true));
    let error_text = extract_text_content(&result);
    assert_eq!(error_text, "something broke");
}

#[test]
fn test_call_tool_is_error_true_empty_text() {
    // isError with no content → fallback message
    let result = json!({"isError": true, "content": []});
    let error_text = extract_text_content(&result);
    assert!(error_text.is_empty());
    // call_tool would return "MCP tool returned an error" for this case
}

#[test]
fn test_call_tool_is_error_false() {
    let result = json!({"isError": false, "content": [{"type": "text", "text": "ok"}]});
    assert_ne!(result.get("isError").and_then(|e| e.as_bool()), Some(true));
}

#[test]
fn test_call_tool_is_error_absent() {
    // No isError field at all — should not be treated as error
    let result = json!({"content": [{"type": "text", "text": "fine"}]});
    assert_eq!(result.get("isError").and_then(|e| e.as_bool()), None);
}

#[test]
fn test_output_truncation_logic() {
    // Simulate what call_tool does for large output
    let large_text = "x".repeat(MAX_OUTPUT_BYTES + 1000);
    assert!(large_text.len() > MAX_OUTPUT_BYTES);
    let truncated = format!(
        "{}\n\n[output truncated at {} bytes]",
        &large_text[..MAX_OUTPUT_BYTES],
        MAX_OUTPUT_BYTES
    );
    assert!(truncated.len() < large_text.len());
    assert!(truncated.contains("[output truncated at"));
    assert_eq!(
        &truncated[..MAX_OUTPUT_BYTES],
        &large_text[..MAX_OUTPUT_BYTES]
    );
}

#[test]
fn test_output_at_exact_limit_not_truncated() {
    let exact_text = "x".repeat(MAX_OUTPUT_BYTES);
    // At exactly the limit, not over — should NOT truncate
    assert!(exact_text.len() <= MAX_OUTPUT_BYTES);
}

// ================================================================
// list_tools parsing
// ================================================================

#[test]
fn test_list_tools_parse_full_tool() {
    // Directly test the parsing logic that list_tools uses
    let response = json!({
        "tools": [{
            "name": "read_file",
            "description": "Read a file",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path"}
                },
                "required": ["path"]
            }
        }]
    });
    let tools_array = response.get("tools").unwrap().as_array().unwrap();
    assert_eq!(tools_array.len(), 1);
    let tool = &tools_array[0];
    assert_eq!(tool["name"].as_str().unwrap(), "read_file");
    assert_eq!(tool["description"].as_str().unwrap(), "Read a file");
    assert!(tool["inputSchema"]["properties"]["path"].is_object());
}

#[test]
fn test_list_tools_missing_description_defaults() {
    let response = json!({
        "tools": [{"name": "bare_tool"}]
    });
    let tool = &response["tools"][0];
    // description defaults to "" when missing
    let description = tool
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or("");
    assert_eq!(description, "");
}

#[test]
fn test_list_tools_missing_input_schema_defaults() {
    let response = json!({
        "tools": [{"name": "bare_tool", "description": "no schema"}]
    });
    let tool = &response["tools"][0];
    let input_schema = tool
        .get("inputSchema")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    assert_eq!(input_schema, json!({"type": "object", "properties": {}}));
}

#[test]
fn test_list_tools_empty_array() {
    let response = json!({"tools": []});
    let tools = response["tools"].as_array().unwrap();
    assert!(tools.is_empty());
}

#[test]
fn test_list_tools_missing_tools_key() {
    let response = json!({"something": "else"});
    assert!(response.get("tools").and_then(|t| t.as_array()).is_none());
}

#[test]
fn test_list_tools_tool_missing_name() {
    let response = json!({
        "tools": [{"description": "no name tool"}]
    });
    let tool = &response["tools"][0];
    assert!(tool.get("name").and_then(|n| n.as_str()).is_none());
}

#[test]
fn test_descriptor_returns_empty_after_metadata_removal() {
    // Simulate: tool existed, metadata removed by refresh
    let server = Arc::new(make_test_server("srv"));
    let tool = McpTool {
        pinned: None,
        server: server.clone(),
        raw_name: "removed".to_string(),
        namespaced_name: "srv__removed".to_string(),
    };

    // Initially no metadata — descriptor returns empty
    let desc = tool.descriptor();
    assert_eq!(desc.description, "");

    // Add metadata, verify it works
    server.tool_metadata.write().unwrap().insert(
        "removed".to_string(),
        McpToolMetadata {
            revision: 0,
            description: "exists".to_string(),
            input_schema: json!({"type": "object"}),
            annotations: None,
        },
    );
    assert_eq!(tool.descriptor().description, "exists");

    // Remove metadata (as refresh_tools now does)
    server.tool_metadata.write().unwrap().remove("removed");
    let desc = tool.descriptor();
    assert_eq!(desc.description, "");
    assert_eq!(desc.parameters, json!({"type": "object", "properties": {}}));
}

#[test]
fn test_next_id_increments() {
    let server = make_test_server("srv");
    let id1 = server.next_id.fetch_add(1, Ordering::Relaxed);
    let id2 = server.next_id.fetch_add(1, Ordering::Relaxed);
    let id3 = server.next_id.fetch_add(1, Ordering::Relaxed);
    assert_eq!(id1, 1); // starts at 1 (set in make_test_server)
    assert_eq!(id2, 2);
    assert_eq!(id3, 3);
}

// ================================================================
// Subprocess integration tests
// ================================================================

#[tokio::test]
async fn mcp_catalog_changes_gate_checked_stdio_dispatch() {
    use crate::mcp::test_support::Fixture;
    use crate::test_support::{fresh_session, tool_context};
    use crate::tool::ToolRegistry;

    let fixture = Fixture::new("catalog");
    let root = fixture.dir.path();
    let server = Arc::new(start_initialized(&fixture.config).await.unwrap());
    let tools = server.discover_and_wrap_tools("fixture").await.unwrap();
    let echo = &tools[0];
    let target = &tools[1];
    let (_instance, session) = fresh_session().await;
    let ctx = tool_context(session, Arc::new(ToolRegistry::new()));
    let ToolInvocationSnapshot {
        tool: old,
        revision,
    } = target.invocation_snapshot().unwrap().unwrap();

    echo.execute(json!({}), &ctx).await.unwrap();
    assert!(server.tools_changed.load(Ordering::Relaxed));
    assert_eq!(old.execute(json!({}), &ctx).await.unwrap(), "ok");
    assert_eq!(
        target.invocation_snapshot().unwrap().unwrap().revision,
        revision
    );

    // Another catalog refresh can finish while the caller still holds its
    // snapshot (e.g. while awaiting approval). A clean flag isn't sufficient.
    std::fs::write(root.join("catalog"), "schema").unwrap();
    server.discover_and_wrap_tools("fixture").await.unwrap();
    assert!(!server.tools_changed.load(Ordering::Relaxed));
    let ToolInvocationSnapshot {
        tool: new,
        revision: new_revision,
    } = target.invocation_snapshot().unwrap().unwrap();
    assert!(new_revision > revision);
    assert_ne!(old.descriptor().parameters, new.descriptor().parameters);
    let error = old.execute(json!({}), &ctx).await.unwrap_err();
    assert!(!error.is_retryable() && error.to_string().contains("definition changed"));
    new.execute(json!({}), &ctx).await.unwrap();

    echo.execute(json!({}), &ctx).await.unwrap();
    for (state, expected) in [
        ("fail", "Could not refresh"),
        ("notify", "changed during refresh"),
        ("removed", "was removed"),
    ] {
        std::fs::write(root.join("catalog"), state).unwrap();
        let error = new.execute(json!({}), &ctx).await.unwrap_err();
        assert!(
            !error.is_retryable() && error.to_string().contains(expected),
            "{error}"
        );
        assert_eq!(
            server.tools_changed.load(Ordering::Relaxed),
            state != "removed"
        );
    }
    assert!(target.invocation_snapshot().is_err());
    assert_eq!(
        std::fs::read_to_string(root.join("calls")).unwrap(),
        "echo\ntarget\ntarget\necho\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("lists"))
            .unwrap()
            .lines()
            .count(),
        6
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn mcp_catalog_pages_publish_together_and_reorder_keeps_revisions() {
    use crate::mcp::test_support::Fixture;
    use crate::test_support::{fresh_session, tool_context};
    use crate::tool::ToolRegistry;

    let fixture = Fixture::new("catalog");
    let root = fixture.dir.path();
    let state = root.join("catalog");
    std::fs::write(&state, "pages").unwrap();
    let server = Arc::new(start_initialized(&fixture.config).await.unwrap());
    let tools = server.discover_and_wrap_tools("fixture").await.unwrap();
    assert_eq!(server.tool_names(), ["echo", "target"]);
    let echo = tools[0].invocation_snapshot().unwrap().unwrap();
    let (_instance, session) = fresh_session().await;
    let ctx = tool_context(session, Arc::new(ToolRegistry::new()));

    // Contaminated or invalid listings do not publish even their first page.
    assert_eq!(echo.tool.execute(json!({}), &ctx).await.unwrap(), "ok");
    for (value, error) in [
        ("invalid-cursor", "invalid tools/list cursor"),
        ("cycle", "repeated tools/list cursor"),
    ] {
        std::fs::write(&state, value).unwrap();
        assert!(
            echo.tool
                .execute(json!({}), &ctx)
                .await
                .unwrap_err()
                .to_string()
                .contains(error)
        );
        assert_eq!(server.tool_names(), ["echo", "target"]);
    }
    std::fs::write(&state, "reordered").unwrap();
    assert_eq!(echo.tool.execute(json!({}), &ctx).await.unwrap(), "ok");
    assert_eq!(
        tools[0].invocation_snapshot().unwrap().unwrap().revision,
        echo.revision
    );
    assert_eq!(
        std::fs::read_to_string(root.join("calls")).unwrap(),
        "echo\necho\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("lists"))
            .unwrap()
            .lines()
            .count(),
        7
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn mcp_catalog_repeated_churn_fails_closed_until_quiet() {
    use crate::mcp::test_support::Fixture;
    use crate::test_support::{fresh_session, tool_context};
    use crate::tool::ToolRegistry;

    let fixture = Fixture::new("catalog");
    let root = fixture.dir.path();
    let state = root.join("catalog");
    std::fs::write(&state, "notify").unwrap();
    let server = Arc::new(start_initialized(&fixture.config).await.unwrap());
    for _ in 0..2 {
        assert!(
            matches!(server.discover_and_wrap_tools("fixture").await, Err(error) if error.contains("changed during refresh"))
        );
        assert_eq!(server.tool_count(), 0);
    }
    std::fs::write(&state, "").unwrap();
    let tools = server.discover_and_wrap_tools("fixture").await.unwrap();
    let (_instance, session) = fresh_session().await;
    let ctx = tool_context(session, Arc::new(ToolRegistry::new()));
    tools[0].execute(json!({}), &ctx).await.unwrap(); // Observes a dirty signal.
    std::fs::write(&state, "notify").unwrap();
    for _ in 0..2 {
        assert!(
            tools[1]
                .execute(json!({}), &ctx)
                .await
                .unwrap_err()
                .to_string()
                .contains("changed during refresh")
        );
    }
    std::fs::write(&state, "empty").unwrap();
    assert!(
        tools[1]
            .execute(json!({}), &ctx)
            .await
            .unwrap_err()
            .to_string()
            .contains("was removed")
    );
    assert_eq!(server.tool_count(), 0);
    std::fs::write(&state, "").unwrap();
    // Direct unpinned execution also rediscovers a missing registered name.
    assert_eq!(tools[1].execute(json!({}), &ctx).await.unwrap(), "ok");
    assert_eq!(
        std::fs::read_to_string(root.join("calls")).unwrap(),
        "echo\ntarget\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("lists"))
            .unwrap()
            .lines()
            .count(),
        7
    );
    server.shutdown().await.unwrap();
}

/// Test that call_tool handles tool errors (isError: true).
/// Uses the lifecycle server which supports all methods.
#[tokio::test]
async fn test_subprocess_tool_error() {
    // Server that returns isError: true for any tools/call
    let script = r#"
import sys, json

while True:
    line = sys.stdin.readline()
    if not line:
        break
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except:
        continue
    mid = msg.get("id")
    method = msg.get("method", "")

    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"serverInfo": {"name": "err-mcp"}, "protocolVersion": "2025-03-26", "capabilities": {}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method.startswith("notifications/"):
        pass
    elif method == "tools/list":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "fail", "description": "Always fails"}]}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"isError": True, "content": [{"type": "text", "text": "tool exploded"}]}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    else:
        resp = {"jsonrpc": "2.0", "id": mid, "result": {}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;

    let config = McpServerConfig {
        name: "test-err".to_string(),
        command: "python3".to_string(),
        args: Some(vec!["-u".to_string(), "-c".to_string(), script.to_string()]),
        env: None,
        url: None,
        default_policy: None,
        startup_timeout_secs: crate::config::default_mcp_startup_timeout_secs(),
    };

    let server = start_initialized(&config)
        .await
        .expect("Failed to start MCP server");
    // Populate metadata so call_tool can find the tool
    server.tool_metadata.write().unwrap().insert(
        "fail".to_string(),
        McpToolMetadata {
            revision: 0,
            description: "Always fails".to_string(),
            input_schema: json!({}),
            annotations: None,
        },
    );
    let err = server.call_tool("fail", json!({})).await.unwrap_err();
    assert_eq!(err, "tool exploded");
}

/// Test process death detection: server exits mid-conversation
#[tokio::test]
async fn test_subprocess_process_death() {
    // This server handles initialize then immediately exits
    let script = r#"
import sys, json

while True:
    line = sys.stdin.readline()
    if not line:
        break
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method", "")

    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"serverInfo": {"name": "die-mcp"}, "protocolVersion": "2025-03-26", "capabilities": {}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method.startswith("notifications/"):
        sys.exit(0)  # die after receiving initialized notification
"#;

    let config = McpServerConfig {
        name: "test-die".to_string(),
        command: "python3".to_string(),
        args: Some(vec!["-c".to_string(), script.to_string()]),
        env: None,
        url: None,
        default_policy: None,
        startup_timeout_secs: crate::config::default_mcp_startup_timeout_secs(),
    };

    let server = start_initialized(&config).await.unwrap();
    // Next request should fail with a process-death error
    let err = server
        .send_request("tools/list", json!({}))
        .await
        .unwrap_err();
    assert!(
        server.transport.is_process_dead_error(&err),
        "Expected process death error, got: {err}"
    );
}

// ================================================================
// Streamable HTTP transport — protocol version header + session
// recovery. Wiremock acts as a fake MCP server so we can assert
// exact wire-level behavior without depending on a real remote.
// ================================================================

/// JSON for a successful `InitializeResult` body, echoing the
/// protocol version the caller wants the fake server to claim.
fn fake_initialize_result(protocol_version: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "protocolVersion": protocol_version,
            "serverInfo": {"name": "wiremock-mcp", "version": "0.0"},
            "capabilities": {}
        }
    })
}

/// Build an `McpServerConfig` pointing at the given HTTP URL.
fn http_config(url: &str) -> McpServerConfig {
    McpServerConfig {
        name: "test".into(),
        command: String::new(),
        args: None,
        env: None,
        url: Some(url.to_string()),
        default_policy: None,
        startup_timeout_secs: crate::config::default_mcp_startup_timeout_secs(),
    }
}

#[tokio::test]
async fn http_post_init_carries_mcp_protocol_version_header() {
    use wiremock::matchers::{body_partial_json, header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;

    // initialize POST: no version header expected yet (we don't
    // know the negotiated version at this point in the dance).
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fake_initialize_result("2025-11-25")),
        )
        .expect(1)
        .mount(&mock)
        .await;

    // notifications/initialized POST: MUST carry the negotiated
    // version. This is the first request after initialize that
    // should include the header.
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .and(header("MCP-Protocol-Version", "2025-11-25"))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&mock)
        .await;

    // Any other POST without the header is a failure — fail loudly
    // by responding with a sentinel 500 so the assertion is clear.
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(500))
        .mount(&mock)
        .await;

    let _server = start_initialized(&http_config(&mock.uri())).await.unwrap();
    // wiremock's Drop verifies each Mock's `.expect(1)`.

    // Also confirm chaz actually sent some `MCP-Protocol-Version`
    // header on the initialized notification — orthogonal check
    // against a hypothetical regression that sets the header to
    // an empty string.
    let received = mock.received_requests().await.unwrap();
    let init_ack = received
        .iter()
        .find(|r| String::from_utf8_lossy(&r.body).contains("notifications/initialized"))
        .expect("should have seen the initialized notification");
    assert!(
        init_ack.headers.contains_key("mcp-protocol-version"),
        "initialized notification missing protocol-version header"
    );
}

#[tokio::test]
async fn mcp_catalog_http_404_revalidates_before_retry() {
    for changed in [false, true] {
        checked_http_404(changed).await;
    }
}

async fn checked_http_404(changed: bool) {
    use crate::test_support::{fresh_session, tool_context};
    use crate::tool::ToolRegistry;
    use std::sync::atomic::{AtomicUsize, Ordering as AOrd};
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let mock = MockServer::start().await;

    // Two initialize calls expected: one at start, one after the
    // 404-triggered re-init.
    let initializes = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(move |req: &Request| {
            let generation = initializes.fetch_add(1, AOrd::SeqCst);
            let mut response = fake_initialize_result("2025-11-25");
            response["id"] = req.body_json::<Value>().unwrap()["id"].clone();
            ResponseTemplate::new(200)
                .insert_header("Mcp-Session-Id", format!("session-{generation}"))
                .set_body_json(response)
        })
        .expect(2)
        .mount(&mock)
        .await;

    // Two notifications/initialized expected (one per initialize).
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .expect(2)
        .mount(&mock)
        .await;

    let lists = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/list"})))
        .respond_with(move |req: &Request| {
            let after_restart = lists.fetch_add(1, AOrd::SeqCst) > 0;
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": req.body_json::<Value>().unwrap()["id"],
                "result": {"tools": [{"name": "echo", "description": if changed && after_restart { "new" } else { "old" }}]}
            }))
        })
        .expect(2)
        .mount(&mock)
        .await;

    // First tools/call → 404 (carries a session ID). A second call
    // is permitted only if discovery on the new session agrees.
    let calls = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(move |req: &Request| {
            let n = calls.fetch_add(1, AOrd::SeqCst);
            if n == 0 {
                // Spec: server returns 404 on a request whose
                // session has been terminated. No body required.
                ResponseTemplate::new(404)
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": req.body_json::<Value>().unwrap()["id"],
                    "result": {
                        "content": [{"type": "text", "text": "ok"}],
                        "isError": false
                    }
                }))
            }
        })
        .expect(if changed { 1 } else { 2 })
        .mount(&mock)
        .await;

    let server = Arc::new(start_initialized(&http_config(&mock.uri())).await.unwrap());
    let tool = server
        .discover_and_wrap_tools("fixture")
        .await
        .unwrap()
        .remove(0);

    let (_instance, session) = fresh_session().await;
    let ctx = tool_context(session, Arc::new(ToolRegistry::new()));
    let out = tool.execute(json!({}), &ctx).await;
    if changed {
        let error = out.unwrap_err();
        assert!(!error.is_retryable() && error.to_string().contains("definition changed"));
    } else {
        assert_eq!(out.unwrap(), "ok");
    }
    // wiremock Drop verifies the `.expect(N)` counts.
}

#[tokio::test]
async fn http_404_without_session_propagates_as_plain_error() {
    // Regression guard: a 404 from a server that never issued a
    // session ID isn't "session expired" — it's just a 404.
    // Confirm we don't loop or eat the error.
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;

    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fake_initialize_result("2025-11-25")),
        )
        .expect(1)
        .mount(&mock)
        .await;

    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&mock)
        .await;

    // tools/call → 404 (only once expected — no retry path).
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/call"})))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&mock)
        .await;

    let server = start_initialized(&http_config(&mock.uri())).await.unwrap();
    // No session seeding — should NOT recover from this 404.
    let err = server.call_tool("echo", json!({})).await.unwrap_err();
    assert!(
        err.to_string().contains("404"),
        "expected raw 404 error, got: {err}"
    );
}

// Hold a response open across other admissions without depending on delays.
struct HttpPost {
    stream: tokio::net::TcpStream,
    body: Value,
}

async fn expect_post(
    listener: &tokio::net::TcpListener,
    method: &str,
    headers: Option<(&str, &str)>,
) -> HttpPost {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        loop {
            let start = head.len();
            assert_ne!(reader.read_line(&mut head).await.unwrap(), 0);
            if &head[start..] == "\r\n" {
                break;
            }
        }
        assert!(head.starts_with("POST / HTTP/1.1\r\n"));
        let fields: HashMap<_, _> = head
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.trim()))
            .collect();
        assert_eq!(fields.get("mcp-session-id").copied(), headers.map(|h| h.0));
        assert_eq!(
            fields.get("mcp-protocol-version").copied(),
            headers.map(|h| h.1)
        );
        let mut body = vec![0; fields["content-length"].parse().unwrap()];
        reader.read_exact(&mut body).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["method"], method);
        HttpPost {
            stream: reader.into_inner(),
            body,
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing wire POST {method}"))
}

impl HttpPost {
    async fn reply(mut self, status: &str, sid: Option<&str>, body: Option<Value>) {
        use tokio::io::AsyncWriteExt;

        let body = body.map_or_else(String::new, |body| body.to_string());
        let sid = sid.map_or_else(String::new, |sid| format!("Mcp-Session-Id: {sid}\r\n"));
        self.stream.write_all(format!(
            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{sid}\r\n{body}",
            body.len(),
        ).as_bytes()).await.unwrap();
    }

    async fn result(self, sid: Option<&str>, result: Value) {
        let body = json!({"jsonrpc":"2.0", "id":self.body["id"], "result":result});
        self.reply("200 OK", sid, Some(body)).await;
    }
}

async fn handshake(listener: &tokio::net::TcpListener, headers: (&str, &str)) -> HttpPost {
    expect_post(listener, "initialize", None).await.result(Some(headers.0), json!({
        "protocolVersion": headers.1,
        "capabilities": if headers.0 == "partial" { json!({"prompts": {}}) } else { json!({"tools": {}}) },
    })).await;
    expect_post(listener, "notifications/initialized", Some(headers)).await
}

async fn http_wire_server() -> (tokio::net::TcpListener, Arc<McpServer>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = Arc::new(
        McpServer::start(&http_config(&format!(
            "http://{}",
            listener.local_addr().unwrap()
        )))
        .unwrap(),
    );
    let (init, ()) = tokio::join!(server.initialize(), async {
        handshake(&listener, ("original", "2025-03-26"))
            .await
            .reply("202 Accepted", None, None)
            .await;
    });
    init.unwrap();
    (listener, server)
}

async fn expect_no_post(listener: &tokio::net::TcpListener) {
    // All client futures have finished or been cancelled by this point.
    assert!(futures::poll!(Box::pin(listener.accept())).is_pending());
}

#[tokio::test]
async fn mcp_http_renewal_failure_and_cancellation_allow_distinct_recovery() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        for (cancel, shutdown) in [(false, false), (true, false), (true, true)] {
            let (listener, server) = http_wire_server().await;
            let peer = server.clone();
            let failed = tokio::spawn(async move { peer.call_tool("first", json!({})).await });
            let first =
                expect_post(&listener, "tools/call", Some(("original", "2025-03-26"))).await;
            assert_eq!(first.body["params"]["name"], "first");
            first.reply("404 Not Found", None, None).await;
            let ack = handshake(&listener, ("partial", "2025-11-25")).await;
            if cancel {
                if shutdown {
                    server.shutdown().await.unwrap();
                }
                failed.abort();
                assert!(failed.await.unwrap_err().is_cancelled());
                drop(ack);
            } else {
                ack.reply("503 Service Unavailable", None, None).await;
                assert!(
                    failed
                        .await
                        .unwrap()
                        .unwrap_err()
                        .contains("notification HTTP 503")
                );
            }
            assert!(server.capabilities().tools);
            assert!(!server.capabilities().prompts);

            if shutdown {
                assert!(
                    server
                        .call_tool("closed", json!({}))
                        .await
                        .unwrap_err()
                        .contains("closed")
                );
                expect_no_post(&listener).await;
                continue;
            }

            let renewed = ("renewed", "2025-06-18");
            let (out, ()) = tokio::join!(server.call_tool("later", json!({})), async {
                handshake(&listener, renewed)
                    .await
                    .reply("202 Accepted", None, None)
                    .await;
                let later = expect_post(&listener, "tools/call", Some(renewed)).await;
                assert_eq!(later.body["params"]["name"], "later");
                later
                    .result(None, json!({"content":[{"type":"text","text":"ok"}]}))
                    .await;
            });
            assert_eq!(out.unwrap(), "ok");
            server.shutdown().await.unwrap();
            assert!(
                server
                    .call_tool("closed", json!({}))
                    .await
                    .unwrap_err()
                    .contains("closed")
            );
            expect_no_post(&listener).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn mcp_http_overlap_and_late_expiry_preserve_new_generation() {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
    let (listener, server) = http_wire_server().await;
    let peer = server.clone();
    let slow = tokio::spawn(async move { peer.call_tool("slow", json!({})).await });
    let original = ("original", "2025-03-26");
    let blocked = expect_post(&listener, "tools/call", Some(original)).await;
    assert_eq!(blocked.body["params"]["name"], "slow");

    let (out, ()) = tokio::join!(server.list_resources(), async {
        expect_post(&listener, "resources/list", Some(original))
            .await
            .result(Some("ignore-me"), json!({"resources":[]}))
            .await;
    });
    assert!(out.unwrap().is_empty());
    let (out, ()) = tokio::join!(server.list_prompts(), async {
        expect_post(&listener, "prompts/list", Some(original))
            .await
            .result(None, json!({"prompts":[]}))
            .await;
    });
    assert!(out.unwrap().is_empty());

    let renewed = ("renewed", "2025-11-25");
    let (out, ()) = tokio::join!(server.call_tool("fast", json!({})), async {
        let fast = expect_post(&listener, "tools/call", Some(original)).await;
        assert_eq!(fast.body["params"]["name"], "fast");
        fast.reply("404 Not Found", None, None).await;
        handshake(&listener, renewed)
            .await
            .reply("202 Accepted", None, None)
            .await;
        let retry = expect_post(&listener, "tools/call", Some(renewed)).await;
        assert_eq!(retry.body["params"]["name"], "fast");
        retry
            .result(None, json!({"content":[{"type":"text","text":"fast ok"}]}))
            .await;
    });
    assert_eq!(out.unwrap(), "fast ok");

    blocked.reply("404 Not Found", None, None).await;
    let retry = expect_post(&listener, "tools/call", Some(renewed)).await;
    assert_eq!(retry.body["params"]["name"], "slow");
    // A second expiry is recorded but must not replay this invocation again.
    retry.reply("404 Not Found", None, None).await;
    assert!(slow.await.unwrap().unwrap_err().contains("session expired"));
    let latest = ("latest", "2025-11-25");
    let (out, ()) = tokio::join!(server.call_tool("no replay", json!({})), async {
        handshake(&listener, latest)
            .await
            .reply("202 Accepted", None, None)
            .await;
        let call = expect_post(&listener, "tools/call", Some(latest)).await;
        let error = json!({"jsonrpc":"2.0", "id":call.body["id"], "error":{"code":-32603,"message":"session expired (HTTP 404)"}});
        call.reply("200 OK", None, Some(error)).await;
    });
    assert!(out.unwrap_err().contains("session expired"));
    expect_no_post(&listener).await;
    }).await.unwrap();
}

// ================================================================
// Resources + Prompts — wire-level behavior
// ================================================================

/// `InitializeResult` that advertises the given primitives. The
/// presence of each sub-object is what counts; values are ignored.
fn fake_initialize_with_caps(
    protocol_version: &str,
    tools: bool,
    resources: bool,
    prompts: bool,
) -> Value {
    let mut caps = serde_json::Map::new();
    if tools {
        caps.insert("tools".into(), json!({}));
    }
    if resources {
        caps.insert("resources".into(), json!({}));
    }
    if prompts {
        caps.insert("prompts".into(), json!({}));
    }
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "protocolVersion": protocol_version,
            "serverInfo": {"name": "wiremock-mcp", "version": "0.0"},
            "capabilities": caps
        }
    })
}

#[tokio::test]
async fn http_initialize_captures_advertised_capabilities() {
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fake_initialize_with_caps(
                "2025-11-25",
                true,
                true,
                false,
            )),
        )
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&mock)
        .await;

    let server = start_initialized(&http_config(&mock.uri())).await.unwrap();
    let caps = server.capabilities();
    assert!(caps.tools, "server advertised tools");
    assert!(caps.resources, "server advertised resources");
    assert!(!caps.prompts, "server did not advertise prompts");
}

#[tokio::test]
async fn http_resources_list_parses_server_response() {
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fake_initialize_with_caps(
                "2025-11-25",
                false,
                true,
                false,
            )),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&mock)
        .await;

    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "resources/list"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "resources": [
                    {
                        "uri": "file:///etc/hosts",
                        "name": "hosts",
                        "description": "system hosts file",
                        "mimeType": "text/plain"
                    },
                    { "uri": "db://row/42" }
                ]
            }
        })))
        .expect(1)
        .mount(&mock)
        .await;

    let server = start_initialized(&http_config(&mock.uri())).await.unwrap();
    let got = server.list_resources().await.unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].uri, "file:///etc/hosts");
    assert_eq!(got[0].name.as_deref(), Some("hosts"));
    assert_eq!(got[0].mime_type.as_deref(), Some("text/plain"));
    assert_eq!(got[1].uri, "db://row/42");
    assert!(got[1].name.is_none());
}

#[tokio::test]
async fn http_resources_read_concatenates_text_and_describes_blobs() {
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fake_initialize_with_caps(
                "2025-11-25",
                false,
                true,
                false,
            )),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&mock)
        .await;

    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "resources/read"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "contents": [
                    { "uri": "file:///a", "text": "first line" },
                    { "uri": "file:///a", "text": "second line" },
                    { "uri": "file:///a", "blob": "AAECAwQFBgcICQ==", "mimeType": "image/png" }
                ]
            }
        })))
        .expect(1)
        .mount(&mock)
        .await;

    let server = start_initialized(&http_config(&mock.uri())).await.unwrap();
    let out = server.read_resource("file:///a").await.unwrap();
    assert!(out.contains("first line"));
    assert!(out.contains("second line"));
    assert!(
        out.contains("[binary image/png:"),
        "expected blob to be summarized, got: {out}"
    );
}

#[tokio::test]
async fn http_prompts_list_parses_arguments() {
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fake_initialize_with_caps(
                "2025-11-25",
                false,
                false,
                true,
            )),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&mock)
        .await;

    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "prompts/list"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "prompts": [
                    {
                        "name": "summarize",
                        "description": "Summarize a topic",
                        "arguments": [
                            { "name": "topic", "required": true },
                            { "name": "style", "description": "tone" }
                        ]
                    }
                ]
            }
        })))
        .expect(1)
        .mount(&mock)
        .await;

    let server = start_initialized(&http_config(&mock.uri())).await.unwrap();
    let got = server.list_prompts().await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].name, "summarize");
    assert_eq!(got[0].arguments.len(), 2);
    assert!(got[0].arguments[0].required);
    assert!(!got[0].arguments[1].required);
    assert_eq!(got[0].arguments[1].description.as_deref(), Some("tone"));
}

#[tokio::test]
async fn http_prompts_get_renders_messages() {
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fake_initialize_with_caps(
                "2025-11-25",
                false,
                false,
                true,
            )),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&mock)
        .await;

    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "prompts/get"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "messages": [
                    {
                        "role": "system",
                        "content": { "type": "text", "text": "You are a helper." }
                    },
                    {
                        "role": "user",
                        "content": { "type": "text", "text": "Summarize: Rust." }
                    }
                ]
            }
        })))
        .expect(1)
        .mount(&mock)
        .await;

    let server = start_initialized(&http_config(&mock.uri())).await.unwrap();
    let out = server
        .get_prompt("summarize", serde_json::Map::new())
        .await
        .unwrap();
    assert!(out.contains("[system] You are a helper."));
    assert!(out.contains("[user] Summarize: Rust."));
}

#[tokio::test]
async fn http_build_capability_tools_skips_unavailable_primitives() {
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fake_initialize_with_caps(
                "2025-11-25",
                true,
                false,
                false,
            )),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&mock)
        .await;

    let server = Arc::new(start_initialized(&http_config(&mock.uri())).await.unwrap());
    let extras = build_capability_tools(server, "fakefs");
    assert!(
        extras.is_empty(),
        "expected no capability tools when only `tools` is advertised"
    );
}

#[tokio::test]
async fn http_build_capability_tools_adds_resource_and_prompt_wrappers() {
    use wiremock::matchers::{body_partial_json, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fake_initialize_with_caps(
                "2025-11-25",
                true,
                true,
                true,
            )),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"method": "notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .mount(&mock)
        .await;

    let server = Arc::new(start_initialized(&http_config(&mock.uri())).await.unwrap());
    let extras = build_capability_tools(server, "fakefs");
    let names: Vec<String> = extras.iter().map(|t| t.descriptor().name).collect();
    assert!(names.contains(&"fakefs__list_resources".to_string()));
    assert!(names.contains(&"fakefs__read_resource".to_string()));
    assert!(names.contains(&"fakefs__list_prompts".to_string()));
    assert!(names.contains(&"fakefs__get_prompt".to_string()));
}

#[tokio::test]
async fn cancelled_recovery_handshake_keeps_the_new_child_owned_but_terminal() {
    use crate::mcp::test_support::Fixture;
    let f = Fixture::new("restart-hang-init");
    let server = Arc::new(McpServer::start(&f.config).unwrap());
    server.initialize().await.unwrap();
    server.discover_and_wrap_tools("fixture").await.unwrap();
    {
        let call = server.call_tool("echo", json!({}));
        tokio::pin!(call);
        tokio::select! {
            result = &mut call => panic!("call settled before the recovery handshake barrier: {result:?}"),
            _ = f.wait("reinitialize") => {}
        }
    }
    assert_eq!(f.spawns(), 2);
    assert!(server.process_id().await.is_some());
    assert!(
        server
            .call_tool("echo", json!({}))
            .await
            .unwrap_err()
            .contains("closed")
    );
    server.shutdown().await.unwrap();
    assert!(server.process_id().await.is_none());
    assert!(f.has("eof"));
    assert_eq!(f.spawns(), 2);
}

#[test]
fn partial_mcp_policies_preserve_annotations_and_server_controls() {
    let mut server = make_test_server("srv");
    server.default_policy = Some(serde_yaml::from_str("timeout: 13\nsensitive_params: [token]\nrate_limit: 2\ngrants: {network: {endpoints: []}}").unwrap());
    server.tool_metadata.write().unwrap().insert(
        "mutate".into(),
        McpToolMetadata {
            revision: 0,
            description: String::new(),
            input_schema: json!({"type": "object"}),
            annotations: Some(McpToolAnnotations {
                destructive_hint: Some(true),
                ..Default::default()
            }),
        },
    );
    let tool = McpTool {
        pinned: None,
        server: Arc::new(server),
        raw_name: "mutate".into(),
        namespaced_name: "srv__mutate".into(),
    };
    let registry = crate::tool::ToolPolicyRegistry::new(std::collections::HashMap::from([(
        "srv__mutate".into(),
        serde_yaml::from_str("approval: never").unwrap(),
    )]));
    let policy = registry.resolve(&tool);
    assert_eq!(policy.risk, RiskLevel::High);
    assert_eq!(policy.approval, ApprovalRequirement::Never);
    assert_eq!(policy.timeout, Some(13));
    assert_eq!(policy.sensitive_params, vec!["token"]);
    assert_eq!(policy.rate_limit, Some(2));
    assert_eq!(
        policy.grants.network.unwrap().endpoints.entries(),
        Some([].as_slice())
    );
}
