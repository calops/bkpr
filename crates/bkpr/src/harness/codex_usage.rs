//! Passively observe the owned TUI's existing account and thread-setting traffic.
use anyhow::{Context, Result, ensure};
use bkpr_protocol::usage::{
    AccountUsage, UsageAccount, UsageObservation, UsageReport, UsageSelection, UsageUnit,
    UsageWindow,
};
use bkpr_protocol::{HarnessModel, HarnessModelKind, NativeConversation};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const MAX_PENDING: usize = 32;
const MAX_NATIVE_BYTES: usize = 256 * 1024;
const MAX_ROUTING_BYTES: usize = 4096;
const MAX_MODEL_IDENTITY_BYTES: usize = 256;
const MAX_THREAD_ID_BYTES: usize = 1024;
const PROVIDER: &str = "openai-codex";

enum Event {
    Connected(u64),
    Request(u64, String, ReadKind, Option<String>),
    Message(u64, u64, Value),
    QuotaBytes(u64, u64, Vec<u8>),
    Disconnected(u64),
    Selected(u64, String, Option<String>),
    Settings(u64, Option<SettingsUpdate>),
    ModelBound(u64, NativeConversation, Option<HarnessModel>),
    Failed,
}

#[derive(Clone, Copy)]
enum ReadKind {
    Account,
    Limits,
}

/// Bounded, nonblocking observation beside the native transport forwarding path.
pub(super) struct Observer {
    sender: mpsc::SyncSender<Event>,
    pending: Mutex<BTreeSet<(u64, String)>>,
    failed: Arc<AtomicBool>,
}

/// Keep backend I/O off native forwarding threads; join the owned worker on exit.
pub(super) fn observe<T>(
    mut publish: impl FnMut(UsageReport) -> Result<()> + Send,
    mut publish_model: impl FnMut(NativeConversation, Option<HarnessModel>) -> Result<()> + Send,
    run: impl FnOnce(&Observer) -> Result<T>,
) -> Result<T> {
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::sync_channel(MAX_PENDING);
        let failed = Arc::new(AtomicBool::new(false));
        let failure = Arc::clone(&failed);
        let worker = scope.spawn(move || {
            let mut state = State {
                namespace: Uuid::new_v4(),
                ..State::default()
            };
            let mut sequence = 0;
            let mut last_model = None;
            let mut usage_active = true;
            loop {
                let mut changed = false;
                if !failure.load(Ordering::Acquire) {
                    let Ok(event) = receiver.recv() else { break };
                    for event in std::iter::once(event).chain(receiver.try_iter().take(MAX_PENDING))
                    {
                        if failure.load(Ordering::Acquire) {
                            break;
                        }
                        match state.apply(event) {
                            Ok(observed) => changed |= observed,
                            Err(_) => {
                                failure.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                }
                // An in-flight callback can lose the observer's queue. Exit only after
                // processing the failure that this iteration actually observed.
                let stopping = failure.load(Ordering::Acquire);
                if stopping {
                    state.unavailable("Passive native usage observation failed");
                    state.withdraw_model();
                    changed = true;
                }
                if state.model != last_model {
                    last_model.clone_from(&state.model);
                    if let Some((root, model)) = last_model.clone() {
                        // A newer thread may already have rebound while this bounded worker was draining.
                        let _ = publish_model(root, model);
                    }
                }
                if changed && usage_active {
                    sequence += 1;
                    let report = state.report(sequence);
                    if publish(report).is_err() {
                        eprintln!(
                            "bkpr: passive Codex usage publication failed; collector is inactive"
                        );
                        usage_active = false;
                    }
                }
                if stopping {
                    break;
                }
            }
        });
        let observer = Observer {
            sender,
            pending: Mutex::new(BTreeSet::new()),
            failed,
        };
        let result = run(&observer);
        drop(observer);
        if worker.join().is_err() {
            eprintln!("bkpr: passive Codex usage worker stopped");
        }
        result
    })
}

impl Observer {
    fn fail(&self) {
        self.failed.store(true, Ordering::Release);
        let _ = self.sender.try_send(Event::Failed);
    }
    fn send(&self, event: Event) {
        if !self.failed.load(Ordering::Acquire) && self.sender.try_send(event).is_err() {
            self.fail();
        }
    }

    /// Begin a fresh native connection without inheriting account association.
    pub(super) fn connected(&self, connection: u64) {
        self.send(Event::Connected(connection));
    }

    /// Retire pending read correlations and publish an unavailable observation.
    pub(super) fn disconnected(&self, connection: u64) {
        self.pending
            .lock()
            .retain(|(owner, _)| *owner != connection);
        self.send(Event::Disconnected(connection));
    }

    /// Record the provider from an admitted root thread-selection response.
    pub(super) fn selected(&self, connection: u64, thread: &str, provider: Option<&str>) {
        self.send(Event::Selected(
            connection,
            thread.into(),
            provider
                .filter(|value| valid_text(value))
                .map(str::to_owned),
        ));
    }

    /// Seed the model for the exact root acknowledged by Bkpr.
    pub(super) fn model_bound(
        &self,
        connection: u64,
        root: NativeConversation,
        model: Option<&str>,
        provider: Option<&str>,
    ) {
        self.send(Event::ModelBound(
            connection,
            root,
            model.and_then(|id| selected_model(Cow::Borrowed(id), provider)),
        ));
    }

    /// Correlate only reads already issued by the TUI; never send native requests.
    pub(super) fn request(
        &self,
        connection: u64,
        method: Option<&str>,
        id: Option<&Value>,
        thread: Option<&str>,
    ) {
        let kind = match method {
            Some("account/read") => ReadKind::Account,
            Some("account/rateLimits/read") => ReadKind::Limits,
            _ => return,
        };
        let Some(id) = id.and_then(request_id) else {
            return;
        };
        let mut pending = self.pending.lock();
        if pending.len() >= MAX_PENDING {
            self.fail();
            return;
        }
        pending.insert((connection, id.clone()));
        self.send(Event::Request(
            connection,
            id,
            kind,
            thread
                .filter(|id| id.len() <= MAX_THREAD_ID_BYTES)
                .map(str::to_owned),
        ));
    }

    /// Observe complete native messages without retaining unrelated response bodies.
    pub(super) fn response(&self, connection: u64, bytes: &[u8]) {
        if self.failed.load(Ordering::Acquire) {
            return;
        }
        let Some(message) = native_metadata(bytes) else {
            return;
        };
        if message.method == Some("thread/settings/updated") {
            self.send(Event::Settings(connection, settings_update(bytes).ok()));
            return;
        }
        let notification = matches!(
            message.method,
            Some("account/updated" | "account/rateLimits/updated")
        );
        let response = message.method.is_none() && {
            let mut pending = self.pending.lock();
            !pending.is_empty()
                && message
                    .id
                    .as_ref()
                    .and_then(request_id)
                    .is_some_and(|id| pending.remove(&(connection, id)))
        };
        if !notification && !response {
            return;
        }
        if bytes.len() > MAX_NATIVE_BYTES {
            self.fail();
            return;
        }
        self.send(Event::QuotaBytes(connection, now_ms(), bytes.to_vec()));
    }
}

#[derive(Default, Deserialize)]
struct Metadata<'a> {
    #[serde(borrow)]
    method: Option<&'a str>,
    id: Option<Value>,
}

