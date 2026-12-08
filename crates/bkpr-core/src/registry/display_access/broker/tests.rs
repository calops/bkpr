use super::*;
use std::future::{pending, ready};
use tokio::io::AsyncReadExt;

const GREETING: [u8; 24] = [
    0, 64, 0, 64, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0, 0, 0, 0, 0,
];

async fn start(access: &Arc<Access>, activation: Option<u64>) -> UnixStream {
    let (client, mut peer) = UnixStream::pair().unwrap();
    peer.write_all(&GREETING).await.unwrap();
    access
        .ensure_input(activation, ready(Ok(client)))
        .await
        .unwrap();
    peer.read_exact(&mut [0; 39]).await.unwrap();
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
        async move { cold.ensure_input(None, ready(Ok(client))).await }
    });
    timeout(Duration::from_secs(2), async {
        assert_eq!(peer.read_u8().await.unwrap(), 1);
        for _ in 0..8 {
            assert!(cold.ensure_input(None, pending()).await.is_err());
        }
        let healthy = Arc::new(Access::new(None));
        let _healthy_peer = start(&healthy, None).await;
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
async fn lost_geometry_only_connection_requires_fresh_activation_and_fences_old_events() {
    timeout(Duration::from_secs(2), async {
        let access = Arc::new(Access::new(None));
        let peer = start(&access, None).await;
        let old = access.state.lock().unwrap().control.snapshot().revision;
        access.update(1, Update::Resize(72, 80)).unwrap();
        disconnect(peer).await;
        let retired = access.state.lock().unwrap().control.snapshot();
        assert!(retired.holder.is_none() && retired.revision > old);
        access.ensure_input(None, pending()).await.unwrap();
        assert!(access.ensure_input(Some(old), pending()).await.is_err());
        let _peer = start(&access, Some(retired.revision)).await;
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
        let mut peer = start(&access, None).await;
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
                .ensure_input(Some(revision), pending())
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
        let mut peer = start(&access, None).await;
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
            match connection.write.try_write(&bytes) {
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
        connection.write.writable().await.unwrap();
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
