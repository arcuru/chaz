use super::*;
use crate::inference::selection_tests::profile;
use serde_json::json;

fn binding() -> ComposerBinding {
    ComposerBinding {
        session: ID::from_bytes(b"session"),
        agent: ID::from_bytes(b"agent"),
        pin: ID::from_bytes(b"pin"),
        intent_heads: [ID::from_bytes(b"intent")].into(),
    }
}

#[test]
fn cycles_capabilities_without_treating_inherited_preference_as_exact() {
    let profile = profile("release");
    let intent = Intent {
        alias: Some("flash"),
        by_alias: [(
            "flash",
            Preference {
                candidate: Some("o"),
                reasoning: Some(Reasoning::Effort(Effort::High)),
            },
        )]
        .into(),
    };
    let binding = binding();
    for mode in [Mode::Require, Mode::Prefer] {
        let mut composer = Composer::new(binding.clone(), mode);
        let mut draft = composer.observe(&binding, &profile, &intent).unwrap();
        assert_eq!(draft.next_default().alias.id, "flash");
        assert_eq!(draft.next_default().candidate_preference, Some("o"));
        assert_eq!(
            draft.next_default().reasoning,
            Reasoning::Effort(Effort::High)
        );
        assert!(draft.pending().is_none());
        for reasoning in [
            Reasoning::ProviderDefault,
            Reasoning::Effort(Effort::None),
            Reasoning::Effort(Effort::High),
        ] {
            draft.cycle_reasoning();
            let request = draft.pending().unwrap();
            assert_eq!(request.mode, mode);
            assert_eq!(request.alias, None);
            assert_eq!(request.settings.candidate, None);
            assert_eq!(request.settings.reasoning, Some(reasoning));
        }
        draft.cycle_reasoning();
        assert!(draft.pending().is_none());

        draft.select_candidate(Some("o")).unwrap();
        assert_eq!(
            draft.reasoning_choices().collect::<Vec<_>>(),
            [
                None,
                Some(Reasoning::ProviderDefault),
                Some(Reasoning::Effort(Effort::High))
            ]
        );
        draft.cycle_reasoning();
        draft.cycle_reasoning();
        draft.cycle_reasoning();
        let request = draft.pending().unwrap();
        assert_eq!(request.settings.candidate, Some("o"));
        assert_eq!(request.settings.reasoning, None);
    }
}

#[test]
fn alias_switch_drops_even_shared_fields_and_never_offers_fallback_effort() {
    let mut raw = json!(profile("release"));
    raw["aliases"].as_array_mut().unwrap().push(json!({
        "id": "no-control", "display_name": "Native",
        "default_reasoning": "provider_default", "candidates": ["native"]
    }));
    raw["candidates"].as_array_mut().unwrap().push(json!({
        "id": "native", "backend_id": "native", "wire_model": "model",
        "api": "anthropic-messages", "reasoning_dialect": "unsupported",
        "supported_efforts": []
    }));
    let profile = serde_json::from_value(raw).unwrap();
    let intent = Intent::default();
    let binding = binding();
    let mut composer = Composer::new(binding.clone(), Mode::Prefer);
    let mut draft = composer.observe(&binding, &profile, &intent).unwrap();
    draft.select_candidate(Some("t")).unwrap();
    draft.cycle_reasoning();
    draft.cycle_reasoning();
    draft.select_alias(Some("small")).unwrap();
    assert_eq!(draft.pending().unwrap().settings.candidate, None);
    assert_eq!(draft.pending().unwrap().settings.reasoning, None);
    draft.select_candidate(Some("t")).unwrap();
    draft.cycle_reasoning();
    draft.select_alias(Some("no-control")).unwrap();
    assert_eq!(draft.next_default().alias.id, "flash");
    let request = draft.pending().unwrap();
    assert_eq!(request.alias, Some("no-control"));
    assert_eq!(request.settings.candidate, None);
    assert_eq!(request.settings.reasoning, None);
    assert_eq!(
        draft.reasoning_choices().collect::<Vec<_>>(),
        [None, Some(Reasoning::ProviderDefault)]
    );
    assert_eq!(
        draft.select_candidate(Some("t")),
        Err(ComposerError::UnknownSelection)
    );
    assert_eq!(
        draft.select_alias(Some("missing")),
        Err(ComposerError::UnknownSelection)
    );
    assert_eq!(draft.pending().unwrap().alias, Some("no-control"));
    draft.select_alias(None).unwrap();
    assert!(draft.pending().is_none());
}

#[test]
fn different_session_agent_pin_or_intent_cannot_reuse_the_draft() {
    let profile = profile("release");
    let intent = Intent::default();
    let binding = binding();
    let other = ID::from_bytes(b"other");
    for changed in [
        ComposerBinding {
            session: other.clone(),
            ..binding.clone()
        },
        ComposerBinding {
            agent: other.clone(),
            ..binding.clone()
        },
        ComposerBinding {
            pin: other.clone(),
            ..binding.clone()
        },
        ComposerBinding {
            intent_heads: [other].into(),
            ..binding.clone()
        },
    ] {
        let mut composer = Composer::new(binding.clone(), Mode::Require);
        composer
            .observe(&binding, &profile, &intent)
            .unwrap()
            .cycle_reasoning();
        assert!(matches!(
            composer.observe(&changed, &profile, &intent),
            Err(ComposerError::StaleBinding)
        ));
        assert!(
            composer
                .observe(&binding, &profile, &intent)
                .unwrap()
                .pending()
                .is_none()
        );
    }
}
