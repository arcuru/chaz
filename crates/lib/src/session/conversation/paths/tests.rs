use super::*;
use crate::session::conversation::{
    Fidelity,
    provenance::{Accounting, CallStatus},
    record::{
        CallId, Fact, MessageRole, NativeResponse, ObservedBinding, OperationKind, Payload,
        Representation, ToolCallId, ToolExecutionId, View,
    },
    turn::{AcceptedInput, Completion},
};
use crate::{
    runtime::{RuntimeMessage, ToolCallRequest, ToolResultOutcome},
    session::{
        EntryType, Session, SessionEntry, TURN_ATTEMPTS_STORE, TurnAttempt, TurnAttemptStatus,
        TurnRequestId, history::HistoryBody, test_helpers::test_session_db,
    },
};
use eidetica::{Instance, NewAccount, backend::database::Sqlite, crdt::Doc, store::Table};

async fn activate(db: &Database) {
    let at = db.snapshot().await.unwrap();
    stage_descriptor(db, &at).await.unwrap();
    let txn = db.new_transaction().await.unwrap();
    stage_genesis(&txn, ROOT, None).await.unwrap();
    txn.commit().await.unwrap();
}

fn child_name() -> String {
    format!("{PREFIX}{}", uuid::Uuid::new_v4())
}

fn path_id(db: &Database, store: &str) -> ConversationPathId {
    ConversationPathId {
        database: db.root_id().clone(),
        store: store.into(),
    }
}

fn origin(point: &ConversationPoint) -> Origin {
    Origin::from(point)
}

struct Turn<'a> {
    db: &'a Database,
    store: &'a str,
    text: &'a str,
    seq: u64,
    input: AcceptedInput,
    attempt: TurnAttempt,
}

