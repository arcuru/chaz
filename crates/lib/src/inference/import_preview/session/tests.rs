use super::*;
use crate::inference::import_preview::{self as agent, Selection};
use crate::session::AgentRef;
use serde_json::{json, to_value};

const PEER: &str = "legacy-peer";
const GLOBAL: &str = "first:team/common:v1";
const SPECIAL: &str = "anthropic/special";
const OVERRIDE: &str = "second:anthropic/special";
const RAW_REASONING: &str =
    r#"{"[\"first\",\"team/common:v1\"]":null,"[\"second\",\"anthropic/special\"]":"none"}"#;

pub(super) mod sqlite;

fn preview(
    source: &Source<'_>,
    profiles: &BTreeMap<ID, AgentInference>,
    routes: &[Route],
    existing: &BTreeMap<ID, Intent>,
    reviewed: Option<&Review>,
) -> Result<Preview, Refusal> {
    let attached = attachments(source)?;
    let profiles = profiles
        .iter()
        .map(|(id, inference)| {
            // Pure mapping tests have no storage. SQLite tests assert the real refs.
            let config = RecordRef {
                database: id.to_string(),
                frontier: Snapshot::from([ID::from_bytes(b"synthetic-config-cut")]),
                store: crate::agent_db::CONFIG_STORE.into(),
                record_digest: "0".repeat(64),
                logical_id: crate::agent_record::KEY.into(),
                member: None,
                format: 1,
            };
            (
                id.clone(),
                ObservedProfile {
                    inference: inference.clone(),
                    config,
                },
            )
        })
        .collect();
    map_review(source, &attached, &profiles, routes, existing, reviewed)
}

struct Fixture {
    root: ID,
    at: Snapshot,
    a: ID,
    b: ID,
    meta: SessionMeta,
    reasoning: Vec<(String, Option<ReasoningEffort>)>,
    routes: Vec<Route>,
    profiles: BTreeMap<ID, AgentInference>,
}

fn attached(root: &ID, name: &str) -> AgentRef {
    AgentRef {
        db_id: root.to_string(),
        display_name: name.into(),
        home_pubkey: None,
    }
}

fn choice(root: &ID, backend: &str, wire: &str, alias: &str) -> Route {
    let explicit = format!("{backend}:{wire}");
    let candidate = format!("{alias}-candidate");
    let runner = serde_json::from_value(json!({"backends": [{
        "type": "openaicompatible", "name": backend,
        "models": [{"name": wire, "reasoning": {"effort": "none"}}]
    }]}))
    .unwrap();
    let config = serde_json::from_value(json!({"model": explicit})).unwrap();
    let choice = Selection {
        source_peer: PEER,
        agent_root: root,
        legacy_backend: backend,
        wire_model: wire,
        // Match the existing recording serializer for the special route.
        backend_id: if wire == SPECIAL { "openrouter" } else { alias },
        alias_id: alias,
        alias_label: alias,
        candidate_id: &candidate,
    };
    let AgentPreview::NeedsReview(review) =
        agent::preview(&runner, &config, &choice, None).unwrap()
    else {
        panic!("Agent review missing")
    };
    let preview = agent::preview(&runner, &config, &choice, Some(&review)).unwrap();
    Route::confirmed(preview, &[&explicit]).unwrap()
}

fn profiles(routes: &[Route]) -> BTreeMap<ID, AgentInference> {
    let mut per_root: BTreeMap<_, agent::InferenceConfig> = BTreeMap::new();
    for route in routes {
        let next = &route.mapping.profile.0;
        per_root
            .entry(route.mapping.agent_root.clone())
            .and_modify(|current| {
                current.aliases.extend_from_slice(&next.aliases);
                current.candidates.extend_from_slice(&next.candidates);
            })
            .or_insert_with(|| next.clone());
    }
    per_root
        .into_iter()
        .map(|(id, profile)| (id, profile.try_into().unwrap()))
        .collect()
}

fn pin(
    backend: &str,
    wire: &str,
    effort: Option<ReasoningEffort>,
) -> (String, Option<ReasoningEffort>) {
    (serde_json::to_string(&(backend, wire)).unwrap(), effort)
}

