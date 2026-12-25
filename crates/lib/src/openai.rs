//! OpenAI-compatible backend for chaz.
//!
//! Uses `async-openai`'s **bring-your-own-type** (byot) API: we pass our
//! own request/response structs to `client.chat().create_byot()` so provider
//! extensions like DeepSeek's `reasoning_content` round-trip without the
//! crate's strict types dropping unknown fields.

use async_openai::{Client, config::OpenAIConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    backends::{ChatCallOptions, ChatContext, LLMBackend, SendPolicy},
    cache::{CacheAnchor, CacheControl, CacheOptions},
    config::{Backend, ChatTokenLimit, ReasoningControl, ReasoningEffort},
    error::LlmError,
    runtime::{LLMResponse, ResponseMetadata, RuntimeMessage, TokenUsage, ToolCallRequest},
    security::SecretStore,
    tool::ToolDefinition,
};

/// Handle connections to an OpenAI compatible backend
pub struct OpenAI {
    /// Stores the backend config (api_key cleared — use secret store)
    backend: Backend,
    /// Secret store for host-boundary key injection
    secrets: SecretStore,
}

// ================================================================
// BYOT wire types
// ================================================================
//
// The openai chat completions shape, written directly so we control every
// field on both the request and response side. `#[serde(flatten)] extra`
// on messages catches unknown provider-specific fields and preserves them
// across round-trips — critical for providers like DeepSeek where the
// `reasoning_content` field must be echoed back verbatim on subsequent
// requests or the API 400s.

#[derive(Debug, Clone, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ChatTool>>,
    /// Model-configured default. This must be omitted rather than serialized
    /// as null when the provider should retain its own reasoning behavior.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<EffortObject>,
    /// OpenAI Chat's top-level spelling, sent only for `format: openai`.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<ReasoningEffort>,
    /// Opt into OpenRouter's extended usage accounting (`cost`, cache details,
    /// reasoning tokens). Unknown to vanilla OpenAI/DeepSeek but ignored
    /// silently per the spec, so we always set it.
    usage: UsageOpts,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

impl ChatRequest<'_> {
    fn set_output_limit(&mut self, dialect: ChatTokenLimit, max_output_tokens: Option<u32>) {
        // Send only the configured dialect: some compatible servers ignore the
        // modern field, while OpenAI reasoning models reject the legacy one.
        match dialect {
            ChatTokenLimit::MaxCompletionTokens => self.max_completion_tokens = max_output_tokens,
            ChatTokenLimit::MaxTokens => self.max_tokens = max_output_tokens,
        }
    }
}

/// `reasoning: {"effort": …}` (OpenRouter's Chat object).
#[derive(Debug, Clone, Copy, Serialize)]
struct EffortObject {
    effort: ReasoningEffort,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct UsageOpts {
    include: bool,
}

/// One content part in the structured (array) message form. We only ever
/// emit `text` parts; the optional `cache_control` is what carries a cache
/// breakpoint on the OpenRouter/Anthropic path.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContentPart {
    #[serde(rename = "type")]
    kind: String,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// A message's content. Serializes as a bare JSON string by default; only the
/// specific message that carries a cache breakpoint is promoted to the parts
/// array form. Keeping everything else a bare string preserves prefix
/// stability (the cached bytes must be byte-identical request to request) and
/// avoids providers mirroring a content-block structure back at us.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl MessageContent {
    /// Flatten back to plain text. Responses always come back as `Text`;
    /// `Parts` is only ever something we constructed, so concatenating its
    /// text parts is a lossless inverse there.
    fn into_text(self) -> String {
        match self {
            MessageContent::Text(s) => s,
            MessageContent::Parts(parts) => parts
                .into_iter()
                .map(|p| p.text)
                .collect::<Vec<_>>()
                .join(""),
        }
    }

