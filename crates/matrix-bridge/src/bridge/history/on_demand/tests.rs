use super::*;
use crate::bridge::attachment_tests::mock_room;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path_regex, query_param},
};

fn text(id: &str, body: &str) -> Value {
    json!({"event_id":id,"type":"m.room.message","sender":"@human:example.com","origin_server_ts":10,
        "content":{"msgtype":"m.text","body":body}})
}

fn leave() -> Value {
    json!({"event_id":"$leave","type":"m.room.member","sender":"@bot:example.com","origin_server_ts":10,
        "state_key":"@bot:example.com","content":{"membership":"leave"}})
}

async fn serve(
    http: &MockServer,
    limit: u32,
    from: Option<&str>,
    end: Option<&str>,
    chunk: Vec<Value>,
    count: u64,
) {
    let mut mock = Mock::given(method("GET"))
        .and(path_regex(r"^/_matrix/client/v3/rooms/.*/messages$"))
        .and(query_param("dir", "b"))
        .and(query_param("limit", limit.to_string()));
    mock = if let Some(token) = from {
        mock.and(query_param("from", token))
    } else {
        mock.and(|r: &wiremock::Request| !r.url.query_pairs().any(|(k, _)| k == "from"))
    };
    let mut response = json!({"start":from.unwrap_or("latest"), "chunk":chunk});
    if let Some(end) = end {
        response["end"] = json!(end);
    }
    mock.respond_with(ResponseTemplate::new(200).set_body_json(response))
        .expect(count)
        .mount(http)
        .await;
}

async fn first_page(http: &MockServer, reader: &mut Reader, head_checks: u64) -> String {
    let recent = text("$recent", "recent discussion");
    serve(
        http,
        2,
        None,
        Some("server-position"),
        vec![recent.clone(), text("$help", "!chaz help")],
        1,
    )
    .await;
    serve(
        http,
        HEAD_LIMIT,
        None,
        Some("ignored"),
        vec![recent],
        head_checks,
    )
    .await;
    let page = reader
        .query(Query {
            limit: Some(2),
            cursor: None,
            query: Some("checkpoint".into()),
        })
        .await;
    match page {
        Page::Truncated { messages, cursor } => {
            assert!(messages.is_empty(), "the latest batch has no match");
            assert_ne!(cursor, "server-position");
            cursor
        }
        other => panic!("expected no-match truncated page, got {other:?}"),
    }
}

#[tokio::test]
async fn matrix_history_search_matches_older_page_with_context_and_stops_at_boundary() {
    let mut thread_clear = text("$thread-clear", "!chaz clear");
    thread_clear["content"]["m.relates_to"] = json!({"rel_type":"m.thread", "event_id":"$root"});
    for boundary in [text("$clear", "!chaz clear"), leave()] {
        let (http, room) = mock_room().await;
        let mut reader = Reader::for_room(room.clone());
        let cursor = first_page(&http, &mut reader, 5).await;
        let mut other_scope = Reader::for_room(room);
        assert!(
            matches!(
                other_scope
                    .query(Query {
                        limit: Some(5),
                        cursor: Some(cursor.clone()),
                        query: None
                    })
                    .await,
                Page::Unavailable { .. }
            ),
            "a cursor is not a transferable room token"
        );
        serve(
            &http,
            6,
            Some("server-position"),
            Some("behind-boundary"),
            vec![
                text("$newer", "newer context"),
                thread_clear.clone(),
                text("$match", "the checkpoint is north"),
                text("$older", "older context"),
                boundary,
                text("$excluded", "another checkpoint behind the boundary"),
            ],
            2,
        )
        .await;
        for query in [Some("checkpoint".into()), None] {
            let matched = query.is_some();
            let page = reader
                .query(Query {
                    limit: Some(6),
                    cursor: Some(cursor.clone()),
                    query,
                })
                .await;
            let Page::Complete { messages } = page else {
                panic!("expected visible boundary, got {page:?}");
            };
            let ids: Vec<_> = messages.iter().map(|m| m.event_id.as_str()).collect();
            assert_eq!(ids, ["$older", "$match", "$newer"]);
            assert_eq!(messages[1].matched, matched);
            assert!(!messages[0].matched && !messages[2].matched);
        }
        http.verify().await;
    }
}