impl<'a> Turn<'a> {
    async fn start(
        db: &'a Database,
        store: &'a str,
        origin: Option<Origin>,
        text: &'a str,
        preceding_seq: u64,
    ) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        let input = AcceptedInput {
            fact: super::super::FactId {
                database: db.root_id().to_string(),
                operation: id.clone(),
                index: 0,
            },
            branch: format!("conversation:{id}"),
            attempt: id,
            pin: None,
            one_call: None,
        };
        let attempt = TurnAttempt {
            attempt_id: input.attempt.clone(),
            request_id: TurnRequestId::parse(input.request()),
            started_at: chrono::Utc::now(),
            generation: 1,
            status: TurnAttemptStatus::Started,
            completed_at: None,
        };
        let mut turn = Self {
            db,
            store,
            text,
            seq: preceding_seq,
            input,
            attempt,
        };
        let at = db.snapshot().await.unwrap();
        let txn = db.new_transaction_at(&at).await.unwrap();
        let mut operation = turn.op(
            at,
            Payload::Input {
                sender: "user".into(),
                text: format!("question-{text}"),
            },
            View::Message(MessageRole::User),
        );
        operation.op_id.clone_from(&turn.input.attempt);
        operation.outputs[0].fact = operation.fact_id(0);
        if let Some(origin) = origin {
            stage(
                &txn,
                store,
                Record::Genesis {
                    origin: Some(origin),
                },
            )
            .await
            .unwrap();
        }
        turn.stage(&txn, operation).await;
        turn.stage(
            &txn,
            Observation::InputAccepted {
                input: turn.input.clone(),
            },
        )
        .await;
        turn.stage_attempt(&txn).await;
        txn.commit().await.unwrap();
        turn
    }

    fn binding(&self, at: Snapshot) -> ObservedBinding {
        ObservedBinding {
            database: self.db.root_id().to_string(),
            frontier: at,
        }
    }

    fn append(&mut self, at: Snapshot) -> Operation {
        self.seq += 1;
        Operation {
            version: 1,
            op_id: uuid::Uuid::new_v4().to_string(),
            branch_id: self.input.branch.clone(),
            observed: self.binding(at),
            causal_seq: self.seq,
            kind: OperationKind::Append,
            targets: vec![],
            facts: vec![],
            outputs: vec![],
        }
    }

    fn op(&mut self, at: Snapshot, payload: Payload, view: View) -> Operation {
        let mut op = self.append(at);
        op.facts.push(Fact {
            payload_version: 1,
            payload,
        });
        op.outputs.push(Representation {
            fact: op.fact_id(0),
            view,
            decoder_version: 1,
        });
        op
    }

    async fn stage(&self, txn: &Transaction, record: impl Into<Record>) {
        stage(txn, self.store, record).await.unwrap();
    }

    async fn stage_attempt(&self, txn: &Transaction) {
        txn.get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await
            .unwrap()
            .set(&self.attempt.attempt_id, self.attempt.clone())
            .await
            .unwrap();
    }

    async fn model_result(&mut self, sequence: u64, tool_calls: Vec<ToolCallRequest>) -> Operation {
        let at = self.db.snapshot().await.unwrap();
        let call = CallId {
            request: self.input.request(),
            branch: self.input.branch.clone(),
            model_sequence: sequence,
        };
        let attempt = self.input.attempt.clone();
        let selected = self.input.representation();
        let txn = self.db.new_transaction_at(&at).await.unwrap();
        self.stage(
            &txn,
            Observation::Prepared {
                input: Box::new(provenance::CallInput {
                    call: call.clone(),
                    attempt: attempt.clone(),
                    observed: self.binding(at),
                    representations: vec![selected.clone()],
                    renderer_version: 1,
                    context_version: 1,
                    requested_model: "synthetic".into(),
                    api: "chat-completions".into(),
                    effective_nonsecret_settings: Default::default(),
                    sources: vec![],
                    accepted_additions: vec![],
                    messages: vec![provenance::CallMessageBinding::Representation(selected)],
                    tools: vec![],
                    fidelity: Fidelity::Approximate,
                    reasons: vec!["synthetic storage fixture".into()],
                }),
            },
        )
        .await;
        txn.commit().await.unwrap();
        let txn = self.db.new_transaction().await.unwrap();
        self.stage(
            &txn,
            Observation::DispatchIntent {
                call: call.clone(),
                attempt: attempt.clone(),
            },
        )
        .await;
        txn.commit().await.unwrap();
        let at = self.db.snapshot().await.unwrap();
        let txn = self.db.new_transaction_at(&at).await.unwrap();
        let content = if tool_calls.is_empty() {
            format!("answer-{}", self.text)
        } else {
            format!("checking-{}", self.text)
        };
        let op = self.op(
            at,
            Payload::NativeModelResponse {
                response: NativeResponse {
                    call: call.clone(),
                    attempt: attempt.clone(),
                    content: Some(content),
                    tool_calls,
                    provider_extra: std::collections::BTreeMap::from([(
                        "fixture_native".into(),
                        serde_json::json!(self.text),
                    )]),
                    metadata: None,
                },
            },
            View::NativeExchange,
        );
        self.stage(&txn, op.clone()).await;
        self.stage(
            &txn,
            Observation::Outcome {
                call,
                attempt,
                status: CallStatus::Responded,
                response: Some(op.fact_id(0)),
                accounting: Some(Box::new(Accounting {
                    agent: "synthetic".into(),
                    timestamp: chrono::Utc::now(),
                    request_budget_tokens: None,
                    input_tokens: 1,
                    output_tokens: 1,
                    prices: None,
                })),
            },
        )
        .await;
        txn.commit().await.unwrap();
        op
    }

    async fn exchange(&mut self) -> [RepresentationId; 2] {
        let response = self
            .model_result(
                0,
                vec![ToolCallRequest {
                    id: format!("call-{}", self.text),
                    name: "lookup".into(),
                    arguments: "{}".into(),
                }],
            )
            .await;
        let at = self.db.snapshot().await.unwrap();
        let txn = self.db.new_transaction_at(&at).await.unwrap();
        let result = self.op(
            at,
            Payload::ToolOutcome {
                execution: ToolExecutionId {
                    call: ToolCallId {
                        response: response.fact_id(0),
                        index: 0,
                    },
                    attempt: self.input.attempt.clone(),
                    ordinal: 0,
                },
                executed_arguments: "{}".into(),
                content: format!("result-{}", self.text),
                outcome: ToolResultOutcome::Success,
            },
            View::ToolResult,
        );
        let id = result.representation_id(0);
        self.stage(&txn, result).await;
        txn.commit().await.unwrap();
        [response.representation_id(0), id]
    }

    async fn finish(&mut self, model_sequence: u64) -> ConversationPoint {
        let response = self.model_result(model_sequence, vec![]).await;
        let at = self.db.snapshot().await.unwrap();
        let txn = self.db.new_transaction_at(&at).await.unwrap();
        let mut op = self.append(at);
        op.kind = OperationKind::Replace;
        op.targets.push(response.representation_id(0));
        op.outputs.push(Representation {
            fact: response.fact_id(0),
            view: View::Message(MessageRole::Assistant),
            decoder_version: 1,
        });
        let reply = op.representation_id(0);
        self.stage(
            &txn,
            Observation::TurnCompleted {
                completion: Completion {
                    response: response.fact_id(0),
                    publication: op.op_id.clone(),
                    attempt: self.input.attempt.clone(),
                    sender: Some("assistant".into()),
                },
            },
        )
        .await;
        self.stage(&txn, op).await;
        self.attempt.status = TurnAttemptStatus::Completed;
        self.attempt.completed_at = Some(chrono::Utc::now());
        self.stage_attempt(&txn).await;
        ConversationPoint {
            path: path_id(self.db, self.store),
            snapshot: Snapshot::from([txn.commit().await.unwrap()]),
            reply,
        }
    }
}

