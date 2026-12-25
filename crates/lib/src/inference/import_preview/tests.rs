use super::*;
use crate::config::{Model, ReasoningControl, ReasoningEffort};
use serde_json::json;

const RUNNER: &str = r#"
state_dir: /var/lib/state-path-sentinel
agent_config_dir: /home/hidden/agent-path-sentinel
backends:
  - type: openaicompatible
    name: first
    models:
      - name: unselected-model-sentinel
        reasoning: { effort: high }
  - type: openaicompatible
    name: chosen
    api: responses
    api_base: https://user:endpoint-password-sentinel@host-sentinel.invalid/endpoint-path-sentinel?token=query-sentinel
    api_key: key-sentinel
    config_dir: /tmp/backend-path-sentinel
    max_tokens: 4096
    models:
      - name: fixture/example:v2
        api: chat-completions
        context_window: 16384
        reasoning: { format: openai, effort: none }
      - name: unselected-same-backend-sentinel
"#;

const AGENT: &str = r#"
model: chosen:fixture/example:v2
max_context_tokens: 8000
system_prompt: prompt-sentinel
system_prompt_files: [/tmp/prompt-path-sentinel]
applied_config_hash: stale-digest-sentinel
"#;

pub(super) fn fixture() -> (Config, AgentDbConfig, ID) {
    let mut runner: Config = serde_yaml::from_str(RUNNER).unwrap();
    // This field cannot be populated by YAML. It can be present in the typed
    // input after startup extraction and is just as private as the raw key.
    runner.backends.as_mut().unwrap()[1].api_key_ref = Some("private-key-ref-sentinel".into());
    let agent = serde_yaml::from_str(AGENT).unwrap();
    (runner, agent, ID::from_bytes(b"synthetic-agent-root"))
}

fn chosen_model(config: &mut Config) -> &mut Model {
    &mut config.backends.as_mut().unwrap()[1]
        .models
        .as_mut()
        .unwrap()[0]
}

pub(super) fn selection(root: &ID) -> Selection<'_> {
    Selection {
        source_peer: "fixture-peer",
        agent_root: root,
        legacy_backend: "chosen",
        wire_model: "fixture/example:v2",
        backend_id: "portable-backend",
        alias_id: "primary",
        alias_label: "Primary Model",
        candidate_id: "primary-route",
    }
}

pub(super) fn review(config: &Config, agent: &AgentDbConfig, selection: &Selection<'_>) -> Mapping {
    let Preview::NeedsReview(mapping) = preview(config, agent, selection, None).unwrap() else {
        panic!("fresh preview did not require review");
    };
    mapping
}

