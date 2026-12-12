//! Launch-owned native AGY quota utilities; never prompts, profile reads or footer hooks.
use std::{
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, ensure};
use bkpr_protocol::usage::{
    AccountUsage, MAX_WINDOWS, UsageAccount, UsageObservation, UsageReport, UsageUnit,
    UsageVersionRequirement, UsageWindow,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::super::{Capture, scrub};

const PROVIDER: &str = "google-antigravity";
const MINIMUM: &str = "1.5.28";
const MAX_REPLY: usize = 1024 * 1024;
const REFRESH: Duration = Duration::from_secs(300);

#[cfg(all(test, target_os = "linux"))]
#[path = "agy_usage_process_tests.rs"]
mod process_tests;

/// Keep native utility work cancellable and independent of the interactive process's exit status.
pub(super) fn run(
    executable: &Path,
    capture: &Capture,
    launch: impl FnOnce() -> Result<i32>,
) -> Result<i32> {
    thread::scope(|scope| {
        let cancelled = CancellationToken::new();
        let worker_cancelled = cancelled.clone();
        let worker = scope.spawn(move || {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                runtime.block_on(collect(executable, capture, &worker_cancelled));
            }
        });
        let result = launch();
        cancelled.cancel();
        let _ = worker.join();
        result
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn account() -> UsageAccount {
    UsageAccount {
        provider_id: PROVIDER.into(),
        provider_name: "Antigravity".into(),
        account_id: None,
        account_label: None,
        local_id: None,
    }
}

fn report(sequence: u64, observation: UsageObservation) -> UsageReport {
    UsageReport {
        sequence,
        accounts: vec![AccountUsage {
            account: account(),
            observed_at_ms: now_ms(),
            observation,
        }],
        active: Vec::new(),
        version_requirement: None,
    }
}

fn unavailable(sequence: u64) -> UsageReport {
    report(
        sequence,
        UsageObservation::Unavailable {
            reason: "Native Antigravity allowance query is unavailable".into(),
        },
    )
}

fn version_parts(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.');
    let mut result = [0; 3];
    for component in &mut result {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *component = part.parse().ok()?;
    }
    parts.next().is_none().then_some(result)
}

fn supported(version: &str) -> bool {
    version_parts(version).is_some_and(|version| version >= [1, 5, 28])
}

struct OwnedUtility(Option<std::process::Child>);

impl OwnedUtility {
    async fn exited(&self, changed: &mut tokio::signal::unix::Signal) -> Result<()> {
        let pid = self.0.as_ref().expect("owned native utility").id();
        loop {
            let exited = {
                let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
                let result = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        pid,
                        &mut info,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                };
                if result == -1 {
                    return Err(std::io::Error::last_os_error())
                        .context("observe native utility exit");
                }
                info.si_signo != 0
            };
            if exited {
                return Ok(());
            }
            changed
                .recv()
                .await
                .context("native utility exit signal closed")?;
        }
    }

    fn finish(mut self) -> std::io::Result<std::process::ExitStatus> {
        terminate_utility(self.0.take().expect("owned native utility"))
    }
}

fn terminate_utility(mut child: std::process::Child) -> std::io::Result<std::process::ExitStatus> {
    // Keep the exact root unreaped until its fresh group has been signalled.
    let result = unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    let signal = if result == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    } else {
        Ok(())
    };
    let status = child.wait();
    signal?;
    status
}

impl Drop for OwnedUtility {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            let _ = terminate_utility(child);
        }
    }
}