    /// Attach a cache breakpoint to this content's last text part,
    /// promoting a bare string to the single-part array form as needed.
    fn set_cache_control(&mut self, cc: CacheControl) {
        match self {
            MessageContent::Text(s) => {
                *self = MessageContent::Parts(vec![ContentPart {
                    kind: "text".to_string(),
                    text: std::mem::take(s),
                    cache_control: Some(cc),
                }]);
            }
            MessageContent::Parts(parts) => {
                if let Some(last_text) = parts.iter_mut().rev().find(|p| p.kind == "text") {
                    last_text.cache_control = Some(cc);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<MessageContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<ChatToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// Catch-all for provider-specific fields on an assistant message:
    /// DeepSeek's `reasoning_content`, Anthropic's `reasoning_details`,
    /// OpenRouter's `reasoning`, and whatever else providers add. Preserving
    /// this across round-trips is essential — DeepSeek thinking mode rejects
    /// the follow-up with 400 if the reasoning field isn't echoed back.
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: ChatToolCallFunction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatToolCallFunction {
    name: String,
    arguments: String,
}

#[derive(Debug, Clone, Serialize)]
struct ChatTool {
    #[serde(rename = "type")]
    kind: &'static str,
    function: ChatToolFunction,
    /// Cache breakpoint, set only on the last tool when caching applies.
    /// Sits at the tool-object top level (sibling of `function`) — the
    /// OpenRouter/Anthropic convention, NOT inside `function`.
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Debug, Clone, Serialize)]
struct ChatToolFunction {
    name: String,
    description: String,
    parameters: Value,
    /// OpenAI strict-mode flag. When `Some(true)`, the model is constrained
    /// to emit arguments matching the schema exactly: every property in
    /// `required`, every nested object closed with `additionalProperties:
    /// false`. Only set on tools that have audited their schema; left
    /// `None` (and thus omitted from the wire) by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
    /// Response id (e.g. OR's `gen-…`). Useful for correlating with the
    /// backend's request logs. Absent on some compatible providers.
    #[serde(default)]
    id: Option<String>,
    /// The model that actually answered. May differ from the requested model
    /// when the backend (OR) falls back or routes elsewhere.
    #[serde(default)]
    model: Option<String>,
    /// Upstream inference provider when reported (OpenRouter-specific).
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    usage: Option<Usage>,
    /// Catch-all for provider extensions we don't normalize but want to
    /// preserve (e.g. OR's `cost_details`, `is_byok`).
    #[serde(flatten, default)]
    extra: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: Option<u32>,
    #[serde(default)]
    completion_tokens: Option<u32>,
    #[serde(default)]
    total_tokens: u32,
    /// Backend-reported cost in USD. Populated when the request opts into
    /// extended usage accounting (OR with `usage.include = true`).
    #[serde(default)]
    cost: Option<f64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
    /// Anthropic-style prompt cache breakdown when the backend surfaces it.
    #[serde(default)]
    cache_read_input_tokens: Option<u32>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u32>,
    /// OpenRouter-only: tokens written into the cache this turn. Its presence
    /// also signals OpenRouter's combined-report quirk where `cached_tokens`
    /// is `(previous_reads + current_writes)` rather than reads alone.
    #[serde(default)]
    cache_write_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u32>,
}

impl Usage {
    /// Project the wire-format Usage onto the normalized `TokenUsage` shape.
    /// Picks the first populated source for each cache/reasoning field so we
    /// transparently handle both OpenAI-style nested details and
    /// Anthropic-style flat fields.
    fn into_token_usage(self) -> TokenUsage {
        let reported_cached = self
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
            .or(self.cache_read_input_tokens);
        let cache_write = self
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cache_write_tokens);
        // OpenRouter quirk: when it reports a nested `cache_write_tokens`,
        // `cached_tokens` is (previous_reads + current_writes), so back the
        // writes out to recover the true cache-read count. Native Anthropic
        // reports reads/creation as already-separate flat fields, which this
        // leaves untouched (no nested cache_write_tokens present there).
        let cached_tokens = match (reported_cached, cache_write) {
            (Some(c), Some(w)) => Some(c.saturating_sub(w)),
            _ => reported_cached,
        };
        let cache_creation_tokens = self.cache_creation_input_tokens.or(cache_write);
        let reasoning_tokens = self
            .completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens);
        TokenUsage {
            prompt_tokens: self.prompt_tokens.unwrap_or(0),
            completion_tokens: self.completion_tokens.unwrap_or(0),
            total_tokens: self.total_tokens,
            cached_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            cost_usd: self.cost,
        }
    }
}

/// Build `ResponseMetadata` from the parsed response. Falls back to the
/// requested model name if the backend didn't echo it.
fn build_metadata(
    response_id: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    usage: Option<Usage>,
    mut extra: Map<String, Value>,
    requested_model: &str,
) -> Option<ResponseMetadata> {
    // If absolutely nothing useful came back, surface None so callers know
    // this call wasn't accounted for.
    if response_id.is_none() && model.is_none() && provider.is_none() && usage.is_none() {
        return None;
    }
    crate::session::usage::mark_usage_fields(
        &mut extra,
        usage.as_ref().is_some_and(|u| u.prompt_tokens.is_some()),
        usage
            .as_ref()
            .is_some_and(|u| u.completion_tokens.is_some()),
    );
    Some(ResponseMetadata {
        model: model.unwrap_or_else(|| requested_model.to_string()),
        provider,
        response_id,
        usage: usage.map(Usage::into_token_usage).unwrap_or_default(),
        turn_attempt_id: None,
        // Per-call occupancy comes from usage. The accumulator sets the
        // finalized turn's last-call context_tokens separately.
        context_tokens: None,
        reasoning_summary: None,
        extra,
    })
}

impl OpenAI {
    pub fn new(backend: &Backend, secrets: &SecretStore) -> Self {
        OpenAI {
            backend: backend.clone(),
            secrets: secrets.clone(),
        }
    }

    fn build_client(&self, send_policy: SendPolicy) -> Result<Client<OpenAIConfig>, LlmError> {
        // Host-boundary injection: resolve API key from SecretStore by reference,
        // falling back to the raw api_key field for backward compatibility.
        let api_key = self.api_key().ok_or_else(|| LlmError::Configuration {
            message: "API key not configured".to_string(),
        })?;
        let api_base = self
            .backend
            .api_base
            .clone()
            .ok_or_else(|| LlmError::Configuration {
                message: "API base URL not configured".to_string(),
            })?;
        let config = OpenAIConfig::new()
            .with_api_base(api_base)
            .with_api_key(api_key);
        let client = Client::with_config(config);
        if send_policy == SendPolicy::SingleAdmission {
            let http = reqwest_openai::Client::builder()
                .redirect(reqwest_openai::redirect::Policy::none())
                .retry(reqwest_openai::retry::never())
                .build()
                .map_err(|e| LlmError::NetworkError {
                    message: format!("client build failed: {e}"),
                })?;
            Ok(client.with_http_client(http))
        } else {
            Ok(client)
        }
    }

    fn raw_model<'m>(&self, model: &'m str) -> &'m str {
        model.trim_start_matches(&format!("{}:", self.backend.get_name()))
    }

    /// The configured reasoning control for `model`, matching either its raw
    /// id or its `backend:model` form. A conflicting format is a configuration
    /// error before any request is sent.
    fn reasoning_control(&self, model: &str) -> Result<Option<ReasoningControl>, LlmError> {
        let control = self
            .backend
            .reasoning_control(self.raw_model(model))
            .map_err(|message| LlmError::Configuration { message })?;
        match control {
            Some(control) => tracing::debug!(
                backend = %self.backend.get_name(),
                model,
                field = control.field(),
                effort = control.effort().as_str(),
                "Chat reasoning control sent"
            ),
            None => tracing::debug!(
                backend = %self.backend.get_name(),
                model,
                "No Chat reasoning control sent"
            ),
        }
        Ok(control)
    }

    /// Attribute a rejected request to the reasoning control it carried, and
    /// keep this backend's credential out of any echoed provider text.
    fn annotate(
        &self,
        control: Option<ReasoningControl>,
        model: &str,
        error: LlmError,
    ) -> LlmError {
        let error = ReasoningControl::annotate(
            control,
            &self.backend.get_name(),
            self.raw_model(model),
            error,
        );
        match self.api_key() {
            Some(key) => error.redact_secret(&key),
            None => error,
        }
    }

    /// Decode a successful Chat body. The SDK hands back raw JSON so that only
    /// provider *error* bodies reach its deserialize-error path, where
    /// [`LlmError::from_openai_error`] keeps a bounded excerpt. An error
    /// envelope returned with HTTP 200 is classified as before; any other
    /// malformed success body (which may echo the conversation) is not quoted.
    fn decode(
        &self,
        control: Option<ReasoningControl>,
        model: &str,
        body: Value,
    ) -> Result<ChatResponse, LlmError> {
        ChatResponse::deserialize(&body).map_err(|e| {
            match crate::error::classify_error_value(&body) {
                Some(error) => self.annotate(control, model, error),
                None => LlmError::InvalidRequest {
                    message: format!("Response deserialize error: {e}"),
                },
            }
        })
    }

    fn api_key(&self) -> Option<String> {
        self.backend
            .api_key_ref
            .as_ref()
            .and_then(|r| self.secrets.get(r))
            .or_else(|| self.backend.api_key.clone())
    }

