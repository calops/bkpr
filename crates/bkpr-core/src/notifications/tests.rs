use super::*;
use bkpr_protocol::{
    ChannelAttentionKind, HarnessKind, Notification, NotificationKind, NotificationScope,
    NotificationSource, ProcessIdentity, SessionInfo, SessionNotificationSource,
    channels::{ChannelId, MessageId},
};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::atomic::AtomicBool,
};

fn root() -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = directory
        .path()
        .canonicalize()
        .unwrap()
        .join("notifications");
    (directory, root)
}
fn store(root: &Path) -> storage::Store {
    match storage::Store::open(root).unwrap() {
        storage::Opened::Ready(store) => store,
        storage::Opened::Unavailable(_) => panic!("fixture store unexpectedly unavailable"),
    }
}
trait ServiceAttention {
    fn record_channel_attention(
        &self,
        source: ChannelNotificationSource,
        observed_at_ms: u64,
        is_connected: &dyn Fn() -> bool,
    ) -> Result<()>;
}
impl ServiceAttention for NotificationService {
    fn record_channel_attention(
        &self,
        source: ChannelNotificationSource,
        observed_at_ms: u64,
        is_connected: &dyn Fn() -> bool,
    ) -> Result<()> {
        self.record_channel_attention_with_content(
            source,
            NotificationContent::default(),
            observed_at_ms,
            is_connected,
        )
    }
}
trait StoreAttention {
    fn record_channel_attention(
        &mut self,
        source: ChannelNotificationSource,
        observed_at_ms: u64,
        now: u64,
    ) -> Result<bool>;
}
impl StoreAttention for storage::Store {
    fn record_channel_attention(
        &mut self,
        source: ChannelNotificationSource,
        observed_at_ms: u64,
        now: u64,
    ) -> Result<bool> {
        self.record_channel_attention_with_content(
            source,
            NotificationContent::default(),
            observed_at_ms,
            now,
        )
    }
}
fn source() -> PaneNotificationSource {
    PaneNotificationSource {
        session: SessionInfo {
            name: "test".into(),
            session_id: "session-a".into(),
            daemon_id: "host-a".into(),
            session_instance_id: "opening-a".into(),
        },
        workspace_id: Some("workspace-a".into()),
        window_id: Some("window-a".into()),
        pane_id: "pane-a".into(),
        harness: HarnessKind::Omp,
        process: ProcessIdentity {
            pid: 42,
            birth: "birth-a".into(),
        },
        launch_id: Some("launch-a".into()),
        binding_generation: Some(1),
    }
}
pub(super) fn channel_source(
    message_id: &str,
    intent: ChannelAttentionKind,
) -> ChannelNotificationSource {
    ChannelNotificationSource {
        session: source().session,
        workspace_id: "workspace-a".into(),
        channel_id: ChannelId("channel-a".into()),
        message_id: MessageId(message_id.into()),
        sequence: 1,
        intent,
    }
}

fn observation(state: Option<&str>) -> NotificationObservation {
    NotificationObservation {
        source: source(),
        state: state.map(str::to_owned),
        kind: (state == Some("blocked")).then(|| "question".into()),
        observed_at_ms: now_ms(),
        content: NotificationContent::default(),
    }
}
fn health() -> NotificationHealth {
    NotificationHealth {
        healthy: true,
        error: None,
        dropped_observations: 0,
        retained: 0,
    }
}
fn page(store: &mut storage::Store, after: Option<&NotificationCursor>) -> NotificationPage {
    store
        .page(
            &NotificationQuery::default(),
            after,
            false,
            now_ms(),
            health(),
        )
        .unwrap()
}
fn inspect(service: &NotificationService) -> NotificationPage {
    inspect_query(service, NotificationQuery::default())
}

fn channel_query() -> NotificationQuery {
    NotificationQuery {
        include_channel_attention: true,
        include_session_aggregates: true,
        ..Default::default()
    }
}

fn inspect_query(service: &NotificationService, query: NotificationQuery) -> NotificationPage {
    serde_json::from_value(
        service
            .request(
                NotificationRequest::Inspect { query, after: None },
                None,
                &|| true,
            )
            .unwrap()
            .into_json()
            .unwrap(),
    )
    .unwrap()
}
fn pause(service: &NotificationService) -> Sender<()> {
    let (entered, ready) = bounded(1);
    let (resume, waiting) = bounded(1);
    service
        .handle
        .queue
        .send(Work::Pause(entered, waiting))
        .unwrap();
    ready.recv().unwrap();
    resume
}
fn wait_finished(service: &NotificationService) {
    let shared = &service.handle.shared;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut epoch = shared.epoch.lock().unwrap();
    while !shared.finished.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "fixture worker did not finish");
        epoch = shared
            .changed
            .wait_timeout(epoch, deadline.saturating_duration_since(Instant::now()))
            .unwrap()
            .0;
    }
}

#[test]
fn episodes_deduplicate_semantic_categories_and_require_working_to_rearm() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let now = now_ms();
    for state in [
        "working", "blocked", "blocked", "error", "blocked", "error", "idle", "blocked", "working",
        "blocked",
    ] {
        store.observe(observation(Some(state)), now).unwrap();
    }
    let page = store
        .page(&session_query(), None, false, now_ms(), health())
        .unwrap();
    assert_eq!(
        page.notifications
            .iter()
            .map(|n| n.kind)
            .collect::<Vec<_>>(),
        [
            NotificationKind::Attention,
            NotificationKind::Error,
            NotificationKind::AllIdle,
            NotificationKind::Attention
        ]
    );
    assert_eq!(
        page.notifications[0].attention_kind.as_deref(),
        Some("question")
    );
    assert_eq!(page.notifications[1].attention_kind, None);
    assert_eq!(page.notifications[2].kind, NotificationKind::AllIdle);
    assert_eq!(
        page.notifications[3].attention_kind.as_deref(),
        Some("question")
    );
    assert_eq!(page.cursor.sequence, 4);
}

#[test]
fn default_policy_records_attention_and_aggregate_idle_without_done_or_idle_spam() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let now = now_ms();
    for state in [
        Some("idle"),
        None,
        Some("blocked"),
        Some("idle"),
        Some("working"),
        Some("idle"),
        Some("idle"),
        Some("done"),
        Some("done"),
        None,
    ] {
        store.observe(observation(state), now).unwrap();
    }
    assert_eq!(
        store
            .page(&session_query(), None, false, now_ms(), health())
            .unwrap()
            .notifications
            .iter()
            .map(|n| n.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::Attention, NotificationKind::AllIdle]
    );
}

#[test]
fn replacement_and_stale_withdrawal_do_not_complete_or_rearm_current_episode() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let now = now_ms();
    store.observe(observation(Some("blocked")), now).unwrap();
    let mut replacement = observation(Some("blocked"));
    replacement.source.process.birth = "birth-b".into();
    replacement.source.binding_generation = Some(2);
    store.observe(replacement.clone(), now).unwrap();
    store.observe(observation(None), now).unwrap();
    store.observe(replacement, now).unwrap();
    let records = page(&mut store, None).notifications;
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|n| n.kind == NotificationKind::Attention)
    );
    assert_eq!(
        records[1].source.as_pane().unwrap().process.birth,
        "birth-b"
    );
}