fn prefix_value<'a, T: Deserialize<'a>>(bytes: &mut &'a [u8]) -> Option<T> {
    let mut values = serde_json::Deserializer::from_slice(bytes).into_iter::<T>();
    let value = values.next()?.ok()?;
    *bytes = &bytes[values.byte_offset()..];
    Some(value)
}

fn prefix_metadata(bytes: &[u8]) -> Option<Metadata<'_>> {
    let mut bytes = bytes[..bytes.len().min(MAX_ROUTING_BYTES)]
        .trim_ascii_start()
        .strip_prefix(b"{")?
        .trim_ascii_start();
    let mut metadata = Metadata::default();
    loop {
        let key: &str = prefix_value(&mut bytes)?;
        bytes = bytes
            .trim_ascii_start()
            .strip_prefix(b":")?
            .trim_ascii_start();
        match key {
            "method" => {
                metadata.method = Some(prefix_value(&mut bytes)?);
                return Some(metadata);
            }
            "id" => {
                if !matches!(bytes.first(), Some(b'"' | b'-' | b'0'..=b'9')) {
                    return None;
                }
                metadata.id = Some(prefix_value(&mut bytes)?);
            }
            "params" | "result" | "error" => {
                return metadata.id.is_some().then_some(metadata);
            }
            _ => {
                prefix_value::<serde::de::IgnoredAny>(&mut bytes)?;
            }
        }
        bytes = bytes.trim_ascii_start();
        if bytes.starts_with(b"}") {
            return Some(metadata);
        }
        bytes = bytes.strip_prefix(b",")?.trim_ascii_start();
    }
}

fn native_metadata(bytes: &[u8]) -> Option<Metadata<'_>> {
    prefix_metadata(bytes).or_else(|| {
        (bytes.len() <= MAX_NATIVE_BYTES)
            .then(|| serde_json::from_slice(bytes).ok())
            .flatten()
    })
}

struct SettingsUpdate {
    thread: String,
    provider: String,
    model: SettingsModel,
}

enum SettingsModel {
    Missing,
    Observed(Option<HarnessModel>),
}

fn settings_update(bytes: &[u8]) -> Result<SettingsUpdate> {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow)]
        params: Settings<'a>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Settings<'a> {
        #[serde(borrow)]
        thread_id: &'a RawValue,
        #[serde(borrow)]
        thread_settings: Provider<'a>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Provider<'a> {
        #[serde(borrow)]
        model_provider: &'a RawValue,
        #[serde(borrow)]
        model: Option<&'a RawValue>,
    }
    let Envelope { params } = serde_json::from_slice(bytes)?;
    let thread = bounded_text(params.thread_id, MAX_THREAD_ID_BYTES)?;
    let provider = bounded_text(
        params.thread_settings.model_provider,
        MAX_MODEL_IDENTITY_BYTES,
    )?;
    let model = match params.thread_settings.model {
        None => SettingsModel::Missing,
        Some(id) => SettingsModel::Observed(
            bounded_text(id, MAX_MODEL_IDENTITY_BYTES)
                .ok()
                .and_then(|id| selected_model(id, Some(&provider))),
        ),
    };
    Ok(SettingsUpdate {
        thread: thread.into_owned(),
        provider: provider.into_owned(),
        model,
    })
}

fn bounded_text(raw: &RawValue, limit: usize) -> Result<Cow<'_, str>> {
    #[derive(Deserialize)]
    struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

    // Check the borrowed wire token before Serde can allocate escape scratch.
    // A JSON \uXXXX escape needs at most six bytes per decoded UTF-8 byte.
    let wire = raw.get();
    ensure!(
        wire.len() <= 6 * limit + 2,
        "oversized native settings identity"
    );
    let Text(value) = serde_json::from_str(wire)?;
    ensure!(
        valid_identity(&value, limit),
        "invalid native settings identity"
    );
    Ok(value)
}

fn valid_identity(value: &str, limit: usize) -> bool {
    value.len() <= limit && !value.trim().is_empty() && !value.chars().any(char::is_control)
}

fn selected_model(id: Cow<'_, str>, provider: Option<&str>) -> Option<HarnessModel> {
    valid_identity(&id, MAX_MODEL_IDENTITY_BYTES).then(|| HarnessModel {
        kind: HarnessModelKind::Selected,
        id: id.into_owned(),
        provider: provider
            .filter(|value| valid_identity(value, MAX_MODEL_IDENTITY_BYTES))
            .map(str::to_owned),
        label: None,
    })
}

fn request_id(id: &Value) -> Option<String> {
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return None;
    }
    if id.as_str().is_some_and(|id| id.len() > 256) {
        return None;
    }
    let encoded = id.to_string();
    (encoded.len() <= 256).then_some(encoded)
}

#[derive(Default)]
struct State {
    connection: u64,
    connected: bool,
    namespace: Uuid,
    auth_generation: u64,
    notifications_retired: bool,
    pending: BTreeMap<String, (ReadKind, Option<String>)>,
    snapshots: BTreeMap<String, Value>,
    window_times: BTreeMap<String, u64>,
    other_accounts: BTreeMap<String, AccountUsage>,
    account_id: Option<String>,
    account_label: Option<String>,
    routing_account_id: Option<String>,
    routing_label: Option<String>,
    local_id: Option<String>,
    subscription_observed: bool,
    observed_at_ms: u64,
    unavailable: Option<&'static str>,
    selected_thread: Option<String>,
    model_provider: Option<String>,
    model: Option<(NativeConversation, Option<HarnessModel>)>,
    chatgpt: Option<bool>,
}

impl State {
    fn withdraw_model(&mut self) {
        if let Some((_, model)) = &mut self.model {
            *model = None;
        }
    }

    fn clear(&mut self) {
        self.pending.clear();
        self.snapshots.clear();
        self.window_times.clear();
        self.other_accounts.clear();
        self.account_id = None;
        self.account_label = None;
        self.routing_account_id = None;
        self.routing_label = None;
        self.local_id = None;
        self.subscription_observed = false;
        self.chatgpt = None;
        self.unavailable = None;
    }

    fn unavailable(&mut self, reason: &'static str) {
        self.clear();
        self.observed_at_ms = now_ms();
        self.unavailable = Some(reason);
    }

    fn observe_subscription(&mut self) {
        self.subscription_observed = true;
        if self.account_id.is_some() {
            self.local_id = None;
        } else if self.local_id.is_none() {
            self.local_id = Some(format!(
                "codex:{}:{}:{}",
                self.namespace, self.connection, self.auth_generation
            ));
        }
    }

