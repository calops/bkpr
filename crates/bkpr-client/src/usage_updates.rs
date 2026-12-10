//! One cancellable full-snapshot usage subscription per attached session generation.
use crate::{observation::Observer, transport::Endpoint};
use anyhow::{Context, Result};
use bkpr_protocol::{
    Operation,
    usage::{MAX_WAIT_MS, UsageCursor, UsageSnapshot},
};

pub(crate) fn start(endpoint: Endpoint) -> Result<Observer<UsageSnapshot>> {
    Observer::spawn(
        "bkpr-usage",
        endpoint,
        |endpoint, mut publisher| async move {
            let mut after = None::<UsageCursor>;
            loop {
                let result = endpoint
                    .checked_observation_async(
                        Operation::Usage {
                            wait_ms: if after.is_some() { MAX_WAIT_MS } else { 0 },
                            after: after.clone(),
                        },
                        &publisher.cancellation,
                    )
                    .await
                    .and_then(|value| {
                        serde_json::from_value::<UsageSnapshot>(value)
                            .context("decoding usage observation")
                    });
                match result {
                    Ok(snapshot) => {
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
                            serde_json::to_value(UsageSnapshot {
                                instance_id: instance.into(),
                                revision,
                                sources: vec![],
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