    fn chat_request<'a>(
        &'a self,
        model: &'a str,
        messages: Vec<ChatMessage>,
        tools: Option<Vec<ChatTool>>,
        reasoning: Option<ReasoningControl>,
    ) -> ChatRequest<'a> {
        let (reasoning, reasoning_effort) = match reasoning {
            Some(ReasoningControl::Object(effort)) => (Some(EffortObject { effort }), None),
            Some(ReasoningControl::TopLevel(effort)) => (None, Some(effort)),
            None => (None, None),
        };
        ChatRequest {
            model,
            messages,
            tools,
            reasoning,
            reasoning_effort,
            usage: UsageOpts { include: true },
            max_completion_tokens: None,
            max_tokens: None,
        }
    }

    /// Pure construction shared with persisted-reload request parity tests.
    fn build_chat_request<'a>(
        &'a self,
        messages: &[RuntimeMessage],
        tools: &[ToolDefinition],
        model: &'a str,
        cache: &CacheOptions,
        reasoning: Option<ReasoningControl>,
    ) -> ChatRequest<'a> {
        let mut openai_messages = convert_runtime_messages(messages);
        let mut openai_tools = convert_tool_definitions(tools);
        apply_cache_options(
            &mut openai_messages,
            &mut openai_tools,
            model,
            &self.backend,
            cache,
        );

        self.chat_request(
            model,
            openai_messages,
            if openai_tools.is_empty() {
                None
            } else {
                Some(openai_tools)
            },
            reasoning,
        )
    }

    /// Execute a single LLM call with tool definitions, returning a structured response.
    ///
    /// This is called by the runtime's ReAct loop. It converts RuntimeMessages
    /// to OpenAI format, includes tool definitions, and parses the response.
    async fn chat_with_tools_impl(
        &self,
        messages: &[RuntimeMessage],
        tools: &[ToolDefinition],
        model: &str,
    ) -> Result<LLMResponse, LlmError> {
        self.chat_with_cache_impl(
            messages,
            tools,
            model,
            &crate::extensions::context::default_cache_options(),
            None,
            ChatCallOptions::default(),
        )
        .await
    }
    pub(crate) async fn chat_with_cache_impl(
        &self,
        messages: &[RuntimeMessage],
        tools: &[ToolDefinition],
        model: &str,
        cache: &CacheOptions,
        max_output_tokens: Option<u32>,
        ChatCallOptions { send_policy, .. }: ChatCallOptions,
    ) -> Result<LLMResponse, LlmError> {
        cache
            .validate(messages)
            .map_err(|e| LlmError::Configuration {
                message: e.to_string(),
            })?;
        let reasoning = self.reasoning_control(model)?;
        let mut client = self.build_client(send_policy)?;
        if max_output_tokens.is_some() || send_policy == SendPolicy::SingleAdmission {
            // The SDK otherwise retries 429/5xx independently of the runtime.
            // Neither bounded auxiliary calls nor admitted history allow SDK backoff.
            client = client.with_backoff(backoff::ExponentialBackoff {
                max_elapsed_time: Some(std::time::Duration::ZERO),
                ..Default::default()
            });
        }

        let mut request = self.build_chat_request(messages, tools, model, cache, reasoning);
        request.set_output_limit(self.backend.chat_token_limit, max_output_tokens);
        let timeout = self.backend.request_timeout();
        let response: Value = tokio::time::timeout(
            timeout,
            client.chat().create_byot::<ChatRequest, Value>(request),
        )
        .await
        .map_err(|_| {
            tracing::warn!(timeout_secs = timeout.as_secs(), "LLM request timed out");
            LlmError::Timeout
        })?
        .map_err(|e| self.annotate(reasoning, model, LlmError::from_openai_error(e)))?;
        let response = self.decode(reasoning, model, response)?;

        let ChatResponse {
            choices,
            id,
            model: response_model,
            provider,
            usage,
            extra: response_extra,
        } = response;

        let metadata = build_metadata(id, response_model, provider, usage, response_extra, model);

        let choice = choices
            .into_iter()
            .next()
            .ok_or_else(|| LlmError::EmptyResponse {
                message: "No choices in response".to_string(),
            })?;

        // A bounded auxiliary call that stopped on its output ceiling holds a
        // partial answer (reasoning counts against the same limit); never
        // hand it back as if it were complete.
        if max_output_tokens.is_some() && choice.finish_reason.as_deref() == Some("length") {
            return Err(LlmError::TruncatedOutput {
                reason: "length".into(),
            });
        }
        let ChatMessage {
            content,
            tool_calls,
            extra,
            ..
        } = choice.message;
        // Responses come back as a bare string; flatten to Option<String>
        // so the rest of the pipeline is unchanged.
        let content = content.map(MessageContent::into_text);

        tracing::debug!(
            "LLM response: content={:?} tool_calls={:?} extra_fields={:?} finish_reason={:?} usage={:?}",
            content
                .as_deref()
                .map(|c| crate::util::truncate_chars(c, 100)),
            tool_calls.as_ref().map(|tc| tc.len()),
            extra.keys().collect::<Vec<_>>(),
            choice.finish_reason,
            metadata.as_ref().map(|m| &m.usage),
        );

        // Check if the LLM wants to call tools
        if let Some(calls) = tool_calls
            && !calls.is_empty()
        {
            let requests = calls
                .into_iter()
                .map(|tc| ToolCallRequest {
                    id: tc.id,
                    name: tc.function.name,
                    arguments: tc.function.arguments,
                })
                .collect();

            return Ok(LLMResponse::ToolCalls {
                content,
                tool_calls: requests,
                provider_extra: extra,
                metadata,
            });
        }

        // Final text response
        Ok(LLMResponse::Text {
            content: content.unwrap_or_default(),
            provider_extra: Map::new(),
            metadata,
        })
    }
}

impl OpenAI {
    /// Models for this backend with the optional pricing carried over from
    /// the YAML config. Separate from the `LLMBackend::list_models` trait
    /// method because the trait keeps a string-only surface that the rest
    /// of the system uses.
    pub fn list_models_with_info(&self) -> Vec<crate::backends::ModelInfo> {
        self.backend
            .models
            .as_ref()
            .map(|models| {
                models
                    .iter()
                    .map(|m| crate::backends::ModelInfo {
                        id: m.name.clone(),
                        price_input: m.price_input,
                        price_output: m.price_output,
                        price_cache_read: m.price_cache_read,
                        price_cache_write: m.price_cache_write,
                        cache_lifetime_seconds: m.cache_lifetime_seconds,
                        input_modalities: Vec::new(),
                        output_modalities: Vec::new(),
                        context_window: m.context_window,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Live-fetch the backend's model catalog via `GET {api_base}/models`.
    /// OpenAI-compatible providers (OpenRouter, vanilla OpenAI, DeepSeek)
    /// expose this endpoint with the shape `{ data: [{ id, pricing? }] }`.
    /// Pricing is optional and read in OpenRouter's $/token format, converted
    /// to $/Mtok to match the YAML-config convention on `ModelInfo`.
    pub async fn fetch_models_from_api(&self) -> Result<Vec<crate::backends::ModelInfo>, LlmError> {
        let api_key = self
            .backend
            .api_key_ref
            .as_ref()
            .and_then(|r| self.secrets.get(r))
            .or_else(|| self.backend.api_key.clone())
            .ok_or_else(|| LlmError::Configuration {
                message: "API key not configured".to_string(),
            })?;
        let api_base = self
            .backend
            .api_base
            .clone()
            .ok_or_else(|| LlmError::Configuration {
                message: "API base URL not configured".to_string(),
            })?;

        let url = format!("{}/models", api_base.trim_end_matches('/'));
        let timeout = self.backend.request_timeout();

        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| LlmError::NetworkError {
                message: format!("client build failed: {e}"),
            })?;

        let resp = client
            .get(&url)
            .bearer_auth(&api_key)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    LlmError::Timeout
                } else {
                    LlmError::NetworkError {
                        message: e.to_string(),
                    }
                }
            })?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::ServerError {
                status: status.as_u16(),
                message: format!("GET {url} returned {status}: {body}"),
            });
        }