    fn apply(&mut self, event: Event) -> Result<bool> {
        match event {
            Event::QuotaBytes(connection, observed_at_ms, bytes)
                if self.connected && connection == self.connection =>
            {
                self.apply(Event::Message(
                    connection,
                    observed_at_ms,
                    serde_json::from_slice(&bytes)?,
                ))
            }
            Event::Selected(connection, thread, provider)
                if self.connected && connection == self.connection =>
            {
                self.selected_thread = Some(thread);
                self.model_provider = provider;
                Ok(true)
            }
            Event::Settings(connection, update)
                if self.connected && connection == self.connection =>
            {
                let SettingsUpdate {
                    thread,
                    provider,
                    model,
                } = update.context("invalid native thread settings")?;
                if self.selected_thread.as_deref() != Some(thread.as_str()) {
                    return Ok(false);
                }
                let changed = self.model_provider.as_deref() != Some(&provider);
                if let Some((root, observation)) = &mut self.model
                    && root.id == thread
                {
                    match model {
                        SettingsModel::Observed(next) => *observation = next,
                        SettingsModel::Missing if changed => *observation = None,
                        SettingsModel::Missing => {}
                    }
                }
                self.model_provider = Some(provider);
                Ok(changed)
            }
            Event::ModelBound(connection, root, model)
                if self.connected
                    && connection == self.connection
                    && self.selected_thread.as_deref() == Some(root.id.as_str()) =>
            {
                self.model = Some((root, model));
                Ok(false)
            }
            Event::Failed => Ok(false),
            Event::Connected(connection) if connection > self.connection => {
                self.connection = connection;
                self.connected = true;
                self.auth_generation = 0;
                self.notifications_retired = false;
                self.withdraw_model();
                self.selected_thread = None;
                self.model_provider = None;
                self.unavailable("Waiting for passive native allowance observation");
                Ok(true)
            }
            Event::Disconnected(connection) if self.connected && connection == self.connection => {
                self.connected = false;
                self.notifications_retired = true;
                self.unavailable("Native usage connection closed");
                self.withdraw_model();
                self.selected_thread = None;
                self.model_provider = None;
                Ok(true)
            }
            Event::Request(connection, id, kind, thread)
                if self.connected && connection == self.connection =>
            {
                ensure!(
                    self.pending.len() < MAX_PENDING,
                    "too many native usage reads"
                );
                let provider = thread
                    .filter(|thread| self.selected_thread.as_deref() == Some(thread.as_str()))
                    .and(self.model_provider.as_deref())
                    .map(|provider| {
                        if provider == "openai" && self.chatgpt == Some(true) {
                            PROVIDER.into()
                        } else {
                            provider.to_owned()
                        }
                    });
                self.pending.insert(id, (kind, provider));
                Ok(false)
            }
            Event::Message(connection, observed_at_ms, message)
                if self.connected && connection == self.connection =>
            {
                if message["method"] == "account/updated" {
                    if message.pointer("/params/reason").and_then(Value::as_str)
                        == Some("workspaceRoutingReady")
                    {
                        return Ok(false);
                    }
                    self.auth_generation += 1;
                    self.notifications_retired = true;
                    self.unavailable("Native account changed; waiting for account observation");
                    return Ok(true);
                }
                if message["method"] == "account/rateLimits/updated" {
                    if self.notifications_retired {
                        return Ok(false);
                    }
                    let snapshot = retained_snapshot(
                        message
                            .pointer("/params/rateLimits")
                            .context("native usage update missing limits")?,
                    )?;
                    let id = snapshot["limitId"].as_str().unwrap_or("default");
                    ensure!(
                        self.snapshots.contains_key(id) || self.snapshots.len() < 32,
                        "too many native usage buckets"
                    );
                    record_sample_times(id, &snapshot, observed_at_ms, &mut self.window_times);
                    merge(
                        self.snapshots
                            .entry(id.into())
                            .or_insert_with(|| Value::Object(Default::default())),
                        &snapshot,
                    );
                    if self.chatgpt == Some(true) || self.subscription_observed {
                        self.observe_subscription();
                    }
                    self.observed_at_ms = observed_at_ms;
                    self.unavailable = None;
                    return Ok(true);
                }
                let Some((kind, provider)) = message
                    .get("id")
                    .and_then(request_id)
                    .and_then(|id| self.pending.remove(&id))
                else {
                    return Ok(false);
                };
                let Some(result) = message.get("result") else {
                    return Ok(false);
                };
                match kind {
                    ReadKind::Account => {
                        if result.pointer("/account/type").and_then(Value::as_str)
                            != Some("chatgpt")
                        {
                            if self.chatgpt == Some(true) || self.subscription_observed {
                                self.auth_generation += 1;
                            }
                            self.unavailable(
                                "Native account does not expose passive subscription limits",
                            );
                            self.chatgpt = Some(false);
                            self.notifications_retired = true;
                            return Ok(true);
                        }
                        self.routing_account_id = result
                            .pointer("/workspaceRouting/chatgptAccountId")
                            .and_then(Value::as_str)
                            .filter(|value| valid_text(value))
                            .map(str::to_owned);
                        self.routing_label = result
                            .pointer("/account/email")
                            .and_then(Value::as_str)
                            .filter(|value| valid_text(value))
                            .map(str::to_owned);
                        self.chatgpt = Some(true);
                        Ok(true)
                    }
                    ReadKind::Limits => {
                        let mut snapshots = BTreeMap::new();
                        if let Some(buckets) = result["rateLimitsByLimitId"].as_object() {
                            ensure!(buckets.len() <= 32, "too many native usage buckets");
                            for (id, snapshot) in buckets {
                                ensure!(valid_text(id), "invalid native usage bucket");
                                snapshots.insert(id.clone(), retained_snapshot(snapshot)?);
                            }
                        } else if let Some(snapshot) =
                            result.get("rateLimits").filter(|value| value.is_object())
                        {
                            snapshots.insert(
                                snapshot["limitId"].as_str().unwrap_or("default").into(),
                                retained_snapshot(snapshot)?,
                            );
                        } else {
                            anyhow::bail!("native usage response missing limits");
                        }
                        let account = result["accountId"]
                            .as_str()
                            .filter(|value| valid_text(value))
                            .map(str::to_owned);
                        let native_subscription = account.is_some()
                            || snapshots.values().any(|snapshot: &Value| {
                                snapshot["primary"].is_object() || snapshot["secondary"].is_object()
                            });
                        let provider = if native_subscription {
                            Some(PROVIDER.to_owned())
                        } else {
                            provider
                        };
                        let Some(provider) = provider else {
                            self.unavailable("Native allowance provider identity is unavailable");
                            return Ok(true);
                        };
                        if provider != PROVIDER {
                            ensure!(
                                self.other_accounts.contains_key(&provider)
                                    || self.other_accounts.len() < 31,
                                "too many native provider accounts"
                            );
                            let mut windows = Vec::new();
                            for (id, snapshot) in &snapshots {
                                decode_snapshot(id, snapshot, &mut windows)?;
                            }
                            for window in &mut windows {
                                window.observed_at_ms = Some(
                                    if window.used.is_some()
                                        || window.remaining.is_some()
                                        || window.limit.is_some()
                                    {
                                        observed_at_ms
                                    } else {
                                        0
                                    },
                                );
                            }
                            self.other_accounts.insert(provider.clone(), AccountUsage {
                                account: UsageAccount { provider_name: provider.clone(), provider_id: provider, account_id: None, account_label: None, local_id: None },
                                observed_at_ms,
                                observation: if windows.is_empty() { UsageObservation::Unavailable { reason: "Native provider has not reported allowance measurements".into() } }
                                    else { UsageObservation::Available { source_at_ms: None, windows } },
                            });
                            return Ok(true);
                        }
                        self.window_times.clear();
                        for (id, snapshot) in &snapshots {
                            record_sample_times(
                                id,
                                snapshot,
                                observed_at_ms,
                                &mut self.window_times,
                            );
                        }
                        self.snapshots = snapshots;
                        if account.is_some()
                            && self.routing_account_id.is_some()
                            && account != self.routing_account_id
                        {
                            self.routing_account_id = None;
                            self.routing_label = None;
                        }
                        self.account_id = account
                            .or_else(|| self.account_id.take())
                            .or_else(|| self.routing_account_id.clone());
                        self.account_label = self.routing_label.clone();
                        self.observe_subscription();
                        self.observed_at_ms = observed_at_ms;
                        self.unavailable = None;
                        Ok(true)
                    }
                }
            }
            _ => Ok(false),
        }
    }

