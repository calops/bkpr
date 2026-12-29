use super::{
    CHANNEL_ATTENTION_RETRY_MS, ChannelAttentionCapacity, NotificationContent,
    NotificationContentPolicy, NotificationObservation, now_ms,
};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::{
    ChannelAttentionKind, ChannelNotificationSource, Notification, NotificationCursor,
    NotificationHealth, NotificationKind, NotificationPage, NotificationPolicy, NotificationQuery,
    NotificationScope, NotificationSource, PaneNotificationSource, SessionNotificationSource,
};
use fs2::FileExt;
use rusqlite::{Connection, OpenFlags, Transaction, params};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

pub(super) const MAX_RECORDS: usize = 4096;
pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 8192;
const PAGE_BYTES: usize = 128 * 1024;
pub(super) const MAX_EPISODES: usize = 4096;
pub(super) const MAX_CHANNEL_ATTENTION_RECEIPTS: usize = 4096;
pub(super) const MAX_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const APPLICATION_ID: i64 = 0x424b4e31;
const STORAGE_VERSION: i64 = 2;
/// The host policy inserted by schema version 1 when no explicit policy existed.
const LEGACY_DEFAULT_KINDS: [NotificationKind; 4] = [
    NotificationKind::Attention,
    NotificationKind::Error,
    NotificationKind::Idle,
    NotificationKind::Done,
];
fn is_legacy_default_policy(policy: &NotificationPolicy) -> bool {
    policy.scope == NotificationScope::default()
        && policy.kinds.as_slice() == LEGACY_DEFAULT_KINDS.as_slice()
}

struct Lease(File);
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

#[derive(Debug)]
struct UnsafeStorage;
impl std::fmt::Display for UnsafeStorage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .write_str("notification storage must be private, current-user-owned and not linked")
    }
}
impl std::error::Error for UnsafeStorage {}

#[derive(Debug)]
struct EpisodeCapacity;
impl std::fmt::Display for EpisodeCapacity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("notification episode capacity exceeded")
    }
}
impl std::error::Error for EpisodeCapacity {}

pub(super) struct Unavailable {
    _directory: File,
    _lease: Arc<Lease>,
}
pub(super) enum Opened {
    Ready(Store),
    Unavailable(Unavailable),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Working,
    Blocked,
    Error,
    Idle,
    Done,
}
struct Identity {
    session_instance_id: String,
    process: bkpr_protocol::ProcessIdentity,
    harness: bkpr_protocol::HarnessKind,
    launch_id: Option<String>,
    binding_generation: Option<u64>,
}
impl Identity {
    fn matches(&self, source: &PaneNotificationSource) -> bool {
        self.session_instance_id == source.session.session_instance_id
            && self.process == source.process
            && self.harness == source.harness
            && self.launch_id == source.launch_id
            && self.binding_generation == source.binding_generation
    }
    fn new(source: &PaneNotificationSource) -> Self {
        Self {
            session_instance_id: source.session.session_instance_id.clone(),
            process: source.process.clone(),
            harness: source.harness,
            launch_id: source.launch_id.clone(),
            binding_generation: source.binding_generation,
        }
    }
}
struct Episode {
    identity: Identity,
    state: State,
    seen: u8,
    worked: bool,
}
struct SessionRuntime {
    daemon_id: String,
    session_instance_id: String,
}
impl SessionRuntime {
    fn new(session: &bkpr_protocol::SessionInfo) -> Self {
        Self {
            daemon_id: session.daemon_id.clone(),
            session_instance_id: session.session_instance_id.clone(),
        }
    }
    fn matches(&self, session: &bkpr_protocol::SessionInfo) -> bool {
        self.daemon_id == session.daemon_id
            && self.session_instance_id == session.session_instance_id
    }
}
struct SessionEpisodes {
    runtime: SessionRuntime,
    panes: BTreeMap<String, Episode>,
    idle: usize,
    worked: usize,
    idle_episode: bool,
}
struct EpisodeUpdate {
    state: State,
    seen: u8,
    worked: bool,
    idle: usize,
    worked_count: usize,
    idle_episode: bool,
    clear_worked: bool,
}

pub(super) struct Store {
    // Connection closes before exclusive authority is released.
    pub(super) connection: Connection,
    _directory: File,
    _lease: Arc<Lease>,
    store_id: String,
    policies: Vec<NotificationPolicy>,
    dropped: u64,
    failed: bool,
    episodes: BTreeMap<String, SessionEpisodes>,
    episode_count: usize,
    next_expiry: Option<Option<u64>>,
    pub(super) push_dirty: bool,
    pub(super) push_deadline_cache: Option<(bool, Option<u64>)>,
    pub(super) push_key: Option<Arc<str>>,
    content_policy: NotificationContentPolicy,
}
impl Store {
    #[cfg(test)]
    pub(super) fn open(root: &Path) -> Result<Opened> {
        Self::open_with_content_policy(root, NotificationContentPolicy::default())
    }

