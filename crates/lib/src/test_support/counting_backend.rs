//! An in-memory backend that counts raw Entry reads.
//!
//! Every method delegates to the native `InMemory` backend unchanged, including
//! the methods with trait defaults, so the fixture keeps native cached-state and
//! traversal behavior. Raw `get` calls, activity-table reads and per-store view
//! resolutions are observed separately: a resolution can reuse native
//! materialization without reading raw history. Service tests count
//! authenticated RPC frames as well.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use eidetica::{
    AccountSession, Instance, NewAccount,
    backend::{
        BackendImpl, InstanceMetadata, InstanceSecrets, Reachability, RecordMutations, RecordPage,
        RecordRange, RecordView, StagingToken, StoreStateRequest, VerificationStatus,
        database::InMemory,
    },
    entry::{Entry, ID},
    snapshot::Snapshot,
};

struct PauseAfterPromotion {
    entry: ID,
    reached: tokio::sync::oneshot::Sender<()>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

#[derive(Clone, Default)]
pub(crate) struct EntryReads(
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<std::sync::Mutex<std::collections::BTreeMap<String, usize>>>,
    Arc<std::sync::Mutex<Option<String>>>,
    Arc<std::sync::Mutex<Option<PauseAfterPromotion>>>,
    Arc<AtomicUsize>,
);

impl EntryReads {
    /// Pause after storing a real promotion but before the verifier can publish it.
    #[allow(dead_code)] // Used by the TUI tests that include this fixture.
    pub(crate) fn pause_after_promotion(
        &self,
        entry: ID,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, at_promotion) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        *self.4.lock().unwrap() = Some(PauseAfterPromotion {
            entry,
            reached,
            resume,
        });
        (at_promotion, release)
    }

    /// Inject a missing backend resource only at one store's state resolution.
    #[allow(dead_code)] // This fixture is also included by the binary's tests.
    pub(crate) fn fail_store_reads(&self, store: Option<&str>) {
        *self.3.lock().unwrap() = store.map(str::to_owned);
    }

    pub(crate) fn activity_tables(&self) -> usize {
        self.1.load(Ordering::SeqCst)
    }

    pub(crate) fn tables(&self) -> std::collections::BTreeMap<String, usize> {
        self.2.lock().unwrap().clone()
    }

    pub(crate) fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    #[allow(dead_code)] // This fixture is also included by binary tests.
    pub(crate) fn historical_traversals(&self) -> usize {
        self.5.load(Ordering::SeqCst)
    }
}

struct Counting {
    inner: InMemory,
    reads: EntryReads,
}

/// Fresh one-user instance whose backend counts raw Entry reads.
pub(crate) async fn counting_eidetica() -> (Instance, AccountSession, EntryReads) {
    let reads = EntryReads::default();
    let (instance, user) = Instance::create_backend(
        Box::new(Counting {
            inner: InMemory::new(),
            reads: reads.clone(),
        }),
        NewAccount::with_password("test", "test-password"),
    )
    .await
    .unwrap();
    (instance, user, reads)
}

#[async_trait::async_trait]
impl BackendImpl for Counting {
    fn supports_private_cache_admission(&self) -> bool {
        self.inner.supports_private_cache_admission()
    }

