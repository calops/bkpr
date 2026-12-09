use std::time::Duration;

use bkpr_rfb::{Client, CursorMode, Error, Input, Rect, Size};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufStream, DuplexStream};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(5);
const SIZE: Size = Size {
    width: 4,
    height: 4,
};
const RGBA: [u8; 16] = [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0];

async fn peer_init(peer: &mut DuplexStream, size: Size) {
    peer.write_all(b"RFB 003.008\n").await.unwrap();
    let mut version = [0; 12];
    peer.read_exact(&mut version).await.unwrap();
    assert_eq!(&version, b"RFB 003.008\n");
    peer.write_all(&[1, 1]).await.unwrap();
    assert_eq!(peer.read_u8().await.unwrap(), 1);
    peer.write_u32(0).await.unwrap();
    assert_eq!(
        peer.read_u8().await.unwrap(),
        1,
        "must leave other viewers attached"
    );
    peer.write_u16(size.width).await.unwrap();
    peer.write_u16(size.height).await.unwrap();
    peer.write_all(&RGBA).await.unwrap();
    peer.write_u32(0).await.unwrap();
}

async fn request(peer: &mut DuplexStream, incremental: bool, size: Size) {
    let mut bytes = [0; 10];
    peer.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes[..6], &[3, u8::from(incremental), 0, 0, 0, 0]);
    assert_eq!(&bytes[6..8], &size.width.to_be_bytes());
    assert_eq!(&bytes[8..], &size.height.to_be_bytes());
}

async fn start() -> (Client, DuplexStream) {
    start_observation(None).await
}

async fn start_observation(cursor: Option<CursorMode>) -> (Client, DuplexStream) {
    let (stream, mut peer) = tokio::io::duplex(128);
    let (client, ()) = timeout(LIMIT, async {
        tokio::join!(
            async {
                match cursor {
                    Some(mode) => {
                        Client::connect_with_cursor(BufStream::new(stream), None, mode).await
                    }
                    None => Client::connect(BufStream::new(stream), None).await,
                }
            },
            async {
                peer_init(&mut peer, SIZE).await;
                let mut configure = [0; 20];
                peer.read_exact(&mut configure).await.unwrap();
                assert_eq!(configure[..4], [0; 4]);
                assert_eq!(configure[4..], RGBA);
                assert_eq!(peer.read_u16().await.unwrap(), 0x0200);
                let count = peer.read_u16().await.unwrap();
                let mut cursor_shape = false;
                for _ in 0..count {
                    cursor_shape |= peer.read_i32().await.unwrap() == -239;
                }
                assert_eq!(cursor_shape, cursor != Some(CursorMode::ServerPainted));
                request(&mut peer, false, SIZE).await;
            }
        )
    })
    .await
    .unwrap();
    (client.unwrap(), peer)
}

fn rect(bytes: &mut Vec<u8>, x: u16, y: u16, width: u16, height: u16, encoding: i32) {
    for value in [x, y, width, height] {
        bytes.extend(value.to_be_bytes());
    }
    bytes.extend(encoding.to_be_bytes());
}

fn raw(
    bytes: &mut Vec<u8>,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    red: impl IntoIterator<Item = u8>,
) {
    rect(bytes, x, y, width, height, 0);
    for r in red {
        bytes.extend([r, 23, 45, 0]);
    }
}

fn copy(bytes: &mut Vec<u8>, x: u16, y: u16, width: u16, height: u16, src_x: u16, src_y: u16) {
    rect(bytes, x, y, width, height, 1);
    bytes.extend(src_x.to_be_bytes());
    bytes.extend(src_y.to_be_bytes());
}

