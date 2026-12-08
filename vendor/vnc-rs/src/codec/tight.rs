use std::{future::Future, io::Read};

use tokio::io::{AsyncRead, AsyncReadExt};

use super::{
    initialized_vec,
    tight_prefix::{Filter, TightPrefix},
    zlib::ZlibReader,
};
use crate::{PixelFormat, Rect, VncError, VncEvent};

#[derive(Default)]
pub struct Decoder {
    zlibs: [Option<flate2::Decompress>; 4],
    prefix: TightPrefix,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            zlibs: std::array::from_fn(|_| Some(flate2::Decompress::new(true))),
            prefix: TightPrefix::default(),
        }
    }

    pub async fn decode<S, F, Fut>(
        &mut self,
        format: &PixelFormat,
        rect: &Rect,
        input: &mut S,
        output_func: &F,
    ) -> Result<(), VncError>
    where
        S: AsyncRead + Unpin,
        F: Fn(VncEvent) -> Fut,
        Fut: Future<Output = Result<(), VncError>>,
    {
        crate::limits::dimensions(rect.width, rect.height)?;
        let layout = Layout::from_format(format)?;
        let (filter, filtered_len, compressed) = self.prefix.read(input, rect).await?;
        let control = self.prefix.wire()[0];
        for (i, zlib) in self.zlibs.iter_mut().enumerate() {
            if control & (1 << i) != 0 {
                zlib.as_mut().ok_or(VncError::InvalidImageData)?.reset(true);
            }
        }

        let width = usize::from(rect.width);
        let height = usize::from(rect.height);
        let count = width * height;
        if matches!(filter, Filter::Fill) {
            let mut rgb = [0; 3];
            input.read_exact(&mut rgb).await?;
            return output_func(VncEvent::RawImage(*rect, layout.pixel(&rgb).repeat(count))).await;
        }

        let output_len = count * 4;
        let mut pixels;
        // Stage filtered bytes at the end of the output. Forward expansion
        // never overtakes unread input: every pixel consumes at most 3 bytes
        // and writes 4. Read the current pixel's input before overwriting it.
        let data = output_len - filtered_len;
        if compressed {
            let mut wire = initialized_vec(self.prefix.payload_len());
            input.read_exact(&mut wire).await?;
            pixels = initialized_vec(output_len);
            let stream = &mut self.zlibs[usize::from((control >> 4) & 3)];
            let mut inflater =
                ZlibReader::new(stream.take().ok_or(VncError::InvalidImageData)?, &wire);
            inflater.read_exact(&mut pixels[data..])?;
            if inflater.read(&mut [0])? != 0 {
                return Err(VncError::InvalidImageData);
            }
            *stream = Some(inflater.into_inner()?);
        } else {
            pixels = initialized_vec(output_len);
            input.read_exact(&mut pixels[data..]).await?;
        }

        match filter {
            Filter::Copy => {
                for i in 0..count {
                    let start = data + i * 3;
                    let pixel = layout.pixel(&pixels[start..start + 3]);
                    pixels[i * 4..i * 4 + 4].copy_from_slice(&pixel);
                }
            }
            Filter::Mono => {
                let stride = width.div_ceil(8);
                let palette = [
                    layout.pixel(self.prefix.palette_color(0)?),
                    layout.pixel(self.prefix.palette_color(1)?),
                ];
                for y in 0..height {
                    for x in 0..width {
                        let byte = pixels[data + y * stride + x / 8];
                        let index = usize::from((byte >> (7 - x % 8)) & 1);
                        let out = (y * width + x) * 4;
                        pixels[out..out + 4].copy_from_slice(&palette[index]);
                    }
                }
            }
            Filter::Palette => {
                for i in 0..count {
                    let color = self.prefix.palette_color(usize::from(pixels[data + i]))?;
                    let pixel = layout.pixel(color);
                    pixels[i * 4..i * 4 + 4].copy_from_slice(&pixel);
                }
            }
            Filter::Gradient => restore_gradient(&mut pixels, data, width, height, layout),
            Filter::Fill => unreachable!(),
        }
        output_func(VncEvent::RawImage(*rect, pixels)).await
    }
}

#[derive(Clone, Copy)]
struct Layout {
    rgb: [usize; 3],
}

impl Layout {
    fn from_format(format: &PixelFormat) -> Result<Self, VncError> {
        format.validate()?;
        if format.bits_per_pixel != 32
            || format.depth != 24
            || format.true_color_flag == 0
            || [format.red_max, format.green_max, format.blue_max] != [255; 3]
        {
            return Err(VncError::WrongPixelFormat);
        }
        let mut rgb = [format.red_shift, format.green_shift, format.blue_shift];
        for shift in &mut rgb {
            if *shift % 8 != 0 {
                return Err(VncError::WrongPixelFormat);
            }
            *shift /= 8;
            if format.big_endian_flag != 0 {
                *shift = 3 - *shift;
            }
        }
        Ok(Self {
            rgb: rgb.map(usize::from),
        })
    }

    fn pixel(self, rgb: &[u8]) -> [u8; 4] {
        let [red, green, blue] = self.rgb;
        let mut pixel = [255; 4];
        pixel[red] = rgb[0];
        pixel[green] = rgb[1];
        pixel[blue] = rgb[2];
        pixel
    }
}

fn restore_gradient(pixels: &mut [u8], data: usize, width: usize, height: usize, layout: Layout) {
    let stride = width * 4;
    for y in 0..height {
        for x in 0..width {
            let i = y * width + x;
            let out = i * 4;
            let source = data + i * 3;
            let mut pixel = [255; 4];
            for (i, channel) in layout.rgb.into_iter().enumerate() {
                let at = out + channel;
                let left = if x == 0 { 0 } else { i16::from(pixels[at - 4]) };
                let up = if y == 0 {
                    0
                } else {
                    i16::from(pixels[at - stride])
                };
                let diagonal = if x == 0 || y == 0 {
                    0
                } else {
                    i16::from(pixels[at - stride - 4])
                };
                let prediction = (left + up - diagonal).clamp(0, 255) as u8;
                pixel[channel] = prediction.wrapping_add(pixels[source + i]);
            }
            pixels[out..out + 4].copy_from_slice(&pixel);
        }
    }
}
