use super::*;
use chaz_core::{server::BuiltServer, session::PathFixture};
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path},
};

async fn open_client(
    built: &BuiltServer,
    backend: &BackendManager,
    db: &Database,
    root: &Path,
    profile: &str,
) -> (App, presentation::Sender) {
    let bookmarks = Bookmarks::for_profile(Some(root.into()), &root.join(profile));
    let (notify, _) = presentation::channel_with_bookmarks(bookmarks);
    let (approvals, _) = mpsc::channel(8);
    let tab = Box::pin(open_live_tab(
        built.server.clone(),
        backend.clone(),
        db.clone(),
        approvals,
        notify.clone(),
    ))
    .await
    .unwrap();
    (App::new(HashSet::new(), tab), notify)
}

fn screen(app: &mut App, built: &BuiltServer, backend: &BackendManager) -> String {
    let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
    terminal
        .draw(|frame| view::ui(frame, app, &built.server, backend, &Config::default()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn key(
    app: &mut App,
    code: KeyCode,
    built: &BuiltServer,
    backend: &BackendManager,
    notify: &presentation::Sender,
) {
    let event = KeyEvent::new(code, KeyModifiers::NONE);
    let action = match input::handle_overlay_key(app, event) {
        input::OverlayKey::NotConsumed => input::handle_chat_key(app, event),
        input::OverlayKey::Chat(action) => Some(action),
        _ => None,
    };
    if let Some(action) = action {
        let (approvals, _) = mpsc::channel(8);
        let (models, _) = mpsc::channel(4);
        handle_chat_action(
            action,
            app,
            &built.server,
            backend,
            &built.secret_store,
            &approvals,
            notify,
            &models,
        );
    }
}

fn enter(
    app: &mut App,
    text: &str,
    built: &BuiltServer,
    backend: &BackendManager,
    notify: &presentation::Sender,
) {
    app.input = text.into();
    app.cursor = text.len();
    key(app, KeyCode::Enter, built, backend, notify);
}

async fn finish(app: &mut App) {
    let completion =
        tokio::time::timeout(std::time::Duration::from_secs(20), app.operations.recv())
            .await
            .unwrap()
            .unwrap();
    operations::apply(app, completion);
    assert!(
        app.operations.indicator().is_empty(),
        "{}",
        app.operations.indicator()
    );
}

#[tokio::test]
async fn tui_branch_browsing_and_reopen_preserve_path_and_provider_context() {
    Box::pin(async {
        let root = tempfile::tempdir().unwrap();
        let built = super::super::transition_tests::runtime(root.path()).await;
        let backend = BackendManager::new(&None, built.secret_store.clone());
        let stub = MockServer::start().await;
        Mock::given(method("POST")).and(path("/chat/completions")).respond_with(|request: &Request| {
            let body: Value = request.body_json().unwrap();
            let input = body["messages"].as_array().unwrap().iter().rfind(|row| row["role"] == "user").unwrap()["content"].as_str().unwrap();
            assert!(matches!(input, "A question" | "B question" | "C question" | "B followup" | "C followup"), "unexpected input: {input}");
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "branch-response", "model":"branch-fixture", "choices": [{"index":0,"message":{"role":"assistant","content":input.replace("question", "reply").replace("followup", "extended")},"finish_reason":"stop"}],"usage":{"prompt_tokens":15,"completion_tokens":3,"total_tokens":18}
            }))
        }).mount(&stub).await;
        let writer = Arc::new(PathFixture::fresh(*stub.address()).await.unwrap());
        let db = writer.database();
        let a = writer.send(db.snapshot().await.unwrap(), None, "A question".into()).await.unwrap();
        let b = writer.send(db.snapshot().await.unwrap(), Some(a.clone()), "B question".into()).await.unwrap();
        let initial = db.snapshot().await.unwrap();
        let (mut app, notify) = open_client(&built, &backend, db, root.path(), "first.yaml").await;
        let (mut other, other_notify) = open_client(&built, &backend, db, root.path(), "second.yaml").await;
        app.branch_fixture = Some(writer.clone());
        enter(&mut other, "/branch", &built, &backend, &other_notify);
        key(&mut other, KeyCode::Enter, &built, &backend, &other_notify);
        finish(&mut other).await;
        enter(&mut other, "not sent", &built, &backend, &other_notify);
        assert!(other.operations.indicator().contains("Path writing is disabled"));
        assert_eq!(other.input, "not sent");
        assert!(!other.operations.is_pending());
        other.input.clear();
        other.cursor = 0;
        input::handle_paste(&mut other, "/quit".into());
        key(&mut other, KeyCode::Home, &built, &backend, &other_notify);
        for _ in 0..2 {
            key(&mut other, KeyCode::Enter, &built, &backend, &other_notify);
            assert_eq!((&*other.input, other.cursor), ("/quit", 0));
            assert!(!other.should_quit && !other.operations.is_pending());
        }
        other.input.clear();
        other.paste = Default::default();

        // At this point only B is a tip. A wrong saved point must not use
        // the otherwise valid singleton default.
        let check = Bookmarks::for_profile(Some(root.path().into()), &root.path().join("unselected.yaml"));
        let mut missing = b.clone();
        missing.reply.index += 1;
        check.save(&missing).unwrap();
        let (mut stale, stale_notify) = open_client(&built, &backend, db, root.path(), "unselected.yaml").await;
        stale.branch_fixture = Some(writer.clone());
        let frontier = db.snapshot().await.unwrap();
        enter(&mut stale, "not sent", &built, &backend, &stale_notify);
        assert!(stale.operations.indicator().contains("Reselect"));
        assert_eq!(stale.input, "not sent");
        assert!(!stale.operations.is_pending());
        assert_eq!(db.snapshot().await.unwrap(), frontier);
        assert_eq!(stub.received_requests().await.unwrap().len(), 2);

        enter(&mut app, "/branch", &built, &backend, &notify);
        let pick = screen(&mut app, &built, &backend);
        assert!(pick.contains("A reply") && pick.contains("B reply [tip] [viewing]"), "{pick}");
        key(&mut app, KeyCode::Up, &built, &backend, &notify);
        key(&mut app, KeyCode::Esc, &built, &backend, &notify);
        assert!(screen(&mut app, &built, &backend).contains("B reply"));
        enter(&mut app, "/branch", &built, &backend, &notify);
        key(&mut app, KeyCode::Up, &built, &backend, &notify);
        key(&mut app, KeyCode::Enter, &built, &backend, &notify);
        finish(&mut app).await;
        let only_a = screen(&mut app, &built, &backend);
        assert!(only_a.contains("A reply") && !only_a.contains("B reply"), "{only_a}");
        assert_eq!(db.snapshot().await.unwrap(), initial);
        assert_eq!(stub.received_requests().await.unwrap().len(), 2);

        enter(&mut app, "C question", &built, &backend, &notify);
        finish(&mut app).await;
        let c = app.active().live.branch.as_ref().unwrap().selected.clone().unwrap();
        assert_ne!(b.path, c.path);
        assert_eq!(db.root_id(), &c.path.database);

        // Submit from the other client's cached B view before consuming its
        // native refresh. The writer must not rebind the request to C (or B
        // under a different frontier), and must not run the stub.
        let after_c = db.snapshot().await.unwrap();
        other.branch_fixture = Some(writer.clone());
        enter(&mut other, "not sent", &built, &backend, &other_notify);
        let completion = other.operations.recv().await.unwrap();
        operations::apply(&mut other, completion);
        assert!(other.operations.indicator().contains("stale path selection"));
        assert_eq!(db.snapshot().await.unwrap(), after_c);
        assert_eq!(stub.received_requests().await.unwrap().len(), 3);
        drop(app);
        notify.drain().await;

        let (mut app, notify) = open_client(&built, &backend, db, root.path(), "first.yaml").await;
        assert_eq!(app.active().live.branch.as_ref().unwrap().selected.as_ref(), Some(&c));
        assert_eq!(other.active().live.branch.as_ref().unwrap().selected.as_ref(), Some(&b));
        let (mut second_reopen, second_notify) = open_client(&built, &backend, db, root.path(), "second.yaml").await;
        let second = screen(&mut second_reopen, &built, &backend);
        assert!(second.contains("B reply") && !second.contains("C reply"), "{second}");
        enter(&mut app, "/branch", &built, &backend, &notify);
        let both = screen(&mut app, &built, &backend);
        assert!(both.contains("B reply [tip]") && both.contains("C reply [tip] [viewing]"), "{both}");
        key(&mut app, KeyCode::Esc, &built, &backend, &notify);
        let only_c = screen(&mut app, &built, &backend);
        assert!(only_c.contains("A reply") && only_c.contains("C reply") && !only_c.contains("B reply"), "{only_c}");
        app.branch_fixture = Some(writer.clone());
        enter(&mut app, "C followup", &built, &backend, &notify);
        finish(&mut app).await;
        enter(&mut app, "/branch", &built, &backend, &notify);
        let view = app.active().live.branch.as_ref().unwrap();
        let b_index = view.replies.iter().position(|r| r.point == b).unwrap();
        let index_c = view.replies.iter().position(|r| view.selected.as_ref() == Some(&r.point)).unwrap();
        for _ in b_index.min(index_c)..b_index.max(index_c) {
            key(&mut app, if b_index < index_c { KeyCode::Up } else { KeyCode::Down }, &built, &backend, &notify);
        }
        key(&mut app, KeyCode::Enter, &built, &backend, &notify);
        finish(&mut app).await;
        enter(&mut app, "B followup", &built, &backend, &notify);
        finish(&mut app).await;
        let on_b = screen(&mut app, &built, &backend);
        assert!(on_b.contains("B extended") && !on_b.contains("C reply"), "{on_b}");
        assert_eq!(Session::history(db).await.unwrap().conversation_paths().await.unwrap().len(), 2);

        let requests = stub.received_requests().await.unwrap();
        assert_eq!(requests.len(), 5);
        let wire: Vec<_> = requests.iter().map(|r| {
            assert_eq!(r.headers["authorization"], "Bearer fixture-only");
            r.body_json::<Value>().unwrap()["messages"].to_string()
        }).collect();
        assert!(wire[2].contains("A reply") && !wire[2].contains("B reply"), "{}", wire[2]);
        assert!(wire[3].contains("C reply") && !wire[3].contains("B reply"), "{}", wire[3]);
        assert!(wire[4].contains("B reply") && !wire[4].contains("C reply"), "{}", wire[4]);

        drop((app, other, second_reopen, stale));
        for sender in [notify, other_notify, second_notify, stale_notify] { sender.drain().await; }
        built.shutdown().await;
    }).await;
}
