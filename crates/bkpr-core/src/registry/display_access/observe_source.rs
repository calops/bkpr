use super::observe::invalid;
use bkpr_rfb::TightPrefix;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

// Only the formats advertised by bkpr-rfb. The broker reads framing lengths
// to suppress side messages; the viewer owns pixel decoding and all deltas.
pub(super) const RAW: i32 = 0;
pub(super) const COPY_RECT: i32 = 1;
pub(super) const TIGHT: i32 = 7;
pub(super) const ZRLE: i32 = 16;
pub(super) const DESKTOP_SIZE: i32 = -223;
pub(super) const LAST_RECT: i32 = -224;
pub(super) const CURSOR: i32 = -239;
pub(super) const FENCE_MESSAGE: u8 = 248;
pub(super) const FENCE_BYTES: usize = 64;
pub(super) const FENCE_REQUEST: u32 = 1 << 31;
pub(super) const FENCE_BEFORE: u32 = 1;
pub(super) const FENCE_AFTER: u32 = 2;
// SetEncodings for DesktopSize (-223), with or without Fence (-312).
pub(super) const RESIZE_WITH_FENCE: [u8; 12] = [2, 0, 0, 2, 255, 255, 255, 33, 255, 255, 254, 200];
const RESIZE_ONLY: [u8; 8] = [2, 0, 0, 1, 255, 255, 255, 33];
const MAX_NAME: usize = 4096;
const MAX_RECTANGLE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
const PIXEL_BYTES: usize = 4;

pub(super) fn allowed_encoding(code: i32) -> bool {
    matches!(
        code,
        RAW | COPY_RECT | ZRLE | DESKTOP_SIZE | LAST_RECT | CURSOR
    )
}

pub(super) struct Greeting {
    header: [u8; 24],
    name: Box<[u8]>,
}

impl Greeting {
    pub(super) fn dimensions(&self) -> (u16, u16) {
        (
            u16::from_be_bytes([self.header[0], self.header[1]]),
            u16::from_be_bytes([self.header[2], self.header[3]]),
        )
    }

    pub(super) async fn read(source: &mut (impl AsyncRead + Unpin)) -> io::Result<Self> {
        let mut header = [0; 24];
        source.read_exact(&mut header).await?;
        let width = u16::from_be_bytes([header[0], header[1]]);
        let height = u16::from_be_bytes([header[2], header[3]]);
        if width == 0 || height == 0 {
            return Err(invalid("empty display source"));
        }
        let name = length(&header[20..]);
        if name > MAX_NAME {
            return Err(invalid("RFB desktop name exceeds display policy"));
        }
        let mut name = vec![0; name].into_boxed_slice();
        source.read_exact(&mut name).await?;
        Ok(Self { header, name })
    }

    pub(super) async fn write(&self, viewer: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        viewer.write_all(&self.header).await?;
        viewer.write_all(&self.name).await
    }
}

