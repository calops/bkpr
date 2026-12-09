use super::{super::tests::start, super::write_packet, *};
use std::{future::poll_fn, task::Poll};
use tokio::io::AsyncWriteExt;

#[test]
fn delayed_first_viewport_packet_cannot_displace_a_newer_client() {
    let root = tempfile::tempdir().unwrap();
    let registry = crate::registry::Registry::open(&root.path().join("state")).unwrap();
    let (a, _a_socket) = registry.test_role_client();
    let (b, _b_socket) = registry.test_role_client();
    let mut authority = Authority::default();
    let first = Size {
        cols: 60,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    let second = Size { cols: 90, ..first };
    let early = next_activity();
    let mut delayed = None;
    let mut current = None;
    Viewport::update_lease(
        &mut authority,
        &b,
        &mut current,
        next_activity(),
        second,
        false,
    )
    .unwrap();
    // Both clients use the same local update pathway; pretend A's first packet carried
    // an activation bit because it was coalesced during admission.
    Viewport::update_lease(&mut authority, &a, &mut delayed, early, first, true).unwrap();
    assert_eq!(
        authority.owner(),
        Some((current.as_deref().unwrap(), second))
    );
    Viewport::update_lease(&mut authority, &a, &mut delayed, early, first, true).unwrap();
    assert_eq!(
        authority.owner(),
        Some((delayed.as_deref().unwrap(), first))
    );
}

fn attach(sizing: &Sizing, width: u16, height: u16) -> String {
    sizing
        .authority
        .lock()
        .unwrap()
        .attach(ViewSpec {
            size: Size {
                cols: width / 8,
                rows: height / 8,
                cell_width: 8,
                cell_height: 8,
            },
            visible: true,
            interactive: true,
            input: false,
            clipboard: false,
            kitty_graphics: true,
        })
        .unwrap()
}

async fn acknowledge_fence(rfb: &mut UnixStream, geometry: DisplayGeometry) {
    let mut fence = [0; 17];
    rfb.read_exact(&mut fence).await.unwrap();
    assert_eq!(fence[0], super::super::FENCE_MESSAGE);
    assert_eq!(fence[4..8], (FENCE_REQUEST | FENCE_BEFORE).to_be_bytes());
    assert_eq!(fence[8], 8);
    assert_eq!(fence[9..], geometry.revision.to_be_bytes());
    fence[4..8].copy_from_slice(&FENCE_BEFORE.to_be_bytes());
    rfb.write_all(&fence).await.unwrap();
}

async fn acknowledge_host(host: &mut UnixStream, width: u16, height: u16) {
    let mut command = [0; 4];
    host.read_exact(&mut command).await.unwrap();
    assert_eq!(command[..2], width.to_be_bytes());
    assert_eq!(command[2..], height.to_be_bytes());
    host.write_all(&[1]).await.unwrap();
}

async fn report_size(rfb: &mut UnixStream, width: u16, height: u16) {
    let mut update = [0; 16];
    update[3] = 1;
    update[8..10].copy_from_slice(&width.to_be_bytes());
    update[10..12].copy_from_slice(&height.to_be_bytes());
    update[12..].copy_from_slice(&(-223i32).to_be_bytes());
    rfb.write_all(&update).await.unwrap();
    let mut next = [0; 10];
    rfb.read_exact(&mut next).await.unwrap();
    assert_eq!(next, super::super::PIXEL);
}

#[tokio::test]
async fn full_input_socket_drains_before_resize_fence_without_replaying() {
    timeout(ADMISSION, async {
        let access = Arc::new(Access::new(None));
        let mut rfb = start(&access, Admission::Viewport).await;
        let sizing = &access.sizing;
        let view = attach(sizing, 80, 72);
        let io = {
            let state = access.state.lock().unwrap();
            let Input::Live(connection) = &state.input else {
                panic!("private RFB input failed to open");
            };
            connection.io.clone()
        };
        let before = access.observation_geometry().unwrap();
        let (mut host, mut supervisor) = UnixStream::pair().unwrap();
        let input = [4, 0, 0, 0, 0, 0, 0, 97];
        io.write.writable().await.unwrap();
        let accepted = (0..4096)
            .find(|_| match write_packet(&io.write, &input) {
                Ok(()) => false,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => true,
                Err(error) => panic!("input pressure fixture: {error}"),
            })
            .expect("private socket never reported pressure");
        assert!(accepted > 0);
        let mut superseded = Box::pin(sizing.apply(&access, &mut host, None));
        assert!(
            poll_fn(|cx| Poll::Ready(superseded.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        sizing.authority.lock().unwrap().detach(&view).unwrap();
        let view = attach(sizing, 88, 80);
        sizing.changed.notify_one();
        assert!(superseded.await.unwrap().is_none());
        assert_eq!(access.observation_geometry(), Some(before));
        let resize = async {
            sizing.changed.notified().await;
            sizing.apply(&access, &mut host, None).await
        };
        let (result, ()) = tokio::join!(resize, async {
            let mut observed = [0; 8];
            for _ in 0..accepted {
                rfb.read_exact(&mut observed).await.unwrap();
                assert_eq!(observed, input);
            }
            acknowledge_fence(&mut rfb, before).await;
            acknowledge_host(&mut supervisor, 88, 80).await;
            report_size(&mut rfb, 88, 80).await;
        });
        let applied = result.unwrap().unwrap();
        assert_eq!(access.observation_geometry(), Some(applied.geometry));
        sizing.authority.lock().unwrap().detach(&view).unwrap();
        attach(sizing, 96, 88);
        let (next, ()) = tokio::join!(sizing.apply(&access, &mut host, Some(applied)), async {
            acknowledge_fence(&mut rfb, applied.geometry).await;
            acknowledge_host(&mut supervisor, 96, 88).await;
            report_size(&mut rfb, 96, 88).await;
        });
        assert_eq!(
            access.observation_geometry(),
            Some(next.unwrap().unwrap().geometry)
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn fresh_view_restores_applied_size_after_headless_source_resize() {
    timeout(ADMISSION, async {
        let access = Arc::new(Access::new(None));
        let mut rfb = start(&access, Admission::Viewport).await;
        let sizing = &access.sizing;
        let (mut host, mut supervisor) = UnixStream::pair().unwrap();
        let view = attach(sizing, 64, 64);
        // Same-size initial admission still asks Xvnc to fit the primary window.
        let (first, ()) = tokio::join!(
            sizing.apply(&access, &mut host, None),
            acknowledge_host(&mut supervisor, 64, 64)
        );
        let applied = first.unwrap().unwrap();
        assert!(
            sizing
                .apply(&access, &mut host, Some(applied))
                .await
                .unwrap()
                .is_none()
        );
        sizing.authority.lock().unwrap().detach(&view).unwrap();
        report_size(&mut rfb, 80, 72).await;
        assert!(
            sizing
                .apply(&access, &mut host, Some(applied))
                .await
                .unwrap()
                .is_none()
        );
        let headless = access.observation_geometry().unwrap();
        assert_eq!((headless.width, headless.height), (80, 72));
        attach(sizing, 64, 64);
        let (restored, ()) = tokio::join!(sizing.apply(&access, &mut host, Some(applied)), async {
            acknowledge_fence(&mut rfb, headless).await;
            acknowledge_host(&mut supervisor, 64, 64).await;
            report_size(&mut rfb, 64, 64).await;
        });
        let restored = restored.unwrap().unwrap();
        assert!(restored.geometry.revision > headless.revision);
        assert_eq!(access.observation_geometry(), Some(restored.geometry));
        assert_eq!(
            (restored.geometry.width, restored.geometry.height),
            (64, 64)
        );
    })
    .await
    .unwrap();
}