#[test]
fn records_sequences_and_policy_survive_restart_but_episode_authority_does_not() {
    let (_directory, root) = root();
    let mut first = store(&root);
    first
        .set_policy(NotificationPolicy {
            scope: NotificationScope {
                session_id: Some("session-a".into()),
                ..Default::default()
            },
            kinds: vec![NotificationKind::Attention, NotificationKind::Done],
        })
        .unwrap();
    first
        .observe(observation(Some("blocked")), now_ms())
        .unwrap();
    let before = page(&mut first, None);
    drop(first);
    let mut reopened = store(&root);
    assert_eq!(reopened.policies().len(), 2);
    reopened
        .observe(observation(Some("blocked")), now_ms())
        .unwrap();
    let restarted = page(&mut reopened, Some(&before.cursor));
    assert_eq!(restarted.notifications.len(), 1);
    assert_eq!(restarted.notifications[0].kind, NotificationKind::Attention);
    reopened
        .observe(observation(Some("working")), now_ms())
        .unwrap();
    reopened
        .observe(observation(Some("done")), now_ms())
        .unwrap();
    let resumed = page(&mut reopened, Some(&restarted.cursor));
    assert_eq!(resumed.cursor.store_id, before.cursor.store_id);
    assert_eq!(
        resumed.notifications[0].sequence,
        restarted.cursor.sequence + 1
    );
    assert_eq!(resumed.notifications[0].kind, NotificationKind::Done);
    assert_eq!(
        resumed.notifications[0].source.session().session_id,
        "session-a"
    );
}

#[test]
fn failed_commit_is_not_a_receipt_and_does_not_consume_episode_or_sequence() {
    let (_directory, root) = root();
    let mut first = store(&root);
    first
        .observe(observation(Some("working")), now_ms())
        .unwrap();
    let cursor = page(&mut first, None).cursor;
    first.fail_writes();
    assert!(
        first
            .observe(observation(Some("blocked")), now_ms())
            .is_err()
    );
    assert!(first.failed());
    first
        .connection_for_test()
        .execute_batch("PRAGMA query_only=OFF")
        .unwrap();
    assert!(
        first
            .observe(observation(Some("blocked")), now_ms())
            .unwrap()
    );
    drop(first);
    let mut reopened = store(&root);
    let resumed = page(&mut reopened, Some(&cursor));
    assert_eq!(resumed.notifications.len(), 1);
    assert_eq!(resumed.notifications[0].sequence, 1);
}

#[test]
fn scoped_policy_overrides_broader_rules_and_rejects_ambiguous_equal_scopes() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let session = NotificationScope {
        session_id: Some("session-a".into()),
        ..Default::default()
    };
    store
        .set_policy(NotificationPolicy {
            scope: session.clone(),
            kinds: vec![],
        })
        .unwrap();
    let workspace = NotificationScope {
        workspace_id: Some("workspace-a".into()),
        ..session.clone()
    };
    store
        .set_policy(NotificationPolicy {
            scope: workspace,
            kinds: vec![NotificationKind::Done],
        })
        .unwrap();
    let ambiguous = NotificationScope {
        pane_id: Some("pane-a".into()),
        ..session.clone()
    };
    assert!(
        store
            .set_policy(NotificationPolicy {
                scope: ambiguous,
                kinds: vec![NotificationKind::Attention]
            })
            .is_err()
    );
    assert!(!store.failed());
    store
        .observe(observation(Some("blocked")), now_ms())
        .unwrap();
    store.observe(observation(Some("done")), now_ms()).unwrap();
    let records = page(&mut store, None).notifications;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, NotificationKind::Done);
    assert!(
        store
            .set_policy(NotificationPolicy {
                scope: NotificationScope {
                    pane_id: Some("unqualified".into()),
                    ..Default::default()
                },
                kinds: vec![]
            })
            .is_err()
    );
}

#[test]
fn policies_have_finite_admission_and_can_replace_at_capacity() {
    let (_directory, root) = root();
    let mut store = store(&root);
    for index in 0..63 {
        store
            .set_policy(NotificationPolicy {
                scope: NotificationScope {
                    session_id: Some(format!("session-{index}")),
                    ..Default::default()
                },
                kinds: vec![],
            })
            .unwrap();
    }
    assert_eq!(store.policies().len(), 64);
    assert!(
        store
            .set_policy(NotificationPolicy {
                scope: NotificationScope {
                    session_id: Some("overflow".into()),
                    ..Default::default()
                },
                kinds: vec![]
            })
            .is_err()
    );
    store.set_policy(NotificationPolicy::default()).unwrap();
    assert_eq!(store.policies().len(), 64);
}

#[test]
fn foreign_and_future_cursors_are_rejected_without_poisoning_storage() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let mut cursor = page(&mut store, None).cursor;
    cursor.sequence += 1;
    assert!(
        store
            .page(
                &NotificationQuery::default(),
                Some(&cursor),
                false,
                now_ms(),
                health()
            )
            .is_err()
    );
    cursor.sequence = 0;
    cursor.store_id = "foreign".into();
    assert!(
        store
            .page(
                &NotificationQuery::default(),
                Some(&cursor),
                false,
                now_ms(),
                health()
            )
            .is_err()
    );
    assert!(!store.failed());
    store
        .observe(observation(Some("blocked")), now_ms())
        .unwrap();
}

#[test]
fn filters_advance_cursors_and_new_inspection_returns_newest_matching_page() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let baseline = page(&mut store, None).cursor;
    for index in 0..4 {
        let mut event = observation(Some("blocked"));
        event.source.pane_id = format!("pane-{index}");
        store.observe(event, now_ms()).unwrap();
    }
    let query = NotificationQuery {
        kinds: vec![NotificationKind::Error],
        ..Default::default()
    };
    let filtered = store
        .page(&query, Some(&baseline), false, now_ms(), health())
        .unwrap();
    assert!(filtered.notifications.is_empty());
    assert_eq!(filtered.cursor.sequence, 4);
    let query = NotificationQuery {
        limit: 2,
        ..Default::default()
    };
    let newest = store.page(&query, None, false, now_ms(), health()).unwrap();
    assert_eq!(
        newest
            .notifications
            .iter()
            .map(|n| n.sequence)
            .collect::<Vec<_>>(),
        [3, 4]
    );
    let first = store
        .page(&query, Some(&baseline), false, now_ms(), health())
        .unwrap();
    assert!(first.has_more);
    assert_eq!(first.cursor.sequence, 2);
    let second = store
        .page(&query, Some(&first.cursor), false, now_ms(), health())
        .unwrap();
    assert_eq!(
        second
            .notifications
            .iter()
            .map(|n| n.sequence)
            .collect::<Vec<_>>(),
        [3, 4]
    );
    assert!(!second.has_more);
}

fn seed(store: &mut storage::Store, count: usize, large: bool, now: u64) {
    let mut source = source();
    if large {
        source.session.name = "n".repeat(1024);
        source.session.session_id = "s".repeat(256);
        source.session.daemon_id = "d".repeat(256);
        source.session.session_instance_id = "i".repeat(256);
        source.workspace_id = Some("w".repeat(256));
        source.window_id = Some("v".repeat(256));
        source.pane_id = "p".repeat(256);
        source.process.birth = "b".repeat(256);
        source.launch_id = Some("l".repeat(256));
    }
    let mut record = Notification {
        sequence: 1,
        id: "record".into(),
        source: NotificationSource::Pane(source),
        kind: NotificationKind::Attention,
        attention_kind: None,
        observed_at_ms: now,
        expires_at_ms: now + storage::MAX_AGE_MS,
    };
    let transaction = store.connection_for_test().transaction().unwrap();
    for sequence in 1..=count {
        record.sequence = sequence as u64;
        let json = serde_json::to_string(&record).unwrap();
        transaction
            .execute(
                "INSERT INTO notifications VALUES (?1,?2,?3,?4)",
                rusqlite::params![
                    sequence as i64,
                    record.expires_at_ms as i64,
                    json.len() as i64,
                    json
                ],
            )
            .unwrap();
    }
    transaction
        .execute("UPDATE metadata SET sequence=?1", [count as i64])
        .unwrap();
    transaction.commit().unwrap();
}

