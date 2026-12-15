//! One cancellable full-snapshot usage subscription per attached session generation.
use crate::{
    observation::Observer,
    transport::{Endpoint, RequestBusy},
};
use anyhow::{Context, Result};
use bkpr_protocol::{
    Operation,
    usage::{MAX_WAIT_MS, UsageCursor, UsageView},
};
use std::time::Duration;

const BUSY_RETRY_INITIAL: Duration = Duration::from_millis(25);
const BUSY_RETRY_MAX: Duration = Duration::from_secs(1);

async fn wait_busy(
    endpoint: &Endpoint,
    cancellation: &tokio_util::sync::CancellationToken,
    delay: Duration,
) -> bool {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        _ = endpoint.wait_revoked() => false,
        _ = tokio::time::sleep(delay) => true,
    }
}

/// Observe one attachment generation, retaining its cursor through typed capacity refusals.
pub(crate) fn start(endpoint: Endpoint) -> Result<Observer<UsageView>> {
    Observer::spawn(
        "bkpr-usage",
        endpoint,
        |endpoint, mut publisher| async move {
            let mut after = None::<UsageCursor>;
            let mut backoff = BUSY_RETRY_INITIAL;
            loop {
                let result = endpoint
                    .checked_observation_async(
                        Operation::Usage {
                            wait_ms: if after.is_some() { MAX_WAIT_MS } else { 0 },
                            after: after.clone(),
                            curated: true,
                        },
                        &publisher.cancellation,
                    )
                    .await
                    .and_then(|value| {
                        let view = serde_json::from_value::<UsageView>(value)
                            .context("decoding curated usage (requires a matching daemon)")?;
                        view.validate()?;
                        anyhow::ensure!(
                            after
                                .as_ref()
                                .is_none_or(|cursor| cursor.instance_id != view.instance_id
                                    || cursor.revision <= view.revision),
                            "usage revision regressed"
                        );
                        Ok(view)
                    });
                match result {
                    Ok(snapshot) => {
                        backoff = BUSY_RETRY_INITIAL;
                        let cursor = UsageCursor {
                            instance_id: snapshot.instance_id.clone(),
                            revision: snapshot.revision,
                        };
                        if after.as_ref() == Some(&cursor) {
                            continue;
                        }
                        after = Some(cursor);
                        if !publisher.send(&endpoint, Ok(snapshot)).await {
                            break;
                        }
                    }
                    Err(error) if error.is::<RequestBusy>() => {
                        if !wait_busy(&endpoint, &publisher.cancellation, backoff).await {
                            break;
                        }
                        backoff = (backoff * 2).min(BUSY_RETRY_MAX);
                    }
                    Err(error) => {
                        publisher.send(&endpoint, Err(error)).await;
                        break;
                    }
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::test_wire::{read_request, write_response};
    use bkpr_protocol::{PROTOCOL_VERSION, Response};
    use std::{
        io::Read,
        os::{fd::AsRawFd, unix::net::UnixListener},
        thread,
        time::Duration,
    };

    fn accept(listener: &UnixListener) -> std::os::unix::net::UnixStream {
        let mut fd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 3000) }, 1);
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
    }

    fn next(observer: &mut Observer<UsageView>) -> Result<UsageView> {
        let mut fd = libc::pollfd {
            fd: observer.wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 3000) }, 1);
        observer.next().expect("usage publication")
    }

    #[test]
    fn busy_refusals_keep_the_cursor_and_snapshot_until_a_change_or_definitive_error() {
        use bkpr_protocol::{
            HarnessKind, RequestFailure,
            usage::{UsageReport, UsageSource},
        };
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("busy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            for step in 0..7 {
                let mut stream = accept(&listener);
                let Operation::Usage {
                    after,
                    wait_ms,
                    curated: true,
                } = read_request(&mut stream).unwrap().operation
                else {
                    panic!("expected usage")
                };
                let expected = match step {
                    0 => None,
                    1..=4 => Some(("first", 7)),
                    5 => Some(("first", 8)),
                    _ => Some(("replacement", 1)),
                };
                assert_eq!(
                    after
                        .as_ref()
                        .map(|cursor| (cursor.instance_id.as_str(), cursor.revision)),
                    expected
                );
                assert_eq!(wait_ms, if expected.is_none() { 0 } else { MAX_WAIT_MS });
                let response = match step {
                    1 | 2 => Response {
                        version: PROTOCOL_VERSION,
                        ok: false,
                        error: Some("usage reservation full".into()),
                        failure: Some(RequestFailure::Busy {
                            target_id: "usage-fixture".into(),
                        }),
                        result: None,
                    },
                    6 => Response {
                        version: PROTOCOL_VERSION,
                        ok: false,
                        error: Some("permanent usage refusal".into()),
                        failure: None,
                        result: None,
                    },
                    _ => {
                        let (instance, revision) = if step == 5 {
                            ("replacement", 1)
                        } else {
                            ("first", if step == 4 { 8 } else { 7 })
                        };
                        let sources = if step == 3 {
                            vec![]
                        } else {
                            vec![UsageSource {
                                launch_id: "retained-launch".into(),
                                pane_id: "pane".into(),
                                harness: HarnessKind::Omp,
                                observed_at_ms: revision,
                                live: true,
                                report: UsageReport {
                                    sequence: revision,
                                    accounts: vec![],
                                    active: vec![],
                                    version_requirement: None,
                                },
                            }]
                        };
                        Response {
                            version: PROTOCOL_VERSION,
                            ok: true,
                            error: None,
                            failure: None,
                            result: Some(
                                serde_json::to_value(UsageView {
                                    instance_id: instance.into(),
                                    revision,
                                    focus: vec![Vec::new(); sources.len()],
                                    sources: sources.into_iter().map(std::sync::Arc::new).collect(),
                                    ..UsageView::default()
                                })
                                .unwrap()
                                .into(),
                            ),
                        }
                    }
                };
                write_response(&mut stream, &response).unwrap();
            }
        });
        let mut observer = start(Endpoint::unmanaged(&socket)).unwrap();
        let mut retained = next(&mut observer).unwrap();
        assert_eq!(retained.revision, 7);
        assert_eq!(retained.sources[0].report.sequence, 7);
        retained = next(&mut observer).unwrap();
        assert_eq!(
            (retained.instance_id.as_str(), retained.revision),
            ("first", 8)
        );
        assert_eq!(retained.sources[0].report.sequence, 8);
        retained = next(&mut observer).unwrap();
        assert_eq!(
            (retained.instance_id.as_str(), retained.revision),
            ("replacement", 1)
        );
        assert!(
            next(&mut observer)
                .unwrap_err()
                .to_string()
                .contains("permanent usage refusal")
        );
        drop(observer);
        server.join().unwrap();
    }

    #[test]
    fn cancellation_interrupts_the_busy_delay_without_waiting_for_its_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::unmanaged(&directory.path().join("unused.sock"));
        let cancellation = tokio_util::sync::CancellationToken::new();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let wait = wait_busy(&endpoint, &cancellation, Duration::from_secs(3600));
                tokio::pin!(wait);
                assert!(futures::poll!(wait.as_mut()).is_pending());
                cancellation.cancel();
                assert!(
                    !tokio::time::timeout(Duration::from_secs(1), wait)
                        .await
                        .unwrap()
                );
            });
    }
    #[test]
    fn unchanged_waits_stay_silent_and_new_incarnations_replace_the_baseline() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("usage.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (held, held_rx) = std::sync::mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            let cases = [
                (None, "first", 7),
                (Some(("first", 7)), "first", 7),
                (Some(("first", 7)), "replacement", 1),
            ];
            for (after, instance, revision) in cases {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let Operation::Usage {
                    after: requested,
                    wait_ms,
                    curated: true,
                } = read_request(&mut stream).unwrap().operation
                else {
                    panic!("expected usage subscription")
                };
                assert_eq!(
                    requested
                        .as_ref()
                        .map(|cursor| (cursor.instance_id.as_str(), cursor.revision)),
                    after
                );
                assert_eq!(wait_ms, if after.is_none() { 0 } else { MAX_WAIT_MS });
                write_response(
                    &mut stream,
                    &Response {
                        version: PROTOCOL_VERSION,
                        ok: true,
                        error: None,
                        failure: None,
                        result: Some(
                            serde_json::to_value(UsageView {
                                instance_id: instance.into(),
                                revision,
                                ..UsageView::default()
                            })
                            .unwrap()
                            .into(),
                        ),
                    },
                )
                .unwrap();
            }
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            read_request(&mut stream).unwrap();
            held.send(()).unwrap();
            assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
        });
        let mut observer = start(Endpoint::unmanaged(&socket)).unwrap();
        for expected in [("first", 7), ("replacement", 1)] {
            let mut fd = libc::pollfd {
                fd: observer.wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut fd, 1, 3000) }, 1);
            let snapshot = observer.next().unwrap().unwrap();
            assert_eq!((snapshot.instance_id.as_str(), snapshot.revision), expected);
        }
        held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        drop(observer);
        server.join().unwrap();
    }
}
