use super::observe_source;
use std::{io, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

const VERSION: &[u8; 12] = b"RFB 003.008\n";
const MAX_ENCODINGS: usize = 64;
const MAX_REQUEST: usize = 4 + 4 * MAX_ENCODINGS;

pub(super) struct Observation<S> {
    source: S,
    greeting: observe_source::Greeting,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Observation<S> {
    // The source is already authenticated and waiting for ClientInit.
    // Refused shared connections fail before a viewer receives admission.
    pub(super) async fn admit(mut source: S, managed: bool) -> io::Result<Self> {
        source.write_all(&[1]).await?;
        source.flush().await?;
        let greeting = observe_source::Greeting::read(&mut source).await?;
        if managed {
            observe_source::admit_resize_safe(&mut source).await?;
        }
        Ok(Self { source, greeting })
    }

    pub(super) async fn serve(
        self,
        mut observer: impl AsyncRead + AsyncWrite + Unpin,
        handshake_timeout: Duration,
    ) -> io::Result<()> {
        timeout(handshake_timeout, async {
            handshake(&mut observer).await?;
            self.greeting.write(&mut observer).await
        })
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "display viewer handshake timed out",
            )
        })??;

        let (mut viewer_read, mut viewer_write) = tokio::io::split(observer);
        let (mut source_read, mut source_write) = tokio::io::split(self.source);
        let requests = async {
            let mut message = [0; MAX_REQUEST];
            let mut format_selected = false;
            loop {
                let length =
                    read_request(&mut viewer_read, &mut message, &mut format_selected).await?;
                if length == 0 {
                    return Ok(());
                }
                source_write.write_all(&message[..length]).await?;
            }
        };
        tokio::select! {
            result = requests => result,
            result = observe_source::serve(&mut source_read, &mut viewer_write, false, |_| Ok(())) => result,
        }
    }
}