#[test]
fn count_byte_and_age_retention_preserve_store_head_and_report_gaps() {
    for large in [false, true] {
        let (_directory, root) = root();
        let mut store = store(&root);
        let baseline = page(&mut store, None).cursor;
        let count = if large {
            3000
        } else {
            storage::MAX_RECORDS + 1
        };
        let now = now_ms();
        seed(&mut store, count, large, now);
        let result = store
            .page(
                &NotificationQuery::default(),
                Some(&baseline),
                false,
                now,
                health(),
            )
            .unwrap();
        assert!(result.gap);
        assert!(result.health.retained < count as u64);
        assert!(result.health.retained <= storage::MAX_RECORDS as u64);
        let bytes: usize = store
            .connection_for_test()
            .query_row("SELECT bytes FROM metadata", [], |row| row.get(0))
            .unwrap();
        assert!(bytes <= storage::MAX_BYTES);
        let expired = store
            .page(
                &NotificationQuery::default(),
                Some(&result.cursor),
                false,
                now + storage::MAX_AGE_MS,
                health(),
            )
            .unwrap();
        assert!(expired.gap);
        assert!(expired.notifications.is_empty());
        assert_eq!(expired.cursor.sequence, count as u64);
        assert_eq!(expired.health.retained, 0);
    }
}

#[test]
fn session_requests_clamp_scopes_and_reject_cross_session_policy_writes() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    service.observe(observation(Some("blocked")));
    let mut other = observation(Some("blocked"));
    other.source.session.session_id = "session-b".into();
    service.observe(other);
    let request = NotificationRequest::Inspect {
        query: NotificationQuery::default(),
        after: None,
    };
    let page: NotificationPage = serde_json::from_value(
        service
            .request(request, Some("session-a"), &|| true)
            .unwrap()
            .into_json()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(page.notifications.len(), 1);
    assert_eq!(
        page.notifications[0].source.session().session_id,
        "session-a"
    );
    let request = NotificationRequest::Inspect {
        query: NotificationQuery {
            scope: NotificationScope {
                session_id: Some("session-b".into()),
                ..Default::default()
            },
            ..Default::default()
        },
        after: None,
    };
    assert!(
        service
            .request(request, Some("session-a"), &|| true)
            .is_err()
    );
    assert!(
        service
            .request(
                NotificationRequest::PolicySet {
                    policy: NotificationPolicy::default()
                },
                Some("session-a"),
                &|| true
            )
            .is_err()
    );
    service.shutdown().unwrap();
    service.shutdown().unwrap();
}

#[test]
fn new_subscription_establishes_baseline_without_replaying_history() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    service.observe(observation(Some("blocked")));
    let before = inspect(&service);
    let result: NotificationPage = serde_json::from_value(
        service
            .request(
                NotificationRequest::Subscribe {
                    query: NotificationQuery::default(),
                    after: None,
                    wait_ms: 0,
                },
                None,
                &|| true,
            )
            .unwrap()
            .into_json()
            .unwrap(),
    )
    .unwrap();
    assert!(result.notifications.is_empty());
    assert_eq!(result.cursor, before.cursor);
    service.observe(observation(Some("working")));
    service.observe(observation(Some("error")));
    let resumed: NotificationPage = serde_json::from_value(
        service
            .request(
                NotificationRequest::Subscribe {
                    query: NotificationQuery::default(),
                    after: Some(result.cursor),
                    wait_ms: 0,
                },
                None,
                &|| true,
            )
            .unwrap()
            .into_json()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(resumed.notifications.len(), 1);
    assert_eq!(resumed.notifications[0].kind, NotificationKind::Error);
    service.shutdown().unwrap();
}

#[test]
fn idle_subscriptions_do_not_serialize_queries_and_are_bounded_and_cancellable() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    let connected = Arc::new(AtomicBool::new(true));
    let (ready, waiting) = bounded(SUBSCRIPTIONS);
    *service.handle.shared.subscription_waiting.lock().unwrap() = Some(ready);
    let mut workers = Vec::new();
    for _ in 0..SUBSCRIPTIONS {
        let service = service.clone();
        let connected = connected.clone();
        workers.push(thread::spawn(move || {
            service.request(
                NotificationRequest::Subscribe {
                    query: NotificationQuery::default(),
                    after: None,
                    wait_ms: 5000,
                },
                None,
                &|| connected.load(Ordering::Acquire),
            )
        }));
    }
    for _ in 0..SUBSCRIPTIONS {
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert!(
        service
            .request(
                NotificationRequest::Subscribe {
                    query: NotificationQuery::default(),
                    after: None,
                    wait_ms: 0
                },
                None,
                &|| true
            )
            .is_err()
    );
    assert!(
        service
            .request(NotificationRequest::PolicyGet {}, None, &|| true)
            .is_ok()
    );
    connected.store(false, Ordering::Release);
    service.handle.shared.changed.notify_all();
    for worker in workers {
        assert!(worker.join().unwrap().is_err());
    }
    service.shutdown().unwrap();
}

#[test]
fn observation_overflow_reports_loss_and_rejects_saturated_admission() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    let resume = pause(&service);
    for _ in 0..QUEUE_CAPACITY + 3 {
        service.observe(observation(Some("working")));
    }
    assert_eq!(service.health().dropped_observations, 3);
    assert!(service.health().healthy);
    assert!(
        service
            .request(NotificationRequest::PolicyGet {}, None, &|| true)
            .is_err()
    );
    resume.send(()).unwrap();
    // A queue barrier, not a sleep, establishes that admitted observations drained.
    let second = pause(&service);
    second.send(()).unwrap();
    service.shutdown().unwrap();
}

#[test]
fn timed_out_shutdown_keeps_writer_authority_and_caches_truthful_outcome() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    let resume = pause(&service);
    service.observe(observation(Some("blocked")));
    let first_error = service.shutdown().unwrap_err().to_string();
    assert!(first_error.contains("timed out"));
    assert!(NotificationService::open(&root).is_err());
    resume.send(()).unwrap();
    wait_finished(&service);
    assert_eq!(service.shutdown().unwrap_err().to_string(), first_error);
    let reopened = NotificationService::open(&root).unwrap();
    assert_eq!(inspect(&reopened).notifications.len(), 1);
    reopened.shutdown().unwrap();
}

#[test]
fn corrupt_store_exposes_health_without_fabricating_cursor_or_modifying_bytes() {
    let (_directory, root) = root();
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let db = root.join("notifications.sqlite3");
    fs::write(&db, b"not a SQLite database").unwrap();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
    let service = NotificationService::open(&root).unwrap();
    let health: NotificationHealth = serde_json::from_value(
        service
            .request(NotificationRequest::Health {}, None, &|| true)
            .unwrap()
            .into_json()
            .unwrap(),
    )
    .unwrap();
    assert!(!health.healthy);
    assert!(
        service
            .request(NotificationRequest::PolicyGet {}, None, &|| true)
            .is_err()
    );
    assert!(
        service
            .request(
                NotificationRequest::Inspect {
                    query: NotificationQuery::default(),
                    after: None
                },
                None,
                &|| true
            )
            .is_err()
    );
    service.observe(observation(Some("blocked")));
    assert_eq!(service.health().dropped_observations, 1);
    assert!(NotificationService::open(&root).is_err());
    assert!(service.shutdown().is_err());
    assert_eq!(fs::read(db).unwrap(), b"not a SQLite database");
}