async fn invoke(
    mut command: Command,
    input: Option<Vec<u8>>,
    limit: usize,
    cancelled: &CancellationToken,
) -> Result<Vec<u8>> {
    use std::os::unix::process::CommandExt;
    ensure!(!cancelled.is_cancelled(), "native usage cancelled");
    command.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut changed = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
    let mut owned = OwnedUtility(Some(command.spawn().context("start native usage utility")?));
    let child = owned.0.as_mut().expect("fresh native utility");
    let stdout = tokio::process::ChildStdout::from_std(
        child
            .stdout
            .take()
            .context("native utility has no output pipe")?,
    )?;
    let stdin = child
        .stdin
        .take()
        .map(tokio::process::ChildStdin::from_std)
        .transpose()?;
    let result = {
        let operation = async {
            let read = async {
                let mut bytes = Vec::new();
                stdout
                    .take((limit + 1) as u64)
                    .read_to_end(&mut bytes)
                    .await?;
                ensure!(bytes.len() <= limit, "native usage output exceeds capacity");
                Ok::<_, anyhow::Error>(bytes)
            };
            let write = async {
                if let (Some(mut stdin), Some(input)) = (stdin, input) {
                    stdin.write_all(&input).await?;
                    stdin.shutdown().await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            let (bytes, ()) = tokio::try_join!(read, write)?;
            owned.exited(&mut changed).await?;
            Ok(bytes)
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(20), operation) => result.unwrap_or_else(|_| Err(anyhow!("native usage deadline"))),
            _ = cancelled.cancelled() => Err(anyhow!("native usage cancelled")),
        }
    };
    let status = owned.finish().context("reap native usage utility group")?;
    let bytes = result?;
    ensure!(status.success(), "native usage utility failed");
    Ok(bytes)
}

fn utility(executable: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(executable);
    scrub(&mut command);
    command.args(arguments);
    command
}

async fn publish(
    capture: &Capture,
    value: &UsageReport,
    cancelled: &CancellationToken,
) -> Result<()> {
    value.validate()?;
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= MAX_REPLY,
        "native usage report exceeds capacity"
    );
    let mut command = Command::new(&capture.program);
    capture.apply(&mut command);
    command.args(["capture", "usage", "--stdin"]);
    // The existing helper exits successfully only after an accepted authenticated receipt.
    invoke(command, Some(bytes), 8192, cancelled).await?;
    Ok(())
}

async fn collect(executable: &Path, capture: &Capture, cancelled: &CancellationToken) {
    let version = invoke(utility(executable, &["--version"]), None, 65, cancelled)
        .await
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|mut value| {
            value.truncate(value.trim_end().len());
            value
        })
        .filter(|value| version_parts(value).is_some());
    let Some(version) = version else {
        if !cancelled.is_cancelled() {
            let _ = publish(capture, &unavailable(1), cancelled).await;
        }
        return;
    };
    if !supported(&version) {
        let mut value = unavailable(1);
        value.version_requirement = Some(UsageVersionRequirement {
            actual_version: Some(version),
            minimum_version: MINIMUM.into(),
        });
        let _ = publish(capture, &value, cancelled).await;
        return;
    }
    let mut sequence = 0u64;
    let mut observed = false;
    loop {
        let result = invoke(
            utility(executable, &["usage", "--json"]),
            None,
            MAX_REPLY,
            cancelled,
        )
        .await;
        if cancelled.is_cancelled() {
            return;
        }
        let observation = result.and_then(|bytes| decode(&bytes));
        if observation.is_ok() || !observed {
            let Some(next) = sequence.checked_add(1) else {
                return;
            };
            sequence = next;
            let value = match observation {
                Ok(observation) => {
                    observed = true;
                    report(sequence, observation)
                }
                Err(_) => unavailable(sequence),
            };
            if publish(capture, &value, cancelled).await.is_err() {
                return;
            }
        }
        tokio::select! {
            _ = cancelled.cancelled() => return,
            _ = tokio::time::sleep(REFRESH) => {},
        }
    }
}

fn text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn note(notes: &mut Vec<String>, value: &str) -> Result<()> {
    for line in value.lines() {
        let mut rest = line;
        while !rest.is_empty() {
            ensure!(
                notes.len() < bkpr_protocol::usage::MAX_WINDOW_NOTES,
                "native quota note capacity exceeded"
            );
            let mut end = rest.len().min(256);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            notes.push(rest[..end].to_owned());
            rest = &rest[end..];
        }
    }
    Ok(())
}

fn reset(value: Option<&Value>) -> Result<Option<u64>> {
    let Some(value) = text(value) else {
        return Ok(None);
    };
    let nanos = OffsetDateTime::parse(value, &Rfc3339)
        .context("invalid native quota reset")?
        .unix_timestamp_nanos();
    ensure!(nanos >= 0, "native quota reset predates epoch");
    if nanos == 0 {
        return Ok(None);
    }
    Ok(Some(
        u64::try_from(nanos / 1_000_000).context("native quota reset exceeds capacity")?,
    ))
}

fn quantity(bucket: &Value, key: &str) -> Result<Option<f64>> {
    let Some(value) = bucket.get(key).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    Ok(Some(
        value
            .as_f64()
            .filter(|value| value.is_finite())
            .context("invalid native quota quantity")?,
    ))
}