        let payload: ModelsResponse = resp.json().await.map_err(|e| LlmError::InvalidRequest {
            message: format!("decode /models response: {e}"),
        })?;

        // OpenRouter quotes prices as $/token (decimal string). ModelInfo
        // carries $/Mtok so the picker can display "$2.50".
        fn parse_per_mtok(s: Option<&str>) -> Option<f64> {
            s.and_then(|s| s.parse::<f64>().ok())
                .map(|per_token| per_token * 1_000_000.0)
        }

        Ok(payload
            .data
            .into_iter()
            .map(|m| {
                let pricing = m.pricing.unwrap_or_default();
                let arch = m.architecture.unwrap_or_default();
                // The routed provider's cap is the operative limit; fall back
                // to the model's headline window when it isn't reported.
                let context_window = m
                    .top_provider
                    .and_then(|tp| tp.context_length)
                    .or(m.context_length);
                crate::backends::ModelInfo {
                    id: m.id,
                    price_input: parse_per_mtok(pricing.prompt.as_deref()),
                    price_output: parse_per_mtok(pricing.completion.as_deref()),
                    price_cache_read: parse_per_mtok(pricing.input_cache_read.as_deref()),
                    price_cache_write: parse_per_mtok(
                        pricing
                            .input_cache_write
                            .as_ref()
                            .and_then(serde_json::Value::as_str),
                    ),
                    cache_lifetime_seconds: None,
                    input_modalities: arch.input_modalities,
                    output_modalities: arch.output_modalities,
                    context_window,
                }
            })
            .collect())
    }
}

#[derive(Debug, Deserialize)]
struct ModelsResponse {
    data: Vec<ModelEntry>,
}

#[derive(Debug, Deserialize)]
struct ModelEntry {
    id: String,
    #[serde(default)]
    pricing: Option<ModelPricing>,
    #[serde(default)]
    architecture: Option<ModelArchitecture>,
    /// OpenRouter's published context window for the model.
    #[serde(default)]
    context_length: Option<u32>,
    /// The provider OpenRouter actually routes to may cap context lower than
    /// the headline `context_length`; prefer this when present.
    #[serde(default)]
    top_provider: Option<TopProvider>,
}

#[derive(Debug, Default, Deserialize)]
struct TopProvider {
    #[serde(default)]
    context_length: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct ModelPricing {
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    completion: Option<String>,
    #[serde(default)]
    input_cache_read: Option<String>,
    // Compatible gateways previously treated this as an unknown field.
    // A nonstandard shape must not invalidate the entire model listing.
    input_cache_write: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct ModelArchitecture {
    #[serde(default)]
    input_modalities: Vec<String>,
    #[serde(default)]
    output_modalities: Vec<String>,
}

impl LLMBackend for OpenAI {
    /// List the models available to this backend
    fn list_models(&self) -> Vec<String> {
        let mut models = Vec::new();
        for model in &self.backend.models.clone().unwrap_or_default() {
            models.push(model.name.clone());
        }
        models
    }

    /// Get the default model for this backend
    fn default_model(&self) -> Option<String> {
        if let Some(models) = &self.backend.models
            && !models.is_empty()
        {
            return Some(models[0].name.clone());
        }
        None
    }

    fn supports_tools(&self) -> bool {
        true
    }

    async fn chat_with_cache(
        &self,
        messages: &[RuntimeMessage],
        tools: &[ToolDefinition],
        model: &str,
        cache: &CacheOptions,
    ) -> Result<LLMResponse, LlmError> {
        self.chat_with_cache_impl(
            messages,
            tools,
            model,
            cache,
            None,
            ChatCallOptions::default(),
        )
        .await
    }
    async fn chat_with_tools(
        &self,
        messages: &[RuntimeMessage],
        tools: &[ToolDefinition],
        model: &str,
    ) -> Result<LLMResponse, LlmError> {
        self.chat_with_tools_impl(messages, tools, model).await
    }

    /// Execute a simple chat request (no tools)
    async fn execute(&self, context: &ChatContext) -> Result<String, LlmError> {
        let client = self.build_client(SendPolicy::Ordinary)?;
        let model_prefix = self.backend.name.clone().unwrap_or("openai".to_string());
        let (model, mut messages) =
            convert_chat_context(context, &model_prefix, &self.default_model());
        apply_anthropic_cache_control(&mut messages, &mut [], &model, &self.backend);

        tracing::debug!(
            model = %model,
            messages = messages.len(),
            "LLM request"
        );

        let reasoning = self.reasoning_control(&model)?;
        let request = self.chat_request(&model, messages, None, reasoning);

        let timeout = self.backend.request_timeout();
        let response: Value = tokio::time::timeout(
            timeout,
            client.chat().create_byot::<ChatRequest, Value>(request),
        )
        .await
        .map_err(|_| {
            tracing::warn!(timeout_secs = timeout.as_secs(), "LLM request timed out");
            LlmError::Timeout
        })?
        .map_err(|e| self.annotate(reasoning, &model, LlmError::from_openai_error(e)))?;
        let response = self.decode(reasoning, &model, response)?;

        Ok(response
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .map(MessageContent::into_text)
            .unwrap_or_else(|| "Error retrieving response".to_string()))
    }
}

/// Convert RuntimeMessages to our BYOT ChatMessages.
fn convert_runtime_messages(messages: &[RuntimeMessage]) -> Vec<ChatMessage> {
    messages
        .iter()
        .map(|msg| match msg {
            RuntimeMessage::System(content) => ChatMessage {
                role: "system".to_string(),
                content: Some(MessageContent::Text(content.clone())),
                tool_calls: None,
                tool_call_id: None,
                extra: Map::new(),
            },
            RuntimeMessage::User(content) => ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Text(content.clone())),
                tool_calls: None,
                tool_call_id: None,
                extra: Map::new(),
            },
            RuntimeMessage::Assistant(content) => ChatMessage {
                role: "assistant".to_string(),
                content: Some(MessageContent::Text(content.clone())),
                tool_calls: None,
                tool_call_id: None,
                extra: Map::new(),
            },
            RuntimeMessage::AssistantWithExtra { content, .. } => ChatMessage {
                role: "assistant".to_string(),
                content: content.clone().map(MessageContent::Text),
                tool_calls: None,
                tool_call_id: None,
                extra: Map::new(),
            },
            RuntimeMessage::AssistantToolCalls {
                content,
                tool_calls,
                provider_extra,
                ..
            } => ChatMessage {
                role: "assistant".to_string(),
                content: content.clone().map(MessageContent::Text),
                tool_calls: Some(
                    tool_calls
                        .iter()
                        .map(|tc| ChatToolCall {
                            id: tc.id.clone(),
                            kind: "function".to_string(),
                            function: ChatToolCallFunction {
                                name: tc.name.clone(),
                                arguments: tc.arguments.clone(),
                            },
                        })
                        .collect(),
                ),
                tool_call_id: None,
                extra: provider_extra
                    .iter()
                    .filter(|(key, _)| {
                        !matches!(
                            key.as_str(),
                            crate::responses::OUTPUT_ITEMS
                                | crate::responses::REPLAY_ORIGIN
                                | crate::responses::ENTRY_PROVENANCE
                        )
                    })
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            },
            RuntimeMessage::ToolResult { call_id, content } => ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text(content.clone())),
                tool_calls: None,
                tool_call_id: Some(call_id.clone()),
                extra: Map::new(),
            },
        })
        .collect()
}

