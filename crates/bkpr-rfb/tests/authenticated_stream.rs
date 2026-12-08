use std::time::Duration;

use bkpr_rfb::{Client, authenticate_stream};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufStream, DuplexStream};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(5);

async fn offer(server: &mut DuplexStream, types: &[u8]) {
    let version = b"RFB 003.008\n";
    server.write_all(version).await.unwrap();
    let mut echoed = [0; 12];
    server.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, version);
    server.write_u8(types.len() as u8).await.unwrap();
    server.write_all(types).await.unwrap();
}

#[tokio::test]
async fn unrecognized_rfb_3_version_negotiates_3_3() {
    let (client, mut server) = tokio::io::duplex(128);
    timeout(LIMIT, async {
        let (result, ()) = tokio::join!(authenticate_stream(client, None), async {
            server.write_all(b"RFB 003.006\n").await.unwrap();
            let mut version = [0; 12];
            server.read_exact(&mut version).await.unwrap();
            assert_eq!(&version, b"RFB 003.003\n");
            server.write_u32(1).await.unwrap();
        });
        assert!(result.is_ok());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn invalid_rfb_versions_are_rejected_before_negotiation() {
    timeout(LIMIT, async {
        for version in [
            b"RFB 004.008\n",
            b"RFB 003.0a8\n",
            b"RFB 003.008\r",
            b"HTTP 1.0 OK\n",
        ] {
            let (client, mut server) = tokio::io::duplex(128);
            let (result, ()) = tokio::join!(authenticate_stream(client, None), async {
                server.write_all(version).await.unwrap();
                server.shutdown().await.unwrap();
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            });
            assert!(result.is_err());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn handoff_keeps_prefetched_bytes_and_leaves_client_init_to_caller() {
    let (client, mut server) = tokio::io::duplex(128);
    timeout(LIMIT, async {
        let (result, ()) = tokio::join!(authenticate_stream(BufReader::new(client), None), async {
            offer(&mut server, &[1, 2]).await;
            assert_eq!(server.read_u8().await.unwrap(), 1);
            // Coalesce the result with bytes at the handoff so BufReader prefetches them.
            server.write_all(b"\0\0\0\0tail").await.unwrap();
        });
        let mut stream = result.unwrap();
        assert_eq!(stream.buffer(), b"tail");
        let mut tail = [0; 4];
        stream.read_exact(&mut tail).await.unwrap();
        assert_eq!(&tail, b"tail");
        stream.write_u8(1).await.unwrap();
        drop(stream);
        let mut received = Vec::new();
        server.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, [1], "only the caller sends ClientInit");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn closes_if_the_required_security_type_is_not_offered() {
    timeout(LIMIT, async {
        for (offered, password) in [(&[1][..], Some("fixture".into())), (&[2][..], None)] {
            let (client, mut server) = tokio::io::duplex(128);
            let (result, ()) = tokio::join!(authenticate_stream(client, password), async {
                offer(&mut server, offered).await;
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            });
            assert!(result.is_err());
        }
    })
    .await
    .unwrap();
}

async fn reject_vnc_auth(server: &mut DuplexStream) {
    offer(server, &[1, 2]).await;
    assert_eq!(server.read_u8().await.unwrap(), 2, "must choose VncAuth");
    server.write_all(&[0x5a; 16]).await.unwrap();
    server.read_exact(&mut [0; 16]).await.unwrap();
    server.write_u32(1).await.unwrap();
    server.write_u32(6).await.unwrap();
    server.write_all(b"denied").await.unwrap();
    assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
}

#[tokio::test]
async fn a_failed_password_never_falls_back_to_none() {
    timeout(LIMIT, async {
        let (client, mut server) = tokio::io::duplex(128);
        let (result, ()) = tokio::join!(
            authenticate_stream(BufStream::new(client), Some("fixture".into())),
            reject_vnc_auth(&mut server)
        );
        assert!(matches!(result, Err(error) if error.to_string().contains("denied")));

        let (client, mut server) = tokio::io::duplex(128);
        let (result, ()) = tokio::join!(
            Client::connect(BufStream::new(client), Some("fixture".into())),
            reject_vnc_auth(&mut server)
        );
        assert!(matches!(result, Err(error) if error.to_string().contains("denied")));
    })
    .await
    .unwrap();
}