fn visible(path: &ConversationPathHistory) -> Vec<String> {
    path.display_rows()
        .unwrap()
        .into_iter()
        .map(|row| row.content)
        .collect()
}

fn exchange(
    path: &ConversationPathHistory,
    expected: &str,
    ids: &[RepresentationId; 2],
) -> Vec<RuntimeMessage> {
    path.context()
        .unwrap()
        .groups
        .into_iter()
        .find_map(|group| {
            let HistoryBody::Recorded { messages, .. } = group.body else {
                return None;
            };
            if let [
                (
                    RuntimeMessage::AssistantToolCalls {
                        tool_calls,
                        provider_extra,
                        ..
                    },
                    _,
                ),
                (RuntimeMessage::ToolResult { call_id, content }, _),
            ] = &messages[..]
                && call_id == &format!("call-{expected}")
            {
                assert_eq!(tool_calls[0].id, *call_id);
                assert_eq!(provider_extra["fixture_native"], expected);
                assert!(content.contains(&format!("result-{expected}")));
                assert!(messages.iter().map(|(_, id)| id).eq(ids));
                return Some(messages.into_iter().map(|(message, _)| message).collect());
            }
            None
        })
        .expect("paired native call and result")
}

#[tokio::test]
async fn frozen_paths_keep_native_prefixes_without_copying_rows_across_reopen() {
    let disk = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        disk.path().join("paths.db").display()
    );
    let (instance, mut user) = Instance::create_backend(
        Box::new(Sqlite::connect(&url).await.unwrap()),
        NewAccount::with_password("test", "test-password"),
    )
    .await
    .unwrap();
    let db = user
        .create_database(Doc::new(), &user.get_default_key().unwrap())
        .await
        .unwrap();
    let id = db.root_id().clone();
    activate(&db).await;

    let mut a = Turn::start(&db, ROOT, None, "A", 0).await;
    let a_exchange = a.exchange().await;
    let a_point = a.finish(1).await;
    let mut b = Turn::start(&db, ROOT, None, "B", a.seq).await;
    let b_exchange = b.exchange().await;
    let b_point = b.finish(1).await;
    let history = Session::history(&db).await.unwrap();
    let a_read = history.conversation_path_at(&a_point).await.unwrap();
    assert_eq!(visible(&a_read), ["question-A", "answer-A"]);
    let a_native = exchange(&a_read, "A", &a_exchange);
    assert_eq!(
        visible(&history.conversation_path(&b_point.path).await.unwrap()),
        ["question-A", "answer-A", "question-B", "answer-B"]
    );
    drop(history);

    let walk = child_name();
    let mut c = Turn::start(&db, &walk, Some(origin(&a_point)), "C", a.seq).await;
    let c_point = c.finish(0).await;
    let history = Session::history(&db).await.unwrap();
    let physical = super::super::entries(&db, &walk, history.snapshot())
        .await
        .unwrap();
    let genesis = physical.first().expect("child has signed records");
    assert_eq!(genesis.parents().unwrap(), b_point.snapshot.tips());
    assert!(genesis.subtree_parents(&walk).unwrap().is_empty());
    let mut atoms = Originals::default();
    for entry in &physical {
        atoms.delta(entry, &walk).unwrap();
    }
    let inherited = super::super::entries(&db, ROOT, &a_point.snapshot)
        .await
        .unwrap();
    let mut parent_atoms = Originals::default();
    for entry in &inherited {
        parent_atoms.delta(entry, ROOT).unwrap();
    }
    assert!(
        atoms
            .data
            .atoms
            .keys()
            .all(|key| !parent_atoms.data.atoms.contains_key(key))
    );
    let raw = atoms
        .data
        .atoms
        .into_values()
        .collect::<Vec<_>>()
        .join("\n");
    for marker in [
        "question-A",
        "answer-A",
        "checking-A",
        "result-A",
        "question-B",
        "answer-B",
        "result-B",
    ] {
        assert!(!raw.contains(marker), "child copied {marker}");
    }
    assert!(raw.contains("question-C") && raw.contains("answer-C"));
    assert!(
        physical
            .iter()
            .all(|entry| !entry.in_subtree(super::super::provenance::STORE))
    );
    let txn = db.new_transaction().await.unwrap();
    let attempt_rows = txn
        .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
        .await
        .unwrap()
        .search(|_| true)
        .await
        .unwrap();
    assert_eq!(attempt_rows.len(), 3, "no duplicate parent attempt records");
    assert!(
        txn.get_store::<Table<SessionEntry>>("entries")
            .await
            .unwrap()
            .search(|_| true)
            .await
            .unwrap()
            .is_empty(),
        "a legacy queue must not see path requests as flat work"
    );
    drop((history, a_read, txn));
    let (b_seq, c_seq) = (b.seq, c.seq);
    drop((db, user, instance));

    let instance = Instance::connect(&url).await.unwrap();
    let user = instance
        .login_account("test", "test-password")
        .await
        .unwrap();
    let db = user.open_database(&id).await.unwrap();
    let history = Session::history(&db).await.unwrap();
    let frontier = history.snapshot().clone();
    let choices = history.conversation_paths().await.unwrap();
    assert_eq!(choices.len(), 2);
    for point in [&b_point, &c_point] {
        assert!(
            choices
                .iter()
                .any(|path| path.id == point.path && path.tip.as_ref() == Some(point))
        );
    }
    assert!(
        history.context().await.is_err(),
        "unselected context must not flatten paths"
    );
    assert!(
        history.entries().await.is_err(),
        "no processable legacy entries may be projected"
    );
    let root = history.conversation_path(&b_point.path).await.unwrap();
    assert_eq!(
        visible(&root),
        ["question-A", "answer-A", "question-B", "answer-B"]
    );
    exchange(&root, "B", &b_exchange);
    let child = history.conversation_path(&c_point.path).await.unwrap();
    assert_eq!(
        visible(&child),
        ["question-A", "answer-A", "question-C", "answer-C"]
    );
    assert_eq!(child.settled_turns(), [a_point.clone(), c_point.clone()]);
    assert_eq!(exchange(&child, "A", &a_exchange), a_native);
    assert!(
        child
            .context()
            .unwrap()
            .groups
            .iter()
            .all(|group| group.representation_id() != Some(&b_exchange[0]))
    );
    assert_eq!(
        db.snapshot().await.unwrap(),
        frontier,
        "reading should not write"
    );

    let mut d = Turn::start(&db, ROOT, None, "D", b_seq).await;
    let d_point = d.finish(0).await;
    let nested = child_name();
    let e_point = Turn::start(&db, &nested, Some(origin(&c_point)), "E", c_seq)
        .await
        .finish(0)
        .await;
    let history = Session::history(&db).await.unwrap();
    assert_eq!(
        visible(&history.conversation_path(&d_point.path).await.unwrap()),
        [
            "question-A",
            "answer-A",
            "question-B",
            "answer-B",
            "question-D",
            "answer-D"
        ]
    );
    assert_eq!(
        visible(&history.conversation_path(&c_point.path).await.unwrap()),
        ["question-A", "answer-A", "question-C", "answer-C"]
    );
    let descendant = history.conversation_path(&e_point.path).await.unwrap();
    assert_eq!(
        visible(&descendant),
        [
            "question-A",
            "answer-A",
            "question-C",
            "answer-C",
            "question-E",
            "answer-E"
        ]
    );
    assert_eq!(exchange(&descendant, "A", &a_exchange), a_native);
    assert_eq!(descendant.settled_turns(), [a_point, c_point, e_point]);
}

