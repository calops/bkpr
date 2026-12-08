use std::{io::Write, time::Duration};

use bkpr_rfb::{Client, CursorMode, Error, Input, Rect, Size};
use flate2::{Compress, Compression, FlushCompress};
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
    start_at(SIZE, false).await
}

async fn start_at(size: Size, overlap: bool) -> (Client, DuplexStream) {
    start_observation(size, overlap, None).await
}

async fn start_observation(
    size: Size,
    overlap: bool,
    cursor: Option<CursorMode>,
) -> (Client, DuplexStream) {
    let (stream, mut peer) = tokio::io::duplex(128);
    let (client, ()) = timeout(LIMIT, async {
        let client = async {
            let stream = BufStream::new(stream);
            match (overlap, cursor) {
                (true, mode) => {
                    Client::connect_with_overlap(stream, None, mode.unwrap_or(CursorMode::Shape))
                        .await
                }
                (false, Some(mode)) => Client::connect_with_cursor(stream, None, mode).await,
                (false, None) => Client::connect(stream, None).await,
            }
        };
        tokio::join!(client, async {
            peer_init(&mut peer, size).await;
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
            request(&mut peer, false, size).await;
        })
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
async fn ordinary_source_can_coalesce_pending_requests_without_stalling() {
    let (mut client, mut peer) = start().await;
    timeout(LIMIT, async {
        let mut baseline = vec![0, 0, 0, 1];
        raw(&mut baseline, 0, 0, 4, 4, 0..16);
        peer.write_all(&baseline).await.unwrap();
        assert!(client.next_update().await.unwrap().frame.is_some());

        let server = tokio::spawn(async move {
            request(&mut peer, true, SIZE).await;
            let mut first = vec![0, 0, 0, 2];
            raw(&mut first, 0, 0, 1, 1, [99]);
            peer.write_all(&first).await.unwrap();
            loop {
                match peer.read_u8().await.unwrap() {
                    3 => {
                        // This source satisfies all demand received before
                        // finishing this response with that one response.
                        peer.read_exact(&mut [0; 9]).await.unwrap();
                    }
                    4 => {
                        peer.read_exact(&mut [0; 7]).await.unwrap();
                        break;
                    }
                    other => panic!("unexpected client message {other}"),
                }
            }
            let mut remainder = Vec::new();
            copy(&mut remainder, 3, 3, 1, 1, 0, 0);
            peer.write_all(&remainder).await.unwrap();
            request(&mut peer, true, SIZE).await;
            let mut last = vec![0, 0, 0, 1];
            raw(&mut last, 3, 3, 1, 1, [101]);
            peer.write_all(&last).await.unwrap();
        });
        while client.frame().is_some() {
            tokio::select! {
                biased;
                _ = client.next_update() => panic!("partial image was published"),
                () = tokio::task::yield_now() => {},
            }
        }
        // A benign input to this owned direct test stream is an ordering
        // marker behind any queued RFB demand. It is not a broker capability.
        client
            .send_input(Input::Key {
                keysym: 0xffe1,
                pressed: true,
            })
            .await
            .unwrap();
        let update = client.next_update().await.unwrap();
        assert_eq!(update.frame.unwrap().rgba()[60], 99);
        let update = client.next_update().await.unwrap();
        assert_eq!(update.frame.unwrap().rgba()[60], 101);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn one_ahead_preserves_ordered_delta_and_survives_canceled_wait() {
    let (mut client, mut peer) = start_at(SIZE, true).await;
    timeout(LIMIT, async {
        let mut baseline = vec![0, 0, 0, 1];
        raw(&mut baseline, 0, 0, 4, 4, 0..16);
        peer.write_all(&baseline).await.unwrap();
        assert_eq!(
            client.next_update().await.unwrap().frame.unwrap().rgba()[..4],
            [0, 23, 45, 255]
        );

        let (credited, credit_seen) = tokio::sync::oneshot::channel();
        let (finish, wait_to_finish) = tokio::sync::oneshot::channel();
        let (idle_requested, idle_seen) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            request(&mut peer, true, SIZE).await;
            let mut first = vec![0, 0, 0, 2];
            rect(&mut first, 0, 0, 1, 1, 7);
            first.extend([0x80, 99, 23, 45]);
            peer.write_all(&first).await.unwrap();
            request(&mut peer, true, SIZE).await;
            credited.send(()).unwrap();
            wait_to_finish.await.unwrap();
            let mut remainder = Vec::new();
            copy(&mut remainder, 3, 3, 1, 1, 0, 0);
            peer.write_all(&remainder).await.unwrap();
            // This response consumed the preissued request but supplies no
            // pixels that could start another overlap.
            peer.write_all(&[0, 0, 0, 0]).await.unwrap();
            request(&mut peer, true, SIZE).await;
            let mut last = vec![0, 0, 0, 1];
            raw(&mut last, 2, 1, 1, 1, [101]);
            peer.write_all(&last).await.unwrap();
            request(&mut peer, true, SIZE).await;
            idle_requested.send(()).unwrap();
            assert_eq!(
                peer.read(&mut [0]).await.unwrap(),
                0,
                "no more than one idle demand"
            );
        });
        tokio::select! {
            biased;
            result = credit_seen => result.unwrap(),
            _ = client.next_update() => panic!("a partial rectangle became a complete update"),
        }
        assert!(client.frame().is_none());
        finish.send(()).unwrap();
        let first = client.next_update().await.unwrap();
        assert_eq!(
            first.regions,
            &[
                Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1
                },
                Rect {
                    x: 3,
                    y: 3,
                    width: 1,
                    height: 1
                },
            ]
        );
        assert_eq!(
            first
                .frame
                .unwrap()
                .rgba()
                .iter()
                .step_by(4)
                .copied()
                .collect::<Vec<_>>(),
            [99, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 99]
        );
        let empty = client.next_update().await.unwrap();
        assert!(empty.regions.is_empty());
        assert_eq!(empty.frame.unwrap().rgba()[60], 99);
        let last = client.next_update().await.unwrap();
        assert_eq!(
            last.regions,
            &[Rect {
                x: 2,
                y: 1,
                width: 1,
                height: 1
            }]
        );
        idle_seen.await.unwrap();
        assert_eq!(last.frame.unwrap().rgba()[24], 101);
        drop(client);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn desktop_size_retires_ahead_credit_and_reopen_starts_full() {
    for next in [
        SIZE,
        Size {
            width: 2,
            height: 3,
        },
    ] {
        timeout(LIMIT, async {
            let (mut client, mut peer) = start_at(SIZE, true).await;
            let mut baseline = vec![0, 0, 0, 1];
            raw(&mut baseline, 0, 0, 4, 4, 0..16);
            peer.write_all(&baseline).await.unwrap();
            assert!(client.next_update().await.unwrap().frame.is_some());

            let (update, ()) = tokio::join!(client.next_update(), async {
                request(&mut peer, true, SIZE).await;
                let mut partial = vec![0, 0, 0, 3];
                raw(&mut partial, 1, 0, 1, 1, [76]);
                peer.write_all(&partial).await.unwrap();
                request(&mut peer, true, SIZE).await;
                let mut resize = Vec::new();
                rect(&mut resize, 0, 0, next.width, next.height, -223);
                peer.write_all(&resize).await.unwrap();
                // Do not finish the old response; this epoch must close now.
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            });
            assert!(matches!(update, Err(Error::RebaselineRequired)));
            assert!(client.frame().is_none());
            assert!(matches!(
                client.next_update().await,
                Err(Error::Disconnected)
            ));

            let (mut client, mut peer) = start_at(next, true).await;
            let mut partial_baseline = vec![0, 0, 0, 1];
            raw(
                &mut partial_baseline,
                0,
                0,
                next.width,
                1,
                0..next.width as u8,
            );
            peer.write_all(&partial_baseline).await.unwrap();
            assert!(client.next_update().await.unwrap().frame.is_none());
            let (complete, ()) = tokio::join!(client.next_update(), async {
                request(&mut peer, false, next).await;
                let mut rest = vec![0, 0, 0, 1];
                raw(
                    &mut rest,
                    0,
                    1,
                    next.width,
                    next.height - 1,
                    (0..next.width * (next.height - 1)).map(|_| 42),
                );
                peer.write_all(&rest).await.unwrap();
            });
            let frame = complete.unwrap().frame.unwrap();
            assert_eq!(frame.size(), next);
            assert_eq!(
                &frame.rgba()[usize::from(next.width) * 4..][..4],
                &[42, 23, 45, 255]
            );
        })
        .await
        .unwrap();
    }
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
    for overlap in [false, true] {
        let (_client, _peer) =
            start_observation(SIZE, overlap, Some(CursorMode::ServerPainted)).await;
    }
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

fn sync_block(stream: &mut Compress, pixels: &[u8]) -> Vec<u8> {
    let before = stream.total_in();
    let mut block = Vec::with_capacity(127);
    stream
        .compress_vec(pixels, &mut block, FlushCompress::Sync)
        .unwrap();
    assert_eq!(stream.total_in() - before, pixels.len() as u64);
    block
}

fn tight_block(update: &mut Vec<u8>, control: u8, filter: Option<u8>, block: &[u8]) {
    update.push(control);
    update.extend(filter);
    let size = u8::try_from(block.len()).unwrap();
    assert!(size < 128);
    update.push(size);
    update.extend(block);
}

#[tokio::test]
async fn tight_palette_fill_and_legacy_fallback_preserve_exact_pixels() {
    let (mut client, mut peer) = start().await;
    timeout(LIMIT, async {
        let mut baseline = vec![0, 0, 0, 4];
        rect(&mut baseline, 0, 0, 4, 1, 7);
        baseline.extend([0x80, 14, 81, 92]);
        rect(&mut baseline, 0, 1, 4, 1, 7);
        baseline.extend([0x40, 1, 1, 1, 2, 3, 5, 6, 7, 0b1010_0000]);
        rect(&mut baseline, 0, 2, 4, 1, 7);
        baseline.extend([0x40, 1, 2, 8, 9, 10, 11, 12, 13, 14, 15, 16, 2, 1, 0, 2]);
        raw(&mut baseline, 0, 3, 4, 1, [9, 10, 11, 12]);
        peer.write_all(&baseline).await.unwrap();
        let pixels = client.next_update().await.unwrap().frame.unwrap().rgba();
        let expected = [
            [14, 81, 92, 255],
            [14, 81, 92, 255],
            [14, 81, 92, 255],
            [14, 81, 92, 255],
            [5, 6, 7, 255],
            [1, 2, 3, 255],
            [5, 6, 7, 255],
            [1, 2, 3, 255],
            [14, 15, 16, 255],
            [11, 12, 13, 255],
            [8, 9, 10, 255],
            [14, 15, 16, 255],
            [9, 23, 45, 255],
            [10, 23, 45, 255],
            [11, 23, 45, 255],
            [12, 23, 45, 255],
        ];
        assert_eq!(pixels, expected.as_flattened());

        let (update, ()) = tokio::join!(client.next_update(), async {
            request(&mut peer, true, SIZE).await;
            let mut update = vec![0, 0, 0, 1];
            rect(&mut update, 0, 2, 4, 1, 16);
            let block = sync_block(
                &mut Compress::new(Compression::fast(), true),
                &[1, 130, 44, 55],
            );
            update.extend((block.len() as u32).to_be_bytes());
            update.extend(block);
            peer.write_all(&update).await.unwrap();
        });
        let mut expected = expected;
        expected[8..12].fill([130, 44, 55, 255]);
        assert_eq!(
            update.unwrap().frame.unwrap().rgba(),
            expected.as_flattened()
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tight_streams_survive_interleave_and_explicit_reset() {
    let (mut client, mut peer) = start().await;
    timeout(LIMIT, async {
        let mut copy = Compress::new(Compression::fast(), true);
        let mut gradient = Compress::new(Compression::fast(), true);
        let mut baseline = vec![0, 0, 0, 2];
        rect(&mut baseline, 0, 0, 4, 2, 7);
        tight_block(
            &mut baseline,
            0,
            None,
            &sync_block(&mut copy, &[4, 2, 9].repeat(8)),
        );
        rect(&mut baseline, 0, 2, 4, 2, 7);
        tight_block(
            &mut baseline,
            0x50,
            Some(2),
            &sync_block(&mut gradient, &[1, 2, 3].repeat(8)),
        );
        peer.write_all(&baseline).await.unwrap();
        let pixels = client.next_update().await.unwrap().frame.unwrap().rgba();
        assert_eq!(&pixels[..32], &[4, 2, 9, 255].repeat(8));
        assert_eq!(
            &pixels[32..],
            [
                [1, 2, 3, 255],
                [2, 4, 6, 255],
                [3, 6, 9, 255],
                [4, 8, 12, 255],
                [2, 4, 6, 255],
                [4, 8, 12, 255],
                [6, 12, 18, 255],
                [8, 16, 24, 255],
            ]
            .as_flattened()
        );

        let (update, ()) = tokio::join!(client.next_update(), async {
            request(&mut peer, true, SIZE).await;
            let mut update = vec![0, 0, 0, 2];
            rect(&mut update, 0, 0, 4, 2, 7);
            tight_block(
                &mut update,
                0,
                None,
                &sync_block(&mut copy, &[4, 2, 9].repeat(8)),
            );
            gradient = Compress::new(Compression::fast(), true);
            rect(&mut update, 0, 2, 4, 2, 7);
            tight_block(
                &mut update,
                0x12,
                None,
                &sync_block(&mut gradient, &[20, 8, 7].repeat(8)),
            );
            peer.write_all(&update).await.unwrap();
        });
        let pixels = update.unwrap().frame.unwrap().rgba();
        assert_eq!(&pixels[..32], &[4, 2, 9, 255].repeat(8));
        assert_eq!(&pixels[32..], &[20, 8, 7, 255].repeat(8));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tight_accepts_finished_members_and_reset_on_fill() {
    let finish = |pixels: &[u8]| {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(pixels).unwrap();
        encoder.finish().unwrap()
    };
    let (mut client, mut peer) = start().await;
    timeout(LIMIT, async {
        let mut baseline = vec![0, 0, 0, 1];
        rect(&mut baseline, 0, 0, 4, 4, 7);
        tight_block(&mut baseline, 0x20, None, &finish(&[3, 5, 7].repeat(16)));
        peer.write_all(&baseline).await.unwrap();
        assert_eq!(
            client.next_update().await.unwrap().frame.unwrap().rgba(),
            [3, 5, 7, 255].repeat(16)
        );

        let (update, ()) = tokio::join!(client.next_update(), async {
            request(&mut peer, true, SIZE).await;
            let mut update = vec![0, 0, 0, 2];
            rect(&mut update, 2, 1, 2, 2, 7);
            update.extend([0x84, 11, 13, 17]); // Fill resets stream 2.
            rect(&mut update, 0, 3, 4, 1, 7);
            tight_block(&mut update, 0x20, None, &finish(&[19, 23, 29].repeat(4)));
            peer.write_all(&update).await.unwrap();
        });
        let old = [3, 5, 7, 255];
        let fill = [11, 13, 17, 255];
        let mixed = [old, old, fill, fill];
        let expected = [[old; 4], mixed, mixed, [[19, 23, 29, 255]; 4]];
        assert_eq!(
            update.unwrap().frame.unwrap().rgba(),
            expected.as_flattened().as_flattened()
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn invalid_tight_rectangles_do_not_publish_a_frame() {
    let excess = sync_block(&mut Compress::new(Compression::fast(), true), &[9; 13]);
    let mut inflated = vec![0, excess.len() as u8];
    inflated.extend(excess);
    for (width, payload) in [
        (4, vec![0x90]),       // JPEG must fail without reading its payload.
        (4, vec![0xa0]),       // TightPNG wasn't negotiated.
        (4, vec![0x40, 3]),    // Unknown filter.
        (4, vec![0x40, 1, 0]), // Too few palette colors.
        (4, vec![0, 0]),       // Empty compressed payload.
        (4, inflated),         // More output than the rectangle can hold.
        (5, vec![]),           // Out of screen before reading any prefix.
    ] {
        let (mut client, mut peer) = start().await;
        timeout(LIMIT, async {
            let mut update = vec![0, 0, 0, 1];
            rect(&mut update, 0, 0, width, 1, 7);
            update.extend(payload);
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
}

#[tokio::test]
async fn tight_prefix_bounds_compact_lengths_without_consuming_payload() {
    let mut prefix = bkpr_rfb::TightPrefix::default();
    for (wire, expected) in [
        (&[0, 0x7f, 42][..], 127),
        (&[0, 0x80, 0x01, 42][..], 128),
        (&[0, 0xff, 0xff, 0xff, 42][..], 4_194_303),
    ] {
        let mut input = wire;
        prefix
            .read_lossless(&mut input, (0, 0), (4, 1), (4, 1))
            .await
            .unwrap();
        assert_eq!(prefix.payload_len(), expected);
        assert_eq!(prefix.wire(), &wire[..wire.len() - 1]);
        assert_eq!(input, [42]);
    }

    let mut truncated = &[0, 0x80, 0x80][..];
    assert!(
        prefix
            .read_lossless(&mut truncated, (0, 0), (4, 1), (4, 1))
            .await
            .is_err()
    );
}