fn decode(bytes: &[u8]) -> Result<UsageObservation> {
    let value = super::strict_json(bytes)?;
    ensure!(
        value["status"] == "SUCCESS" && value["command"]["name"] == "usage",
        "not a successful native usage command"
    );
    let data = &value["command"]["data"];
    let groups = data["groups"]
        .as_array()
        .context("native quota groups are missing")?;
    let mut windows = Vec::new();
    let observed_at_ms = now_ms();
    for group in groups {
        let group_name = text(group.get("name")).context("native quota group has no name")?;
        let mut notes = Vec::new();
        note(&mut notes, group_name)?;
        if let Some(description) = text(group.get("description")) {
            note(&mut notes, description)?;
        }
        if let Some(description) = text(data.get("description")) {
            note(&mut notes, description)?;
        }
        for bucket in group["buckets"]
            .as_array()
            .context("native quota buckets are missing")?
        {
            let id = text(bucket.get("id")).context("native quota bucket has no identity")?;
            let cadence = text(bucket.get("window"));
            let mut qualifier = notes.clone();
            note(&mut qualifier, id)?;
            if let Some(description) = text(bucket.get("description")) {
                note(&mut qualifier, description)?;
            }
            if let Some(cadence) = cadence {
                note(&mut qualifier, cadence)?;
            }
            if let Some(disabled) = bucket.get("disabled").and_then(Value::as_bool) {
                note(
                    &mut qualifier,
                    if disabled {
                        "Native bucket disabled"
                    } else {
                        "Native bucket enabled"
                    },
                )?;
            }
            if let Some(seconds) = quantity(bucket, "reset_in_seconds")? {
                note(
                    &mut qualifier,
                    &format!("Native reset in {seconds} seconds"),
                )?;
            }
            let remaining_fraction = quantity(bucket, "remaining_fraction")?;
            let remaining_amount = quantity(bucket, "remaining_amount")?;
            if remaining_fraction.is_some()
                && let Some(amount) = remaining_amount
            {
                note(
                    &mut qualifier,
                    &format!("Native remaining amount: {amount}"),
                )?;
            }
            let (kind, remaining) = if remaining_fraction.is_some() {
                ("fraction", remaining_fraction)
            } else {
                ("amount", remaining_amount)
            };
            ensure!(
                windows.len() < MAX_WINDOWS,
                "native quota window capacity exceeded"
            );
            let mut hash = Sha256::new();
            for part in [group_name, id, cadence.unwrap_or("")] {
                hash.update((part.len() as u64).to_le_bytes());
                hash.update(part.as_bytes());
            }
            windows.push(UsageWindow {
                id: format!("{:x}", hash.finalize()),
                label: text(bucket.get("name")).unwrap_or(id).to_owned(),
                unit: if kind == "fraction" {
                    UsageUnit::Fraction {}
                } else {
                    UsageUnit::Other {
                        label: "quota units".into(),
                    }
                },
                used: None,
                remaining,
                limit: None,
                resets_at_ms: reset(bucket.get("reset_time"))?,
                duration_seconds: match cadence {
                    Some("5h") => Some(18000),
                    Some("weekly") => Some(604800),
                    _ => None,
                },
                notes: qualifier,
                limited: None,
                next_expiry_at_ms: None,
                observed_at_ms: Some(if remaining.is_some() {
                    observed_at_ms
                } else {
                    0
                }),
            });
        }
    }
    ensure!(
        !windows.is_empty(),
        "native command returned no quota buckets"
    );
    let mut value = report(
        1,
        UsageObservation::Available {
            source_at_ms: None,
            windows,
        },
    );
    value.validate()?;
    Ok(value.accounts.remove(0).observation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quota_windows_preserve_native_scopes_missing_counts_and_explicit_zero() -> Result<()> {
        let bytes = serde_json::to_vec(
            &json!({"status":"SUCCESS","command":{"name":"usage","data":{
                "groups":[{"name":"Native group","description":"Native model family","buckets":[
                    {"id":"a","name":"Five hour","window":"5h","remaining_fraction":0.66,"reset_time":"2026-12-10T18:00:00Z"},
                    {"id":"b","name":"Weekly","window":"weekly","remaining_fraction":0.35,"remaining_amount":0},
                    {"id":"c","name":"Unknown","window":"custom","disabled":true},
                    {"id":"d","name":"Count zero","remaining_amount":0,"reset_time":"1970-01-01T00:00:00Z"},
                ]},{"name":"Other scope","buckets":[{"id":"a","name":"Same bucket label","remaining_amount":-2}]}]
            }}}),
        )?;
        let UsageObservation::Available { windows, .. } = decode(&bytes)? else {
            anyhow::bail!("native observation unavailable")
        };
        assert_eq!(windows.len(), 5);
        assert!(windows.iter().all(|window| window.used.is_none()
            && window.limit.is_none()
            && window.limited.is_none()));
        assert_eq!(windows[0].remaining, Some(0.66));
        assert_eq!(windows[0].duration_seconds, Some(18000));
        assert_eq!(windows[0].resets_at_ms, Some(1796925600000));
        assert!(windows.iter().any(|window| window.remaining == Some(0.0)
            && matches!(window.unit, UsageUnit::Other { .. })));
        assert!(
            windows[1]
                .notes
                .iter()
                .any(|note| note == "Native remaining amount: 0")
        );
        let unknown = windows
            .iter()
            .find(|window| window.label == "Unknown")
            .unwrap();
        assert_eq!(unknown.remaining, None);
        assert_eq!(unknown.duration_seconds, None);
        assert!(
            unknown
                .notes
                .iter()
                .any(|note| note == "Native bucket disabled")
        );
        assert_ne!(windows[0].id, windows[4].id);
        assert_eq!(windows[3].resets_at_ms, None);
        Ok(())
    }

    #[test]
    fn only_corrected_native_releases_can_run_the_quota_utility() {
        for version in [
            "1.5.6",
            "1.5.22",
            "1.5.27",
            "dev",
            "1.5",
            "1.5.28-dev",
            "+1.5.28",
            "",
        ] {
            assert!(!supported(version), "{version}");
        }
        for version in ["1.5.28", "1.6.0", "2.0.0"] {
            assert!(supported(version), "{version}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn old_native_versions_publish_requirement_without_invoking_usage() -> Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt, sync::atomic::AtomicBool};
        let root = tempfile::tempdir()?;
        let native = root.path().join("agy");
        let marker = root.path().join("unexpected-usage");
        let frame = root.path().join("report.json");
        let helper = root.path().join("capture");
        let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
        fs::write(
            &native,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then printf '1.5.6\\n'; else printf unexpected > {}; exit 9; fi\n",
                quote(&marker),
            ),
        )?;
        fs::write(
            &helper,
            format!(
                "#!/bin/sh\ncat > {}\nprintf '{{\"accepted\":true}}\\n'\n",
                quote(&frame),
            ),
        )?;
        for path in [&native, &helper] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        let capture = Capture {
            grant: bkpr_protocol::CaptureGrant {
                launch_id: "fixture".into(),
                pane_id: "fixture".into(),
                token: "fixture".into(),
                kind: bkpr_protocol::HarnessKind::Agy,
            },
            program: helper,
            socket: root.path().join("unused.sock"),
            revoke_on_drop: false,
            ended: AtomicBool::new(false),
        };
        collect(&native, &capture, &CancellationToken::new()).await;
        let value: UsageReport = serde_json::from_slice(&fs::read(frame)?)?;
        assert_eq!(
            value.version_requirement,
            Some(UsageVersionRequirement {
                actual_version: Some("1.5.6".into()),
                minimum_version: "1.5.28".into(),
            })
        );
        assert!(!marker.exists());
        assert!(matches!(
            value.accounts[0].observation,
            UsageObservation::Unavailable { .. }
        ));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_collection_never_starts_a_native_process() {
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let result = invoke(Command::new("/deliberately/missing"), None, 65, &cancelled).await;
        assert_eq!(result.unwrap_err().to_string(), "native usage cancelled");
    }

    #[test]
    fn oversized_and_nonusage_native_payloads_do_not_become_partial_observations() -> Result<()> {
        let buckets: Vec<_> = (0..=MAX_WINDOWS)
            .map(|index| json!({"id":index.to_string(),"remaining_amount":0}))
            .collect();
        let value = json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Native","buckets":buckets}]}}});
        assert!(decode(&serde_json::to_vec(&value)?).is_err());
        assert!(decode(br#"{"status":"ERROR","error":"private fixture data"}"#).is_err());
        assert!(
            decode(br#"{"status":"SUCCESS","command":{"name":"models","data":{"groups":[]}}}"#)
                .is_err()
        );
        Ok(())
    }
}