#[test]
fn storage_rejects_symlinks_hardlinks_and_public_files_without_touching_targets() {
    for mode in ["symlink", "hardlink", "public"] {
        let (directory, root) = root();
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let protected = directory.path().join("protected");
        fs::write(&protected, b"keep").unwrap();
        fs::set_permissions(&protected, fs::Permissions::from_mode(0o600)).unwrap();
        let path = root.join("notifications.sqlite3");
        match mode {
            "symlink" => symlink(&protected, &path).unwrap(),
            "hardlink" => fs::hard_link(&protected, &path).unwrap(),
            "public" => {
                fs::write(&path, b"keep").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(NotificationService::open(&root).is_err());
        assert_eq!(fs::read(protected).unwrap(), b"keep");
    }
}

#[test]
fn observation_loss_is_persisted_and_resumed_pages_expose_a_gap() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    let baseline = inspect(&service).cursor;
    service.record_dropped_observations(7);
    service.observe(observation(Some("blocked")));
    service.shutdown().unwrap();
    let reopened = NotificationService::open(&root).unwrap();
    assert_eq!(reopened.health().dropped_observations, 7);
    let page: NotificationPage = serde_json::from_value(
        reopened
            .request(
                NotificationRequest::Inspect {
                    query: NotificationQuery::default(),
                    after: Some(baseline),
                },
                None,
                &|| true,
            )
            .unwrap()
            .into_json()
            .unwrap(),
    )
    .unwrap();
    assert!(page.gap);
    assert_eq!(page.notifications.len(), 1);
    assert!(page.health.healthy);
    assert_eq!(page.cursor.loss_generation, 7);
    let acknowledged: NotificationPage = serde_json::from_value(
        reopened
            .request(
                NotificationRequest::Subscribe {
                    query: NotificationQuery::default(),
                    after: Some(page.cursor),
                    wait_ms: 0,
                },
                None,
                &|| true,
            )
            .unwrap()
            .into_json()
            .unwrap(),
    )
    .unwrap();
    assert!(!acknowledged.gap);
    reopened.shutdown().unwrap();
}

#[test]
fn runtime_storage_failure_is_explicit_and_does_not_claim_durable_success() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    let connection = rusqlite::Connection::open(root.join("notifications.sqlite3")).unwrap();
    connection.execute_batch("BEGIN EXCLUSIVE").unwrap();
    service.observe(observation(Some("blocked")));
    let resume = pause(&service);
    assert!(!service.health().healthy);
    assert_eq!(service.health().dropped_observations, 1);
    assert!(
        service
            .request(NotificationRequest::PolicyGet {}, None, &|| true)
            .is_err()
    );
    connection.execute_batch("ROLLBACK").unwrap();
    drop(connection);
    resume.send(()).unwrap();
    assert!(service.shutdown().is_err());
    let reopened = NotificationService::open(&root).unwrap();
    assert!(inspect(&reopened).notifications.is_empty());
    reopened.shutdown().unwrap();
}

#[test]
fn retained_history_expiry_does_not_rearm_a_still_live_attention_episode() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let now = now_ms();
    let old = now - storage::MAX_AGE_MS - 1;
    let mut first = observation(Some("blocked"));
    first.observed_at_ms = old;
    store.observe(first, old).unwrap();
    let mut other = observation(Some("working"));
    other.source.pane_id = "other-pane".into();
    store.observe(other, now).unwrap();
    assert!(!store.observe(observation(Some("blocked")), now).unwrap());
    assert!(page(&mut store, None).notifications.is_empty());
}

#[test]
fn source_capacity_overflow_preserves_existing_episodes_and_does_not_poison_store() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let now = now_ms();
    for index in 0..storage::MAX_EPISODES {
        let mut active = observation(Some("working"));
        active.source.pane_id = format!("pane-{index}");
        store.observe(active, now).unwrap();
    }
    assert!(store.observe(observation(Some("blocked")), now).is_err());
    assert!(!store.failed());
    let mut existing = observation(Some("error"));
    existing.source.pane_id = "pane-0".into();
    store.observe(existing, now).unwrap();
    assert_eq!(
        page(&mut store, None).notifications[0].kind,
        NotificationKind::Error
    );
}

#[test]
fn attention_category_changes_are_distinct_but_repeats_do_not_storm() {
    let (_directory, root) = root();
    let mut store = store(&root);
    for kind in [
        "question",
        "question",
        "permission",
        "auth",
        "permission",
        "auth",
    ] {
        let mut event = observation(Some("blocked"));
        event.kind = Some(kind.into());
        store.observe(event, now_ms()).unwrap();
    }
    let records = page(&mut store, None).notifications;
    assert_eq!(
        records
            .iter()
            .map(|record| record.attention_kind.as_deref())
            .collect::<Vec<_>>(),
        [Some("question"), Some("permission"), Some("auth")]
    );
}

#[test]
fn working_duplicates_and_disabled_notifications_never_require_a_database_write() {
    let (_directory, root) = root();
    let mut store = store(&root);
    store
        .set_policy(NotificationPolicy {
            scope: NotificationScope::default(),
            kinds: vec![],
        })
        .unwrap();
    store.fail_writes();
    for state in ["working", "working", "idle", "done", "working"] {
        assert!(!store.observe(observation(Some(state)), now_ms()).unwrap());
    }
    store.observe(observation(None), now_ms()).unwrap();
    assert!(!store.failed());
}

#[test]
fn expiry_deadline_is_derived_from_retained_data_and_empty_store_has_none() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let now = now_ms();
    assert_eq!(store.next_expiry().unwrap(), None);
    store.observe(observation(Some("blocked")), now).unwrap();
    assert_eq!(
        store.next_expiry().unwrap(),
        Some(now + storage::MAX_AGE_MS)
    );
    assert!(!store.expire(now + storage::MAX_AGE_MS - 1).unwrap());
    assert!(store.expire(now + storage::MAX_AGE_MS).unwrap());
    assert_eq!(store.next_expiry().unwrap(), None);
}

#[test]
fn future_loss_generation_is_rejected_without_poisoning_storage() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let mut cursor = page(&mut store, None).cursor;
    cursor.loss_generation += 1;
    assert!(
        store
            .page(
                &NotificationQuery::default(),
                Some(&cursor),
                false,
                now_ms(),
                health()
            )
            .is_err()
    );
    assert!(!store.failed());
}

#[test]
fn acknowledged_loss_cursor_can_resume_an_idle_subscription_without_repeated_gap() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    let baseline = inspect(&service).cursor;
    let resume = pause(&service);
    for _ in 0..QUEUE_CAPACITY + 3 {
        service.observe(observation(Some("working")));
    }
    resume.send(()).unwrap();
    let drained = pause(&service);
    drained.send(()).unwrap();
    let gap: NotificationPage = serde_json::from_value(
        service
            .request(
                NotificationRequest::Subscribe {
                    query: NotificationQuery::default(),
                    after: Some(baseline),
                    wait_ms: 0,
                },
                None,
                &|| true,
            )
            .unwrap()
            .into_json()
            .unwrap(),
    )
    .unwrap();
    assert!(gap.gap);
    assert_eq!(gap.cursor.loss_generation, 3);
    assert!(gap.health.healthy);
    assert_eq!(gap.health.dropped_observations, 3);
    let baseline: NotificationPage = serde_json::from_value(
        service
            .request(
                NotificationRequest::Subscribe {
                    query: NotificationQuery::default(),
                    after: None,
                    wait_ms: 0,
                },
                None,
                &|| true,
            )
            .unwrap()
            .into_json()
            .unwrap(),
    )
    .unwrap();
    assert!(!baseline.gap);
    assert!(baseline.notifications.is_empty());
    assert_eq!(baseline.cursor.loss_generation, 3);
    let (ready, waiting) = bounded(1);
    *service.handle.shared.subscription_waiting.lock().unwrap() = Some(ready);
    let connected = Arc::new(AtomicBool::new(true));
    let connected_worker = connected.clone();
    let subscriber = service.clone();
    let (result, completed) = bounded(1);
    let worker = thread::spawn(move || {
        let reply = subscriber.request(
            NotificationRequest::Subscribe {
                query: NotificationQuery::default(),
                after: Some(gap.cursor),
                wait_ms: 5000,
            },
            None,
            &|| connected_worker.load(Ordering::Acquire),
        );
        result.send(reply).unwrap();
    });
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        completed.try_recv(),
        Err(crossbeam_channel::TryRecvError::Empty)
    ));
    connected.store(false, Ordering::Release);
    service.handle.shared.changed.notify_all();
    assert!(
        completed
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .is_err()
    );
    worker.join().unwrap();
    service.shutdown().unwrap();
}