pub(super) async fn admit_resize_safe(
    source: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> io::Result<()> {
    source.write_all(&RESIZE_WITH_FENCE).await?;
    // TigerVNC solicits a Fence only after installing the encoding list. This
    // proves DesktopSize is active without asking for or discarding pixels.
    let mut reply = [0; 9 + FENCE_BYTES];
    loop {
        match source.read_u8().await? {
            2 => {} // A bell before admission has no viewer.
            3 => skip_clipboard(source, &mut reply).await?,
            FENCE_MESSAGE => {
                let (flags, count) = read_fence(source, &mut reply[9..]).await?;
                if flags != FENCE_REQUEST {
                    return Err(invalid("unexpected managed display admission fence"));
                }
                reply[0] = FENCE_MESSAGE;
                reply[1..8].fill(0);
                reply[8] = count as u8;
                source.write_all(&reply[..9 + count]).await?;
                break;
            }
            _ => return Err(invalid("expected managed display admission fence")),
        }
    }
    // The fence extension is private to admission, not part of the relay.
    source.write_all(&RESIZE_ONLY).await
}

pub(super) enum Update<'a> {
    Resize(u16, u16),
    Complete,
    Fence(u32, &'a [u8]),
}

pub(super) async fn serve(
    mut source: impl AsyncRead + Unpin,
    mut viewer: impl AsyncWrite + Unpin,
    mut screen: (u16, u16),
    input_fences: bool,
    tight: impl Fn() -> bool,
    mut update: impl FnMut(Update<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let mut buffer = [0; 16 * 1024];
    let mut prefix = TightPrefix::default();
    let mut tag = [0];
    while source.read(&mut tag).await? != 0 {
        match tag[0] {
            0 => {
                let mut header = [0; 4];
                source.read_exact(&mut header[1..]).await?;
                viewer.write_all(&header).await?;
                let rectangles = u16::from_be_bytes([header[2], header[3]]);
                for _ in 0..rectangles {
                    let mut rectangle = [0; 12];
                    source.read_exact(&mut rectangle).await?;
                    let width = u16::from_be_bytes([rectangle[4], rectangle[5]]);
                    let height = u16::from_be_bytes([rectangle[6], rectangle[7]]);
                    let code =
                        i32::from_be_bytes(rectangle[8..].try_into().expect("encoding field"));
                    let mut compressed = [0; 4];
                    let pixels = match code {
                        RAW => usize::from(width)
                            .saturating_mul(usize::from(height))
                            .saturating_mul(PIXEL_BYTES),
                        COPY_RECT => 4,
                        ZRLE => {
                            source.read_exact(&mut compressed).await?;
                            length(&compressed)
                        }
                        TIGHT if tight() => {
                            let x = u16::from_be_bytes([rectangle[0], rectangle[1]]);
                            let y = u16::from_be_bytes([rectangle[2], rectangle[3]]);
                            prefix
                                .read_lossless(&mut source, (x, y), (width, height), screen)
                                .await
                                .map_err(|error| {
                                    io::Error::new(io::ErrorKind::InvalidData, error)
                                })?;
                            prefix.payload_len()
                        }
                        CURSOR => {
                            let width = usize::from(width);
                            (width * PIXEL_BYTES + width.div_ceil(8))
                                .saturating_mul(usize::from(height))
                        }
                        DESKTOP_SIZE | LAST_RECT => 0,
                        _ => return Err(invalid("unexpected display source encoding")),
                    };
                    if pixels > MAX_RECTANGLE_BYTES {
                        return Err(invalid("RFB rectangle exceeds display policy"));
                    }
                    if code == DESKTOP_SIZE {
                        screen = (width, height);
                        update(Update::Resize(width, height))?;
                    }
                    viewer.write_all(&rectangle).await?;
                    if code == ZRLE {
                        viewer.write_all(&compressed).await?;
                    } else if code == TIGHT {
                        viewer.write_all(prefix.wire()).await?;
                    }
                    copy(&mut source, &mut viewer, &mut buffer, pixels).await?;
                    if code == LAST_RECT {
                        break;
                    }
                }
                update(Update::Complete)?;
            }
            2 => viewer.write_all(&tag).await?, // Bell.
            3 => skip_clipboard(&mut source, &mut buffer).await?,
            FENCE_MESSAGE if input_fences => {
                let (flags, count) = read_fence(&mut source, &mut buffer).await?;
                update(Update::Fence(flags, &buffer[..count]))?;
            }
            _ => return Err(invalid("unexpected display source message")),
        }
    }
    Ok(())
}

async fn skip_clipboard(
    source: &mut (impl AsyncRead + Unpin),
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut header = [0; 7];
    source.read_exact(&mut header).await?;
    let bytes = i32::from_be_bytes(header[3..].try_into().expect("clipboard length")).unsigned_abs()
        as usize;
    if bytes > MAX_CLIPBOARD_BYTES {
        return Err(invalid("RFB clipboard exceeds display policy"));
    }
    copy(source, &mut tokio::io::sink(), buffer, bytes).await
}

async fn read_fence(
    source: &mut (impl AsyncRead + Unpin),
    payload: &mut [u8],
) -> io::Result<(u32, usize)> {
    let mut header = [0; 8];
    source.read_exact(&mut header).await?;
    let flags = u32::from_be_bytes(header[3..7].try_into().expect("fence flags"));
    let count = usize::from(header[7]);
    if count > FENCE_BYTES {
        return Err(invalid("RFB fence exceeds display policy"));
    }
    source.read_exact(&mut payload[..count]).await?;
    Ok((flags, count))
}

fn length(bytes: &[u8]) -> usize {
    u32::from_be_bytes(bytes.try_into().expect("length field")) as usize
}

async fn copy(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    buffer: &mut [u8],
    mut count: usize,
) -> io::Result<()> {
    while count != 0 {
        let step = count.min(buffer.len());
        let read = read.read(&mut buffer[..step]).await?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        write.write_all(&buffer[..read]).await?;
        count -= read;
    }
    Ok(())
}