    pub(super) fn open_with_content_policy(
        root: &Path,
        content_policy: NotificationContentPolicy,
    ) -> Result<Opened> {
        // Reuse registry ownership/mode policy, then reject symlink traversal and
        // retain directory/file authority for the entire SQLite connection lifetime.
        let parent = root
            .parent()
            .context("notification root requires a parent")?;
        private_path(parent)?;
        super::super::registry::private_directory(root)?;
        let directory = private_path(root)?;
        let lease = open_private(&root.join("store.lock"), true)?;
        ensure!(
            lease.metadata()?.nlink() == 1,
            "notification lease must have one link"
        );
        FileExt::try_lock_exclusive(&lease).context("notification storage already owned")?;
        let lease = Arc::new(Lease(lease));
        let authority = Unavailable {
            _directory: directory.try_clone()?,
            _lease: lease.clone(),
        };
        let initialized = (|| {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                let path = root.join(format!("notifications.sqlite3{suffix}"));
                if path.try_exists()? || std::fs::symlink_metadata(&path).is_ok() {
                    let file = open_private(&path, false)?;
                    ensure!(
                        file.metadata()?.len() <= MAX_FILE_BYTES,
                        "notification storage exceeds physical bound"
                    );
                }
            }
            let db_path = root.join("notifications.sqlite3");
            let file = open_private(&db_path, true)?;
            Self::initialize(
                directory,
                lease,
                &db_path,
                file.metadata()?.len() == 0,
                content_policy,
            )
        })();
        match initialized {
            Ok(store) => Ok(Opened::Ready(store)),
            Err(error) if error.downcast_ref::<UnsafeStorage>().is_some() => Err(error),
            Err(_) => Ok(Opened::Unavailable(authority)),
        }
    }
    fn initialize(
        directory: File,
        lease: Arc<Lease>,
        db_path: &Path,
        empty: bool,
        content_policy: NotificationContentPolicy,
    ) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::from_bits_retain(rusqlite::ffi::SQLITE_OPEN_NOFOLLOW);
        let connection = Connection::open_with_flags(db_path, flags)?;
        connection.busy_timeout(Duration::from_millis(100))?;
        let application: i64 =
            connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
        ensure!(
            (empty && application == 0) || application == APPLICATION_ID,
            "foreign notification database"
        );
        let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        ensure!(
            version == 0 || version == 1 || version == STORAGE_VERSION,
            "unsupported notification storage version"
        );
        let integrity: String =
            connection.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        ensure!(
            integrity == "ok",
            "notification database integrity check failed"
        );
        connection.execute_batch(
            "PRAGMA journal_mode=DELETE;
             PRAGMA synchronous=FULL;
             PRAGMA mmap_size=0;
             PRAGMA cache_size=-512;
             PRAGMA temp_store=MEMORY;
             PRAGMA max_page_count=8192;
             PRAGMA journal_size_limit=33554432;
             PRAGMA auto_vacuum=FULL;",
        )?;
        if empty {
            let transaction = connection.unchecked_transaction()?;
            transaction.execute_batch(
                "CREATE TABLE metadata (singleton INTEGER PRIMARY KEY CHECK(singleton=1), store_id TEXT NOT NULL, sequence INTEGER NOT NULL, pruned INTEGER NOT NULL, retained INTEGER NOT NULL, bytes INTEGER NOT NULL, dropped INTEGER NOT NULL);
                 CREATE TABLE notifications (sequence INTEGER PRIMARY KEY, expires INTEGER NOT NULL, bytes INTEGER NOT NULL, record TEXT NOT NULL);
                 CREATE INDEX notifications_expiry ON notifications(expires);
                 CREATE TRIGGER notification_insert AFTER INSERT ON notifications BEGIN UPDATE metadata SET retained=retained+1,bytes=bytes+new.bytes; END;
                 CREATE TRIGGER notification_delete AFTER DELETE ON notifications BEGIN UPDATE metadata SET retained=retained-1,bytes=bytes-old.bytes; END;
                 CREATE TABLE policies (scope TEXT PRIMARY KEY, rule TEXT NOT NULL);
                 PRAGMA application_id=1112231473;
                 PRAGMA user_version=2;"
            )?;
            transaction.execute(
                "INSERT INTO metadata VALUES (1, ?1, 0, 0, 0, 0, 0)",
                [Uuid::new_v4().to_string()],
            )?;
            let policy = NotificationPolicy::default();
            transaction.execute(
                "INSERT INTO policies VALUES (?1, ?2)",
                params![
                    serde_json::to_string(&policy.scope)?,
                    serde_json::to_string(&policy)?
                ],
            )?;
            transaction.commit()?;
        }
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS channel_attention_receipts (
                session_id TEXT NOT NULL,
                message_id TEXT NOT NULL,
                expires INTEGER NOT NULL,
                PRIMARY KEY(session_id,message_id)
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS channel_attention_expiry
                ON channel_attention_receipts(expires);",
        )?;
        super::push_store::initialize(&connection)?;
        let store_id: String = connection.query_row(
            "SELECT store_id FROM metadata WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        ensure!(
            Uuid::parse_str(&store_id).is_ok(),
            "invalid notification store identity"
        );
        let mut policies = Vec::new();
        {
            let mut statement =
                connection.prepare("SELECT rule FROM policies ORDER BY scope LIMIT 65")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                let policy: NotificationPolicy = serde_json::from_str(&row?)?;
                policy.validate()?;
                policies.push(policy);
            }
        }
        ensure!(
            policies.len() <= 64,
            "too many persisted notification policies"
        );
        ensure!(
            !policies.is_empty(),
            "notification policy storage is incomplete"
        );
        for (index, policy) in policies.iter().enumerate() {
            ensure!(
                !policies[..index]
                    .iter()
                    .any(|other| ambiguous(&policy.scope, &other.scope)),
                "ambiguous persisted notification policy"
            );
        }
        let upgrade_schema = !empty && version < STORAGE_VERSION;
        let migrated_root = if upgrade_schema {
            policies
                .iter()
                .position(is_legacy_default_policy)
                .map(|index| {
                    let policy = NotificationPolicy::default();
                    policies[index] = policy.clone();
                    policy
                })
        } else {
            None
        };
        let dropped: u64 = connection.query_row(
            "SELECT dropped FROM metadata WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let mut store = Self {
            connection,
            _directory: directory,
            _lease: lease,
            store_id,
            policies,
            dropped,
            failed: false,
            episodes: BTreeMap::new(),
            episode_count: 0,
            next_expiry: None,
            push_dirty: true,
            push_deadline_cache: None,
            push_key: None,
            content_policy,
        };
        let (latest, pruned, retained, bytes): (i64, i64, i64, i64) = store.connection.query_row(
            "SELECT sequence,pruned,retained,bytes FROM metadata WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let actual: (i64, i64) = store.connection.query_row(
            "SELECT COUNT(*),COALESCE(SUM(bytes),0) FROM notifications",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(
            latest >= pruned
                && pruned >= 0
                && retained == latest - pruned
                && bytes >= 0
                && actual == (retained, bytes),
            "notification metadata integrity failed"
        );
        // Validate retained bounded payloads before exposing any cursor or policy.
        {
            let mut statement = store
                .connection
                .prepare("SELECT sequence,bytes,record FROM notifications ORDER BY sequence")?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, usize>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            let mut expected = pruned;
            for row in rows {
                let (sequence, bytes, record) = row?;
                expected += 1;
                let notification: Notification = serde_json::from_str(&record)?;
                notification.validate()?;
                ensure!(
                    record.len() <= MAX_RECORD_BYTES
                        && bytes == record.len()
                        && sequence == expected
                        && notification.sequence == sequence as u64,
                    "invalid persisted notification sequence or size"
                );
            }
            ensure!(
                expected == latest,
                "incomplete persisted notification sequence"
            );
        }
        if upgrade_schema {
            let transaction = store.connection.unchecked_transaction()?;
            if let Some(policy) = migrated_root {
                transaction.execute(
                    "INSERT INTO policies VALUES (?1,?2) ON CONFLICT(scope) DO UPDATE SET rule=excluded.rule",
                    params![
                        serde_json::to_string(&policy.scope)?,
                        serde_json::to_string(&policy)?
                    ],
                )?;
            }
            transaction.pragma_update(None, "user_version", STORAGE_VERSION)?;
            transaction.commit()?;
        }
        store.prune(now_ms())?;
        Ok(store)
    }
    pub(super) fn retained(&self) -> Result<u64> {
        Ok(self.connection.query_row(
            "SELECT retained FROM metadata WHERE singleton=1",
            [],
            |row| row.get(0),
        )?)
    }
    pub(super) fn failed(&self) -> bool {
        self.failed
    }
    pub(super) fn mark_failed(&mut self) {
        self.failed = true;
    }
    pub(super) fn policies(&self) -> &[NotificationPolicy] {
        &self.policies
    }
    pub(super) fn dropped(&self) -> u64 {
        self.dropped
    }
    pub(super) fn sync_dropped(&mut self, dropped: u64) -> Result<()> {
        let dropped = dropped.min(i64::MAX as u64);
        if dropped <= self.dropped {
            return Ok(());
        }
        if let Err(error) = self.connection.execute(
            "UPDATE metadata SET dropped=?1 WHERE singleton=1",
            [dropped as i64],
        ) {
            self.failed = true;
            return Err(error.into());
        }
        self.dropped = dropped;
        Ok(())
    }
    #[cfg(test)]
    pub(super) fn fail_writes(&self) {
        self.connection
            .execute_batch("PRAGMA query_only=ON")
            .unwrap();
    }
    #[cfg(test)]
    pub(super) fn connection_for_test(&mut self) -> &mut Connection {
        &mut self.connection
    }
    pub(super) fn set_policy(&mut self, policy: NotificationPolicy) -> Result<()> {
        policy.validate()?;
        let position = self
            .policies
            .iter()
            .position(|rule| rule.scope == policy.scope);
        ensure!(
            position.is_some() || self.policies.len() < 64,
            "notification policy rule limit reached"
        );
        ensure!(
            !self
                .policies
                .iter()
                .any(|rule| ambiguous(&rule.scope, &policy.scope)),
            "ambiguous equal-specificity notification policy"
        );
        let scope = serde_json::to_string(&policy.scope)?;
        let rule = serde_json::to_string(&policy)?;
        let result = self.connection.execute("INSERT INTO policies VALUES (?1,?2) ON CONFLICT(scope) DO UPDATE SET rule=excluded.rule", params![scope, rule]);
        if let Err(error) = result {
            self.failed = true;
            return Err(error.into());
        }
        if let Some(index) = position {
            self.policies[index] = policy;
        } else {
            self.policies.push(policy);
        }
        Ok(())
    }
    fn policy_enables(
        &self,
        kind: NotificationKind,
        session_id: &str,
        workspace_id: Option<&str>,
        pane_id: Option<&str>,
    ) -> bool {
        self.policies
            .iter()
            .filter(|policy| scope_matches(&policy.scope, session_id, workspace_id, pane_id))
            .max_by_key(|policy| specificity(&policy.scope))
            .is_some_and(|policy| policy.kinds.contains(&kind))
    }

    pub(super) fn record_channel_attention_with_content(
        &mut self,
        source: ChannelNotificationSource,
        content: NotificationContent,
        observed_at_ms: u64,
        now: u64,
    ) -> Result<bool> {
        // The channel commit may precede a wall-clock rollback. Keep its original
        // observation and retry deadline; history retention starts at host acceptance.
        let expires = observed_at_ms.saturating_add(CHANNEL_ATTENTION_RETRY_MS);
        ensure!(
            now < expires,
            "channel attention timestamp is outside the retry horizon"
        );
        let result =
            self.record_channel_attention_inner(source, content, observed_at_ms, now, expires);
        if result
            .as_ref()
            .is_err_and(|error| error.downcast_ref::<ChannelAttentionCapacity>().is_none())
        {
            self.failed = true;
        }
        result
    }

    fn record_channel_attention_inner(
        &mut self,
        source: ChannelNotificationSource,
        content: NotificationContent,
        observed_at_ms: u64,
        now: u64,
        expires: u64,
    ) -> Result<bool> {
        let session_id = &source.session.session_id;
        let message_id = source.message_id.as_ref();
        let now_sql = as_i64(now)?;
        let known: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_attention_receipts
                WHERE session_id=?1 AND message_id=?2 AND expires>?3)",
            params![session_id, message_id, now_sql],
            |row| row.get(0),
        )?;
        if known {
            return Ok(false);
        }
        let enabled = self.policy_enables(
            NotificationKind::Attention,
            session_id,
            Some(&source.workspace_id),
            None,
        );
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "DELETE FROM channel_attention_receipts WHERE expires<=?1",
            [now_sql],
        )?;
        let receipts: usize = transaction.query_row(
            "SELECT COUNT(*) FROM channel_attention_receipts",
            [],
            |row| row.get(0),
        )?;
        if receipts >= MAX_CHANNEL_ATTENTION_RECEIPTS {
            let next_expiry_ms = transaction.query_row(
                "SELECT MIN(expires) FROM channel_attention_receipts",
                [],
                |row| row.get(0),
            )?;
            return Err(ChannelAttentionCapacity { next_expiry_ms }.into());
        }
        transaction.execute(
            "INSERT INTO channel_attention_receipts VALUES (?1,?2,?3)",
            params![session_id, message_id, as_i64(expires)?],
        )?;
        let push_created = if enabled {
            insert_notification(
                &transaction,
                NotificationSource::Channel(source),
                NotificationKind::Attention,
                None,
                Insertion {
                    store_id: &self.store_id,
                    content: &content,
                    content_policy: self.content_policy,
                    observed_at_ms,
                    now,
                },
            )?
        } else {
            false
        };
        transaction.commit()?;
        self.accepted_record_or_receipt(push_created);
        Ok(enabled)
    }

    fn accepted_record_or_receipt(&mut self, push_created: bool) {
        self.push_dirty |= push_created;
        if push_created {
            self.push_deadline_cache = None;
        }
        self.next_expiry = None;
    }

    pub(super) fn observe(
        &mut self,
        observation: NotificationObservation,
        now: u64,
    ) -> Result<bool> {
        let result = self.observe_inner(observation, now);
        if result
            .as_ref()
            .is_err_and(|error| error.downcast_ref::<EpisodeCapacity>().is_none())
        {
            self.failed = true;
        }
        result
    }
    fn observe_inner(&mut self, observation: NotificationObservation, now: u64) -> Result<bool> {
        let source = &observation.source;
        let session_id = source.session.session_id.as_str();
        let Some(state) = observation.state.as_deref() else {
            let session = self.episodes.get(session_id);
            let previous = session.and_then(|session| session.panes.get(&source.pane_id));
            let prior_matches = session
                .is_some_and(|session| session.runtime.matches(&source.session))
                && previous.is_some_and(|episode| episode.identity.matches(source));
            if prior_matches {
                let mut empty = false;
                {
                    let session = self.episodes.get_mut(session_id).unwrap();
                    if let Some(removed) = session.panes.remove(&source.pane_id) {
                        if removed.state == State::Idle {
                            session.idle -= 1;
                        }
                        if removed.worked {
                            session.worked -= 1;
                        }
                        if session.panes.is_empty() {
                            empty = true;
                        } else if session.idle == session.panes.len()
                            && session.worked > 0
                            && !session.idle_episode
                        {
                            // A withdrawn source is not an explicit idle transition.
                            session.idle_episode = true;
                            session.worked = 0;
                            for episode in session.panes.values_mut() {
                                episode.worked = false;
                            }
                        }
                    }
                }
                self.episode_count -= 1;
                if empty {
                    self.episodes.remove(session_id);
                }
            }
            return Ok(false);
        };
        if self
            .episodes
            .get(session_id)
            .is_some_and(|session| !session.runtime.matches(&source.session))
        {
            let retired = self.episodes.remove(session_id).unwrap();
            self.episode_count -= retired.panes.len();
        }
        let session = self.episodes.get(session_id);
        let previous = session.and_then(|session| session.panes.get(&source.pane_id));
        let prior_matches = previous.is_some_and(|episode| episode.identity.matches(source));
        let prior = previous.filter(|_| prior_matches);
        let state = match state {
            "working" => State::Working,
            "blocked" => State::Blocked,
            "error" => State::Error,
            "idle" => State::Idle,
            "done" => State::Done,
            _ => anyhow::bail!("invalid notification observation state"),
        };
        ensure!(
            previous.is_some() || self.episode_count < MAX_EPISODES,
            EpisodeCapacity
        );
        let prior_state = prior.map(|episode| episode.state);
        let mut seen = prior.map_or(0, |episode| episode.seen);
        let attention = match observation.kind.as_deref() {
            None => 1,
            Some("question") => 2,
            Some("permission") => 4,
            Some("auth") => 8,
            _ => anyhow::bail!("invalid notification attention category"),
        };
        let candidate = match state {
            State::Working => {
                seen = 0;
                None
            }
            State::Blocked if seen & attention == 0 => {
                seen |= attention;
                Some(NotificationKind::Attention)
            }
            State::Error if seen & 16 == 0 => {
                seen |= 16;
                Some(NotificationKind::Error)
            }
            State::Done if seen & 32 == 0 => {
                seen |= 32;
                Some(NotificationKind::Done)
            }
            State::Idle if prior_state == Some(State::Working) => Some(NotificationKind::Idle),
            _ => None,
        };
        let pane_kind = candidate.filter(|kind| {
            self.policy_enables(
                *kind,
                session_id,
                source.workspace_id.as_deref(),
                Some(&source.pane_id),
            )
        });

        let old_state = previous.map(|episode| episode.state);
        let old_worked = previous.is_some_and(|episode| episode.worked);
        let (panes_len, idle, worked, idle_episode, prior_worked) =
            session.map_or((0, 0, 0, false, false), |session| {
                (
                    session.panes.len(),
                    session.idle,
                    session.worked,
                    session.idle_episode,
                    prior.is_some_and(|episode| episode.worked),
                )
            });
        let replaced = previous.is_some() && !prior_matches;
        let new_worked = if replaced {
            state == State::Working
        } else {
            prior_worked || state == State::Working
        };
        let idle_after =
            idle - usize::from(old_state == Some(State::Idle)) + usize::from(state == State::Idle);
        let mut worked_after = worked - usize::from(old_worked) + usize::from(new_worked);
        let panes_len_after = panes_len + usize::from(previous.is_none());
        let mut idle_episode_after = if state == State::Working {
            false
        } else {
            idle_episode
        };
        let all_idle = panes_len_after > 0 && idle_after == panes_len_after;
        let idle_episode_ready =
            all_idle && worked_after > 0 && !idle_episode_after && prior_state != Some(State::Idle);
        let aggregate_enabled = if idle_episode_ready {
            idle_episode_after = true;
            worked_after = 0;
            prior_matches && self.policy_enables(NotificationKind::AllIdle, session_id, None, None)
        } else {
            false
        };
        let clear_worked = idle_episode_ready;

        let episode_changed = !prior_matches
            || prior_state != Some(state)
            || seen != prior.map_or(0, |episode| episode.seen)
            || old_worked != new_worked
            || idle_episode != idle_episode_after;
        if pane_kind.is_none() && !aggregate_enabled && !episode_changed {
            return Ok(false);
        }

        let mut changed = false;
        if pane_kind.is_some() || aggregate_enabled {
            let transaction = self.connection.transaction()?;
            let mut push_created = false;
            if let Some(kind) = pane_kind {
                push_created |= insert_notification(
                    &transaction,
                    NotificationSource::Pane(observation.source.clone()),
                    kind,
                    if kind == NotificationKind::Attention {
                        observation.kind.clone()
                    } else {
                        None
                    },
                    Insertion {
                        store_id: &self.store_id,
                        content: &observation.content,
                        content_policy: self.content_policy,
                        observed_at_ms: observation.observed_at_ms,
                        now,
                    },
                )?;
            }
            if aggregate_enabled {
                let content = NotificationContent::default();
                push_created |= insert_notification(
                    &transaction,
                    NotificationSource::Session(SessionNotificationSource {
                        session: observation.source.session.clone(),
                    }),
                    NotificationKind::AllIdle,
                    None,
                    Insertion {
                        store_id: &self.store_id,
                        content: &content,
                        content_policy: self.content_policy,
                        observed_at_ms: observation.observed_at_ms,
                        now,
                    },
                )?;
            }
            transaction.commit()?;
            self.accepted_record_or_receipt(push_created);
            changed = true;
        }
        self.apply_episode(
            &observation.source,
            EpisodeUpdate {
                state,
                seen,
                worked: new_worked,
                idle: idle_after,
                worked_count: worked_after,
                idle_episode: idle_episode_after,
                clear_worked,
            },
        );
        Ok(changed)
    }
    fn apply_episode(&mut self, source: &PaneNotificationSource, update: EpisodeUpdate) {
        if !self.episodes.contains_key(&source.session.session_id) {
            let mut panes = BTreeMap::new();
            panes.insert(
                source.pane_id.clone(),
                Episode {
                    identity: Identity::new(source),
                    state: update.state,
                    seen: update.seen,
                    worked: update.worked,
                },
            );
            self.episode_count += 1;
            let session = SessionEpisodes {
                runtime: SessionRuntime::new(&source.session),
                panes,
                idle: update.idle,
                worked: update.worked_count,
                idle_episode: update.idle_episode,
            };
            self.episodes
                .insert(source.session.session_id.clone(), session);
            return;
        }
        let session = self.episodes.get_mut(&source.session.session_id).unwrap();
        if let Some(episode) = session.panes.get_mut(&source.pane_id) {
            if !episode.identity.matches(source) {
                episode.identity = Identity::new(source);
            }
            episode.state = update.state;
            episode.seen = update.seen;
            episode.worked = update.worked;
        } else {
            session.panes.insert(
                source.pane_id.clone(),
                Episode {
                    identity: Identity::new(source),
                    state: update.state,
                    seen: update.seen,
                    worked: update.worked,
                },
            );
            self.episode_count += 1;
        }
        session.idle = update.idle;
        session.idle_episode = update.idle_episode;
        if update.clear_worked {
            session.worked = 0;
            for episode in session.panes.values_mut() {
                episode.worked = false;
            }
        } else {
            session.worked = update.worked_count;
        }
    }
    fn prune(&mut self, now: u64) -> Result<()> {
        let transaction = self.connection.transaction()?;
        prune_transaction(&transaction, now)?;
        transaction.commit()?;
        self.next_expiry = None;
        Ok(())
    }
    pub(super) fn next_expiry(&mut self) -> Result<Option<u64>> {
        if let Some(expiry) = self.next_expiry {
            return Ok(expiry);
        }
        let expiry = self.connection.query_row(
            "SELECT MIN(expires) FROM (
                SELECT MIN(expires) AS expires FROM notifications
                UNION ALL
                SELECT MIN(expires) FROM channel_attention_receipts
            )",
            [],
            |row| row.get(0),
        )?;
        self.next_expiry = Some(expiry);
        Ok(expiry)
    }
    pub(super) fn expire(&mut self, now: u64) -> Result<bool> {
        let result = (|| {
            let before = self.retained()?;
            let transaction = self.connection.transaction()?;
            transaction.execute(
                "DELETE FROM channel_attention_receipts WHERE expires<=?1",
                [as_i64(now)?],
            )?;
            prune_transaction(&transaction, now)?;
            transaction.commit()?;
            self.next_expiry = None;
            Ok(self.retained()? != before)
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    pub(super) fn page(
        &mut self,
        query: &NotificationQuery,
        after: Option<&NotificationCursor>,
        baseline: bool,
        now: u64,
        mut health: NotificationHealth,
    ) -> Result<NotificationPage> {
        // Cursor mistakes are caller errors, not a poisoned storage engine.
        if let Some(cursor) = after {
            ensure!(
                cursor.store_id == self.store_id,
                "notification cursor belongs to another store"
            );
            ensure!(
                cursor.loss_generation <= self.dropped,
                "notification cursor loss generation is in the future"
            );
            let latest: u64 = match self.connection.query_row(
                "SELECT sequence FROM metadata WHERE singleton=1",
                [],
                |row| row.get(0),
            ) {
                Ok(latest) => latest,
                Err(error) => {
                    self.failed = true;
                    return Err(error.into());
                }
            };
            ensure!(
                cursor.sequence <= latest,
                "notification cursor is in the future"
            );
        }
        let result = self.page_inner(query, after, baseline, now, &mut health);
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    fn page_inner(
        &mut self,
        query: &NotificationQuery,
        after: Option<&NotificationCursor>,
        baseline: bool,
        now: u64,
        health: &mut NotificationHealth,
    ) -> Result<NotificationPage> {
        self.prune(now)?;
        let (latest, pruned): (u64, u64) = self.connection.query_row(
            "SELECT sequence,pruned FROM metadata WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        health.retained = self.retained()?;
        health.dropped_observations = health.dropped_observations.max(self.dropped);
        let mut notifications = Vec::new();
        let mut bytes = 0;
        let mut sequence = after.map_or(latest, |cursor| cursor.sequence);
        let gap = after.is_some_and(|cursor| {
            cursor.sequence < pruned || cursor.loss_generation < self.dropped
        });
        let mut has_more = false;
        if !baseline {
            // First inspection selects the newest matching page, while resumed
            // requests scan forwards. Both advance over nonmatching records.
            let sql = if after.is_some() {
                "SELECT sequence,record FROM notifications WHERE sequence>?1 ORDER BY sequence ASC"
            } else {
                "SELECT sequence,record FROM notifications WHERE sequence<=?1 ORDER BY sequence DESC"
            };
            let bound = after.map_or(latest, |cursor| cursor.sequence);
            let mut statement = self.connection.prepare(sql)?;
            let rows = statement.query_map([as_i64(bound)?], |row| {
                Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (entry_sequence, record) = row?;
                let mut notification: Notification = serde_json::from_str(&record)?;
                let mut record_bytes = record.len();
                if let NotificationSource::Channel(source) = &mut notification.source
                    && source.intent == ChannelAttentionKind::Note
                    && !query.supports_channel_notes
                {
                    source.intent = ChannelAttentionKind::Report;
                    record_bytes += "report".len() - "note".len();
                }
                let source_included = match &notification.source {
                    NotificationSource::Pane(_) => true,
                    NotificationSource::Channel(_) => query.include_channel_attention,
                    NotificationSource::Session(_) => query.include_session_aggregates,
                };
                let matches = source_included
                    && matches_scope(&query.scope, &notification.source)
                    && (query.kinds.is_empty() || query.kinds.contains(&notification.kind));
                if matches
                    && (notifications.len() >= usize::from(query.limit)
                        || bytes + record_bytes > PAGE_BYTES)
                {
                    has_more = after.is_some();
                    break;
                }
                if after.is_some() {
                    sequence = entry_sequence;
                }
                if matches {
                    bytes += record_bytes;
                    notifications.push(notification);
                }
            }
            if after.is_none() {
                notifications.reverse();
            }
            if !has_more {
                sequence = latest;
            }
        }
        Ok(NotificationPage {
            notifications,
            cursor: NotificationCursor {
                store_id: self.store_id.clone(),
                sequence,
                loss_generation: self.dropped,
            },
            gap,
            has_more,
            health: health.clone(),
        })
    }
}

struct Insertion<'a> {
    store_id: &'a str,
    content: &'a NotificationContent,
    content_policy: NotificationContentPolicy,
    observed_at_ms: u64,
    now: u64,
}

fn insert_notification(
    transaction: &Transaction<'_>,
    source: NotificationSource,
    kind: NotificationKind,
    attention_kind: Option<String>,
    insertion: Insertion<'_>,
) -> Result<bool> {
    let Insertion {
        store_id,
        content,
        content_policy,
        observed_at_ms,
        now,
    } = insertion;
    let sequence: i64 = transaction.query_row(
        "SELECT sequence FROM metadata WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    let sequence = sequence
        .checked_add(1)
        .context("notification sequence exhausted")?;
    let notification = Notification {
        sequence: sequence as u64,
        id: Uuid::new_v4().to_string(),
        source,
        attention_kind,
        kind,
        observed_at_ms,
        expires_at_ms: now.saturating_add(MAX_AGE_MS),
    };
    notification.validate()?;
    let record = serde_json::to_string(&notification)?;
    ensure!(
        record.len() <= MAX_RECORD_BYTES,
        "notification record exceeds byte bound"
    );
    transaction.execute(
        "INSERT INTO notifications VALUES (?1,?2,?3,?4)",
        params![
            sequence,
            as_i64(notification.expires_at_ms)?,
            record.len() as i64,
            record
        ],
    )?;
    transaction.execute(
        "UPDATE metadata SET sequence=?1 WHERE singleton=1",
        [sequence],
    )?;
    let push_created = super::push_store::enqueue_notification(
        transaction,
        &notification,
        content,
        content_policy,
        store_id,
        now,
    )?;
    prune_transaction(transaction, now)?;
    Ok(push_created)
}

fn as_i64(value: u64) -> Result<i64> {
    i64::try_from(value).context("notification integer exceeds durable range")
}
fn specificity(scope: &NotificationScope) -> usize {
    usize::from(scope.session_id.is_some())
        + usize::from(scope.workspace_id.is_some())
        + usize::from(scope.pane_id.is_some())
}
fn ambiguous(a: &NotificationScope, b: &NotificationScope) -> bool {
    fn overlap(a: &Option<String>, b: &Option<String>) -> bool {
        a.is_none() || b.is_none() || a == b
    }
    a != b
        && specificity(a) == specificity(b)
        && overlap(&a.session_id, &b.session_id)
        && overlap(&a.workspace_id, &b.workspace_id)
        && overlap(&a.pane_id, &b.pane_id)
}
pub(super) fn matches_scope(scope: &NotificationScope, source: &NotificationSource) -> bool {
    scope_matches(
        scope,
        &source.session().session_id,
        source.workspace_id(),
        source.pane_id(),
    )
}

fn scope_matches(
    scope: &NotificationScope,
    session_id: &str,
    workspace_id: Option<&str>,
    pane_id: Option<&str>,
) -> bool {
    scope
        .session_id
        .as_ref()
        .is_none_or(|id| id.as_str() == session_id)
        && scope
            .workspace_id
            .as_ref()
            .is_none_or(|id| workspace_id == Some(id.as_str()))
        && scope
            .pane_id
            .as_ref()
            .is_none_or(|id| pane_id == Some(id.as_str()))
}
fn prune_transaction(transaction: &Transaction<'_>, now: u64) -> Result<()> {
    let expired: Option<i64> = transaction.query_row(
        "SELECT MAX(sequence) FROM notifications WHERE expires<=?1",
        [as_i64(now)?],
        |row| row.get(0),
    )?;
    if let Some(sequence) = expired {
        prune_through(transaction, sequence)?;
    }
    let (mut count, mut bytes): (usize, usize) = transaction.query_row(
        "SELECT retained,bytes FROM metadata WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if count > MAX_RECORDS || bytes > MAX_BYTES {
        let mut statement = transaction
            .prepare("SELECT sequence,bytes FROM notifications ORDER BY sequence ASC")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, usize>(1)?))
        })?;
        let mut cutoff = None;
        for row in rows {
            let (sequence, entry_bytes) = row?;
            count -= 1;
            bytes -= entry_bytes;
            cutoff = Some(sequence);
            if count <= MAX_RECORDS && bytes <= MAX_BYTES {
                break;
            }
        }
        drop(statement);
        if let Some(sequence) = cutoff {
            prune_through(transaction, sequence)?;
        }
    }
    Ok(())
}
fn prune_through(transaction: &Transaction<'_>, sequence: i64) -> Result<()> {
    transaction.execute("DELETE FROM notifications WHERE sequence<=?1", [sequence])?;
    transaction.execute(
        "UPDATE metadata SET pruned=MAX(pruned,?1) WHERE singleton=1",
        [sequence],
    )?;
    Ok(())
}
fn private_path(path: &Path) -> Result<File> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut current = PathBuf::from("/");
    for component in absolute.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => {
                current.push(name);
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&current)?;
            }
            _ => anyhow::bail!("notification path may not traverse parent components"),
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&absolute)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.permissions().mode() & 0o077 == 0,
        "notification directory must be private and current-user-owned"
    );
    Ok(file)
}
fn open_private(path: &Path, create: bool) -> Result<File> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => ensure!(
            metadata.is_file()
                && metadata.nlink() == 1
                && metadata.uid() == rustix::process::geteuid().as_raw()
                && metadata.permissions().mode() & 0o077 == 0,
            UnsafeStorage
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) {
                anyhow::Error::new(UnsafeStorage)
            } else {
                error.into()
            }
        })?;
    super::super::registry::check_file(&file).map_err(|_| anyhow::Error::new(UnsafeStorage))?;
    ensure!(file.metadata()?.nlink() == 1, UnsafeStorage);
    Ok(file)
}