impl Fixture {
    fn new() -> Self {
        Self::with_roots(ID::from_bytes(b"agent-one"), ID::from_bytes(b"agent-two"))
    }

    fn with_roots(a: ID, b: ID) -> Self {
        let routes = vec![
            choice(&a, "first", "team/common:v1", "a-common"),
            choice(&a, "second", SPECIAL, "a-special"),
            choice(&b, "first", "team/common:v1", "b-common"),
            choice(&b, "second", SPECIAL, "b-special"),
        ];
        let profiles = profiles(&routes);
        let root = ID::from_bytes(b"session-root");
        let at = Snapshot::from([ID::from_bytes(b"legacy-cut")]);
        let meta = SessionMeta {
            agents: vec![
                attached(&a, "historic-first"),
                attached(&b, "historic-second"),
            ],
            model: Some(GLOBAL.into()),
            agent_models: [("historic-second".into(), OVERRIDE.into())].into(),
            ..SessionMeta::default()
        };
        // The retained DocStore value was a JSON map with stringified pair keys.
        let reasoning = serde_json::from_str::<BTreeMap<_, _>>(RAW_REASONING)
            .unwrap()
            .into_iter()
            .collect();
        Self {
            root,
            at,
            a,
            b,
            meta,
            reasoning,
            routes,
            profiles,
        }
    }

    fn source(&self) -> Source<'_> {
        Source {
            peer: PEER,
            root: &self.root,
            at: &self.at,
            meta: &self.meta,
            reasoning: &self.reasoning,
        }
    }

    fn run(
        &self,
        existing: &BTreeMap<ID, Intent>,
        review: Option<&Review>,
    ) -> Result<Preview, Refusal> {
        preview(
            &self.source(),
            &self.profiles,
            &self.routes,
            existing,
            review,
        )
    }

    fn review(&self) -> Review {
        let Preview::NeedsReview(review) = self.run(&BTreeMap::new(), None).unwrap() else {
            panic!("fresh Session preview did not require review");
        };
        review
    }
}

#[test]
fn name_override_wins_for_only_its_historical_root() {
    let mut f = Fixture::new();
    // These labels can be renamed and reused by different roots at the live
    // head. That is not evidence about the historical Session cut.
    let newcomer = ID::from_bytes(b"attached-later");
    let mut live = f.meta.clone();
    live.agents[1].display_name = "renamed".into();
    live.agents.push(attached(&newcomer, "historic-second"));
    assert_ne!(live.agents, f.meta.agents);

    let review = f.review();
    assert_eq!(review.agents.len(), 2);
    assert_eq!(
        review.agents[&f.a].intent.alias.as_deref(),
        Some("a-common")
    );
    assert_eq!(
        review.agents[&f.b].intent.alias.as_deref(),
        Some("b-special")
    );
    assert!(!review.agents.contains_key(&newcomer));
    assert_eq!(
        f.run(&BTreeMap::new(), Some(&review)),
        Ok(Preview::Proposed(f.review()))
    );
    assert_eq!(
        preview(
            &Source {
                meta: &live,
                ..f.source()
            },
            &f.profiles,
            &f.routes,
            &BTreeMap::new(),
            Some(&review)
        ),
        Err(Refusal::MissingMapping)
    );

    f.meta.agents.reverse();
    f.routes.reverse();
    f.reasoning.reverse();
    assert_eq!(to_value(f.review()).unwrap(), to_value(review).unwrap());
}