#[tokio::test]
async fn frozen_paths_refuse_invalid_origins_without_borrowing_history() {
    let (_instance, _user, db) = test_session_db().await;
    activate(&db).await;
    let mut a = Turn::start(&db, ROOT, None, "A", 0).await;
    let unsettled = db.snapshot().await.unwrap();
    let a_point = a.finish(0).await;
    let valid = child_name();
    let c = Turn::start(&db, &valid, Some(origin(&a_point)), "C", a.seq)
        .await
        .finish(0)
        .await;
    let cyclic = child_name();
    let (_foreign_instance, _foreign_user, foreign) = test_session_db().await;
    for (store, pin, preceding_seq, expected) in [
        (
            child_name(),
            Origin {
                snapshot: unsettled,
                ..origin(&a_point)
            },
            1,
            "does not end in a settled reply",
        ),
        (
            child_name(),
            Origin {
                snapshot: Snapshot::from([ID::from_bytes("missing")]),
                ..origin(&a_point)
            },
            a.seq,
            "not a prior cut",
        ),
        (
            child_name(),
            Origin {
                database: foreign.root_id().clone(),
                ..origin(&a_point)
            },
            a.seq,
            "not a prior cut",
        ),
        (
            cyclic.clone(),
            Origin {
                store: cyclic,
                ..origin(&a_point)
            },
            a.seq,
            "not a prior cut",
        ),
        (
            child_name(),
            Origin {
                snapshot: c.snapshot.clone(),
                ..origin(&a_point)
            },
            a.seq,
            "one of its own signed entries",
        ),
    ] {
        Turn::start(&db, &store, Some(pin), "invalid", preceding_seq).await;
        let history = Session::history(&db).await.unwrap();
        let error = history
            .conversation_path(&path_id(&db, &store))
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains(expected), "{error:#}");
        assert_eq!(
            visible(&history.conversation_path(&c.path).await.unwrap()),
            ["question-A", "answer-A", "question-C", "answer-C"]
        );
    }
    let history = Session::history(&db).await.unwrap();
    assert!(history.conversation_paths().await.is_err());
    let wrong_reply = ConversationPoint {
        reply: c.reply,
        ..a_point.clone()
    };
    assert!(history.conversation_path_at(&wrong_reply).await.is_err());
    assert!(
        history
            .conversation_path(&path_id(&foreign, ROOT))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn frozen_path_refuses_unproven_summary_coverage() {
    let (_instance, _user, db) = test_session_db().await;
    activate(&db).await;
    let mut a = Turn::start(&db, ROOT, None, "A", 0).await;
    let settled = a.finish(0).await;
    let mut b = Turn::start(&db, ROOT, None, "B", a.seq).await;
    let at = db.snapshot().await.unwrap();
    let txn = db.new_transaction_at(&at).await.unwrap();
    let summary = b.op(
        at,
        Payload::TransformationOutput {
            text: "unscoped summary".into(),
        },
        View::Summary,
    );
    b.stage(&txn, summary).await;
    txn.commit().await.unwrap();
    let read = Session::history(&db).await.unwrap();
    let error = read
        .conversation_path(&settled.path)
        .await
        .err()
        .expect("unsupported coverage");
    assert!(
        error
            .to_string()
            .contains("compaction on a conversation path")
    );
    assert_eq!(
        visible(&read.conversation_path_at(&settled).await.unwrap()),
        ["question-A", "answer-A"]
    );
}

#[tokio::test]
async fn frozen_paths_recheck_current_read_authority_on_a_cached_history() {
    use eidetica::auth::types::{AuthKey, Permission, SigKey};

    let (instance, owner, db) = test_session_db().await;
    activate(&db).await;
    let mut parent = Turn::start(&db, ROOT, None, "A", 0).await;
    let a = parent.finish(0).await;
    let child = Turn::start(&db, &child_name(), Some(origin(&a)), "C", parent.seq)
        .await
        .finish(0)
        .await;

    let key = eidetica::PrivateKey::generate();
    let public = key.public_key();
    let txn = db.new_transaction().await.unwrap();
    txn.get_settings()
        .unwrap()
        .set_auth_key(&public, AuthKey::active(None, Permission::Read))
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let keyless = Database::open(&instance, db.root_id()).await.unwrap();
    assert!(
        Session::history(&keyless)
            .await
            .unwrap()
            .conversation_paths()
            .await
            .is_err()
    );
    let reader = keyless.with_key(key.clone());
    let history = Session::history(&reader).await.unwrap();
    assert_eq!(
        visible(&history.conversation_path_at(&child).await.unwrap()),
        ["question-A", "answer-A", "question-C", "answer-C"]
    );

    // The service connection's login is not a Session member. Reads must
    // keep the DB handle's distinct read-only identity down to frozen cuts.
    owner
        .admin()
        .await
        .unwrap()
        .create_account(NewAccount::with_password("reader", "test-password"))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("paths.sock");
    let server = eidetica::service::ServiceServer::bind(instance.clone(), &sock)
        .await
        .unwrap();
    let (shutdown, receiver) = tokio::sync::watch::channel(());
    let service = tokio::spawn(server.run(receiver));
    let client = Instance::connect(format!("unix://{}", sock.display()))
        .await
        .unwrap();
    client
        .login_account("reader", "test-password")
        .await
        .unwrap();
    Database::create(&client, key, Doc::new()).await.unwrap();
    let remote = Database::open_remote(
        &client,
        client.remote_connection().unwrap(),
        db.root_id(),
        SigKey::from_pubkey(&public),
    )
    .await
    .unwrap();
    let remote_history = Session::history(&remote).await.unwrap();
    assert_eq!(
        visible(&remote_history.conversation_path_at(&child).await.unwrap()),
        ["question-A", "answer-A", "question-C", "answer-C"]
    );

    let txn = db.new_transaction().await.unwrap();
    txn.get_settings()
        .unwrap()
        .revoke_auth_key(&public)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert!(history.conversation_paths().await.is_err());
    assert!(history.conversation_path_at(&child).await.is_err());
    assert!(remote_history.conversation_path_at(&child).await.is_err());
    assert!(
        Session::history(&db)
            .await
            .unwrap()
            .conversation_path_at(&child)
            .await
            .is_ok()
    );
    drop(shutdown);
    service.await.unwrap().unwrap();
}

#[tokio::test]
async fn registered_path_without_descriptor_never_falls_back_to_linear_history() {
    let (_instance, _user, db) = test_session_db().await;
    let txn = db.new_transaction().await.unwrap();
    let table = txn
        .get_store::<Table<SessionEntry>>("entries")
        .await
        .unwrap();
    let key = table
        .insert(SessionEntry {
            entry_type: EntryType::Message,
            sender: "user".into(),
            content: "legacy message".into(),
            timestamp: chrono::Utc::now(),
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let tip = txn.commit().await.unwrap();
    let history = Session::history(&db).await.unwrap();
    assert!(history.conversation_paths().await.unwrap().is_empty());
    assert!(
        history
            .conversation_path(&path_id(&db, ROOT))
            .await
            .is_err()
    );
    let rows = history.entries().await.unwrap();
    assert_eq!(rows[0].0.as_str(), key);
    let context = history.context().await.unwrap();
    assert_eq!(context.groups[0].entry_id(), Some(&rows[0].0));
    assert_eq!(context.entries().next().unwrap().content, "legacy message");
    assert_eq!(db.snapshot().await.unwrap(), Snapshot::from([tip]));
    Session::require_legacy_history(&db).await.unwrap();

    // Register a reserved Store without a descriptor or any path records.
    let txn = db.new_transaction().await.unwrap();
    txn.get_index()
        .await
        .unwrap()
        .set_entry(
            child_name(),
            <ConversationStore as eidetica::Registered>::type_id(),
            Doc::new(),
        )
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let history = Session::history(&db).await.unwrap();
    assert!(
        history
            .conversation_paths()
            .await
            .unwrap_err()
            .to_string()
            .contains("path Stores without their descriptor")
    );
    assert_eq!(
        (
            history.context().await.is_err(),
            Session::require_legacy_history(&db).await.is_err(),
        ),
        (true, true),
        "both ordinary context and legacy admission must refuse the malformed Session"
    );
}