async fn handshake(observer: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> io::Result<()> {
    observer.write_all(VERSION).await?;
    let mut version = [0; VERSION.len()];
    observer.read_exact(&mut version).await?;
    if version != *VERSION {
        return Err(invalid("display observers require RFB 3.8"));
    }
    observer.write_all(&[1, 1]).await?;
    if observer.read_u8().await? != 1 {
        return Err(invalid("unsupported observation security selection"));
    }
    observer.write_all(&[0; 4]).await?;
    if observer.read_u8().await? != 1 {
        return Err(invalid("graphical observation must be shared"));
    }
    Ok(())
}

pub(super) fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

async fn read_request(
    read: &mut (impl AsyncRead + Unpin),
    message: &mut [u8; MAX_REQUEST],
    format_selected: &mut bool,
) -> io::Result<usize> {
    if read.read(&mut message[..1]).await? == 0 {
        return Ok(0);
    }
    match message[0] {
        // RFC 6143 SetPixelFormat and FramebufferUpdateRequest are fixed size.
        0 => {
            read.read_exact(&mut message[1..20]).await?;
            if message[4] != 32 || message[7] != 1 {
                return Err(invalid(
                    "display observation requires 32-bit true-color pixels",
                ));
            }
            *format_selected = true;
            Ok(20)
        }
        3 => {
            read.read_exact(&mut message[1..10]).await?;
            if !*format_selected {
                return Err(invalid(
                    "select a display pixel format before requesting updates",
                ));
            }
            Ok(10)
        }
        2 => {
            read.read_exact(&mut message[1..4]).await?;
            let count = usize::from(u16::from_be_bytes([message[2], message[3]]));
            if count > MAX_ENCODINGS {
                return Err(invalid("too many display observation encodings"));
            }
            let end = 4 + count * 4;
            read.read_exact(&mut message[4..end]).await?;
            for encoding in message[4..end].chunks_exact(4) {
                let code = i32::from_be_bytes(encoding.try_into().expect("four-byte encoding"));
                if !observe_source::allowed_encoding(code) {
                    return Err(invalid("unsupported display observation encoding"));
                }
            }
            Ok(end)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "RFB observer cannot send input, clipboard, resize or extension commands",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::{net::UnixStream, time::timeout};

    const GREETING: [u8; 24] = [
        0, 64, 0, 64, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0, 0, 0, 0, 0,
    ];

    async fn relay(peer: UnixStream, source: UnixStream) -> io::Result<()> {
        Observation::admit(source, false)
            .await?
            .serve(peer, Duration::from_secs(3))
            .await
    }

    async fn accept_shared(server: &mut UnixStream) {
        assert_eq!(server.read_u8().await.unwrap(), 1);
        server.write_all(&GREETING).await.unwrap();
    }

    async fn handshake(viewer: &mut UnixStream, shared: u8) {
        let mut version = [0; 12];
        viewer.read_exact(&mut version).await.unwrap();
        assert_eq!(version, *VERSION);
        viewer.write_all(VERSION).await.unwrap();
        assert_eq!(viewer.read_u16().await.unwrap(), 0x0101);
        viewer.write_u8(1).await.unwrap();
        assert_eq!(viewer.read_u32().await.unwrap(), 0);
        viewer.write_u8(shared).await.unwrap();
    }

    #[tokio::test]
    async fn framebuffer_requests_reach_source_but_keys_and_clipboard_do_not() {
        timeout(Duration::from_secs(3), async {
            for mut forbidden in [
                vec![4, 1, 0, 0, 0, 0, 0, 97],      // KeyEvent.
                vec![5, 1, 0, 10, 0, 20],           // PointerEvent.
                vec![6, 0, 0, 0, 0, 0, 0, 1, b'x'], // ClientCutText.
                vec![251, 0, 0, 64, 0, 64, 0, 0],   // SetDesktopSize.
            ] {
                let (mut viewer, peer) = UnixStream::pair().unwrap();
                let (mut server, upstream) = UnixStream::pair().unwrap();
                let relay = tokio::spawn(relay(peer, upstream));
                accept_shared(&mut server).await;
                handshake(&mut viewer, 1).await;
                let mut greeting = [0; 24];
                viewer.read_exact(&mut greeting).await.unwrap();
                assert_eq!(greeting, GREETING);
                let mut format = [0; 20];
                format[4] = 32;
                format[5] = 24;
                format[7] = 1;
                viewer.write_all(&format).await.unwrap();
                let mut forwarded = [0; 20];
                server.read_exact(&mut forwarded).await.unwrap();
                assert_eq!(format, forwarded);
                let request = [3, 0, 0, 0, 0, 0, 0, 64, 0, 64];
                viewer.write_all(&request).await.unwrap();
                let mut delivered = [0; 10];
                server.read_exact(&mut delivered).await.unwrap();
                assert_eq!(delivered, request);
                forbidden.extend_from_slice(&request);
                viewer.write_all(&forbidden).await.unwrap();
                let error = relay.await.unwrap().unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                assert_eq!(server.read(&mut delivered).await.unwrap(), 0);
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn exclusive_observer_cannot_evict_existing_viewers() {
        timeout(Duration::from_secs(3), async {
            let (mut viewer, peer) = UnixStream::pair().unwrap();
            let (mut server, upstream) = UnixStream::pair().unwrap();
            let relay = tokio::spawn(relay(peer, upstream));
            accept_shared(&mut server).await;
            handshake(&mut viewer, 0).await;
            assert!(relay.await.unwrap().is_err());
            assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stalled_handshake_expires_but_an_idle_initialized_view_stays_open() {
        let deadline = Duration::from_millis(150);
        timeout(Duration::from_secs(3), async {
            let (mut viewer, relay) = UnixStream::pair().unwrap();
            let (mut server, upstream) = UnixStream::pair().unwrap();
            let task = tokio::spawn(async move {
                Observation::admit(upstream, false)
                    .await?
                    .serve(relay, deadline)
                    .await
            });
            accept_shared(&mut server).await;
            let mut version = [0; 12];
            viewer.read_exact(&mut version).await.unwrap();
            assert_eq!(
                task.await.unwrap().unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            assert_eq!(server.read(&mut version).await.unwrap(), 0);

            let (mut viewer, relay) = UnixStream::pair().unwrap();
            let (mut server, upstream) = UnixStream::pair().unwrap();
            let task = tokio::spawn(async move {
                Observation::admit(upstream, false)
                    .await?
                    .serve(relay, deadline)
                    .await
            });
            accept_shared(&mut server).await;
            handshake(&mut viewer, 1).await;
            let mut greeting = [0; 24];
            viewer.read_exact(&mut greeting).await.unwrap();
            tokio::time::sleep(deadline).await;
            server.write_u8(2).await.unwrap();
            assert_eq!(viewer.read_u8().await.unwrap(), 2);
            drop(viewer);
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn managed_admission_rejects_source_lost_before_resize_support_is_confirmed() {
        timeout(Duration::from_secs(3), async {
            let (mut server, upstream) = UnixStream::pair().unwrap();
            let admit = tokio::spawn(Observation::admit(upstream, true));

            accept_shared(&mut server).await;
            let mut encodings = [0; 12];
            // The server received the client's offer but closed before it
            // acknowledged support; no downstream open may report success.
            server.read_exact(&mut encodings).await.unwrap();
            drop(server);
            assert!(matches!(admit.await.unwrap(), Err(error) if error.kind() == io::ErrorKind::UnexpectedEof));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn refused_shared_connection_never_leaves_admission() {
        timeout(Duration::from_secs(3), async {
            let (mut server, upstream) = UnixStream::pair().unwrap();
            let admit = tokio::spawn(Observation::admit(upstream, false));
            assert_eq!(server.read_u8().await.unwrap(), 1);
            drop(server);
            assert!(matches!(admit.await.unwrap(), Err(error) if error.kind() == io::ErrorKind::UnexpectedEof));
        })
        .await
        .unwrap();
    }
}

#[cfg(test)]
#[tokio::test]
async fn server_clipboard_is_suppressed_without_dropping_following_pixels() {
    use std::time::Duration;
    use tokio::{net::UnixStream, time::timeout};

    timeout(Duration::from_secs(3), async {
        let (mut viewer, relay) = UnixStream::pair().unwrap();
        let (mut server, upstream) = UnixStream::pair().unwrap();
        let relay = tokio::spawn(async move {
            let mut upstream = upstream;
            let greeting = observe_source::Greeting::read(&mut upstream).await?;
            let mut relay = relay;
            greeting.write(&mut relay).await?;
            observe_source::serve(upstream, relay, false, |_| Ok(())).await
        });
        let mut init = [0; 24];
        init[1] = 2;
        init[3] = 2;
        init[4] = 32;
        init[5] = 24;
        init[7] = 1;
        server.write_all(&init).await.unwrap();
        let clipboard = [3, 0, 0, 0, 0, 0, 0, 4, b'p', b'a', b's', b's'];
        let frame = [
            0, 0, 0, 1, // FramebufferUpdate, one rectangle.
            0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, // Raw rectangle at (0,0), 1×1.
            12, 34, 56, 0, // One 32-bit pixel.
        ];
        server.write_all(&clipboard).await.unwrap();
        server.write_all(&frame).await.unwrap();
        server.shutdown().await.unwrap();
        let mut actual = Vec::new();
        viewer.read_to_end(&mut actual).await.unwrap();
        relay.await.unwrap().unwrap();
        assert_eq!(actual, [init.as_slice(), frame.as_slice()].concat());
    })
    .await
    .unwrap();
}
