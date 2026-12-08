use super::*;
#[cfg(target_os = "linux")]
use crate::control_lease::ControlLease;
#[cfg(target_os = "linux")]
use bkpr_protocol::display::DisplayAgent;
use bkpr_protocol::display::DisplayWheelDirection;
use std::future::{pending, ready};
use tokio::io::AsyncReadExt;

const GREETING: [u8; 24] = [
    0, 64, 0, 64, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0, 0, 0, 0, 0,
];

pub(super) async fn start(access: &Arc<Access>, activation: Admission) -> UnixStream {
    let (client, mut peer) = UnixStream::pair().unwrap();
    peer.write_all(&GREETING).await.unwrap();
    access
        .ensure_input(activation, ready(Ok(client)))
        .await
        .unwrap();
    peer.read_exact(&mut [0; 43]).await.unwrap();
    peer
}

async fn disconnect(mut peer: UnixStream) {
    peer.shutdown().await.unwrap();
    assert_eq!(
        peer.read_u8().await.unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}

#[tokio::test]
async fn duplicate_cold_requests_finish_without_waiting_for_the_source() {
    let cold = Arc::new(Access::new(None));
    let (client, mut peer) = UnixStream::pair().unwrap();
    let waiting = tokio::spawn({
        let cold = cold.clone();
        async move {
            cold.ensure_input(Admission::Passive, ready(Ok(client)))
                .await
        }
    });
    timeout(Duration::from_secs(2), async {
        assert_eq!(peer.read_u8().await.unwrap(), 1);
        for _ in 0..8 {
            assert!(
                cold.ensure_input(Admission::Passive, pending())
                    .await
                    .is_err()
            );
        }
        let healthy = Arc::new(Access::new(None));
        let _healthy_peer = start(&healthy, Admission::Passive).await;
        assert!(matches!(
            healthy.state.lock().unwrap().input,
            Input::Live(_)
        ));
        assert!(!waiting.is_finished());
    })
    .await
    .unwrap();
    cold.stop();
    assert!(waiting.await.unwrap().is_err());
}

#[tokio::test]
async fn managed_observation_joins_the_cold_start_without_holding_control_admission() {
    let access = Arc::new(Access::new(None));
    let (client, mut peer) = UnixStream::pair().unwrap();
    let startup = tokio::spawn({
        let access = access.clone();
        async move {
            access
                .ensure_input(Admission::Observation, ready(Ok(client)))
                .await
        }
    });
    timeout(Duration::from_secs(2), async {
        assert_eq!(peer.read_u8().await.unwrap(), 1);
        let mut joined = std::pin::pin!(access.ensure_input(Admission::Observation, async {
            panic!("joined view opened a second input connection")
        }));
        let poll =
            std::future::poll_fn(|ctx| std::task::Poll::Ready(joined.as_mut().poll(ctx))).await;
        assert!(poll.is_pending());
        assert!(
            access
                .ensure_input(Admission::Focus, pending())
                .await
                .is_err()
        );
        peer.write_all(&GREETING).await.unwrap();
        joined.await.unwrap();
        let state = access.state.lock().unwrap();
        assert!(matches!(&state.input, Input::Live(connection)
            if connection.geometry.width == 64 && connection.geometry.height == 64));
        assert!(state.control.snapshot().holder.is_none());
    })
    .await
    .unwrap();
    startup.await.unwrap().unwrap();
}

#[tokio::test]
async fn lost_geometry_only_connection_requires_fresh_activation_and_fences_old_events() {
    timeout(Duration::from_secs(2), async {
        let access = Arc::new(Access::new(None));
        let peer = start(&access, Admission::Passive).await;
        let old = access.state.lock().unwrap().control.snapshot().revision;
        access.update(1, Update::Resize(72, 80)).unwrap();
        disconnect(peer).await;
        let retired = access.state.lock().unwrap().control.snapshot();
        assert!(retired.holder.is_none() && retired.revision > old);
        access
            .ensure_input(Admission::Passive, pending())
            .await
            .unwrap();
        assert!(
            access
                .ensure_input(Admission::AtRevision(old), pending())
                .await
                .is_err()
        );
        let _peer = start(&access, Admission::AtRevision(retired.revision)).await;
        assert!(access.update(1, Update::Resize(80, 72)).is_err());
        access.state.lock().unwrap().retire_input(1);
        let state = access.state.lock().unwrap();
        let Input::Live(connection) = &state.input else {
            panic!("old reader retired the replacement");
        };
        assert!(connection.geometry.revision > 2);
        assert_eq!(
            (connection.geometry.width, connection.geometry.height),
            (64, 64)
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn lost_connection_after_input_cannot_activate_a_replacement() {
    timeout(Duration::from_secs(2), async {
        let access = Arc::new(Access::new(None));
        let mut peer = start(&access, Admission::Passive).await;
        {
            let mut state = access.state.lock().unwrap();
            let Input::Live(connection) = &mut state.input else {
                panic!("input not admitted");
            };
            connection
                .send(DisplayInput::Key {
                    keysym: 0xffe1,
                    down: true,
                })
                .unwrap();
        }
        let mut key = [0; 8];
        peer.read_exact(&mut key).await.unwrap();
        assert_eq!(key, [4, 1, 0, 0, 0, 0, 0xff, 0xe1]);
        disconnect(peer).await;
        let revision = access.state.lock().unwrap().control.snapshot().revision;
        assert!(
            access
                .ensure_input(Admission::AtRevision(revision), pending())
                .await
                .is_err()
        );
        assert!(matches!(
            access.state.lock().unwrap().input,
            Input::Uncertain
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn zero_byte_backpressure_does_not_send_or_track_the_original_key() {
    timeout(Duration::from_secs(2), async {
        let access = Arc::new(Access::new(None));
        let mut peer = start(&access, Admission::Passive).await;
        let mut connection = {
            let mut state = access.state.lock().unwrap();
            let Input::Live(connection) = std::mem::replace(&mut state.input, Input::Closed) else {
                panic!("input not admitted");
            };
            connection
        };
        let bytes = [0; 8192];
        let mut queued = 0;
        loop {
            match connection.io.write.try_write(&bytes) {
                Ok(count) if count > 0 => queued += count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                result => panic!("unexpected fixture write: {result:?}"),
            }
        }
        let blocked = DisplayInput::Key {
            keysym: u32::from(b'a'),
            down: true,
        };
        assert_eq!(
            connection.send(blocked).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(!connection.possible_input);
        while queued > 0 {
            let mut drained = [1; 8192];
            let count = queued.min(drained.len());
            peer.read_exact(&mut drained[..count]).await.unwrap();
            assert!(drained[..count].iter().all(|&byte| byte == 0));
            queued -= count;
        }
        connection.io.write.writable().await.unwrap();
        connection
            .send(DisplayInput::Key {
                keysym: u32::from(b'z'),
                down: true,
            })
            .unwrap();
        let mut key = [0; 8];
        peer.read_exact(&mut key).await.unwrap();
        assert_eq!(key, [4, 1, 0, 0, 0, 0, 0, b'z']);
    })
    .await
    .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn blocked_release_drains_held_state_on_writability_without_a_caller() {
    timeout(Duration::from_secs(2), async {
        let process = crate::harness_process::process(std::process::id() as i32)
            .unwrap()
            .unwrap();
        let lease = ControlLease::default();
        lease.bind(&process, &process).unwrap();
        let principal = || Principal::Agent {
            launch_id: "held",
            binding_generation: 1,
            lease: &lease,
        };
        let access = Arc::new(Access::new(Some((
            DisplayAgent {
                launch_id: "held".into(),
                binding_generation: 1,
            },
            lease.clone(),
        ))));
        let mut peer = start(&access, Admission::Passive).await;
        {
            let mut state = access.state.lock().unwrap();
            let State { control, input, .. } = &mut *state;
            let Input::Live(connection) = input else {
                panic!("input not admitted");
            };
            for event in [
                DisplayInput::Key {
                    keysym: 0xffe1,
                    down: true,
                },
                DisplayInput::Pointer {
                    x: 11,
                    y: 12,
                    buttons: 1,
                },
            ] {
                control
                    .input(
                        principal(),
                        1,
                        connection.geometry,
                        connection.geometry,
                        event,
                        |event| Ok(connection.send(event)?),
                    )
                    .unwrap();
            }
        }
        let mut input = [0; 14];
        peer.read_exact(&mut input).await.unwrap();
        assert_eq!(input, [4, 1, 0, 0, 0, 0, 0xff, 0xe1, 5, 1, 0, 11, 0, 12]);
        let queued = {
            let mut state = access.state.lock().unwrap();
            let Input::Live(connection) = &state.input else {
                panic!("input not admitted");
            };
            let generation = connection.generation;
            let mut queued = 0;
            loop {
                match connection.io.write.try_write(&[0; 8192]) {
                    Ok(count) if count > 0 => queued += count,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    result => panic!("unexpected fixture write: {result:?}"),
                }
            }
            let mut receipt = state.release(principal(), 1).unwrap().unwrap();
            assert!(matches!(
                receipt.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            drop(receipt);
            assert!(state.resume_release(generation + 1).unwrap());
            assert!(state.release(principal(), 1).is_err());
            queued
        };

        let neighbor = Arc::new(Access::new(None));
        let _neighbor_peer = start(&neighbor, Admission::Passive).await;
        neighbor.stop();

        let mut filled = vec![1; queued];
        peer.read_exact(&mut filled).await.unwrap();
        assert!(filled.iter().all(|&byte| byte == 0));
        let mut release = [0; 14];
        peer.read_exact(&mut release).await.unwrap();
        assert_eq!(release, [5, 0, 0, 11, 0, 12, 4, 0, 0, 0, 0, 0, 0xff, 0xe1]);
        assert!(
            access
                .state
                .lock()
                .unwrap()
                .release(principal(), 1)
                .unwrap()
                .is_none()
        );
        let mut extra = [0; 1];
        assert_eq!(
            peer.try_read(&mut extra).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        access.stop();
    })
    .await
    .unwrap();
}

#[test]
fn wheel_requires_both_edges_accepted_in_source_order() {
    for (direction, bit) in [
        (DisplayWheelDirection::Up, 8),
        (DisplayWheelDirection::Down, 16),
        (DisplayWheelDirection::Left, 32),
        (DisplayWheelDirection::Right, 64),
    ] {
        let event = DisplayInput::Wheel {
            x: 0x123,
            y: 0x234,
            direction,
            buttons: 5,
        };
        for accepted in [6, 11, 12] {
            let result = send_inputs(&[event], |packet| {
                assert_eq!(
                    packet,
                    [5, 5 | bit, 1, 0x23, 2, 0x34, 5, 5, 1, 0x23, 2, 0x34]
                );
                Ok(accepted)
            });
            if accepted == 12 {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WriteZero);
            }
        }
    }
}