#[tokio::test]
async fn matrix_history_search_and_around_cross_the_native_fixed_carrier() -> Result<()> {
    use chaz_core::{
        runtime::ToolCallRequest,
        session::{
            EntryType, Session, SessionEntry, TurnCallIdentity, TurnTranscriptMessage,
            TurnTranscriptRecord, bind_conversational_transport,
            fixed_call::{Answer, Binding, FixedCall, Resource, Wait, allocate_root, install},
            matrix_join,
            worker_links::WorkerCallSite,
        },
        types::ConversationId,
    };
    use chrono::{TimeDelta, Utc};
    use eidetica::{
        Instance, NewAccount, PrivateKey, auth::types::SigKey, backend::database::InMemory,
    };

    let (http, room) = mock_room().await;
    let reader = Mutex::new(Reader::for_room(room.clone()));
    let window = LocalMutex::default();
    let login = room.own_user_id().to_string();
    let channel = room.room_id().to_string();
    let tool = "matrix__history";
    let (_instance, mut account) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("history-probe", "fixture-only"),
    )
    .await?;
    let admin = account.get_default_key()?;
    let db = allocate_root(&mut account, &admin).await?;
    let journal = tempfile::tempdir()?;
    let journal_path = journal.path().join("private-history-journal");
    let requester = account
        .import_private_key(PrivateKey::generate(), Some("executor"))
        .await?;
    let fulfiller = account
        .import_private_key(PrivateKey::generate(), Some("bridge"))
        .await?;
    let binding = Binding::provision(
        &journal_path,
        db.root_id().clone(),
        Resource {
            transport: "matrix".into(),
            login: login.clone(),
            channel: channel.clone(),
            operation: tool.into(),
        },
        requester.clone(),
        fulfiller.clone(),
    )?;
    install(&db, &binding).await?;
    bind_conversational_transport(&db, "matrix", &login, &channel).await?;
    matrix_join::record(&db, &channel, "$previous-join").await?;
    matrix_join::record(&db, &channel, &current_join(&room).await?).await?;
    for key in [&requester, &fulfiller] {
        account
            .map_key(key, db.root_id(), SigKey::from_pubkey(key))
            .await?;
    }
    let mut session = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
    let request_id = session
        .add_entry(SessionEntry {
            sender: "fixture-human".into(),
            content: "where was the checkpoint?".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await?;
    let attempt = session.start_turn_attempt(request_id.clone()).await?;
    let context = db.snapshot().await?;
    let recent = text("$recent", "recent discussion");
    let after = text("$newer", "after the checkpoint was announced");
    let hit = text("$match", "agreed code is moss-green");
    let before = text("$older", "before the decision");
    serve(
        &http,
        2,
        None,
        Some("server-pos-1"),
        vec![recent.clone()],
        1,
    )
    .await;
    serve(&http, HEAD_LIMIT, None, None, vec![recent], 8).await;
    serve(
        &http,
        5,
        Some("server-pos-1"),
        Some("behind-previous-join"),
        vec![
            after,
            hit,
            before,
            text("$previous-join", "opaque marker"),
            text("$excluded", "must not cross the saved join"),
        ],
        2,
    )
    .await;
    let mut cursor = None;
    for n in 0..3 {
        let args = json!({"limit":if n == 0 {2} else {5}, "cursor":cursor,
            "query": if n < 2 {Some("moss-green")} else {None} });
        let call = WorkerCallSite {
            request_id: request_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            execution_id: Some("original-branch".into()),
            agent: "fixture".into(),
            model_sequence: n,
            call_index: 0,
            call_id: format!("history-{n}"),
        };
        session
            .append_turn_transcript(
                TurnTranscriptRecord {
                    request_id: request_id.clone(),
                    attempt_id: attempt.attempt_id.clone(),
                    sequence: n * 2,
                    timestamp: Utc::now(),
                    identity: Some(TurnCallIdentity {
                        agent: call.agent.clone(),
                        requested_model: "no-model-transport".into(),
                        execution_id: call.execution_id.clone(),
                    }),
                    message: TurnTranscriptMessage::ModelResponse {
                        model_sequence: n,
                        content: None,
                        terminal: false,
                        metadata: None,
                        provider_extra: Default::default(),
                        tool_calls: vec![ToolCallRequest {
                            id: call.call_id.clone(),
                            name: tool.into(),
                            arguments: args.to_string(),
                        }],
                    },
                },
                Vec::new(),
            )
            .await?;
        let mut executor = FixedCall::open(&account, binding.clone(), &requester).await?;
        executor
            .issue(
                call.clone(),
                args.to_string(),
                context.clone(),
                Utc::now() + TimeDelta::seconds(30),
            )
            .await
            .expect("issue exact Matrix request");
        drop(executor);
        let bridge = FixedCall::open(&account, binding.clone(), &fulfiller).await?;
        assert!(matches!(
            Reader::reconcile(&reader, &bridge, &journal_path, &window).await?,
            Some(Answer::Reply(_))
        ));
        let mut executor = FixedCall::open(&account, binding.clone(), &requester).await?;
        let recovered = executor
            .pending_call(&request_id, &attempt.attempt_id)
            .await?
            .unwrap();
        assert_eq!(recovered, call);
        let Wait::Paired(Answer::Reply(result)) = executor.resume(&recovered).await? else {
            anyhow::bail!("fixture did not recover the exact wait");
        };
        assert_eq!(executor.resume(&recovered).await?, Wait::Settled);
        assert!(!result.contains("server-pos-1"));
        let page: Value = serde_json::from_str(&result)?;
        if n == 0 {
            assert_eq!(page["status"], "truncated");
            assert_eq!(page["messages"], json!([]));
            cursor = page["cursor"].as_str().map(str::to_owned);
            assert!(cursor.is_some());
        } else {
            assert_eq!(page["status"], "complete");
            let ids: Vec<_> = page["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["event_id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, ["$older", "$match", "$newer"]);
            assert_eq!(page["messages"][1]["matched"], n == 1);
        }
    }
    let reopened = Session::new(ConversationId(db.root_id().to_string()), db).await;
    assert_eq!(reopened.entries().len(), 1);
    assert_eq!(
        reopened.turn_transcript(&attempt.attempt_id).await?.len(),
        6
    );
    http.verify().await;
    Ok(())
}

#[tokio::test]
async fn matrix_history_new_clear_closes_a_saved_cursor_without_fetching_it() -> Result<()> {
    let (http, room) = mock_room().await;
    let mut reader = Reader::for_room(room);
    let cursor = first_page(&http, &mut reader, 1).await;
    let position = &reader.cursors.front().expect("cursor position").1;
    let window = Window {
        join: position.join.clone(),
        previous_join: position.previous_join.clone(),
        cut: position.cut,
        anchor: Some(position.head.clone()),
    };
    http.verify().await;
    http.reset().await;
    serve(
        &http,
        HEAD_LIMIT,
        None,
        None,
        vec![
            text("$clear", "!chaz clear"),
            text("$recent", "recent discussion"),
        ],
        2,
    )
    .await;
    assert!(
        !reader.check_window(&window).await?,
        "a fresh journal result must not publish across a new clear"
    );
    let page = reader
        .query(Query {
            limit: Some(5),
            cursor: Some(cursor),
            query: None,
        })
        .await;
    assert!(matches!(page, Page::Complete { messages } if messages.is_empty()));
    assert_eq!(http.received_requests().await.unwrap().len(), 2);
    http.verify().await;
    Ok(())
}

#[tokio::test]
async fn matrix_history_local_close_invalidates_cursor_without_a_visible_marker() {
    let (http, room) = mock_room().await;
    let mut reader = Reader::for_room(room);
    let cursor = first_page(&http, &mut reader, 1).await;
    http.verify().await;
    http.reset().await;

    let mut window = LocalWindow::default();
    window.observed += 1;
    assert_eq!(window.current(), None, "pending close cannot publish");
    window.signed = window.observed;
    let (page, _) = reader
        .fetch(
            Query {
                limit: None,
                cursor: Some(cursor),
                query: None,
            },
            window.current().unwrap(),
            None,
        )
        .await;
    assert!(matches!(page, Page::Unavailable { .. }));
    assert!(
        !http
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path().ends_with("/messages")),
        "a bridge-observed close must reject the old cursor before pagination"
    );
}

#[tokio::test]
async fn matrix_history_withholding_and_failed_fetch_are_not_complete() {
    let (http, room) = mock_room().await;
    let mut reader = Reader::for_room(room);
    serve(
        &http,
        DEFAULT_LIMIT,
        None,
        Some("not-proof-of-visible-history"),
        vec![],
        1,
    )
    .await;
    let got = reader.query(serde_json::from_str("{}").unwrap()).await;
    assert!(matches!(got, Page::Unavailable { .. }));
    assert!(serde_json::to_value(got).unwrap().get("messages").is_none());
    http.verify().await;
    http.reset().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/_matrix/client/v3/rooms/.*/messages$"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_json(json!({"errcode":"M_FORBIDDEN", "error":"not authorized"})),
        )
        .expect(1)
        .mount(&http)
        .await;
    assert!(matches!(
        reader.query(serde_json::from_str("{}").unwrap()).await,
        Page::Unavailable { .. }
    ));
    http.verify().await;
}