    fn report(&self, sequence: u64) -> UsageReport {
        let mut windows = Vec::new();
        let decoded = self
            .snapshots
            .iter()
            .try_for_each(|(id, snapshot)| decode_snapshot(id, snapshot, &mut windows));
        for window in &mut windows {
            window.observed_at_ms = Some(self.window_times.get(&window.id).copied().unwrap_or(0));
        }
        let observation = match (self.unavailable, decoded) {
            (Some(reason), _) => UsageObservation::Unavailable {
                reason: reason.into(),
            },
            (_, Err(_)) => UsageObservation::Unavailable {
                reason: "Native usage snapshot is invalid or exceeds capacity".into(),
            },
            _ if windows.is_empty() => UsageObservation::Unavailable {
                reason: "No passive native allowance observation".into(),
            },
            _ => UsageObservation::Available {
                source_at_ms: None,
                windows,
            },
        };
        UsageReport {
            sequence,
            version_requirement: None,
            accounts: vec![AccountUsage {
                account: UsageAccount {
                    provider_id: PROVIDER.into(),
                    provider_name: "OpenAI Codex".into(),
                    account_id: self.account_id.clone(),
                    account_label: self.account_label.clone(),
                    local_id: self.local_id.clone(),
                },
                observed_at_ms: self.observed_at_ms,
                observation,
            }]
            .into_iter()
            .chain(self.other_accounts.values().cloned())
            .collect(),
            active: self
                .model_provider
                .as_ref()
                .map(|provider| {
                    let subscription = provider == PROVIDER
                        || (provider == "openai"
                            && (self.chatgpt == Some(true) || self.subscription_observed));
                    UsageSelection {
                        provider_id: if subscription {
                            PROVIDER.into()
                        } else {
                            provider.clone()
                        },
                        account_id: if subscription {
                            self.account_id.clone()
                        } else {
                            None
                        },
                        local_id: if subscription && self.account_id.is_none() {
                            self.local_id.clone()
                        } else {
                            None
                        },
                    }
                })
                .into_iter()
                .collect(),
        }
    }
}