#[test]
fn explicit_none_validates_roundtrips_and_identical_approved_profile_is_a_noop() {
    let (config, agent, root) = fixture();
    let selection = selection(&root);
    let mapping = review(&config, &agent, &selection);
    let alias = mapping
        .profile
        .alias(mapping.profile.default_alias())
        .unwrap();
    assert_eq!(alias.id, "primary");
    assert_eq!(alias.display_name, "Primary Model");
    assert_eq!(alias.candidates, ["primary-route"]);
    assert_eq!(
        alias.default_reasoning,
        Reasoning::Effort(ReasoningEffort::None)
    );
    let candidate = mapping.profile.candidate(&alias.candidates[0]).unwrap();
    assert_eq!(candidate.backend_id, "portable-backend");
    assert_eq!(candidate.wire_model, "fixture/example:v2");
    assert_eq!(candidate.api, ModelApi::ChatCompletions);
    assert_eq!(
        candidate.control(alias.default_reasoning),
        Some(Some(ReasoningControl::TopLevel(ReasoningEffort::None)))
    );
    assert_eq!(candidate.supported_efforts, [ReasoningEffort::None]);
    assert_eq!(candidate.context_window, Some(16384));
    assert_eq!(candidate.max_output, None);
    assert!(!mapping.unknown.contains(&Unknown::ContextWindow));
    assert_eq!(
        mapping.review,
        [ReviewRequirement::ConfirmConfiguredEffortSupport]
    );
    let portable = serde_json::to_value(&mapping).unwrap();
    assert_eq!(portable["version"], 1);
    assert_eq!(portable["profile"]["version"], 2);
    assert_eq!(portable["source_peer"], "fixture-peer");
    assert_eq!(portable["agent_root"], root.to_string());
    assert_eq!(
        portable["requires_local_endpoint_and_secret_confirmation"],
        true
    );

    let before = agent.clone();
    let Preview::Proposed(approved) = preview(&config, &agent, &selection, Some(&mapping)).unwrap()
    else {
        panic!("approval did not produce a proposal");
    };
    assert_eq!(approved, mapping);
    assert_eq!(agent, before);
    // Pure codec check: the only profile bytes an eventual writer would add
    // use the existing AgentDbConfig schema. This creates no DB or binding.
    let mut encoded = serde_json::to_value(&agent).unwrap();
    encoded["inference"] = portable["profile"].clone();
    let reopened: AgentDbConfig = serde_json::from_value(encoded).unwrap();
    assert_eq!(reopened.inference.as_ref(), Some(&approved.profile));
    assert_eq!(reopened.max_context_tokens, Some(8000));
    assert_eq!(
        preview(&config, &reopened, &selection, Some(&approved)),
        Ok(Preview::Unchanged(mapping))
    );
}

#[test]
fn omission_and_implicit_routes_require_explicit_review() {
    let (mut config, mut agent, root) = fixture();
    let selection = selection(&root);
    let model = chosen_model(&mut config);
    model.context_window = None;
    model.reasoning.as_mut().unwrap().effort = None;
    // The caller explicitly chose the second backend; no first-route lookup
    // is even attempted when the Agent did not supply a model.
    agent.model = None;
    let mapping = review(&config, &agent, &selection);
    assert_eq!(
        mapping.review,
        [
            ReviewRequirement::ChooseUnspecifiedAgentModel,
            ReviewRequirement::ConfirmProviderDefault
        ]
    );
    let alias = mapping.profile.alias("primary").unwrap();
    let candidate = mapping.profile.candidate("primary-route").unwrap();
    assert_eq!(alias.default_reasoning, Reasoning::ProviderDefault);
    assert_eq!(candidate.control(alias.default_reasoning), Some(None));
    assert!(candidate.supported_efforts.is_empty());
    assert_eq!(candidate.context_window, None);
    assert_eq!(
        mapping.unknown,
        [
            Unknown::OtherSupportedEfforts,
            Unknown::Modalities,
            Unknown::Tools,
            Unknown::ContextWindow,
            Unknown::MaxOutput
        ]
    );
    assert_eq!(
        serde_json::to_value(alias).unwrap()["default_reasoning"],
        json!("provider_default")
    );
    assert!(matches!(
        preview(&config, &agent, &selection, Some(&mapping)),
        Ok(Preview::Proposed(_))
    ));

    config.backends.as_mut().unwrap().swap(0, 1);
    agent.model = Some(selection.wire_model.into());
    let mapping = review(&config, &agent, &selection);
    assert_eq!(
        mapping.review,
        [
            ReviewRequirement::ConfirmImplicitBackend,
            ReviewRequirement::ConfirmProviderDefault
        ]
    );
    config.backends.as_mut().unwrap().swap(0, 1);
    // Reordering changes the actual legacy route for a bare saved model.
    assert_eq!(
        preview(&config, &agent, &selection, Some(&mapping)),
        Err(Refusal::ConflictingAgentModel)
    );
}