/// Convert ToolDefinitions to our BYOT tool shape.
fn convert_tool_definitions(tools: &[ToolDefinition]) -> Vec<ChatTool> {
    tools
        .iter()
        .map(|td| ChatTool {
            kind: "function",
            function: ChatToolFunction {
                name: td.name.clone(),
                description: td.description.clone(),
                parameters: td.parameters.clone(),
                strict: td.strict.then_some(true),
            },
            cache_control: None,
        })
        .collect()
}

/// Whether inline Anthropic `cache_control` markers should be emitted: only
/// for an `anthropic/…` model on OpenRouter. Every other provider/model on an
/// OpenAI-compatible endpoint caches server-side automatically (and may 400 on
/// unexpected inline markers), so we send nothing and just read usage back.
fn anthropic_cache_control(backend: &Backend, model: &str) -> Option<CacheControl> {
    let is_openrouter = backend
        .api_base
        .as_deref()
        .is_some_and(|b| b.contains("openrouter.ai"))
        || backend
            .name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case("openrouter"));
    if is_openrouter && model.starts_with("anthropic/") {
        Some(CacheControl::ephemeral())
    } else {
        None
    }
}

/// Stamp Anthropic prompt-cache breakpoints onto the assembled request.
///
/// The legacy non-strategy caller explicitly selects the built-in defaults.
/// Runtime requests carry the selected extension's typed cache options.
/// No-op unless [`anthropic_cache_control`] says inline markers apply — every
/// other provider caches server-side and may 400 on unexpected markers. The
/// breakpoint *policy* is shared with the native Anthropic backend; only this
/// inline `content`/tool-object serialization is OpenAI-compatible-specific.
fn apply_anthropic_cache_control(
    messages: &mut [ChatMessage],
    tools: &mut [ChatTool],
    model: &str,
    backend: &Backend,
) {
    apply_cache_options(
        messages,
        tools,
        model,
        backend,
        &crate::extensions::context::default_cache_options(),
    );
}
fn apply_cache_options(
    messages: &mut [ChatMessage],
    tools: &mut [ChatTool],
    model: &str,
    backend: &Backend,
    options: &CacheOptions,
) {
    let Some(_) = anthropic_cache_control(backend, model) else {
        return;
    };
    let cc = options.control();
    let mut remaining = crate::cache::MAX_BREAKPOINTS;
    for region in &options.anchors {
        if remaining == 0 {
            break;
        }
        let placed = match region {
            CacheAnchor::LastTool => {
                if let Some(last_tool) = tools.last_mut() {
                    last_tool.cache_control = Some(cc.clone());
                    true
                } else {
                    false
                }
            }
            CacheAnchor::System => {
                if let Some(content) = messages
                    .iter_mut()
                    .find(|m| m.role == "system")
                    .and_then(|m| m.content.as_mut())
                {
                    content.set_cache_control(cc.clone());
                    true
                } else {
                    false
                }
            }
            CacheAnchor::Message(index) => {
                if let Some(content) = messages.get_mut(*index).and_then(|m| m.content.as_mut()) {
                    content.set_cache_control(cc.clone());
                    true
                } else {
                    false
                }
            }
            CacheAnchor::LatestUser => {
                if let Some(content) = messages
                    .iter_mut()
                    .rev()
                    .find(|m| m.role == "user")
                    .and_then(|m| m.content.as_mut())
                {
                    content.set_cache_control(cc.clone());
                    true
                } else {
                    false
                }
            }
        };
        if placed {
            remaining -= 1;
        }
    }
}

/// Convert a ChatContext (legacy, no-tools path) to (model, messages) for a request.
fn convert_chat_context(
    context: &ChatContext,
    model_prefix: &str,
    default_model: &Option<String>,
) -> (String, Vec<ChatMessage>) {
    let mut messages = Vec::new();
    if let Some(prompt) = &context.system_prompt {
        messages.push(ChatMessage {
            role: "system".to_string(),
            content: Some(MessageContent::Text(prompt.clone())),
            tool_calls: None,
            tool_call_id: None,
            extra: Map::new(),
        });
    }
    for message in &context.messages {
        messages.push(ChatMessage {
            role: message.role.as_str().to_string(),
            content: Some(MessageContent::Text(message.content.clone())),
            tool_calls: None,
            tool_call_id: None,
            extra: Map::new(),
        });
    }
    let mut model = context.model.clone().unwrap_or_default();
    model = model
        .trim_start_matches(&format!("{}:", model_prefix))
        .to_string();
    if model.is_empty() {
        model = default_model.clone().unwrap_or_default();
    }
    (model, messages)
}

#[cfg(all(test, unix))]
pub(crate) async fn pinned_chat_fixture(
    resolved: &crate::inference::Resolved<'_>,
    base: &str,
    messages: &[RuntimeMessage],
    cache: &CacheOptions,
    tools: &[ToolDefinition],
) -> anyhow::Result<Value> {
    let secrets = crate::test_support::empty_secrets().await;
    serialize_pinned_chat_fixture(resolved, base, messages, cache, tools, &secrets)
}