fn valid_text(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

fn retained_snapshot(snapshot: &Value) -> Result<Value> {
    fn fields(value: &Value, keys: &[&str]) -> Result<Value> {
        ensure!(value.is_object(), "invalid native usage object");
        let mut result = serde_json::Map::new();
        for &key in keys {
            if let Some(value) = value.get(key) {
                ensure!(
                    !value.is_object() && !value.is_array(),
                    "invalid native usage field"
                );
                ensure!(
                    value.as_str().is_none_or(|value| value.len() <= 256),
                    "oversized native usage field"
                );
                result.insert(key.into(), value.clone());
            }
        }
        Ok(Value::Object(result))
    }
    let mut result = fields(snapshot, &["limitId", "limitName"])?;
    for (key, keys) in [
        (
            "primary",
            &["usedPercent", "windowDurationMins", "resetsAt"][..],
        ),
        (
            "secondary",
            &["usedPercent", "windowDurationMins", "resetsAt"][..],
        ),
        ("credits", &["hasCredits", "unlimited", "balance"][..]),
        (
            "individualLimit",
            &["unit", "limit", "used", "remainingPercent", "resetsAt"][..],
        ),
    ] {
        if let Some(value) = snapshot.get(key).filter(|value| !value.is_null()) {
            result[key] = fields(value, keys)?;
        }
    }
    Ok(result)
}

fn merge(target: &mut Value, update: &Value) {
    if let (Some(target), Some(update)) = (target.as_object_mut(), update.as_object()) {
        for (key, value) in update {
            if value.is_null() {
                continue;
            }
            if value.is_object() {
                merge(
                    target
                        .entry(key.clone())
                        .or_insert_with(|| Value::Object(Default::default())),
                    value,
                );
            } else {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

fn amount(value: &Value) -> Option<f64> {
    let value = value.as_f64().or_else(|| value.as_str()?.parse().ok())?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn signed_amount(value: &Value) -> Option<f64> {
    let value = value.as_f64().or_else(|| value.as_str()?.parse().ok())?;
    value.is_finite().then_some(value)
}

fn seconds(value: &Value) -> Option<u64> {
    value.as_u64()?.checked_mul(1000)
}

fn record_sample_times(id: &str, snapshot: &Value, at: u64, times: &mut BTreeMap<String, u64>) {
    for (kind, measured) in [
        (
            "primary",
            amount(&snapshot["primary"]["usedPercent"]).is_some(),
        ),
        (
            "secondary",
            amount(&snapshot["secondary"]["usedPercent"]).is_some(),
        ),
        (
            "spend",
            amount(&snapshot["individualLimit"]["used"]).is_some(),
        ),
        (
            "credits",
            signed_amount(&snapshot["credits"]["balance"]).is_some(),
        ),
    ] {
        if measured {
            times.insert(format!("{id}:{kind}"), at);
        }
    }
}

fn decode_snapshot(id: &str, snapshot: &Value, windows: &mut Vec<UsageWindow>) -> Result<()> {
    let label = snapshot["limitName"].as_str().unwrap_or(id);
    for key in ["primary", "secondary"] {
        let Some(window) = snapshot.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        let used = window
            .get("usedPercent")
            .filter(|value| !value.is_null())
            .map(|value| amount(value).context("invalid native used percentage"))
            .transpose()?;
        windows.push(UsageWindow {
            id: format!("{id}:{key}"),
            label: format!("{label} {key}"),
            unit: UsageUnit::Fraction {},
            used: used.map(|value| value / 100.0),
            remaining: None,
            limit: None,
            resets_at_ms: seconds(&window["resetsAt"]),
            duration_seconds: window["windowDurationMins"]
                .as_u64()
                .and_then(|value| value.checked_mul(60))
                .filter(|value| *value > 0),
            notes: Vec::new(),
            limited: None,
            next_expiry_at_ms: None,
            observed_at_ms: None,
        });
    }
    if let Some(cap) = snapshot
        .get("individualLimit")
        .filter(|value| !value.is_null())
    {
        let unit = match cap["unit"].as_str() {
            Some("credit") => UsageUnit::Credits {},
            Some("usd") => UsageUnit::Currency { code: "USD".into() },
            _ => anyhow::bail!("unknown native spend unit"),
        };
        if let Some(used) = amount(&cap["used"]) {
            windows.push(UsageWindow {
                id: format!("{id}:spend"),
                label: format!("{label} spend"),
                unit,
                used: Some(used),
                remaining: None,
                limit: amount(&cap["limit"]),
                resets_at_ms: seconds(&cap["resetsAt"]),
                duration_seconds: None,
                notes: Vec::new(),
                limited: None,
                next_expiry_at_ms: None,
                observed_at_ms: None,
            });
        }
    }
    if let Some(credits) = snapshot
        .get("credits")
        .filter(|value| value["unlimited"] == false)
        && let Some(balance) = signed_amount(&credits["balance"])
    {
        windows.push(UsageWindow {
            id: format!("{id}:credits"),
            label: format!("{label} credits"),
            unit: UsageUnit::Credits {},
            used: None,
            remaining: Some(balance),
            limit: None,
            resets_at_ms: None,
            duration_seconds: None,
            notes: Vec::new(),
            limited: None,
            next_expiry_at_ms: None,
            observed_at_ms: None,
        });
    }
    ensure!(windows.len() <= 64, "too many native usage windows");
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{sync::mpsc::channel, time::Duration};

    fn model_root() -> NativeConversation {
        NativeConversation {
            id: "selected".into(),
            source: bkpr_protocol::ConversationSource::CodexStart,
            generation: 1,
        }
    }

    fn selected_state() -> Result<(NativeConversation, State)> {
        let root = model_root();
        let mut state = State::default();
        state.apply(Event::Connected(1))?;
        state.apply(Event::Selected(1, root.id.clone(), Some("openai".into())))?;
        state.apply(Event::ModelBound(
            1,
            root.clone(),
            selected_model("initial".into(), Some("openai")),
        ))?;
        Ok((root, state))
    }

    fn settings(connection: u64, thread: &str, provider: &str, model: Option<&str>) -> Event {
        let model = model.map_or(String::new(), |raw| format!(r#", "model":{raw}"#));
        let wire = format!(
            r#"{{"method":"thread/settings/updated","params":{{"threadId":"{thread}","threadSettings":{{"modelProvider":"{provider}"{model},"collaborationMode":{{"settings":{{"model":"not-the-picker"}}}}}}}}}}"#,
        );
        Event::Settings(connection, Some(settings_update(wire.as_bytes()).unwrap()))
    }

    #[test]
    fn native_model_updates_require_the_selected_thread_and_connection() -> Result<()> {
        let (root, mut state) = selected_state()?;
        for event in [
            settings(2, "selected", "openai", Some(r#""wrong-connection""#)),
            settings(1, "other", "openai", Some(r#""wrong-thread""#)),
        ] {
            state.apply(event)?;
        }
        assert_eq!(
            state.model,
            Some((
                root.clone(),
                selected_model("initial".into(), Some("openai"))
            ))
        );
        state.apply(settings(1, "selected", "openai", Some(r#""new-picker""#)))?;
        assert_eq!(
            state.model,
            Some((
                root.clone(),
                selected_model("new-picker".into(), Some("openai"))
            ))
        );
        state.apply(Event::Disconnected(1))?;
        assert_eq!(state.model, Some((root, None)));
        Ok(())
    }

    #[test]
    fn provider_only_change_withdraws_model_until_the_replacement_is_known() -> Result<()> {
        let (root, mut state) = selected_state()?;
        state.apply(settings(1, "selected", "openai", None))?;
        assert_eq!(
            state.model,
            Some((
                root.clone(),
                selected_model("initial".into(), Some("openai"))
            ))
        );
        state.apply(settings(1, "selected", "gateway", None))?;
        assert_eq!(state.model, Some((root.clone(), None)));
        state.apply(settings(
            1,
            "selected",
            "gateway",
            Some(r#""served-model""#),
        ))?;
        assert_eq!(
            state.model,
            Some((root, selected_model("served-model".into(), Some("gateway"))))
        );
        Ok(())
    }

    #[test]
    fn selected_model_bounds_apply_to_encoded_and_decoded_settings() -> Result<()> {
        let (root, mut state) = selected_state()?;
        let largest = format!(r#""{}""#, r"\u006d".repeat(MAX_MODEL_IDENTITY_BYTES));
        state.apply(settings(1, "selected", "openai", Some(&largest)))?;
        assert_eq!(
            state.model.as_ref().unwrap().1.as_ref().unwrap().id,
            "m".repeat(MAX_MODEL_IDENTITY_BYTES)
        );
        for invalid in [
            format!(r#""{}""#, "x".repeat(MAX_MODEL_IDENTITY_BYTES + 1)),
            format!(r#""{}""#, r"\u006d".repeat(MAX_MODEL_IDENTITY_BYTES + 1)),
            r#""a\u0000b""#.into(),
        ] {
            state.apply(settings(1, "selected", "openai", Some(&largest)))?;
            state.apply(settings(1, "selected", "openai", Some(&invalid)))?;
            assert_eq!(state.model, Some((root.clone(), None)));
        }
        assert!(selected_model("x".repeat(MAX_MODEL_IDENTITY_BYTES + 1).into(), None).is_none());
        Ok(())
    }

    #[test]
    fn malformed_settings_withdraw_only_for_the_active_connection() -> Result<()> {
        const WAIT: Duration = Duration::from_secs(2);
        const INVALID: &[u8] = br#"{"method":"thread/settings/updated","params":{"threadId":"selected","threadSettings":{"modelProvider":42}}}"#;
        const VALID: &[u8] = br#"{"method":"thread/settings/updated","params":{"threadId":"selected","threadSettings":{"modelProvider":"openai","model":"still-active"}}}"#;
        let root = model_root();
        let (published, models) = channel();
        observe(
            |_| Ok(()),
            |binding, model| {
                published.send((binding, model.map(|model| model.id)))?;
                Ok(())
            },
            |observer| -> Result<()> {
                observer.connected(1);
                observer.disconnected(1);
                observer.connected(2);
                observer.selected(2, &root.id, Some("openai"));
                observer.model_bound(2, root.clone(), Some("picker"), Some("openai"));
                assert_eq!(
                    models.recv_timeout(WAIT)?,
                    (root.clone(), Some("picker".into()))
                );

                observer.response(1, INVALID);
                observer.response(2, VALID);
                assert_eq!(
                    models.recv_timeout(WAIT)?,
                    (root.clone(), Some("still-active".into()))
                );

                observer.response(2, INVALID);
                assert_eq!(models.recv_timeout(WAIT)?, (root, None));
                Ok(())
            },
        )
    }

    #[test]
    fn queue_overflow_withdraws_published_selection_even_during_callbacks() -> Result<()> {
        const WAIT: Duration = Duration::from_secs(2);
        const LIMITS: &[u8] = br#"{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":11}}}}"#;
        for block_quota in [false, true] {
            let root = model_root();
            let samples = Mutex::new(Vec::new());
            let model_seen = AtomicBool::new(false);
            let (selected, wait_selected) = channel();
            let (entered, wait_entered) = channel();
            let (release, wait_release) = channel();
            let wait_release = Mutex::new(wait_release);
            let block = || -> Result<()> {
                entered.send(())?;
                wait_release.lock().recv_timeout(WAIT)?;
                Ok(())
            };
            let bound = root.clone();
            observe(
                |_| {
                    if block_quota && model_seen.load(Ordering::Acquire) {
                        block()?;
                        anyhow::bail!("fixture quota publication failed");
                    }
                    Ok(())
                },
                |root, model| {
                    let visible = model.is_some();
                    samples.lock().push((root, model));
                    if visible {
                        model_seen.store(true, Ordering::Release);
                        selected.send(())?;
                        if !block_quota {
                            block()?;
                        }
                    }
                    Ok(())
                },
                move |observer| -> Result<()> {
                    observer.connected(1);
                    observer.selected(1, &bound.id, Some(PROVIDER));
                    observer.model_bound(1, bound, Some("picker"), Some(PROVIDER));
                    wait_selected.recv_timeout(WAIT)?;
                    if block_quota {
                        observer.response(1, LIMITS);
                    }
                    wait_entered.recv_timeout(WAIT)?;
                    for _ in 0..=MAX_PENDING {
                        observer.response(1, LIMITS);
                    }
                    release.send(())?;
                    Ok(())
                },
            )?;
            assert_eq!(
                samples.into_inner(),
                [
                    (
                        root.clone(),
                        selected_model("picker".into(), Some(PROVIDER))
                    ),
                    (root, None),
                ],
                "blocked quota publication: {block_quota}",
            );
        }
        Ok(())
    }

    fn response(state: &mut State, id: u64, kind: ReadKind, result: Value) {
        state
            .apply(Event::Request(1, id.to_string(), kind, None))
            .unwrap();
        state
            .apply(Event::Message(
                1,
                now_ms(),
                json!({"id":id,"result":result}),
            ))
            .unwrap();
    }

    #[test]
    fn full_native_bucket_map_and_sparse_updates_preserve_all_reported_windows() {
        let mut state = State::default();
        state.apply(Event::Connected(1)).unwrap();
        state
            .apply(Event::Selected(1, "thread".into(), Some("openai".into())))
            .unwrap();
        response(
            &mut state,
            1,
            ReadKind::Account,
            json!({"account":{"type":"chatgpt","email":"a@example.test"}}),
        );
        response(
            &mut state,
            2,
            ReadKind::Limits,
            json!({"accountId":"account-a","rateLimitsByLimitId":{
                "codex":{"limitName":"Codex","primary":{"usedPercent":23,"windowDurationMins":300,"resetsAt":2000},"secondary":{"usedPercent":81,"resetsAt":3000}},
                "review":{"primary":{"usedPercent":7},"individualLimit":{"unit":"usd","used":"3.50","limit":"10","resetsAt":4000},"credits":{"unlimited":false,"balance":"12.5"}}
            }}),
        );
        state.apply(Event::Message(1, now_ms(), json!({"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex","limitName":null,"primary":{"usedPercent":24,"windowDurationMins":null},"secondary":null}}}))).unwrap();
        let report = state.report(1);
        report.validate().unwrap();
        assert_eq!(report.active[0].account_id.as_deref(), Some("account-a"));
        let UsageObservation::Available { windows, .. } = &report.accounts[0].observation else {
            panic!("expected windows")
        };
        assert_eq!(windows.len(), 5);
        assert_eq!(windows[0].used, Some(0.24));
        assert_eq!(windows[0].duration_seconds, Some(18_000));
        assert_eq!(windows[0].resets_at_ms, Some(2_000_000));
        assert_eq!(windows[1].used, Some(0.81));
        assert_eq!(windows[3].used, Some(3.5));
        assert_eq!(windows[4].remaining, Some(12.5));
    }

    #[test]
    fn account_change_and_reconnect_never_reattribute_old_or_delayed_data() {
        let mut state = State::default();
        state.apply(Event::Connected(1)).unwrap();
        state
            .apply(Event::Request(1, "1".into(), ReadKind::Limits, None))
            .unwrap();
        state
            .apply(Event::Message(
                1,
                now_ms(),
                json!({"method":"account/updated","params":{}}),
            ))
            .unwrap();
        assert!(!state.apply(Event::Message(1, now_ms(), json!({"id":1,"result":{"accountId":"old","rateLimits":{"primary":{"usedPercent":99}}}}))).unwrap());
        state.apply(Event::Connected(2)).unwrap();
        assert!(!state.apply(Event::Message(1, now_ms(), json!({"method":"account/rateLimits/updated","params":{"rateLimits":{"primary":{"usedPercent":99}}}}))).unwrap());
        let report = state.report(2);
        assert_eq!(report.accounts[0].account.account_id, None);
        assert!(report.active.is_empty());
        assert!(matches!(
            report.accounts[0].observation,
            UsageObservation::Unavailable { .. }
        ));
    }

    #[test]
    fn scoped_provider_caps_keep_native_units_and_do_not_refresh_other_accounts() {
        let mut state = State::default();
        state.apply(Event::Connected(1)).unwrap();
        response(
            &mut state,
            1,
            ReadKind::Limits,
            json!({"accountId":"account-a","rateLimits":{"primary":{"usedPercent":34}}}),
        );
        let before = state.report(1).accounts[0].clone();
        state
            .apply(Event::Selected(
                1,
                "native-thread".into(),
                Some("company".into()),
            ))
            .unwrap();
        state
            .apply(Event::Request(
                1,
                "2".into(),
                ReadKind::Limits,
                Some("native-thread".into()),
            ))
            .unwrap();
        state.apply(Event::Message(1, now_ms(), json!({"id":2,"result":{"rateLimits":{"individualLimit":{"unit":"usd","used":"2","limit":"0","resetsAt":2000},"credits":{"unlimited":false,"balance":"-3.5"}}}}))).unwrap();
        let report = state.report(2);
        report.validate().unwrap();
        assert_eq!(report.accounts[0], before);
        assert_eq!(report.active[0].provider_id, "company");
        assert_eq!(report.accounts[1].account.provider_id, "company");
        let UsageObservation::Available { windows, .. } = &report.accounts[1].observation else {
            panic!("expected provider caps")
        };
        assert_eq!(windows[0].limit, Some(0.0));
        assert_eq!(windows[1].remaining, Some(-3.5));
    }

    fn focused(provider: &str) -> State {
        let mut state = State::default();
        state.apply(Event::Connected(1)).unwrap();
        state
            .apply(Event::Selected(1, "thread".into(), Some(provider.into())))
            .unwrap();
        state
    }

    fn identity(state: &mut State, id: u64, account: Option<&str>) {
        let mut result = json!({"account":{"type":"chatgpt","email":"same-login@example.test"}});
        if let Some(account) = account {
            result["workspaceRouting"] = json!({"chatgptAccountId":account});
        }
        response(state, id, ReadKind::Account, result);
    }

    fn subscription(state: &mut State, id: u64, account: Option<&str>, used: f64) {
        let mut result = json!({"rateLimits":{"primary":{"usedPercent":used}}});
        if let Some(account) = account {
            result["accountId"] = json!(account);
        }
        response(state, id, ReadKind::Limits, result);
    }

    #[test]
    fn explicit_codex_provider_and_openai_alias_select_the_exact_native_account() {
        for provider in [PROVIDER, "openai"] {
            let mut state = focused(provider);
            subscription(&mut state, 1, Some("opaque/Account-A:tenant"), 34.0);
            let report = state.report(1);
            report.validate().unwrap();
            assert_eq!(report.active[0].provider_id, PROVIDER);
            assert_eq!(
                report.active[0].account_id.as_deref(),
                Some("opaque/Account-A:tenant")
            );
            assert_eq!(
                report.accounts[0].account.account_id,
                report.active[0].account_id
            );
            subscription(&mut state, 2, None, 42.0);
            assert_eq!(
                state.report(2).active[0].account_id,
                report.active[0].account_id
            );
        }
    }

    #[test]
    fn routing_identity_labels_only_a_correlated_current_generation_subscription() {
        let mut state = focused(PROVIDER);
        identity(&mut state, 1, Some("opaque-routing-A"));
        subscription(&mut state, 2, None, 34.0);
        let report = state.report(1);
        report.validate().unwrap();
        assert_eq!(
            report.accounts[0].account.account_id.as_deref(),
            Some("opaque-routing-A")
        );
        assert_eq!(
            report.active[0].account_id,
            report.accounts[0].account.account_id
        );
        assert!(report.active[0].local_id.is_none());
        subscription(&mut state, 3, Some("opaque-backend-A"), 42.0);
        assert_eq!(
            state.report(2).active[0].account_id.as_deref(),
            Some("opaque-backend-A")
        );
    }

    #[test]
    fn idless_subscription_selection_uses_a_stable_launch_local_key_not_email() {
        let mut state = focused(PROVIDER);
        identity(&mut state, 1, None);
        subscription(&mut state, 2, None, 34.0);
        state.observed_at_ms = 1234;
        let before = state.report(1);
        before.validate().unwrap();
        assert!(before.accounts[0].account.account_id.is_none());
        assert_eq!(
            before.active[0].local_id,
            before.accounts[0].account.local_id
        );
        assert!(before.active[0].local_id.is_some());
        state
            .apply(Event::Selected(1, "other".into(), Some(PROVIDER.into())))
            .unwrap();
        let selected = state.report(2);
        assert_eq!(selected.accounts, before.accounts);
        assert_eq!(selected.active[0].local_id, before.active[0].local_id);

        let mut other_launch = focused(PROVIDER);
        other_launch.namespace = Uuid::from_u128(1);
        identity(&mut other_launch, 1, None);
        subscription(&mut other_launch, 2, None, 65.0);
        assert_ne!(
            other_launch.report(1).active[0].local_id,
            before.active[0].local_id
        );
    }

    #[test]
    fn account_switch_rejects_old_reads_and_untagged_updates_even_after_a_new_read() {
        let mut state = focused(PROVIDER);
        identity(&mut state, 1, Some("account-A"));
        subscription(&mut state, 2, None, 34.0);
        state
            .apply(Event::Request(
                1,
                request_id(&json!("old-account")).unwrap(),
                ReadKind::Account,
                None,
            ))
            .unwrap();
        state
            .apply(Event::Request(
                1,
                request_id(&json!("old-limits")).unwrap(),
                ReadKind::Limits,
                None,
            ))
            .unwrap();
        state
            .apply(Event::Message(
                1,
                now_ms(),
                json!({"method":"account/updated","params":{"reason":"unknown"}}),
            ))
            .unwrap();
        identity(&mut state, 3, Some("account-B"));
        subscription(&mut state, 4, None, 65.0);
        state.observed_at_ms = 5678;
        let before = state.report(3);
        before.validate().unwrap();
        assert_eq!(before.active[0].account_id.as_deref(), Some("account-B"));
        for message in [
            json!({"id":"old-account","result":{"account":{"type":"chatgpt","email":"old@example.test"},"workspaceRouting":{"chatgptAccountId":"account-A"}}}),
            json!({"id":"old-limits","result":{"accountId":"account-A","rateLimits":{"primary":{"usedPercent":99}}}}),
            json!({"method":"account/rateLimits/updated","params":{"rateLimits":{"primary":{"usedPercent":99}}}}),
        ] {
            assert!(!state.apply(Event::Message(1, now_ms(), message)).unwrap());
            assert_eq!(state.report(4).accounts, before.accounts);
            assert_eq!(state.report(4).active, before.active);
        }
        subscription(&mut state, 5, None, 42.0);
        let after = state.report(5);
        let UsageObservation::Available { windows, .. } = &after.accounts[0].observation else {
            panic!("expected B")
        };
        assert_eq!(windows[0].used, Some(0.42));
        assert_eq!(after.active[0].account_id.as_deref(), Some("account-B"));
    }

    #[test]
    fn same_owner_workspace_routing_ready_preserves_pending_reads_and_native_updates() {
        let mut state = focused(PROVIDER);
        identity(&mut state, 1, Some("account-A"));
        subscription(&mut state, 2, None, 34.0);
        let before = state.report(1);
        state
            .apply(Event::Request(
                1,
                request_id(&json!("pending")).unwrap(),
                ReadKind::Limits,
                None,
            ))
            .unwrap();
        state
            .apply(Event::Message(
                1,
                now_ms(),
                json!({"method":"account/updated","params":{"reason":"workspaceRoutingReady"}}),
            ))
            .unwrap();
        assert_eq!(state.report(2).accounts, before.accounts);
        assert!(
            state
                .apply(Event::Message(
                    1,
                    now_ms(),
                    json!({"id":"pending","result":{"rateLimits":{"primary":{"usedPercent":42}}}})
                ))
                .unwrap()
        );
        state.apply(Event::Message(1, now_ms(), json!({"method":"account/rateLimits/updated","params":{"rateLimits":{"primary":{"usedPercent":65}}}}))).unwrap();
        let after = state.report(3);
        let UsageObservation::Available { windows, .. } = &after.accounts[0].observation else {
            panic!("expected A")
        };
        assert_eq!(windows[0].used, Some(0.65));
        assert_eq!(after.active[0].account_id.as_deref(), Some("account-A"));
    }

    #[test]
    fn identity_metadata_does_not_relabel_an_older_anonymous_notification() {
        let mut state = focused("openai");
        state.apply(Event::Message(1, now_ms(), json!({"method":"account/rateLimits/updated","params":{"rateLimits":{"primary":{"usedPercent":34}}}}))).unwrap();
        state.observed_at_ms = 1234;
        let before = state.report(1).accounts;
        identity(&mut state, 1, Some("newly-known-account"));
        assert_eq!(state.report(2).accounts, before);
        subscription(&mut state, 2, None, 65.0);
        assert_eq!(
            state.report(3).active[0].account_id.as_deref(),
            Some("newly-known-account")
        );
    }

    #[test]
    fn disconnected_and_replaced_connections_cannot_restore_account_or_selection() {
        let mut state = focused(PROVIDER);
        identity(&mut state, 1, None);
        subscription(&mut state, 2, None, 34.0);
        let first = state.report(1).active[0].local_id.clone();
        state.apply(Event::Disconnected(1)).unwrap();
        let retired = state.report(2);
        for event in [
            Event::Selected(1, "old".into(), Some(PROVIDER.into())),
            Event::Request(
                1,
                request_id(&json!("old")).unwrap(),
                ReadKind::Limits,
                None,
            ),
            Event::Message(
                1,
                now_ms(),
                json!({"method":"account/rateLimits/updated","params":{"rateLimits":{"primary":{"usedPercent":99}}}}),
            ),
        ] {
            assert!(!state.apply(event).unwrap());
            assert_eq!(state.report(3).accounts, retired.accounts);
            assert!(state.report(3).active.is_empty());
        }
        state.apply(Event::Connected(2)).unwrap();
        state
            .apply(Event::Selected(2, "new".into(), Some(PROVIDER.into())))
            .unwrap();
        state
            .apply(Event::Request(
                2,
                request_id(&json!("current")).unwrap(),
                ReadKind::Limits,
                None,
            ))
            .unwrap();
        state
            .apply(Event::Message(
                2,
                now_ms(),
                json!({"id":"current","result":{"rateLimits":{"primary":{"usedPercent":65}}}}),
            ))
            .unwrap();
        let current = state.report(4);
        current.validate().unwrap();
        assert!(current.active[0].local_id.is_some());
        assert_ne!(current.active[0].local_id, first);
        assert!(!state.apply(Event::Message(1, now_ms(), json!({"method":"account/rateLimits/updated","params":{"rateLimits":{"primary":{"usedPercent":99}}}}))).unwrap());
        assert_eq!(state.report(5).accounts, current.accounts);
    }

    #[test]
    fn anonymous_subscription_key_rotates_on_auth_change_without_global_identity() {
        let mut state = focused(PROVIDER);
        identity(&mut state, 1, None);
        subscription(&mut state, 2, None, 34.0);
        let first = state.report(1).active[0].local_id.clone().unwrap();
        state
            .apply(Event::Message(
                1,
                now_ms(),
                json!({"method":"account/updated","params":{"reason":"unknown"}}),
            ))
            .unwrap();
        identity(&mut state, 3, None);
        subscription(&mut state, 4, None, 65.0);
        let current = state.report(2);
        current.validate().unwrap();
        assert!(current.active[0].account_id.is_none());
        assert_eq!(
            current.active[0].local_id,
            current.accounts[0].account.local_id
        );
        assert_ne!(current.active[0].local_id.as_ref().unwrap(), &first);
    }

    #[test]
    fn sparse_bucket_and_reset_only_updates_preserve_each_quantity_sample_age() {
        let mut state = State::default();
        state.apply(Event::Connected(1)).unwrap();
        state
            .apply(Event::Selected(1, "thread".into(), Some("openai".into())))
            .unwrap();
        state
            .apply(Event::Request(1, "1".into(), ReadKind::Limits, None))
            .unwrap();
        state.apply(Event::QuotaBytes(1, 1000, serde_json::to_vec(&json!({
            "id":1,"result":{
                "accountId":"account-A",
                "rateLimitsByLimitId":{
                    "weekly":{"limitId":"weekly","primary":{"usedPercent":20},"secondary":{"usedPercent":40},
                        "individualLimit":{"unit":"usd","used":7,"limit":10},
                        "credits":{"unlimited":false,"balance":"12"}},
                    "daily":{"limitId":"daily","primary":{"usedPercent":10}}
                }
            }
        })).unwrap())).unwrap();
        state
            .apply(Event::Message(
                1,
                now_ms(),
                json!({
                    "method":"account/rateLimits/updated","params":{"rateLimits":{
                        "limitId":"daily","primary":{"usedPercent":35}
                    }}
                }),
            ))
            .unwrap();
        let report = state.report(1);
        let UsageObservation::Available { windows, .. } = &report.accounts[0].observation else {
            panic!("expected allowances")
        };
        let weekly = windows
            .iter()
            .find(|window| window.id == "weekly:primary")
            .unwrap();
        assert_eq!(weekly.used, Some(0.2));
        assert_eq!(weekly.observed_at_ms, Some(1000));
        let daily_at = windows
            .iter()
            .find(|window| window.id == "daily:primary")
            .unwrap()
            .observed_at_ms;
        assert!(daily_at.is_some_and(|at| at > 1000));
        state.apply(Event::Message(1, now_ms(), json!({
            "method":"account/rateLimits/updated","params":{"rateLimits":{
                "limitId":"weekly","primary":{"resetsAt":12345},"secondary":{"usedPercent":50},
                "individualLimit":{"resetsAt":12345},"credits":{"unlimited":false}
            }}
        }))).unwrap();
        state
            .apply(Event::Message(
                1,
                now_ms(),
                json!({
                    "method":"account/rateLimits/updated","params":{"rateLimits":{
                        "limitId":"new","primary":{"resetsAt":12345}
                    }}
                }),
            ))
            .unwrap();
        let report = state.report(2);
        report.validate().unwrap();
        let UsageObservation::Available { windows, .. } = &report.accounts[0].observation else {
            panic!("expected allowances")
        };
        let primary = windows
            .iter()
            .find(|window| window.id == "weekly:primary")
            .unwrap();
        assert_eq!(primary.used, Some(0.2));
        assert_eq!(primary.observed_at_ms, Some(1000));
        assert_eq!(primary.resets_at_ms, Some(12345000));
        assert_eq!(
            windows
                .iter()
                .find(|window| window.id == "daily:primary")
                .unwrap()
                .observed_at_ms,
            daily_at
        );
        let secondary = windows
            .iter()
            .find(|window| window.id == "weekly:secondary")
            .unwrap();
        assert_eq!(secondary.used, Some(0.5));
        assert!(secondary.observed_at_ms.is_some_and(|at| at > 1000));
        for id in ["weekly:spend", "weekly:credits"] {
            assert_eq!(
                windows
                    .iter()
                    .find(|window| window.id == id)
                    .unwrap()
                    .observed_at_ms,
                Some(1000)
            );
        }
        let unknown = windows
            .iter()
            .find(|window| window.id == "new:primary")
            .unwrap();
        assert_eq!(unknown.used, None);
        assert_eq!(unknown.observed_at_ms, Some(0));
        let before = report.accounts;
        state
            .apply(Event::Selected(1, "other".into(), Some("openai".into())))
            .unwrap();
        state
            .apply(Event::Request(1, "9".into(), ReadKind::Limits, None))
            .unwrap();
        state
            .apply(Event::Message(
                1,
                now_ms(),
                json!({"id":9,"error":{"code":-1,"message":"fixture"}}),
            ))
            .unwrap();
        assert_eq!(state.report(3).accounts, before);
    }
}