#[tokio::test]
async fn ordered_updates_survive_canceled_wait_and_overlapping_copy() {
    let (mut client, mut peer) = start().await;
    timeout(LIMIT, async {
        let mut baseline = vec![0, 0, 0, 1];
        raw(&mut baseline, 0, 0, 4, 4, 0..16);
        peer.write_all(&baseline).await.unwrap();
        let frame = client.next_update().await.unwrap().frame.unwrap();
        assert_eq!(frame.rgba()[..4], [0, 23, 45, 255]);
        let before: [u8; 64] = frame.rgba().try_into().unwrap();

        let mut first = vec![0, 0, 255, 255];
        raw(&mut first, 0, 0, 1, 1, [99]);
        peer.write_all(&first).await.unwrap();
        while client.frame().is_some() {
            tokio::select! {
                biased;
                _ = client.next_update() => panic!("a rectangle was published before LastRect"),
                () = tokio::task::yield_now() => {},
            }
        }
        request(&mut peer, true, SIZE).await;
        let mut last = Vec::new();
        copy(&mut last, 1, 1, 3, 3, 0, 0);
        copy(&mut last, 0, 0, 3, 3, 1, 1);
        rect(&mut last, 0, 0, 0, 0, -224);
        peer.write_all(&last).await.unwrap();
        let update = client.next_update().await.unwrap();
        assert!(!update.size_changed);
        let frame = update.frame.unwrap();
        assert_eq!(
            frame.rgba().iter().step_by(4).copied().collect::<Vec<_>>(),
            [99, 1, 2, 3, 4, 5, 6, 2, 8, 9, 10, 6, 12, 8, 9, 10]
        );
        for (index, (old, new)) in before
            .chunks_exact(4)
            .zip(frame.rgba().chunks_exact(4))
            .enumerate()
        {
            if old != new {
                let index = index as u16;
                let (x, y) = (index % SIZE.width, index / SIZE.width);
                assert!(
                    update.regions.iter().any(|region| {
                        (region.x..region.x + region.width).contains(&x)
                            && (region.y..region.y + region.height).contains(&y)
                    }),
                    "changed pixel ({x}, {y}) is outside the reported damage"
                );
            }
        }
        let rect = Rect {
            x: 1,
            y: 1,
            width: 3,
            height: 3,
        };
        assert_eq!(
            frame.rows(rect).unwrap().next().unwrap(),
            [5, 23, 45, 255, 6, 23, 45, 255, 2, 23, 45, 255]
        );

        client
            .send_input(Input::Key {
                keysym: 0xff0d,
                pressed: true,
            })
            .await
            .unwrap();
        client
            .send_input(Input::Key {
                keysym: 0xff0d,
                pressed: false,
            })
            .await
            .unwrap();
        client
            .send_input(Input::Pointer {
                x: 3,
                y: 2,
                buttons: 1,
            })
            .await
            .unwrap();
        client
            .send_input(Input::Pointer {
                x: 3,
                y: 2,
                buttons: 0,
            })
            .await
            .unwrap();
        let error = client
            .send_input(Input::Pointer {
                x: 4,
                y: 2,
                buttons: 0,
            })
            .await
            .unwrap_err();
        assert!(matches!(error, Error::PointerOutsideDesktop));
        let mut input = [0; 28];
        peer.read_exact(&mut input).await.unwrap();
        assert_eq!(
            input,
            [
                4, 1, 0, 0, 0, 0, 255, 13, 4, 0, 0, 0, 0, 0, 255, 13, 5, 1, 0, 3, 0, 2, 5, 0, 0, 3,
                0, 2
            ]
        );
        drop(client);
        assert_eq!(peer.read(&mut input).await.unwrap(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn pixel_only_view_does_not_negotiate_local_cursor_drawing() {
    let (_client, _peer) = start_observation(Some(CursorMode::ServerPainted)).await;
}

#[tokio::test]
async fn desktop_size_is_observable_even_when_the_dimensions_match() {
    let (mut client, mut peer) = start().await;
    timeout(LIMIT, async {
        let mut baseline = vec![0, 0, 0, 2];
        raw(&mut baseline, 0, 0, 4, 4, 0..16);
        rect(&mut baseline, 0, 0, 4, 4, -223);
        peer.write_all(&baseline).await.unwrap();
        let update = client.next_update().await.unwrap();
        assert_eq!(update.size, SIZE);
        assert!(update.frame.is_some());
        assert!(
            update.resized,
            "the baseline must not keep its original geometry stamp"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn resize_and_cursor_do_not_invent_baseline_pixels() {
    let (mut client, mut peer) = start().await;
    timeout(LIMIT, async {
        let mut baseline = vec![0, 0, 0, 1];
        raw(&mut baseline, 0, 0, 4, 4, 0..16);
        peer.write_all(&baseline).await.unwrap();
        assert!(client.next_update().await.unwrap().frame.is_some());

        let size = Size {
            width: 2,
            height: 3,
        };
        let mut change = vec![0, 0, 0, 2];
        rect(&mut change, 1, 0, 2, 1, -239);
        change.extend([42, 43, 44, 0, 50, 51, 52, 0, 0b1000_0000]);
        rect(&mut change, u16::MAX, 17, 2, 3, -223);
        peer.write_all(&change).await.unwrap();
        let update = client.next_update().await.unwrap();
        assert!(update.size_changed && update.cursor_changed);
        assert_eq!(update.size, size);
        assert!(update.frame.is_none() && update.regions.is_empty());
        let cursor = update.cursor.unwrap();
        assert_eq!((cursor.hotspot_x, cursor.hotspot_y), (1, 0));
        assert_eq!(cursor.rgba, [42, 43, 44, 255, 50, 51, 52, 0]);
        request(&mut peer, true, SIZE).await;

        let (update, ()) = tokio::join!(client.next_update(), async {
            request(&mut peer, false, size).await;
            let mut part = vec![0, 0, 0, 1];
            raw(&mut part, 1, 0, 1, 3, [20, 21, 22]);
            peer.write_all(&part).await.unwrap();
        });
        assert!(update.unwrap().frame.is_none());
        let (update, ()) = tokio::join!(client.next_update(), async {
            request(&mut peer, false, size).await;
            let mut part = vec![0, 0, 0, 2];
            raw(&mut part, 0, 0, 1, 3, [30, 31, 32]);
            rect(&mut part, 0, 0, 0, 0, -239);
            peer.write_all(&part).await.unwrap();
        });
        let update = update.unwrap();
        assert!(update.cursor_changed && update.cursor.is_none());
        assert_eq!(
            update.regions,
            &[Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 3
            }]
        );
        assert_eq!(
            update
                .frame
                .unwrap()
                .rgba()
                .iter()
                .step_by(4)
                .copied()
                .collect::<Vec<_>>(),
            [30, 20, 31, 21, 32, 22]
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_oversized_zrle_before_payload_and_closes() {
    let (mut client, mut peer) = start().await;
    timeout(LIMIT, async {
        let mut update = vec![0, 0, 0, 1];
        rect(&mut update, 0, 0, 4, 4, 16);
        update.extend((64_u32 * 1024 * 1024 + 1).to_be_bytes());
        peer.write_all(&update).await.unwrap();
        assert!(matches!(
            client.next_update().await,
            Err(Error::Protocol(_))
        ));
        assert!(client.frame().is_none());
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
}