/// Serialize the supported pinned test binding without constructing an HTTP client.
#[cfg(all(unix, any(test, feature = "tui-inference-fixture")))]
pub(crate) fn serialize_pinned_chat_fixture(
    resolved: &crate::inference::Resolved<'_>,
    base: &str,
    messages: &[RuntimeMessage],
    cache: &CacheOptions,
    tools: &[ToolDefinition],
    secrets: &SecretStore,
) -> anyhow::Result<Value> {
    use crate::{
        config::{BackendType, ModelApi},
        inference::Dialect,
    };

    let candidate = resolved.candidate;
    let model = candidate.wire_model.as_str();
    anyhow::ensure!(
        resolved.fallback.is_none(),
        "pinned fixture rejects fallback"
    );
    let first_tool_message = messages.iter().position(|message| {
        matches!(
            message,
            RuntimeMessage::AssistantToolCalls { .. } | RuntimeMessage::ToolResult { .. }
        )
    });
    let tool = match tools {
        [] => None,
        [tool] => {
            anyhow::ensure!(
                candidate.backend_id == "openrouter"
                    && model == "anthropic/o"
                    && candidate.api == ModelApi::ChatCompletions
                    && candidate.reasoning_dialect == Dialect::Object
                    && candidate.tools == Some(true)
                    && tool.strict,
                "invalid tool replay: unsupported binding or non-strict tool"
            );
            if let Some(start) = first_tool_message {
                anyhow::ensure!(
                    matches!(
                        &messages[start..],
                        [RuntimeMessage::AssistantToolCalls { tool_calls, .. }, RuntimeMessage::ToolResult { call_id, .. }]
                            if matches!(tool_calls.as_slice(), [call]
                                if call.name == tool.name && !call_id.is_empty() && &call.id == call_id)
                    ),
                    "invalid tool replay: expected one trailing call and matching result"
                );
            }
            Some(tool)
        }
        _ => anyhow::bail!("invalid tool replay: expected exactly one tool"),
    };
    anyhow::ensure!(
        candidate.api == ModelApi::ChatCompletions,
        "unsupported pinned Chat fixture binding"
    );
    let (token_limit, anchors) = match (candidate.backend_id.as_str(), candidate.reasoning_dialect)
    {
        ("openrouter", Dialect::Object)
            if model
                .strip_prefix("anthropic/")
                .is_some_and(|id| !id.is_empty()) =>
        {
            (ChatTokenLimit::MaxTokens, &[CacheAnchor::LatestUser][..])
        }
        ("openai-chat-fixture", Dialect::TopLevel)
            if matches!(model, "synthetic-chat-o" | "synthetic-chat-t") =>
        {
            (ChatTokenLimit::MaxCompletionTokens, &[][..])
        }
        _ => anyhow::bail!("unsupported pinned Chat fixture binding"),
    };
    match resolved.reasoning {
        None => {}
        Some(ReasoningControl::Object(effort))
            if candidate.reasoning_dialect == Dialect::Object
                && candidate.supported_efforts.contains(&effort) => {}
        Some(ReasoningControl::TopLevel(effort))
            if candidate.reasoning_dialect == Dialect::TopLevel
                && candidate.supported_efforts.contains(&effort) => {}
        Some(_) => anyhow::bail!("unsupported pinned Chat fixture reasoning control"),
    }
    let max_tokens = u32::try_from(resolved.output_reserve)?;
    anyhow::ensure!(
        max_tokens > 0,
        "pinned fixture requires a nonzero output limit"
    );

    cache.validate(messages)?;
    anyhow::ensure!(
        cache.anchors == anchors,
        "wrong cache anchors for pinned Chat fixture binding"
    );
    anyhow::ensure!(
        tool.is_some() || first_tool_message.is_none(),
        "pinned fixture does not support tool messages"
    );
    let mut backend = Backend::new(BackendType::OpenAICompatible);
    backend.name = Some(candidate.backend_id.clone());
    backend.api_base = Some(base.into());
    backend.chat_token_limit = token_limit;
    let adapter = OpenAI::new(&backend, secrets);
    let mut request = adapter.build_chat_request(messages, tools, model, cache, resolved.reasoning);
    request.set_output_limit(backend.chat_token_limit, Some(max_tokens));

    let wire = serde_json::to_value(request)?;
    if let Some(tool) = tool {
        anyhow::ensure!(
            wire["tools"]
                == serde_json::json!([{
                    "type": "function",
                    "function": {
                        "strict": true,
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }
                }]),
            "invalid tool replay: serialized tool does not match the strict definition"
        );
    }
    if !anchors.is_empty() {
        let latest_user = messages
            .iter()
            .rposition(|message| matches!(message, RuntimeMessage::User(_)))
            .ok_or_else(|| anyhow::anyhow!("LatestUser cache anchor has no user message"))?;
        anyhow::ensure!(
            wire["messages"][latest_user]["content"][0]["cache_control"]
                == serde_json::to_value(cache.control())?,
            "pinned fixture did not apply the LatestUser cache control"
        );
    }
    Ok(wire)
}