#[test]
fn legacy_subscription_advances_past_channel_attention_and_still_reads_pane_alerts() {
    #[derive(serde::Deserialize)]
    struct LegacyNotification {
        source: PaneNotificationSource,
    }

    #[derive(serde::Deserialize)]
    struct LegacyPage {
        notifications: Vec<LegacyNotification>,
        cursor: NotificationCursor,
    }

    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    let subscribe = |after: Option<NotificationCursor>| -> LegacyPage {
        let request = serde_json::from_value(serde_json::json!({
            "method": "subscribe",
            "query": {"scope": {}, "kinds": ["attention"], "limit": 1},
            "after": after,
            "wait_ms": 0
        }))
        .unwrap();
        serde_json::from_value(
            service
                .request(request, Some("session-a"), &|| true)
                .unwrap()
                .into_json()
                .unwrap(),
        )
        .unwrap()
    };

    let baseline = subscribe(None);
    assert_eq!(baseline.cursor.sequence, 0);
    service
        .record_channel_attention(
            channel_source("hidden-report", ChannelAttentionKind::Report),
            now_ms(),
            &|| true,
        )
        .unwrap();
    let skipped = subscribe(Some(baseline.cursor));
    assert!(skipped.notifications.is_empty());
    assert_eq!(skipped.cursor.sequence, 1);
    let inspected = inspect(&service);
    assert!(inspected.notifications.is_empty());
    assert_eq!(inspected.cursor, skipped.cursor);

    service.observe(observation(Some("blocked")));
    let pane_alert = subscribe(Some(skipped.cursor));
    assert_eq!(pane_alert.notifications.len(), 1);
    assert_eq!(pane_alert.notifications[0].source, source());
    assert_eq!(pane_alert.cursor.sequence, 2);
    service.shutdown().unwrap();
}

#[test]
fn channel_attention_cancellation_distinguishes_unadmitted_and_unknown_work() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    let resume = pause(&service);
    let observed_at = now_ms();
    let error = service
        .record_channel_attention(
            channel_source("unadmitted", ChannelAttentionKind::Question),
            observed_at,
            &|| false,
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "notification request canceled");

    let pending = channel_source("pending", ChannelAttentionKind::Report);
    let connected = AtomicBool::new(true);
    let error = service
        .record_channel_attention(pending.clone(), observed_at, &|| {
            connected.swap(false, Ordering::AcqRel)
        })
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "notification request canceled; queued work outcome unknown"
    );
    resume.send(()).unwrap();
    let retained = inspect_query(&service, channel_query());
    assert_eq!(retained.notifications.len(), 1);
    assert_eq!(
        retained.notifications[0].source,
        NotificationSource::Channel(pending)
    );
    service.shutdown().unwrap();
}

#[test]
fn future_dated_channel_attention_preserves_observation_without_blocking_later_posts() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let now = now_ms();
    let future = now + 2 * CHANNEL_ATTENTION_RETRY_MS;
    let future_post = channel_source("future", ChannelAttentionKind::Question);
    assert!(
        store
            .record_channel_attention(future_post.clone(), future, now)
            .unwrap()
    );
    let ready = channel_source("ready", ChannelAttentionKind::Report);
    assert!(store.record_channel_attention(ready, now, now).unwrap());
    let retained = store
        .page(&channel_query(), None, false, now, health())
        .unwrap();
    assert_eq!(retained.notifications.len(), 2);
    assert_eq!(retained.notifications[0].observed_at_ms, future);
    assert_eq!(retained.notifications[1].observed_at_ms, now);
    assert_eq!(
        retained.notifications[0].expires_at_ms,
        now + storage::MAX_AGE_MS
    );

    let retention_expiry = now + storage::MAX_AGE_MS;
    assert!(store.expire(retention_expiry).unwrap());
    assert_eq!(
        store.next_expiry().unwrap(),
        Some(future + CHANNEL_ATTENTION_RETRY_MS)
    );
    assert!(
        !store
            .record_channel_attention(future_post, future, retention_expiry)
            .unwrap()
    );
}

#[test]
fn channel_attention_worker_deduplicates_sessions_and_survives_restart() {
    let (_directory, root) = root();
    let service = NotificationService::open(&root).unwrap();
    let observed_at = now_ms();
    let question = channel_source("same-message", ChannelAttentionKind::Question);
    service
        .record_channel_attention(question.clone(), observed_at, &|| true)
        .unwrap();
    let retained = inspect_query(&service, channel_query());
    assert_eq!(retained.health.retained, 1);
    service.shutdown().unwrap();

    let service = NotificationService::open(&root).unwrap();
    let mut retry = question.clone();
    retry.session.session_instance_id = "opening-b".into();
    service
        .record_channel_attention(retry, observed_at, &|| true)
        .unwrap();
    let mut report = channel_source("same-message", ChannelAttentionKind::Report);
    report.session.session_id = "session-b".into();
    service
        .record_channel_attention(report.clone(), observed_at, &|| true)
        .unwrap();
    let page = inspect_query(&service, channel_query());
    assert_eq!(page.health.retained, 2);
    assert_eq!(page.notifications[0], retained.notifications[0]);
    assert_eq!(
        page.notifications[0].source,
        NotificationSource::Channel(question)
    );
    assert_eq!(
        page.notifications[1].source,
        NotificationSource::Channel(report)
    );
    assert!(page.notifications.iter().all(|record| {
        record.kind == NotificationKind::Attention && record.attention_kind.is_none()
    }));
    service.shutdown().unwrap();
}

#[test]
fn suppressed_channel_attention_is_durable_until_the_original_retry_deadline() {
    let (_directory, root) = root();
    let mut first = store(&root);
    let observed_at = now_ms();
    let suppressed = channel_source("suppressed", ChannelAttentionKind::Question);
    let scope = NotificationScope {
        session_id: Some(suppressed.session.session_id.clone()),
        workspace_id: Some(suppressed.workspace_id.clone()),
        pane_id: None,
    };
    first
        .set_policy(NotificationPolicy {
            scope: scope.clone(),
            kinds: vec![],
        })
        .unwrap();
    first
        .set_policy(NotificationPolicy {
            scope: NotificationScope {
                pane_id: Some("pane-a".into()),
                ..scope.clone()
            },
            kinds: vec![NotificationKind::Attention],
        })
        .unwrap();
    assert!(
        !first
            .record_channel_attention(suppressed.clone(), observed_at, observed_at)
            .unwrap()
    );
    assert_eq!(first.retained().unwrap(), 0);
    drop(first);

    let mut reopened = store(&root);
    reopened
        .set_policy(NotificationPolicy {
            scope,
            kinds: vec![NotificationKind::Attention],
        })
        .unwrap();
    let deadline = observed_at + CHANNEL_ATTENTION_RETRY_MS;
    assert_eq!(reopened.next_expiry().unwrap(), Some(deadline));
    assert!(
        !reopened
            .record_channel_attention(suppressed.clone(), observed_at, deadline - 1)
            .unwrap()
    );
    assert!(!reopened.expire(deadline).unwrap());
    assert_eq!(reopened.next_expiry().unwrap(), None);
    assert!(
        reopened
            .record_channel_attention(suppressed, observed_at, deadline)
            .is_err()
    );
    assert_eq!(reopened.retained().unwrap(), 0);
    assert!(!reopened.failed());
}