#[test]
fn retains_inactive_reasoning_pins_without_inventing_a_model_pin() {
    let mut f = Fixture::new();
    f.meta.model = None;
    f.meta.agent_models.clear();
    f.routes
        .push(choice(&f.a, "third", "unmodified", "a-unmodified"));
    f.profiles = profiles(&f.routes);
    let review = f.review();
    for (root, common, special) in [
        (&f.a, "a-common", "a-special"),
        (&f.b, "b-common", "b-special"),
    ] {
        let intent = &review.agents[root].intent;
        let wire = to_value(intent).unwrap();
        assert_eq!(
            wire,
            json!({"by_alias": {
                (common): {"reasoning": "provider_default"},
                (special): {"reasoning": {"effort": "none"}}
            }})
        );
        assert_eq!(serde_json::from_value::<Intent>(wire).unwrap(), *intent);
    }
    // Missing key remains absent even though the alias is mapped.
    assert!(
        !review.agents[&f.a]
            .intent
            .by_alias
            .contains_key("a-unmodified")
    );

    f.reasoning.clear();
    let empty = f.review();
    assert!(
        empty
            .agents
            .values()
            .all(|agent| agent.intent == Intent::default())
    );
    assert!(matches!(
        f.run(&BTreeMap::new(), Some(&empty)),
        Ok(Preview::Unchanged(_))
    ));
}

#[test]
fn rejects_stale_cut_session_and_portable_mapping() {
    let mut f = Fixture::new();
    let review = f.review();
    let next = Snapshot::from([f.root.clone(), ID::from_bytes(b"later-cut")]);
    assert_eq!(
        preview(
            &Source {
                at: &next,
                ..f.source()
            },
            &f.profiles,
            &f.routes,
            &BTreeMap::new(),
            Some(&review)
        ),
        Err(Refusal::ReviewedMappingChanged)
    );
    let other = ID::from_bytes(b"different-session-root");
    assert_eq!(
        preview(
            &Source {
                root: &other,
                ..f.source()
            },
            &f.profiles,
            &f.routes,
            &BTreeMap::new(),
            Some(&review)
        ),
        Err(Refusal::ReviewedMappingChanged)
    );
    // Changing a portable route approval can leave the resulting intent byte-identical.
    f.routes[0].selectors.insert("team/common:v1".into());
    assert_eq!(f.review().agents[&f.a].intent, review.agents[&f.a].intent);
    assert_eq!(
        f.run(&BTreeMap::new(), Some(&review)),
        Err(Refusal::ReviewedMappingChanged)
    );
}

#[test]
fn unchanged_is_a_noop_but_partial_and_conflicting_imports_refuse() {
    let f = Fixture::new();
    let review = f.review();
    let mut existing: BTreeMap<_, _> = review
        .agents
        .iter()
        .map(|(root, row)| (root.clone(), row.intent.clone()))
        .collect();
    assert_eq!(
        f.run(&existing, Some(&review)),
        Ok(Preview::Unchanged(f.review()))
    );
    existing.get_mut(&f.a).unwrap().alias = Some("a-special".into());
    assert_eq!(
        f.run(&existing, Some(&review)),
        Err(Refusal::ExistingIntentConflict)
    );
    existing.remove(&f.a);
    assert_eq!(
        f.run(&existing, Some(&review)),
        Err(Refusal::ExistingIntentConflict)
    );
    existing.insert(ID::from_bytes(b"orphan"), Intent::default());
    assert_eq!(
        f.run(&existing, Some(&review)),
        Err(Refusal::OrphanIdentity)
    );
}

#[test]
fn refuses_missing_duplicate_and_orphaned_historical_identities() {
    let mut f = Fixture::new();
    let empty = BTreeMap::new();
    f.meta.agents.push(attached(&f.a, "another-name"));
    assert_eq!(f.run(&empty, None), Err(Refusal::DuplicateIdentity));
    f.meta.agents.pop();
    f.meta.agents[0].display_name = "historic-second".into();
    assert_eq!(f.run(&empty, None), Err(Refusal::DuplicateIdentity));
    f.meta.agents[0] = attached(&f.a, "historic-first");
    f.meta.agents[1].db_id.clear();
    assert_eq!(f.run(&empty, None), Err(Refusal::MissingIdentity));
    f.meta.agents[1] = attached(&f.b, "historic-second");
    f.meta
        .agent_models
        .insert("detached".into(), OVERRIDE.into());
    assert_eq!(f.run(&empty, None), Err(Refusal::OrphanIdentity));
    f.meta.agents.clear();
    f.meta.agent_name = Some("historic-first".into());
    assert_eq!(f.run(&empty, None), Err(Refusal::MissingIdentity));
}