#[test]
fn rejects_unlisted_duplicate_or_conflicting_sources() {
    let (mut config, mut agent, root) = fixture();
    let selection = selection(&root);
    assert_eq!(
        preview(
            &config,
            &agent,
            &Selection {
                legacy_backend: "unknown",
                ..selection
            },
            None
        ),
        Err(Refusal::MissingBackend)
    );
    assert_eq!(
        preview(
            &config,
            &agent,
            &Selection {
                wire_model: "discovered-only",
                ..selection
            },
            None
        ),
        Err(Refusal::MissingModel)
    );
    let backends = config.backends.as_mut().unwrap();
    backends.push(backends[1].clone());
    assert_eq!(
        preview(&config, &agent, &selection, None),
        Err(Refusal::AmbiguousBackend)
    );
    let backends = config.backends.as_mut().unwrap();
    backends.pop();
    let models = backends[1].models.as_mut().unwrap();
    models.push(models[0].clone());
    assert_eq!(
        preview(&config, &agent, &selection, None),
        Err(Refusal::AmbiguousModel)
    );
    config.backends.as_mut().unwrap()[1]
        .models
        .as_mut()
        .unwrap()
        .pop();
    for saved in [
        "first:unselected-model-sentinel",
        "chosen:",
        "",
        "unknown:fixture/example:v2",
    ] {
        agent.model = Some(saved.into());
        assert_eq!(
            preview(&config, &agent, &selection, None),
            Err(Refusal::ConflictingAgentModel)
        );
    }
    let backends = config.backends.as_mut().unwrap();
    backends[0].models = backends[1].models.clone();
    backends.swap(0, 1);
    agent.model = Some(selection.wire_model.into());
    assert_eq!(
        preview(&config, &agent, &selection, None),
        Err(Refusal::AmbiguousModel)
    );
    let root_yaml: Config =
        serde_yaml::from_str("agents: [{name: legacy-agent, model: old}]").unwrap();
    config.agents = root_yaml.agents;
    assert_eq!(
        preview(&config, &agent, &selection, None),
        Err(Refusal::RootAgentDefinitions)
    );
}

#[test]
fn requires_fresh_review_and_refuses_to_replace_existing_profile() {
    let (mut config, mut agent, root) = fixture();
    let selection = selection(&root);
    let mapping = review(&config, &agent, &selection);
    let another = ID::from_bytes(b"other-synthetic-agent-root");
    for changed in [
        Selection {
            agent_root: &another,
            ..selection
        },
        Selection {
            source_peer: "other-peer",
            ..selection
        },
        Selection {
            alias_id: "different-id",
            ..selection
        },
    ] {
        assert_eq!(
            preview(&config, &agent, &changed, Some(&mapping)),
            Err(Refusal::ReviewedMappingChanged)
        );
    }
    let models = config.backends.as_mut().unwrap()[1]
        .models
        .as_mut()
        .unwrap();
    models[0].context_window = Some(10000);
    assert_eq!(
        preview(&config, &agent, &selection, Some(&mapping)),
        Err(Refusal::ReviewedMappingChanged)
    );
    agent.inference = Some(mapping.profile);
    assert_eq!(
        preview(&config, &agent, &selection, None),
        Err(Refusal::ExistingProfileConflict)
    );
    assert_eq!(
        agent
            .inference
            .as_ref()
            .unwrap()
            .candidate("primary-route")
            .unwrap()
            .context_window,
        Some(16384)
    );
}