#[test]
fn channel_attention_retry_does_not_restore_pruned_history() {
    let (_directory, root) = root();
    let mut first = store(&root);
    let observed_at = now_ms();
    let event = channel_source("pruned", ChannelAttentionKind::Report);
    assert!(
        first
            .record_channel_attention(event.clone(), observed_at, observed_at)
            .unwrap()
    );
    first
        .connection
        .execute("UPDATE notifications SET expires=0", [])
        .unwrap();
    drop(first);

    let mut reopened = store(&root);
    let pruned = reopened
        .page(&channel_query(), None, false, now_ms(), health())
        .unwrap();
    assert!(pruned.notifications.is_empty());
    assert!(
        !reopened
            .record_channel_attention(event, observed_at, now_ms())
            .unwrap()
    );
    let after = reopened
        .page(
            &channel_query(),
            Some(&pruned.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(after.cursor, pruned.cursor);
    assert!(after.notifications.is_empty());
}

#[test]
fn channel_attention_receipt_capacity_preserves_existing_retry_guarantees() {
    let (_directory, root) = root();
    let mut storage = store(&root);
    let now = now_ms();
    let next_expiry_ms = now + 60 * 60 * 1000;
    let existing = channel_source("existing", ChannelAttentionKind::Question);
    let new = channel_source("new", ChannelAttentionKind::Report);
    assert!(
        storage
            .record_channel_attention(existing.clone(), now, now)
            .unwrap()
    );
    storage
        .connection
        .execute(
            "WITH RECURSIVE filled(id) AS (
                SELECT 1 UNION ALL SELECT id+1 FROM filled WHERE id<?1
            )
            INSERT INTO channel_attention_receipts
            SELECT 'fixture', CAST(id AS TEXT), ?2 FROM filled",
            rusqlite::params![
                (storage::MAX_CHANNEL_ATTENTION_RECEIPTS - 1) as i64,
                next_expiry_ms
            ],
        )
        .unwrap();
    drop(storage);

    let service = NotificationService::open(&root).unwrap();
    service
        .record_channel_attention(existing.clone(), now, &|| true)
        .unwrap();
    let error = service
        .record_channel_attention(new.clone(), now, &|| true)
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<ChannelAttentionCapacity>()
            .unwrap()
            .next_expiry_ms,
        next_expiry_ms
    );
    assert!(service.health().healthy);
    assert_eq!(service.health().retained, 1);
    service.shutdown().unwrap();

    let mut storage = store(&root);
    assert!(
        storage
            .record_channel_attention(new, now, next_expiry_ms)
            .unwrap()
    );
    assert!(
        !storage
            .record_channel_attention(existing, now, next_expiry_ms)
            .unwrap()
    );
    assert_eq!(storage.retained().unwrap(), 2);
}

fn session_query() -> NotificationQuery {
    NotificationQuery {
        include_session_aggregates: true,
        ..Default::default()
    }
}

fn observe_pane(store: &mut storage::Store, pane: &str, workspace: &str, state: Option<&str>) {
    let mut event = observation(state);
    event.source.pane_id = pane.into();
    event.source.workspace_id = Some(workspace.into());
    store.observe(event, now_ms()).unwrap();
}

#[test]
fn default_policy_notifies_every_attention_category_and_channel_intent_but_not_done_or_per_agent_idle()
 {
    let (_directory, root) = root();
    let mut store = store(&root);
    for kind in ["question", "permission", "auth"] {
        let mut event = observation(Some("blocked"));
        event.kind = Some(kind.into());
        store.observe(event, now_ms()).unwrap();
    }
    store.observe(observation(Some("error")), now_ms()).unwrap();
    store
        .observe(observation(Some("working")), now_ms())
        .unwrap();
    store.observe(observation(Some("idle")), now_ms()).unwrap();
    store.observe(observation(Some("done")), now_ms()).unwrap();
    let now = now_ms();
    for (message, intent) in [
        ("channel-note", ChannelAttentionKind::Note),
        ("channel-question", ChannelAttentionKind::Question),
        ("channel-report", ChannelAttentionKind::Report),
    ] {
        assert!(
            store
                .record_channel_attention(channel_source(message, intent), now, now)
                .unwrap()
        );
    }
    let records = store
        .page(&channel_query(), None, false, now, health())
        .unwrap()
        .notifications;
    assert_eq!(
        records
            .iter()
            .map(|record| (record.kind, record.attention_kind.as_deref()))
            .collect::<Vec<_>>(),
        [
            (NotificationKind::Attention, Some("question")),
            (NotificationKind::Attention, Some("permission")),
            (NotificationKind::Attention, Some("auth")),
            (NotificationKind::Error, None),
            (NotificationKind::AllIdle, None),
            (NotificationKind::Attention, None),
            (NotificationKind::Attention, None),
            (NotificationKind::Attention, None),
        ]
    );
    assert!(records[4].source.as_pane().is_none());
    assert!(matches!(
        &records[4].source,
        NotificationSource::Session(source) if source.session.session_id == "session-a"
    ));
    assert!(records.iter().all(|record| {
        record.kind != NotificationKind::Idle && record.kind != NotificationKind::Done
    }));
}

