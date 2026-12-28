use super::*;
use crate::{
    agent_db::AgentDbConfig,
    config::{ReasoningControl::*, ReasoningEffort as Effort},
};
use serde_json::json;

pub(crate) fn profile(model: &str) -> AgentInference {
    serde_json::from_value(json!({
        "version": 2, "default_alias": "flash",
        "aliases": [
            {"id":"flash", "display_name":"Flash", "default_reasoning":{"effort":"high"}, "candidates":["o","t"]},
            {"id":"small", "display_name":"Small", "default_reasoning":"provider_default", "candidates":["t"]}
        ],
        "candidates": [
            {"id":"o", "backend_id":"router", "wire_model":model, "api":"chat-completions",
             "reasoning_dialect":"object", "supported_efforts":["high"], "context_window":1000000,
             "modalities":["image"], "tools":true},
            {"id":"t", "backend_id":"private", "wire_model":model, "api":"chat-completions",
             "reasoning_dialect":"top_level", "supported_efforts":["none","high"], "context_window":128000}
        ]
    })).unwrap()
}

fn selection<'a>(intent: &'a Intent<'a>) -> Selection<'a> {
    Selection {
        intent,
        worker_or_preset: None,
        request: None,
        needs_tools: false,
        modalities: &[],
        required_input: None,
        requested_output: 4000,
        fallback_context: 8192,
    }
}

fn allow(_: &Candidate, _: Option<crate::config::ReasoningControl>) -> Option<RouteLimits> {
    Some(RouteLimits {
        context: None,
        output: None,
    })
}

pub(crate) fn default_model(cfg: &AgentDbConfig) -> &str {
    &cfg.resolve_inference(&selection(&Intent::default()), allow)
        .unwrap()
        .candidate
        .wire_model
}

fn config() -> AgentDbConfig {
    AgentDbConfig {
        inference: Some(profile("release")),
        max_context_tokens: Some(200000),
        ..Default::default()
    }
}

#[test]
fn selection_rebudgets_and_never_relaxes_a_requirement() {
    let cfg = config();
    let intent = Intent::default();
    let mut call = selection(&intent);
    let first = cfg.resolve_inference(&call, allow).unwrap();
    assert_eq!(first.input_budget(), 196000);
    assert_eq!(first.reasoning, Some(Object(Effort::High)));
    call.request = Some(CallRequest {
        mode: Mode::Require,
        alias: None,
        settings: Preference {
            candidate: Some("t"),
            reasoning: Some(Reasoning::Effort(Effort::None)),
        },
    });
    let second = cfg.resolve_inference(&call, allow).unwrap();
    assert_eq!(second.input_budget(), 124000);
    assert_eq!(second.reasoning, Some(TopLevel(Effort::None)));
    let only_o = |c: &Candidate, control| allow(c, control).filter(|_| c.id == "o");
    assert_eq!(
        cfg.resolve_inference(&call, only_o),
        Err(Refusal::NoEligibleRoute)
    );
    call.required_input = Some(124001);
    assert_eq!(
        cfg.resolve_inference(&call, allow),
        Err(Refusal::NoEligibleRoute)
    );
    call.request.as_mut().unwrap().mode = Mode::Prefer;
    let fallback = cfg.resolve_inference(&call, only_o).unwrap();
    assert_eq!(fallback.fallback, Some(Refusal::NoEligibleRoute));
    assert_eq!(fallback.candidate.id, "o");
    assert_eq!(fallback.reasoning, first.reasoning);
    assert_eq!(
        cfg.resolve_inference(&call, |_, _| None),
        Err(Refusal::NoEligibleRoute)
    );
    call.request = None;
    assert_eq!(cfg.resolve_inference(&call, allow).unwrap(), first);
}

#[test]
fn unknown_window_is_only_a_budget_and_legacy_is_not_a_profile() {
    let mut cfg = AgentDbConfig::default();
    let intent = Intent {
        alias: Some("small"),
        ..Default::default()
    };
    let mut call = selection(&intent);
    call.worker_or_preset = Some("flash");
    assert_eq!(cfg.resolve_inference(&call, allow), Err(Refusal::Legacy));
    let mut raw = serde_json::to_value(profile("release")).unwrap();
    raw["candidates"][1]
        .as_object_mut()
        .unwrap()
        .remove("context_window");
    cfg.inference = Some(serde_json::from_value(raw).unwrap());
    let preview = cfg.resolve_inference(&call, allow).unwrap();
    assert_eq!(preview.alias.id, "small");
    assert_eq!(preview.context_ceiling, 8192);
    assert_eq!(preview.candidate.context_window, None);
    call.required_input = Some(100);
    assert_eq!(
        cfg.resolve_inference(&call, allow),
        Err(Refusal::NoEligibleRoute)
    );
}

#[test]
fn selection_scopes_defaults_to_the_alias_and_checks_each_route() {
    let cfg = config();
    let mut intent = Intent::default();
    intent.by_alias.insert(
        "flash",
        Preference {
            candidate: Some("t"),
            reasoning: Some(Reasoning::ProviderDefault),
        },
    );
    let mut call = selection(&intent);
    let preferred = cfg.resolve_inference(&call, allow).unwrap();
    assert_eq!(preferred.candidate.id, "t");
    assert_eq!(preferred.reasoning, None);
    call.needs_tools = true;
    call.modalities = &["image"];
    assert_eq!(
        cfg.resolve_inference(&call, allow).unwrap().candidate.id,
        "o"
    );
    call.worker_or_preset = Some("small");
    assert_eq!(
        cfg.resolve_inference(&call, allow),
        Err(Refusal::NoEligibleRoute)
    );
    call.request = Some(CallRequest {
        mode: Mode::Require,
        alias: Some("flash"),
        settings: Preference::default(),
    });
    let local = cfg
        .resolve_inference(&call, |_, _| {
            Some(RouteLimits {
                context: Some(16000),
                output: Some(1000),
            })
        })
        .unwrap();
    assert_eq!(local.input_budget(), 15000);
    call.request.as_mut().unwrap().alias = Some("router:release");
    assert_eq!(
        cfg.resolve_inference(&call, allow),
        Err(Refusal::UnknownSelection)
    );
}
