use super::*;
use crate::{
    cache::CacheOptions,
    config::{ReasoningControl, ReasoningEffort},
    session::conversation::{
        atom,
        settings::{Execution, Output, STORE, Settings, read_result},
    },
};
use eidetica::{
    auth::{AuthKey, SigKey, crypto::generate_keypair, types::Permission},
    database::DatabaseKey,
};

fn assert_delta(entry: &Entry, fields: usize) {
    assert_eq!(entry.in_subtree(STORE), fields != 0, "{}", entry.id());
    if fields != 0 {
        let delta = atom::decode_doc(entry.data(STORE).unwrap()).unwrap();
        assert_eq!(delta.len(), fields, "{}", entry.id());
        // Count the full signed Doc too: len() hides tombstones.
        let raw = serde_json::to_value(delta).unwrap();
        assert_eq!(raw["children"].as_object().unwrap().len(), fields);
    }
}

#[tokio::test]
async fn pinned_fixture_sparse_settings_reopen_preserves_parent_and_signer_scope() {
    let disk = tempfile::tempdir().unwrap();
    let (instance, db) = sqlite_fixture_db(&disk).await;
    let first = agent(&instance, "first", A).await;
    let other = agent(&instance, "other", OTHER).await;
    let session = session(&db).await;
    Session::fixture_join_agent(&session, &first).await.unwrap();
    Session::fixture_join_agent(&session, &other).await.unwrap();
    let (first_id, other_id) = (first.id(), other.id());

    let (x_key, x) = generate_keypair();
    let (y_key, y) = generate_keypair();
    let txn = db.new_transaction().await.unwrap();
    for public in [&x, &y] {
        txn.get_settings()
            .unwrap()
            .set_auth_key(public, AuthKey::active(None, Permission::Write(10)))
            .await
            .unwrap();
    }
    txn.commit().await.unwrap();
    let x_db = db
        .clone()
        .with_key(DatabaseKey::with_identity(x_key, SigKey::from_pubkey(&x)));
    let y_db = db
        .clone()
        .with_key(DatabaseKey::with_identity(y_key, SigKey::from_pubkey(&y)));
    assert_eq!(x_db.auth_identity(), Some(&SigKey::from_pubkey(&x)));
    assert_eq!(y_db.auth_identity(), Some(&SigKey::from_pubkey(&y)));
    assert_ne!(x, y);

    let o = Settings {
        candidate_id: "o".into(),
        requested_model: "o-model".into(),
        reasoning: None,
        output: Some(Output::MaxTokens(4_000)),
        window: Some(1_000_000),
        context_ceiling: 200_000,
        output_reserve: 4_000,
        cache: CacheOptions::default(),
    };
    let t = Settings {
        candidate_id: "t".into(),
        requested_model: "t-model".into(),
        reasoning: Some(ReasoningControl::Object(ReasoningEffort::None)),
        window: Some(128_000),
        context_ceiling: 128_000,
        ..o.clone()
    };
    let reset = Settings {
        reasoning: None,
        ..t.clone()
    };

    let x_o = Execution::begin(&x_db, &first_id)
        .await
        .unwrap()
        .finish(&o)
        .await
        .unwrap();
    let retained = Execution::begin(&x_db, &first_id).await.unwrap();
    let x_t = Execution::begin(&x_db, &first_id)
        .await
        .unwrap()
        .finish(&t)
        .await
        .unwrap();
    let x_retained_o = retained.finish(&o).await.unwrap();
    let o_parents = Snapshot::from([x_o.clone()]);
    for id in [&x_t, &x_retained_o] {
        let entry = db.get_entry(id).await.unwrap();
        assert_eq!(Snapshot::from(entry.parents().unwrap()), o_parents);
    }

    // Y observes both siblings but starts its own settings history.
    let y_o = Execution::begin(&y_db, &first_id)
        .await
        .unwrap()
        .finish(&o)
        .await
        .unwrap();
    assert_eq!(
        Snapshot::from(db.get_entry(&y_o).await.unwrap().parents().unwrap()),
        Snapshot::from([x_t.clone(), x_retained_o.clone()]),
    );
    let x_unchanged_t = Execution::begin(&x_db, &first_id)
        .await
        .unwrap()
        .finish(&t)
        .await
        .unwrap();
    let x_reset = Execution::begin(&x_db, &first_id)
        .await
        .unwrap()
        .finish(&reset)
        .await
        .unwrap();
    let x_other_o = Execution::begin(&x_db, &other_id)
        .await
        .unwrap()
        .finish(&o)
        .await
        .unwrap();

    let root = db.root_id().clone();
    drop((session, first, other, x_db, y_db, db, instance));
    let instance = reopen(&disk).await;
    let account = instance
        .login_account("test", "test-password")
        .await
        .unwrap();
    let reopened = account.open_database(&root).await.unwrap();
    let results = [
        (x_o, &first_id, &x, &o, 8),
        (x_t, &first_id, &x, &t, 5),
        (x_retained_o, &first_id, &x, &o, 0),
        (y_o, &first_id, &y, &o, 8),
        (x_unchanged_t, &first_id, &x, &t, 0),
        (x_reset, &first_id, &x, &reset, 1),
        (x_other_o, &other_id, &x, &o, 8),
    ];
    for (id, agent, signer, settings, fields) in results {
        let entry = reopened.get_entry(&id).await.unwrap();
        assert_eq!(entry.auth().key, SigKey::from_pubkey(signer), "{id}");
        assert_delta(&entry, fields);
        let actual = read_result(&reopened, &id, agent).await.unwrap();
        assert_eq!((&actual.0, &actual.1), (signer, settings), "{id}");
    }
}