#[cfg(test)]
pub(crate) async fn serialize_cache_fixture(
    messages: &[RuntimeMessage],
    tools: &[ToolDefinition],
    options: &CacheOptions,
    openrouter: bool,
    model: &str,
) -> Value {
    let mut backend = Backend::new(crate::config::BackendType::OpenAICompatible);
    backend.name = Some(if openrouter { "openrouter" } else { "local" }.into());
    backend.api_base = Some(
        if openrouter {
            "https://openrouter.ai/api/v1"
        } else {
            "http://localhost/v1"
        }
        .into(),
    );
    let secrets = crate::test_support::empty_secrets().await;
    let adapter = OpenAI::new(&backend, &secrets);
    let reasoning = adapter.reasoning_control(model).unwrap();
    serde_json::to_value(adapter.build_chat_request(messages, tools, model, options, reasoning))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ReasoningEffort;

    #[test]
    fn usage_normalizes_openai_style_cached_tokens() {
        let u = Usage {
            prompt_tokens: Some(100),
            completion_tokens: Some(50),
            total_tokens: 150,
            cost: Some(0.0123),
            prompt_tokens_details: Some(PromptTokensDetails {
                cached_tokens: Some(40),
                ..Default::default()
            }),
            completion_tokens_details: Some(CompletionTokensDetails {
                reasoning_tokens: Some(20),
            }),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        };
        let t = u.into_token_usage();
        assert_eq!(t.prompt_tokens, 100);
        assert_eq!(t.cached_tokens, Some(40));
        assert_eq!(t.reasoning_tokens, Some(20));
        assert_eq!(t.cost_usd, Some(0.0123));
        assert_eq!(t.cache_creation_tokens, None);
    }

    #[test]
    fn usage_normalizes_anthropic_style_cache_fields() {
        // Anthropic uses flat cache_read_input_tokens / cache_creation_input_tokens
        // instead of nested prompt_tokens_details.cached_tokens.
        let u = Usage {
            prompt_tokens: Some(200),
            completion_tokens: Some(100),
            total_tokens: 300,
            cost: None,
            prompt_tokens_details: None,
            completion_tokens_details: None,
            cache_read_input_tokens: Some(50),
            cache_creation_input_tokens: Some(10),
        };
        let t = u.into_token_usage();
        assert_eq!(t.cached_tokens, Some(50));
        assert_eq!(t.cache_creation_tokens, Some(10));
        assert_eq!(t.cost_usd, None);
    }

    #[test]
    fn usage_prefers_nested_over_flat_when_both_present() {
        // If a backend somehow returns both shapes, the nested OpenAI-style
        // field wins. Arbitrary but consistent.
        let u = Usage {
            prompt_tokens: Some(0),
            completion_tokens: Some(0),
            total_tokens: 0,
            cost: None,
            prompt_tokens_details: Some(PromptTokensDetails {
                cached_tokens: Some(7),
                ..Default::default()
            }),
            completion_tokens_details: None,
            cache_read_input_tokens: Some(99),
            cache_creation_input_tokens: None,
        };
        assert_eq!(u.into_token_usage().cached_tokens, Some(7));
    }

    #[test]
    fn build_metadata_returns_none_when_response_has_nothing() {
        let m = build_metadata(
            None,
            None,
            None,
            None,
            Map::new(),
            "anthropic/claude-haiku-4-5",
        );
        assert!(m.is_none());
    }

    #[test]
    fn build_metadata_falls_back_to_requested_model() {
        let m = build_metadata(
            Some("gen-abc".into()),
            None, // backend didn't echo model
            None,
            None,
            Map::new(),
            "openai/gpt-5",
        )
        .expect("response_id alone is enough to surface metadata");
        assert_eq!(m.model, "openai/gpt-5");
        assert_eq!(m.response_id.as_deref(), Some("gen-abc"));
    }

    // --- prompt caching ---

    fn openrouter_backend() -> Backend {
        let mut b = Backend::new(crate::config::BackendType::OpenAICompatible);
        b.name = Some("openrouter".to_string());
        b.api_base = Some("https://openrouter.ai/api/v1".to_string());
        b
    }

    fn msg(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: Some(MessageContent::Text(text.to_string())),
            tool_calls: None,
            tool_call_id: None,
            extra: Map::new(),
        }
    }

    fn tool(name: &str) -> ChatTool {
        ChatTool {
            kind: "function",
            function: ChatToolFunction {
                name: name.to_string(),
                description: String::new(),
                parameters: Value::Null,
                strict: None,
            },
            cache_control: None,
        }
    }

    async fn openai_for(reasoning: Option<ReasoningEffort>) -> OpenAI {
        let (_instance, mut user) = eidetica::Instance::create_backend(
            Box::new(eidetica::backend::database::InMemory::new()),
            eidetica::NewAccount::with_password("t", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let mut doc = eidetica::crdt::Doc::new();
        doc.set("name", "test");
        let secrets = SecretStore::new(user.create_database(doc, &key).await.unwrap()).await;
        let mut backend = Backend::new(crate::config::BackendType::OpenAICompatible);
        backend.name = Some("proxy".to_string());
        backend.api_base = Some("http://localhost:18081/v1".into());
        backend.api_key = Some("test-key".into());
        backend.models = Some(vec![crate::config::Model {
            name: "test-model".into(),
            api: None,
            reasoning: reasoning.map(|effort| crate::config::ReasoningConfig {
                effort: Some(effort),
                format: None,
                summary: None,
            }),
            price_input: None,
            price_output: None,
            price_cache_read: None,
            price_cache_write: None,
            cache_lifetime_seconds: None,
            context_window: None,
        }]);
        OpenAI::new(&backend, &secrets)
    }

    #[tokio::test]
    async fn configured_reasoning_is_serialized_in_outbound_request() {
        let backend = openai_for(Some(ReasoningEffort::None)).await;
        let request = backend.chat_request(
            "test-model",
            vec![msg("user", "hello")],
            None,
            backend.reasoning_control("test-model").unwrap(),
        );
        let body = serde_json::to_value(request).unwrap();
        assert_eq!(body["reasoning"], serde_json::json!({"effort": "none"}));
    }

    #[tokio::test]
    async fn nonzero_reasoning_effort_is_serialized_verbatim() {
        let backend = openai_for(Some(ReasoningEffort::High)).await;
        let request = backend.chat_request(
            "test-model",
            vec![msg("user", "hello")],
            None,
            backend.reasoning_control("test-model").unwrap(),
        );
        let body = serde_json::to_value(request).unwrap();
        assert_eq!(body["reasoning"], serde_json::json!({"effort": "high"}));
    }

    #[test]
    fn every_reasoning_effort_matches_openrouter_wire_string() {
        // The gateway only accepts these exact strings; `xhigh` in
        // particular must not become `x_high` under a rename rule change.
        let cases = [
            (ReasoningEffort::None, "none"),
            (ReasoningEffort::Minimal, "minimal"),
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::XHigh, "xhigh"),
            (ReasoningEffort::Max, "max"),
        ];
        for (effort, wire) in cases {
            let v = serde_json::to_value(EffortObject { effort }).unwrap();
            assert_eq!(v, serde_json::json!({"effort": wire}));
            assert_eq!(effort.as_str(), wire);
        }
    }

    #[tokio::test]
    async fn unconfigured_reasoning_is_omitted_from_outbound_request() {
        // Absent config must omit the field rather than null it, so the
        // provider default applies.
        let backend = openai_for(None).await;
        let request = backend.chat_request(
            "test-model",
            vec![msg("user", "hello")],
            None,
            backend.reasoning_control("test-model").unwrap(),
        );
        let body = serde_json::to_value(request).unwrap();
        assert!(
            body.get("reasoning").is_none(),
            "expected no `reasoning` field, got: {body}"
        );
    }

    #[tokio::test]
    async fn configured_reasoning_matches_backend_prefixed_model_id() {
        // Callers may pass `backend:model`; the configured default still applies.
        let backend = openai_for(Some(ReasoningEffort::None)).await;
        let request = backend.chat_request(
            "proxy:test-model",
            vec![msg("user", "hi")],
            None,
            backend.reasoning_control("proxy:test-model").unwrap(),
        );
        let body = serde_json::to_value(request).unwrap();
        assert_eq!(body["reasoning"], serde_json::json!({"effort": "none"}));
    }

    #[tokio::test]
    async fn unknown_model_omits_reasoning_field() {
        let backend = openai_for(Some(ReasoningEffort::None)).await;
        let request = backend.chat_request(
            "other-model",
            vec![msg("user", "hi")],
            None,
            backend.reasoning_control("other-model").unwrap(),
        );
        let body = serde_json::to_value(request).unwrap();
        assert!(
            body.get("reasoning").is_none(),
            "expected no `reasoning` field, got: {body}"
        );
    }

    #[test]
    fn cache_control_gating() {
        let or = openrouter_backend();
        assert!(anthropic_cache_control(&or, "anthropic/claude-sonnet-4.6").is_some());
        // Non-Anthropic model on OpenRouter → no inline markers.
        assert!(anthropic_cache_control(&or, "deepseek/deepseek-v4-flash").is_none());
        assert!(anthropic_cache_control(&or, "inclusionai/ring-2.6-1t:free").is_none());
        // Anthropic-named model on a non-OpenRouter backend → no markers.
        let mut other = Backend::new(crate::config::BackendType::OpenAICompatible);
        other.name = Some("openai".to_string());
        other.api_base = Some("https://api.openai.com/v1".to_string());
        assert!(anthropic_cache_control(&other, "anthropic/claude-sonnet-4.6").is_none());
    }

    #[test]
    fn apply_places_three_breakpoints_for_anthropic_on_openrouter() {
        let mut messages = vec![
            msg("system", "you are helpful"),
            msg("user", "first"),
            msg("assistant", "reply"),
            msg("user", "latest question"),
        ];
        let mut tools = vec![tool("a"), tool("b")];
        apply_anthropic_cache_control(
            &mut messages,
            &mut tools,
            "anthropic/claude-sonnet-4.6",
            &openrouter_backend(),
        );

        // Last tool only, at the tool-object top level (sibling of function).
        assert!(tools[0].cache_control.is_none());
        let t = serde_json::to_value(&tools[1]).unwrap();
        assert_eq!(t["cache_control"]["type"], "ephemeral");
        assert!(t["function"].get("cache_control").is_none());

        // System promoted to a parts array with the marker.
        let sys = serde_json::to_value(&messages[0]).unwrap();
        assert_eq!(sys["content"][0]["type"], "text");
        assert_eq!(sys["content"][0]["cache_control"]["type"], "ephemeral");

        // The *latest* user message is marked; the earlier one stays a
        // bare string.
        assert_eq!(
            serde_json::to_value(&messages[1]).unwrap()["content"],
            Value::String("first".into())
        );
        let last_user = serde_json::to_value(&messages[3]).unwrap();
        assert_eq!(
            last_user["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        // Assistant left untouched (bare string).
        assert_eq!(
            serde_json::to_value(&messages[2]).unwrap()["content"],
            Value::String("reply".into())
        );
    }

    #[test]
    fn apply_is_noop_when_caching_does_not_apply() {
        let mut messages = vec![msg("system", "s"), msg("user", "u")];
        let mut tools = vec![tool("a")];
        apply_anthropic_cache_control(
            &mut messages,
            &mut tools,
            "deepseek/deepseek-v4-flash",
            &openrouter_backend(),
        );
        assert!(tools[0].cache_control.is_none());
        // Content stays a bare string — no structural churn.
        for m in &messages {
            let v = serde_json::to_value(m).unwrap();
            assert!(v["content"].is_string());
        }
    }

    #[test]
    fn text_content_serializes_as_bare_string() {
        let v = serde_json::to_value(msg("user", "hello")).unwrap();
        assert_eq!(v["content"], Value::String("hello".into()));
    }

    #[test]
    fn cached_tokens_back_out_openrouter_cache_write_double_count() {
        // OpenRouter quirk: cached_tokens = previous_reads + current_writes.
        let u = Usage {
            prompt_tokens: Some(1000),
            completion_tokens: Some(10),
            total_tokens: 1010,
            cost: None,
            prompt_tokens_details: Some(PromptTokensDetails {
                cached_tokens: Some(90),
                cache_write_tokens: Some(30),
            }),
            completion_tokens_details: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        };
        let t = u.into_token_usage();
        assert_eq!(t.cached_tokens, Some(60), "writes backed out of reads");
        assert_eq!(
            t.cache_creation_tokens,
            Some(30),
            "nested cache_write surfaced as creation"
        );
    }

    #[test]
    fn anthropic_flat_cache_fields_unaffected_by_double_count_fix() {
        // Native Anthropic reports reads/creation already separate and has no
        // nested cache_write_tokens, so the subtraction must not fire.
        let u = Usage {
            prompt_tokens: Some(300),
            completion_tokens: Some(100),
            total_tokens: 400,
            cost: None,
            prompt_tokens_details: None,
            completion_tokens_details: None,
            cache_read_input_tokens: Some(50),
            cache_creation_input_tokens: Some(10),
        };
        let t = u.into_token_usage();
        assert_eq!(t.cached_tokens, Some(50));
        assert_eq!(t.cache_creation_tokens, Some(10));
    }

    // --- tool definitions: strict-mode opt-in ---

    #[test]
    fn convert_tool_definitions_omits_strict_when_false() {
        let defs = vec![ToolDefinition {
            name: "loose".into(),
            description: "loose tool".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            strict: false,
        }];
        let wire = convert_tool_definitions(&defs);
        let json = serde_json::to_value(&wire[0]).unwrap();
        assert!(
            json["function"].get("strict").is_none(),
            "expected `strict` to be omitted when ToolDefinition.strict=false, got: {json}"
        );
    }

    #[test]
    fn convert_tool_definitions_sets_strict_when_opted_in() {
        let defs = vec![ToolDefinition {
            name: "tight".into(),
            description: "tight tool".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"x": {"type": "string"}},
                "required": ["x"],
                "additionalProperties": false
            }),
            strict: true,
        }];
        let wire = convert_tool_definitions(&defs);
        let json = serde_json::to_value(&wire[0]).unwrap();
        assert_eq!(json["function"]["strict"], serde_json::Value::Bool(true));
    }

    #[test]
    fn matrix_send_name_is_provider_safe_in_definitions_and_history() {
        let defs = vec![ToolDefinition {
            name: "matrix__send".into(),
            description: "Post to an attached Matrix room".into(),
            parameters: serde_json::json!({"type": "object"}),
            strict: false,
        }];
        let wire_name = &convert_tool_definitions(&defs)[0].function.name;
        assert_eq!(wire_name, "matrix__send");
        assert!(
            wire_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );

        let history = convert_runtime_messages(&[RuntimeMessage::AssistantToolCalls {
            exchange_id: None,
            content: None,
            tool_calls: vec![ToolCallRequest {
                id: "call_1".into(),
                name: "matrix__send".into(),
                arguments: r#"{"body":"hello"}"#.into(),
            }],
            provider_extra: Map::new(),
        }]);
        assert_eq!(
            history[0].tool_calls.as_ref().unwrap()[0].function.name,
            "matrix__send"
        );
    }
}

#[cfg(test)]
mod request_reload_tests;

#[cfg(test)]
mod reasoning_tests;

#[cfg(test)]
mod telemetry_tests {
    use super::*;
    #[test]
    fn omitted_usage_fields_differ_from_explicit_zero_without_changing_counts() {
        for (raw, prompt, completion) in [
            ("{}", false, false),
            (r#"{"prompt_tokens":0}"#, true, false),
            (r#"{"prompt_tokens":0,"completion_tokens":0}"#, true, true),
        ] {
            let metadata = build_metadata(
                None,
                Some("wire".into()),
                None,
                Some(serde_json::from_str(raw).unwrap()),
                Map::new(),
                "alias",
            )
            .unwrap();
            assert_eq!(metadata.usage.prompt_tokens, 0);
            assert_eq!(
                metadata.extra["chaz_usage_fields"],
                serde_json::json!({"prompt": prompt, "completion": completion})
            );
        }
        let metadata =
            build_metadata(None, Some("wire".into()), None, None, Map::new(), "alias").unwrap();
        assert_eq!(
            metadata.extra["chaz_usage_fields"],
            serde_json::json!({"prompt": false, "completion": false})
        );
    }
}