    async fn local_account_record(&self, name: &str) -> eidetica::Result<Option<Vec<u8>>> {
        self.inner.local_account_record(name).await
    }
    async fn compare_exchange_local_account_record(
        &self,
        name: &str,
        expected: Option<&[u8]>,
        replacement: &[u8],
    ) -> eidetica::Result<bool> {
        self.inner
            .compare_exchange_local_account_record(name, expected, replacement)
            .await
    }
    async fn local_account_names(&self) -> eidetica::Result<Vec<String>> {
        self.inner.local_account_names().await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    async fn get(&self, id: &ID) -> eidetica::Result<Entry> {
        self.reads.0.fetch_add(1, Ordering::SeqCst);
        self.inner.get(id).await
    }
    async fn get_verification_status(&self, id: &ID) -> eidetica::Result<VerificationStatus> {
        self.inner.get_verification_status(id).await
    }
    async fn put(&self, entry: Entry) -> eidetica::Result<()> {
        self.inner.put(entry).await
    }
    async fn update_verification_status(
        &self,
        id: &ID,
        status: VerificationStatus,
    ) -> eidetica::Result<()> {
        self.inner.update_verification_status(id, status).await?;
        let pause = self
            .reads
            .4
            .lock()
            .unwrap()
            .take_if(|p| status == VerificationStatus::Verified && p.entry == *id);
        if let Some(pause) = pause {
            let _ = pause.reached.send(());
            let _ = pause.resume.await;
        }
        Ok(())
    }
    async fn get_entries_by_verification_status(
        &self,
        status: VerificationStatus,
    ) -> eidetica::Result<Vec<ID>> {
        self.inner.get_entries_by_verification_status(status).await
    }
    async fn snapshot(&self, tree: &ID) -> eidetica::Result<Snapshot> {
        self.inner.snapshot(tree).await
    }
    async fn non_failed_snapshot(&self, tree: &ID) -> eidetica::Result<Snapshot> {
        self.inner.non_failed_snapshot(tree).await
    }
    async fn store_snapshot(&self, tree: &ID, store: &str) -> eidetica::Result<Snapshot> {
        self.inner.store_snapshot(tree, store).await
    }
    async fn try_verified_store_boundary(
        &self,
        tree: &ID,
        store: &str,
    ) -> eidetica::Result<Option<(Snapshot, Snapshot)>> {
        self.inner.try_verified_store_boundary(tree, store).await
    }
    async fn store_snapshot_at(
        &self,
        tree: &ID,
        store: &str,
        snapshot: &Snapshot,
    ) -> eidetica::Result<Snapshot> {
        self.reads.5.fetch_add(1, Ordering::SeqCst);
        self.inner.store_snapshot_at(tree, store, snapshot).await
    }
    async fn all_roots(&self) -> eidetica::Result<Vec<ID>> {
        self.inner.all_roots().await
    }
    async fn find_merge_base(
        &self,
        tree: &ID,
        store: &str,
        entry_ids: &[ID],
    ) -> eidetica::Result<Option<ID>> {
        self.inner.find_merge_base(tree, store, entry_ids).await
    }
    async fn get_tree(&self, tree: &ID) -> eidetica::Result<Vec<Entry>> {
        self.reads.5.fetch_add(1, Ordering::SeqCst);
        self.inner.get_tree(tree).await
    }
    async fn get_store(&self, tree: &ID, store: &str) -> eidetica::Result<Vec<Entry>> {
        self.reads.5.fetch_add(1, Ordering::SeqCst);
        self.inner.get_store(tree, store).await
    }
    async fn get_tree_from_tips(&self, tree: &ID, tips: &[ID]) -> eidetica::Result<Vec<Entry>> {
        self.reads.5.fetch_add(1, Ordering::SeqCst);
        self.inner.get_tree_from_tips(tree, tips).await
    }
    async fn check_targets_reachable_from(
        &self,
        tree: &ID,
        from: &[ID],
        targets: &[ID],
    ) -> eidetica::Result<Reachability> {
        self.inner
            .check_targets_reachable_from(tree, from, targets)
            .await
    }
    async fn store_at(
        &self,
        tree: &ID,
        store: &str,
        snapshot: &Snapshot,
    ) -> eidetica::Result<Vec<Entry>> {
        self.reads.5.fetch_add(1, Ordering::SeqCst);
        self.inner.store_at(tree, store, snapshot).await
    }
    async fn get_sorted_store_parents(
        &self,
        tree: &ID,
        id: &ID,
        store: &str,
    ) -> eidetica::Result<Vec<ID>> {
        self.inner.get_sorted_store_parents(tree, id, store).await
    }
    async fn get_path_from_to(
        &self,
        tree: &ID,
        store: &str,
        from: Option<&ID>,
        to: &[ID],
    ) -> eidetica::Result<Vec<ID>> {
        self.inner.get_path_from_to(tree, store, from, to).await
    }
    async fn get_instance_metadata(&self) -> eidetica::Result<Option<InstanceMetadata>> {
        self.inner.get_instance_metadata().await
    }
    async fn set_instance_metadata(&self, metadata: &InstanceMetadata) -> eidetica::Result<()> {
        self.inner.set_instance_metadata(metadata).await
    }
    async fn get_instance_secrets(&self) -> eidetica::Result<Option<InstanceSecrets>> {
        self.inner.get_instance_secrets().await
    }
    async fn set_instance_secrets(&self, secrets: &InstanceSecrets) -> eidetica::Result<()> {
        self.inner.set_instance_secrets(secrets).await
    }
    async fn resolve_store_state(
        &self,
        request: &StoreStateRequest,
    ) -> eidetica::Result<Option<RecordView>> {
        if self.reads.3.lock().unwrap().as_deref() == Some(request.store.as_str()) {
            return Err(eidetica::backend::errors::BackendError::EntryNotFound {
                id: request.database.clone(),
            }
            .into());
        }
        if matches!(request.store.as_str(), "turn_attempts" | "turn_activity") {
            self.reads.1.fetch_add(1, Ordering::SeqCst);
        }
        *self
            .reads
            .2
            .lock()
            .unwrap()
            .entry(request.store.clone())
            .or_default() += 1;
        self.inner.resolve_store_state(request).await
    }
    async fn begin_store_state_staging(
        &self,
        request: StoreStateRequest,
    ) -> eidetica::Result<StagingToken> {
        self.inner.begin_store_state_staging(request).await
    }
    async fn stage_store_state_records(
        &self,
        token: &StagingToken,
        mutations: RecordMutations,
    ) -> eidetica::Result<()> {
        self.inner.stage_store_state_records(token, mutations).await
    }
    async fn publish_store_state(&self, token: StagingToken) -> eidetica::Result<RecordView> {
        self.inner.publish_store_state(token).await
    }
    async fn abort_store_state(&self, token: StagingToken) -> eidetica::Result<()> {
        self.inner.abort_store_state(token).await
    }
    async fn store_state_record_get(
        &self,
        view: &RecordView,
        key: &[u8],
    ) -> eidetica::Result<Option<Vec<u8>>> {
        self.inner.store_state_record_get(view, key).await
    }
    async fn store_state_record_scan(
        &self,
        view: &RecordView,
        range: &RecordRange,
        after: Option<&[u8]>,
        limit: usize,
    ) -> eidetica::Result<RecordPage> {
        self.inner
            .store_state_record_scan(view, range, after, limit)
            .await
    }
    async fn clear_derived_store_state(&self) -> eidetica::Result<()> {
        self.inner.clear_derived_store_state().await
    }
    async fn reset_local_verification(&self) -> eidetica::Result<()> {
        self.inner.reset_local_verification().await
    }
}