#[test]
fn refuses_unapproved_missing_conflicting_and_ambiguous_routes() {
    let mut f = Fixture::new();
    let empty = BTreeMap::new();
    let route = f.routes[0].clone();
    assert_eq!(
        Route::confirmed(AgentPreview::NeedsReview(route.mapping.clone()), &[GLOBAL]),
        Err(Refusal::UnapprovedRoute)
    );
    assert_eq!(
        Route::confirmed(AgentPreview::Proposed(route.mapping.clone()), &["first:"]),
        Err(Refusal::InvalidSelector)
    );
    f.routes.push(route.clone());
    assert_eq!(f.run(&empty, None), Err(Refusal::AmbiguousMapping));
    f.routes.pop();
    let missing = f.routes.pop().unwrap();
    assert_eq!(f.run(&empty, None), Err(Refusal::MissingMapping));
    f.routes.push(missing);
    // A qualified approval does not implicitly approve the bare spelling.
    f.meta.model = Some("team/common:v1".into());
    assert_eq!(f.run(&empty, None), Err(Refusal::MissingMapping));
    f.routes[0] = Route::confirmed(
        AgentPreview::Proposed(route.mapping),
        &[GLOBAL, "team/common:v1"],
    )
    .unwrap();
    assert_eq!(
        f.review().agents[&f.a].intent.alias.as_deref(),
        Some("a-common")
    );

    // Both candidates are valid, but a single legacy route cannot map to
    // multiple aliases on this root; neither should win by iteration order.
    f.routes
        .push(choice(&f.a, "first", "team/common:v1", "other-alias"));
    f.profiles = profiles(&f.routes);
    assert_eq!(f.run(&empty, None), Err(Refusal::AmbiguousMapping));
    f.routes.pop();

    // One bare spelling cannot resolve to different legacy backends on the
    // same historical peer, even when the approvals are for different roots.
    let mut other = choice(&f.b, "other", "team/common:v1", "other-alias");
    other.selectors.insert("team/common:v1".into());
    f.routes.push(other);
    f.profiles = profiles(&f.routes);
    assert_eq!(f.run(&empty, None), Err(Refusal::AmbiguousMapping));
    f.routes.pop();

    f.profiles = profiles(&f.routes);
    let mut conflict = f.profiles[&f.a].0.clone();
    conflict.candidates[0].context_window = Some(40_000);
    f.profiles.insert(f.a.clone(), conflict.try_into().unwrap());
    assert_eq!(f.run(&empty, None), Err(Refusal::ConflictingMapping));
}

#[test]
fn refuses_lossy_reasoning_and_sanitizes_review() {
    let mut f = Fixture::new();
    let empty = BTreeMap::new();
    f.meta.backend_url = Some("https://secret-url.invalid".into());
    f.meta.backend_key_ref = Some("secret-key-sentinel".into());
    f.meta.role_prompt = Some("private-prompt-sentinel".into());
    let review = f.review();
    for text in [
        format!("{review:?}"),
        serde_json::to_string(&review).unwrap(),
    ] {
        for forbidden in [
            "secret-url",
            "secret-key",
            "private-prompt",
            "historic-second",
        ] {
            assert!(!text.contains(forbidden));
        }
    }
    let bad = [
        (
            ("https://secret-reasoning-key.invalid".into(), None),
            Refusal::InvalidReasoningKey,
        ),
        (
            (r#"["first", "team/common:v1"]"#.into(), None),
            Refusal::InvalidReasoningKey,
        ),
        (f.reasoning[0].clone(), Refusal::InvalidReasoningKey),
        (pin("unknown", "inactive", None), Refusal::UnmappedReasoning),
    ];
    for (pin, error) in bad {
        f.reasoning.push(pin);
        assert_eq!(f.run(&empty, None), Err(error));
        f.reasoning.pop();
    }
    f.reasoning[1].1 = Some(ReasoningEffort::High);
    assert_eq!(f.run(&empty, None), Err(Refusal::IncompatibleReasoning));
}