#[test]
fn previews_declared_responses_and_refuses_lossy_reasoning_conversion() {
    let (mut config, agent, root) = fixture();
    let selection = selection(&root);
    chosen_model(&mut config).api = None;
    assert_eq!(
        preview(&config, &agent, &selection, None),
        Err(Refusal::IncompatibleReasoning)
    );
    chosen_model(&mut config).reasoning.as_mut().unwrap().format = None;
    let mapping = review(&config, &agent, &selection);
    let candidate = mapping.profile.candidate("primary-route").unwrap();
    assert_eq!(candidate.api, ModelApi::Responses);
    assert_eq!(candidate.reasoning_dialect, Dialect::Object);
    assert_eq!(candidate.max_output, Some(4096));
    assert_eq!(
        candidate.control(Reasoning::Effort(ReasoningEffort::None)),
        Some(Some(ReasoningControl::Object(ReasoningEffort::None)))
    );

    let model = &mut config.backends.as_mut().unwrap()[1]
        .models
        .as_mut()
        .unwrap()[0];
    model.reasoning.as_mut().unwrap().effort = Some(ReasoningEffort::Max);
    assert_eq!(
        preview(&config, &agent, &selection, None),
        Err(Refusal::InvalidProfile)
    );
    let model = &mut config.backends.as_mut().unwrap()[1]
        .models
        .as_mut()
        .unwrap()[0];
    model.reasoning.as_mut().unwrap().effort = Some(ReasoningEffort::None);
    model.reasoning.as_mut().unwrap().summary = Some(ReasoningSummary::None);
    assert_eq!(
        preview(&config, &agent, &selection, None),
        Err(Refusal::UnsupportedSummaryOmission)
    );
    chosen_model(&mut config).api = Some(ModelApi::AnthropicMessages);
    assert_eq!(
        preview(&config, &agent, &selection, None),
        Err(Refusal::IncompatibleReasoning)
    );
    chosen_model(&mut config).reasoning = None;
    let mapping = review(&config, &agent, &selection);
    let candidate = mapping.profile.candidate("primary-route").unwrap();
    assert_eq!(candidate.reasoning_dialect, Dialect::Unsupported);
    assert_eq!(candidate.control(Reasoning::ProviderDefault), Some(None));
}

#[test]
fn public_output_and_refusals_do_not_capture_private_input() {
    let (mut config, mut agent, root) = fixture();
    let selection = selection(&root);
    let first = review(&config, &agent, &selection);
    let previewed = preview(&config, &agent, &selection, Some(&first));
    for output in [
        format!("{previewed:?}"),
        serde_json::to_string(&previewed).unwrap(),
    ] {
        assert!(
            !output.contains("sentinel"),
            "private input leaked: {output}"
        );
        assert!(!output.contains("https://"));
    }
    // These edits simulate credential rotation and machine-local path changes.
    // Portable output stays identical; private binding still needs local review.
    let backend = &mut config.backends.as_mut().unwrap()[1];
    backend.api_base = Some("https://other-host-sentinel.invalid".into());
    backend.api_key = Some("other-key-sentinel".into());
    backend.api_key_ref = Some("other-key-ref-sentinel".into());
    backend.config_dir = Some("/tmp/other-path-sentinel".into());
    config.state_dir = Some("/tmp/other-state-sentinel".into());
    agent.system_prompt = "other-prompt-sentinel".into();
    agent.applied_config_hash = Some("other-digest-sentinel".into());
    assert_eq!(review(&config, &agent, &selection), first);

    // A legacy reasoning error quotes this model name; the preview must not
    // relay that diagnostic or include fields from Config/AgentDbConfig.
    let model = &mut config.backends.as_mut().unwrap()[1]
        .models
        .as_mut()
        .unwrap()[0];
    model.name = "unapproved-label-sentinel".into();
    model.api = Some(ModelApi::Responses);
    agent.model = Some("chosen:unapproved-label-sentinel".into());
    let result = preview(
        &config,
        &agent,
        &Selection {
            wire_model: "unapproved-label-sentinel",
            ..selection
        },
        None,
    );
    assert_eq!(result, Err(Refusal::IncompatibleReasoning));
    for output in [
        format!("{result:?}"),
        serde_json::to_string(&result).unwrap(),
    ] {
        assert!(
            !output.contains("sentinel"),
            "private diagnostic leaked: {output}"
        );
    }
    for malformed in [
        Selection {
            source_peer: "/tmp/peer-path-sentinel",
            ..selection
        },
        Selection {
            agent_root: &ID::default(),
            ..selection
        },
        Selection {
            wire_model: "https://user@host-sentinel.invalid/path",
            ..selection
        },
        Selection {
            alias_label: "../path-sentinel",
            ..selection
        },
    ] {
        assert_eq!(
            preview(&config, &agent, &malformed, None),
            Err(Refusal::InvalidPublicIdentity)
        );
    }
}