#[test]
fn aggregate_all_idle_spans_workspaces_and_rearms_only_after_explicit_work() {
    let (_directory, root) = root();
    let mut store = store(&root);
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-b", "workspace-b", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let after_a = store
        .page(&session_query(), None, false, now_ms(), health())
        .unwrap();
    assert!(after_a.notifications.is_empty());
    observe_pane(&mut store, "pane-b", "workspace-b", Some("idle"));
    observe_pane(&mut store, "pane-b", "workspace-b", Some("idle"));
    let first = store
        .page(&session_query(), None, false, now_ms(), health())
        .unwrap();
    assert_eq!(first.notifications.len(), 1);
    assert_eq!(first.notifications[0].kind, NotificationKind::AllIdle);
    assert_eq!(
        first.notifications[0].source,
        NotificationSource::Session(SessionNotificationSource {
            session: source().session
        })
    );
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-b", Some("working"));
    let working = store
        .page(
            &session_query(),
            Some(&first.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(working.notifications.is_empty());
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let second = store
        .page(
            &session_query(),
            Some(&working.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(second.notifications.len(), 1);
    assert_eq!(second.notifications[0].kind, NotificationKind::AllIdle);
    // A baseline idle agent does not fabricate another idle episode.
    observe_pane(&mut store, "pane-c", "workspace-a", Some("idle"));
    let baseline = store
        .page(
            &session_query(),
            Some(&second.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(baseline.notifications.is_empty());
    // Non-idle blocked/error agents keep the session out of the aggregate episode.
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-b", "workspace-b", Some("error"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let blocked_by_error = store
        .page(
            &session_query(),
            Some(&baseline.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(
        blocked_by_error
            .notifications
            .iter()
            .all(|record| record.kind != NotificationKind::AllIdle)
    );
    observe_pane(&mut store, "pane-b", "workspace-b", Some("blocked"));
    let blocked = store
        .page(
            &session_query(),
            Some(&blocked_by_error.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(
        blocked
            .notifications
            .iter()
            .all(|record| record.kind != NotificationKind::AllIdle)
    );
    observe_pane(&mut store, "pane-b", "workspace-b", Some("idle"));
    let resolved = store
        .page(
            &session_query(),
            Some(&blocked.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(
        resolved
            .notifications
            .iter()
            .map(|record| record.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::AllIdle]
    );
}

#[test]
fn aggregate_withdrawal_does_not_invent_idle_and_scope_overrides_reenable_per_agent_rules() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let session = NotificationScope {
        session_id: Some("session-a".into()),
        ..Default::default()
    };
    store
        .set_policy(NotificationPolicy {
            scope: session.clone(),
            kinds: vec![
                NotificationKind::Attention,
                NotificationKind::Error,
                NotificationKind::Idle,
                NotificationKind::Done,
            ],
        })
        .unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-b", "workspace-b", Some("idle"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let overridden = store
        .page(&session_query(), None, false, now_ms(), health())
        .unwrap();
    assert_eq!(
        overridden
            .notifications
            .iter()
            .map(|record| record.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::Idle]
    );
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("done"));
    let done = store
        .page(
            &session_query(),
            Some(&overridden.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(
        done.notifications
            .iter()
            .map(|record| record.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::Done]
    );
    store
        .set_policy(NotificationPolicy {
            scope: session,
            ..Default::default()
        })
        .unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let reenabled = store
        .page(
            &session_query(),
            Some(&done.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(
        reenabled
            .notifications
            .iter()
            .map(|record| record.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::AllIdle]
    );
}

#[test]
fn suppressed_aggregate_and_done_states_are_tracked_without_later_replay() {
    let (_directory, root) = root();
    let mut store = store(&root);
    store
        .set_policy(NotificationPolicy {
            scope: NotificationScope::default(),
            kinds: vec![NotificationKind::Attention],
        })
        .unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let baseline = store
        .page(&session_query(), None, false, now_ms(), health())
        .unwrap();
    assert!(baseline.notifications.is_empty());
    store.set_policy(NotificationPolicy::default()).unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let replay = store
        .page(
            &session_query(),
            Some(&baseline.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(
        replay.notifications.is_empty(),
        "enabling AllIdle must not replay an already-tracked idle episode"
    );
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let aggregate = store
        .page(
            &session_query(),
            Some(&replay.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(
        aggregate
            .notifications
            .iter()
            .map(|record| record.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::AllIdle]
    );
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("done"));
    let suppressed_done = store
        .page(
            &session_query(),
            Some(&aggregate.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(suppressed_done.notifications.is_empty());
    store
        .set_policy(NotificationPolicy {
            scope: NotificationScope::default(),
            kinds: vec![
                NotificationKind::Attention,
                NotificationKind::Error,
                NotificationKind::AllIdle,
                NotificationKind::Done,
            ],
        })
        .unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("done"));
    let duplicate_done = store
        .page(
            &session_query(),
            Some(&suppressed_done.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(
        duplicate_done.notifications.is_empty(),
        "enabling Done must not replay a tracked completion episode"
    );
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("done"));
    let enabled = store
        .page(
            &session_query(),
            Some(&duplicate_done.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(
        enabled
            .notifications
            .iter()
            .map(|record| record.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::Done]
    );
    // Withdrawal from working does not fabricate all-idle.
    observe_pane(&mut store, "pane-b", "workspace-a", Some("idle"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    let mut withdrawn = observation(None);
    withdrawn.source.pane_id = "pane-a".into();
    withdrawn.source.workspace_id = Some("workspace-a".into());
    store.observe(withdrawn, now_ms()).unwrap();
    let after_withdrawal = store
        .page(
            &session_query(),
            Some(&enabled.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(after_withdrawal.notifications.is_empty());
}
#[test]
fn legacy_queries_advance_past_session_aggregates() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let baseline = page(&mut store, None).cursor;
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let legacy = page(&mut store, Some(&baseline));
    assert!(legacy.notifications.is_empty());
    assert_eq!(legacy.cursor.sequence, 1);
    let channel_only = store
        .page(
            &NotificationQuery {
                include_channel_attention: true,
                ..Default::default()
            },
            Some(&baseline),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(channel_only.notifications.is_empty());
    assert_eq!(channel_only.cursor.sequence, 1);
    let aggregate = store
        .page(&session_query(), Some(&baseline), false, now_ms(), health())
        .unwrap();
    assert_eq!(aggregate.notifications.len(), 1);
    assert_eq!(aggregate.notifications[0].kind, NotificationKind::AllIdle);
}

#[test]
fn legacy_implicit_default_policy_migrates_without_overwriting_explicit_policies() {
    let (_first_directory, first_root) = root();
    let legacy = NotificationPolicy {
        scope: NotificationScope::default(),
        kinds: vec![
            NotificationKind::Attention,
            NotificationKind::Error,
            NotificationKind::Idle,
            NotificationKind::Done,
        ],
    };
    let scoped = NotificationPolicy {
        scope: NotificationScope {
            session_id: Some("session-a".into()),
            workspace_id: Some("workspace-a".into()),
            pane_id: None,
        },
        kinds: vec![NotificationKind::Done],
    };
    let mut first = store(&first_root);
    first.set_policy(scoped.clone()).unwrap();
    first
        .connection_for_test()
        .execute(
            "UPDATE policies SET rule=?1 WHERE scope=?2",
            rusqlite::params![
                serde_json::to_string(&legacy).unwrap(),
                serde_json::to_string(&legacy.scope).unwrap()
            ],
        )
        .unwrap();
    first
        .connection_for_test()
        .execute_batch("PRAGMA user_version=1;")
        .unwrap();
    drop(first);
    let reopened = store(&first_root);
    assert_eq!(reopened.policies().len(), 2);
    assert!(reopened.policies().contains(&NotificationPolicy::default()));
    assert!(reopened.policies().contains(&scoped));
    assert_eq!(
        reopened
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
    drop(reopened);
    let reopened_again = store(&first_root);
    assert_eq!(reopened_again.policies().len(), 2);
    assert!(
        reopened_again
            .policies()
            .contains(&NotificationPolicy::default())
    );
    assert!(reopened_again.policies().contains(&scoped));
    drop(reopened_again);

    let (_reordered_directory, reordered_root) = root();
    let reordered = NotificationPolicy {
        scope: NotificationScope::default(),
        kinds: vec![
            NotificationKind::Done,
            NotificationKind::Idle,
            NotificationKind::Error,
            NotificationKind::Attention,
        ],
    };
    let mut first = store(&reordered_root);
    first.set_policy(reordered.clone()).unwrap();
    first
        .connection_for_test()
        .execute_batch("PRAGMA user_version=1;")
        .unwrap();
    drop(first);
    let reopened = store(&reordered_root);
    assert_eq!(
        reopened.policies(),
        [reordered],
        "explicitly reordered legacy policies must be preserved"
    );
    drop(reopened);

    let (_directory, explicit_root) = root();
    let explicit = NotificationPolicy {
        scope: NotificationScope::default(),
        kinds: vec![NotificationKind::Attention, NotificationKind::Error],
    };
    let mut first = store(&explicit_root);
    first.set_policy(explicit.clone()).unwrap();
    first
        .connection_for_test()
        .execute_batch("PRAGMA user_version=1;")
        .unwrap();
    drop(first);
    let reopened = store(&explicit_root);
    assert_eq!(reopened.policies(), [explicit]);
    drop(reopened);

    let mut current = store(&explicit_root);
    current.set_policy(legacy.clone()).unwrap();
    drop(current);
    let reopened = store(&explicit_root);
    assert_eq!(
        reopened.policies(),
        [legacy],
        "explicit legacy-shaped overrides on storage version 2 must be preserved"
    );
}

#[test]
fn aggregate_retires_previous_session_runtime_but_ignores_stale_withdrawal() {
    let (_directory, root) = root();
    let mut store = store(&root);
    let now = now_ms();
    for index in 0..storage::MAX_EPISODES {
        let mut old = observation(Some("working"));
        old.source.pane_id = format!("old-pane-{index}");
        store.observe(old, now).unwrap();
    }
    let mut replacement = observation(Some("working"));
    replacement.source.session.session_instance_id = "opening-b".into();
    replacement.source.pane_id = "pane-b".into();
    store
        .observe(replacement.clone(), now)
        .expect("previous runtime capacity must be released");
    let mut stale = observation(None);
    stale.source.pane_id = "old-pane-0".into();
    store.observe(stale, now).unwrap();
    replacement.state = Some("idle".into());
    store.observe(replacement, now).unwrap();
    let records = store
        .page(&session_query(), None, false, now, health())
        .unwrap()
        .notifications;
    assert_eq!(
        records.iter().map(|record| record.kind).collect::<Vec<_>>(),
        [NotificationKind::AllIdle]
    );
}

#[test]
fn aggregate_clears_prior_work_credits_when_an_episode_is_consumed() {
    let (_directory, root) = root();
    let mut store = store(&root);
    store
        .set_policy(NotificationPolicy {
            scope: NotificationScope::default(),
            kinds: vec![NotificationKind::AllIdle],
        })
        .unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-b", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    observe_pane(&mut store, "pane-b", "workspace-a", Some("idle"));
    let first = store
        .page(&session_query(), None, false, now_ms(), health())
        .unwrap();
    assert_eq!(first.notifications.len(), 1);
    observe_pane(&mut store, "pane-a", "workspace-a", Some("blocked"));
    observe_pane(&mut store, "pane-b", "workspace-a", Some("working"));
    let mut withdrawn = observation(None);
    withdrawn.source.pane_id = "pane-b".into();
    withdrawn.source.workspace_id = Some("workspace-a".into());
    store.observe(withdrawn, now_ms()).unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let stale_credit = store
        .page(
            &session_query(),
            Some(&first.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(
        stale_credit.notifications.is_empty(),
        "work from the previous idle episode must not satisfy the next withdrawal path"
    );
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let rearmed = store
        .page(
            &session_query(),
            Some(&stale_credit.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(
        rearmed
            .notifications
            .iter()
            .map(|record| record.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::AllIdle]
    );
}

#[test]
fn aggregate_withdrawal_latch_consumes_idle_without_notifying_then_rearms() {
    let (_directory, root) = root();
    let mut store = store(&root);
    store
        .set_policy(NotificationPolicy {
            scope: NotificationScope::default(),
            kinds: vec![NotificationKind::AllIdle],
        })
        .unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-b", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let mut withdrawn = observation(None);
    withdrawn.source.pane_id = "pane-b".into();
    withdrawn.source.workspace_id = Some("workspace-a".into());
    store.observe(withdrawn, now_ms()).unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("blocked"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let consumed = store
        .page(&session_query(), None, false, now_ms(), health())
        .unwrap();
    assert!(consumed.notifications.is_empty());
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let rearmed = store
        .page(
            &session_query(),
            Some(&consumed.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(
        rearmed
            .notifications
            .iter()
            .map(|record| record.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::AllIdle]
    );
}

#[test]
fn pane_idle_and_aggregate_idle_commit_or_roll_back_atomically() {
    let (_directory, root) = root();
    let policy = NotificationPolicy {
        scope: NotificationScope::default(),
        kinds: vec![NotificationKind::Idle, NotificationKind::AllIdle],
    };
    {
        let mut first = store(&root);
        first.set_policy(policy.clone()).unwrap();
        observe_pane(&mut first, "pane-a", "workspace-a", Some("working"));
        first
            .connection
            .execute_batch(
                "CREATE TEMP TRIGGER fail_second_notification
                 BEFORE INSERT ON notifications WHEN NEW.sequence=2
                 BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
            )
            .unwrap();
        let mut idle = observation(Some("idle"));
        idle.source.pane_id = "pane-a".into();
        idle.source.workspace_id = Some("workspace-a".into());
        assert!(first.observe(idle, now_ms()).is_err());
        assert_eq!(first.retained().unwrap(), 0);
        let sequence: i64 = first
            .connection
            .query_row(
                "SELECT sequence FROM metadata WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sequence, 0);
    }
    let mut reopened = store(&root);
    assert_eq!(reopened.policies(), [policy]);
    observe_pane(&mut reopened, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut reopened, "pane-a", "workspace-a", Some("idle"));
    let page = reopened
        .page(&session_query(), None, false, now_ms(), health())
        .unwrap();
    assert_eq!(
        page.notifications
            .iter()
            .map(|record| (record.sequence, record.kind))
            .collect::<Vec<_>>(),
        [(1, NotificationKind::Idle), (2, NotificationKind::AllIdle)]
    );
}

#[test]
fn aggregate_consumes_credits_when_replacement_leaves_every_pane_idle() {
    let (_directory, root) = root();
    let mut store = store(&root);
    store
        .set_policy(NotificationPolicy {
            scope: NotificationScope::default(),
            kinds: vec![NotificationKind::AllIdle],
        })
        .unwrap();
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-b", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let mut replacement = observation(Some("idle"));
    replacement.source.pane_id = "pane-b".into();
    replacement.source.workspace_id = Some("workspace-a".into());
    replacement.source.process.birth = "birth-b".into();
    store.observe(replacement, now_ms()).unwrap();
    let replaced = store
        .page(&session_query(), None, false, now_ms(), health())
        .unwrap();
    assert!(replaced.notifications.is_empty());
    observe_pane(&mut store, "pane-a", "workspace-a", Some("blocked"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let no_stale_credit = store
        .page(
            &session_query(),
            Some(&replaced.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert!(no_stale_credit.notifications.is_empty());
    observe_pane(&mut store, "pane-a", "workspace-a", Some("working"));
    observe_pane(&mut store, "pane-a", "workspace-a", Some("idle"));
    let rearmed = store
        .page(
            &session_query(),
            Some(&no_stale_credit.cursor),
            false,
            now_ms(),
            health(),
        )
        .unwrap();
    assert_eq!(
        rearmed
            .notifications
            .iter()
            .map(|record| record.kind)
            .collect::<Vec<_>>(),
        [NotificationKind::AllIdle]
    );
}

#[test]
fn failed_retained_validation_does_not_commit_legacy_migration() {
    let (_directory, root) = root();
    let legacy = NotificationPolicy {
        scope: NotificationScope::default(),
        kinds: vec![
            NotificationKind::Attention,
            NotificationKind::Error,
            NotificationKind::Idle,
            NotificationKind::Done,
        ],
    };
    {
        let first = store(&root);
        first
            .connection
            .execute(
                "UPDATE policies SET rule=?1 WHERE scope=?2",
                rusqlite::params![
                    serde_json::to_string(&legacy).unwrap(),
                    serde_json::to_string(&legacy.scope).unwrap()
                ],
            )
            .unwrap();
        first
            .connection
            .execute_batch(
                "UPDATE metadata SET retained=1 WHERE singleton=1;
                 PRAGMA user_version=1;",
            )
            .unwrap();
    }
    assert!(matches!(
        storage::Store::open(&root).unwrap(),
        storage::Opened::Unavailable(_)
    ));
    let connection = rusqlite::Connection::open(root.join("notifications.sqlite3")).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1);
    let stored: String = connection
        .query_row("SELECT rule FROM policies", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        serde_json::from_str::<NotificationPolicy>(&stored).unwrap(),
        legacy
    );
}
