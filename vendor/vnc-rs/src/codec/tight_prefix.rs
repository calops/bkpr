use crate::{limits, Rect, VncError};
use tokio::io::{AsyncRead, AsyncReadExt};

// Control, filter, palette count, up to 256 RGB entries, then 3 size bytes.
const PREFIX_CAP: usize = 1 + 1 + 1 + 256 * 3 + 3;

pub(super) enum Filter {
    Fill,
    Copy,
    Mono,
    Palette,
    Gradient,
}

/// Bounded wire framing scratch for lossless Tight with 32-bit RGB888 negotiation.
/// The relay can preserve prefixes without decoding pixels or tracking zlib state.
pub struct TightPrefix {
    wire: [u8; PREFIX_CAP],
    end: usize,
    payload_len: usize,
}

impl Default for TightPrefix {
    fn default() -> Self {
        Self {
            wire: [0; PREFIX_CAP],
            end: 0,
            payload_len: 0,
        }
    }
}

impl TightPrefix {
    /// Read a rectangle prefix. Tight must have been negotiated with RGB888.
    /// Rejects out-of-screen rectangles, malformed prefixes and lossy modes.
    pub async fn read_lossless(
        &mut self,
        input: &mut (impl AsyncRead + Unpin),
        origin: (u16, u16),
        size: (u16, u16),
        screen: (u16, u16),
    ) -> Result<(), VncError> {
        let rect = Rect {
            x: origin.0,
            y: origin.1,
            width: size.0,
            height: size.1,
        };
        limits::rectangle(&rect, screen)?;
        self.read(input, &rect).await?;
        Ok(())
    }

    /// Original consumed bytes after a successful read.
    pub fn wire(&self) -> &[u8] {
        &self.wire[..self.end]
    }

    /// Number of payload bytes still to read after a successful prefix read.
    pub fn payload_len(&self) -> usize {
        self.payload_len
    }

    pub(super) async fn read(
        &mut self,
        input: &mut (impl AsyncRead + Unpin),
        rect: &Rect,
    ) -> Result<(Filter, usize, bool), VncError> {
        self.end = 0;
        let control = self.byte(input).await? >> 4;
        let width = usize::from(rect.width);
        let height = usize::from(rect.height);
        let (filter, filtered_len) = match control {
            8 => (Filter::Fill, 3),
            0..=7 => {
                let kind = if control & 4 != 0 {
                    self.byte(input).await?
                } else {
                    0
                };
                match kind {
                    0 => (Filter::Copy, width * height * 3),
                    1 => {
                        let colors = usize::from(self.byte(input).await?) + 1;
                        if colors < 2 {
                            return Err(VncError::InvalidImageData);
                        }
                        let end = self.end + colors * 3;
                        input.read_exact(&mut self.wire[self.end..end]).await?;
                        self.end = end;
                        if colors == 2 {
                            (Filter::Mono, width.div_ceil(8) * height)
                        } else {
                            (Filter::Palette, width * height)
                        }
                    }
                    2 => (Filter::Gradient, width * height * 3),
                    _ => return Err(VncError::InvalidImageData),
                }
            }
            _ => return Err(VncError::InvalidImageData),
        };
        let compressed = filtered_len >= 12;
        self.payload_len = if compressed {
            self.compact_len(input).await?
        } else {
            filtered_len
        };
        if self.payload_len == 0 {
            return Err(VncError::InvalidImageData);
        }
        Ok((filter, filtered_len, compressed))
    }

    pub(super) fn palette_color(&self, index: usize) -> Result<&[u8], VncError> {
        if index > usize::from(self.wire[2]) {
            return Err(VncError::InvalidImageData);
        }
        let start = 3 + index * 3;
        Ok(&self.wire[start..start + 3])
    }

    async fn byte(&mut self, input: &mut (impl AsyncRead + Unpin)) -> Result<u8, VncError> {
        let value = input.read_u8().await?;
        self.wire[self.end] = value;
        self.end += 1;
        Ok(value)
    }

    async fn compact_len(
        &mut self,
        input: &mut (impl AsyncRead + Unpin),
    ) -> Result<usize, VncError> {
        let first = self.byte(input).await?;
        let mut len = usize::from(first & 0x7f);
        if first & 0x80 != 0 {
            let second = self.byte(input).await?;
            len |= usize::from(second & 0x7f) << 7;
            if second & 0x80 != 0 {
                len |= usize::from(self.byte(input).await?) << 14;
            }
        }
        Ok(len)
    }
}
