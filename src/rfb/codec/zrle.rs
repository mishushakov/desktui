use crate::rfb::{PixelFormat, Rect, VncError, VncEvent};
use std::future::Future;
use tokio::io::{AsyncRead, AsyncReadExt};
use tracing::error;

use super::initialized_vec;

/// The rectangle's tile data, inflated, and how far into it the tiles have read.
///
/// The whole rectangle is inflated in one pass before any tile is looked at. Pulling
/// it through zlib a pixel at a time instead -- three bytes a call, which is what a
/// `Read` impl over the decompressor amounts to here -- costs a trip into the inflater
/// per pixel, and on a full-screen photographic update from a Retina display that was
/// seven million of them: 115ms of a 120ms decode.
struct Bytes<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bytes<'a> {
    #[inline]
    fn read_u8(&mut self) -> Result<u8, VncError> {
        let byte = *self.data.get(self.pos).ok_or(VncError::InvalidImageData)?;
        self.pos += 1;
        Ok(byte)
    }

    #[inline]
    fn take(&mut self, n: usize) -> Result<&'a [u8], VncError> {
        let end = self.pos.checked_add(n).ok_or(VncError::InvalidImageData)?;
        let out = self
            .data
            .get(self.pos..end)
            .ok_or(VncError::InvalidImageData)?;
        self.pos = end;
        Ok(out)
    }

    fn is_empty(&self) -> bool {
        self.pos == self.data.len()
    }
}

/// How a compressed pixel on the wire becomes a pixel in the negotiated format.
#[derive(Clone, Copy)]
struct Cpixel {
    /// Bytes on the wire.
    compressed: usize,
    /// Bytes in the negotiated format.
    bpp: usize,
    /// Whether the wire bytes land one byte in, leaving the first as alpha.
    pad: bool,
}

impl Cpixel {
    /// One pixel, padded out with opaque alpha to the negotiated size.
    #[inline]
    fn read(self, reader: &mut Bytes) -> Result<[u8; 4], VncError> {
        let mut buf = [255; 4];
        let wire = reader.take(self.compressed)?;
        buf[self.pad as usize..self.pad as usize + self.compressed].copy_from_slice(wire);
        Ok(buf)
    }

    #[inline]
    fn push(self, reader: &mut Bytes, pixels: &mut Vec<u8>) -> Result<(), VncError> {
        let buf = self.read(reader)?;
        pixels.extend_from_slice(&buf[..self.bpp]);
        Ok(())
    }
}

fn read_run_length(reader: &mut Bytes, remaining: usize) -> Result<usize, VncError> {
    let mut run_length_part;
    let mut run_length = 1;
    loop {
        run_length_part = reader.read_u8()?;
        run_length += run_length_part as usize;
        if run_length > remaining {
            return Err(VncError::InvalidImageData);
        }
        if 255 != run_length_part {
            break;
        }
    }
    Ok(run_length)
}

fn palette_entry(palette: &[u8], bpp: usize, index: u8) -> Result<&[u8], VncError> {
    let start = index as usize * bpp;
    palette
        .get(start..start + bpp)
        .ok_or(VncError::InvalidImageData)
}

/// Push `count` copies of `pixel`.
#[inline]
fn repeat(pixels: &mut Vec<u8>, pixel: &[u8], count: usize) {
    for _ in 0..count {
        pixels.extend_from_slice(pixel);
    }
}

/// Inflate everything `input` holds, continuing the session's stream.
///
/// `cap` bounds the output: a few bytes of deflate can stand for a great many, and the
/// tiles of a rectangle this size can never need more.
fn inflate(
    decompressor: &mut flate2::Decompress,
    input: &[u8],
    cap: usize,
) -> Result<Vec<u8>, VncError> {
    let mut out = Vec::with_capacity((input.len() * 3).max(4096).min(cap));
    let mut consumed = 0;
    loop {
        if out.len() == out.capacity() {
            if out.len() >= cap {
                return Err(VncError::InvalidImageData);
            }
            let more = out.capacity().min(cap - out.len()).max(4096);
            out.reserve(more);
        }
        let in_before = decompressor.total_in();
        let out_before = out.len();
        let status = decompressor
            .decompress_vec(&input[consumed..], &mut out, flate2::FlushDecompress::Sync)
            .map_err(|err| VncError::General(format!("zlib: {err}")))?;
        consumed += (decompressor.total_in() - in_before) as usize;
        if status == flate2::Status::StreamEnd {
            return Err(VncError::General("zlib stream end".into()));
        }
        // Done once the input is used up and the last call had room to spare: the
        // inflater stops short of filling the buffer only when it has nothing left.
        if consumed == input.len() && out.len() < out.capacity() {
            return Ok(out);
        }
        // Room to write, input to read, and neither moved: the inflater is stuck, and
        // asking again would only spin.
        if decompressor.total_in() == in_before && out.len() == out_before {
            return Err(VncError::InvalidImageData);
        }
    }
}

pub struct Decoder {
    decompressor: Option<flate2::Decompress>,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            decompressor: Some(flate2::Decompress::new(true)),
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
        crate::rfb::limits::dimensions(rect.width, rect.height)?;
        format.validate()?;
        let data_len = input.read_u32().await? as usize;
        if data_len > crate::rfb::limits::MAX_COMPRESSED {
            return Err(VncError::InvalidImageData);
        }
        let mut zlib_data = initialized_vec(data_len);
        input.read_exact(&mut zlib_data).await?;

        let bpp = format.bits_per_pixel as usize / 8;
        let pixel_mask = if format.true_color_flag != 0 {
            ((format.red_max as u32) << format.red_shift)
                | ((format.green_max as u32) << format.green_shift)
                | ((format.blue_max as u32) << format.blue_shift)
        } else {
            0
        };

        let (compressed_bpp, alpha_at_first) =
            if format.bits_per_pixel == 32 && format.true_color_flag > 0 && format.depth <= 24 {
                if pixel_mask & 0x000000ff == 0 {
                    // rgb at the most significant bits
                    // if format.big_endian_flag is set
                    // then decompressed data is excepted to be [rgb.0, rgb.1, rgb.2, alpha]
                    // otherwise the decompressed data should be [alpha, rgb.0, rgb.1, rgb.2]
                    (3, format.big_endian_flag == 0)
                } else if pixel_mask & 0xff000000 == 0 {
                    // rgb at the least significant bits
                    // if format.big_endian_flag is set
                    // then decompressed data should be [alpha, rgb.0, rgb.1, rgb.2]
                    // otherwise the decompressed data should be [rgb.0, rgb.1, rgb.2, alpha]
                    (3, format.big_endian_flag > 0)
                } else {
                    (4, false)
                }
            } else {
                (bpp, false)
            };
        let cpixel = Cpixel {
            compressed: compressed_bpp,
            bpp,
            pad: alpha_at_first,
        };

        // The most a rectangle's tiles can take: every pixel raw or a run of one (a
        // pixel, or a palette index, and a run byte), plus a full palette and a control
        // byte per tile.
        let pixels = rect.width as usize * rect.height as usize;
        let tiles = (rect.width as usize).div_ceil(64) * (rect.height as usize).div_ceil(64);
        let cap = pixels * (compressed_bpp + 2) + tiles * (1 + 127 * compressed_bpp) + 1024;

        // Inflate before touching a tile, and put the stream back whatever the tiles
        // then make of it: the inflater has consumed this rectangle's input either way,
        // so it is exactly where the next rectangle needs it. A tile that fails -- a
        // palette index off the end, a subencoding that does not exist, each a single
        // byte the server chooses -- must not take the decompressor with it, or every
        // later rectangle in the session fails too.
        let mut decompressor = self.decompressor.take().ok_or(VncError::InvalidImageData)?;
        let inflated = inflate(&mut decompressor, &zlib_data, cap);
        match &inflated {
            Ok(_) => self.decompressor = Some(decompressor),
            Err(_) => self.decompressor = Some(flate2::Decompress::new(true)),
        }
        let data = inflated?;

        let mut reader = Bytes {
            data: &data,
            pos: 0,
        };
        Self::decode_tiles(rect, &mut reader, output_func, cpixel).await?;
        if !reader.is_empty() {
            return Err(VncError::General("leftover zlib byte data".into()));
        }
        Ok(())
    }

    async fn decode_tiles<F, Fut>(
        rect: &Rect,
        reader: &mut Bytes<'_>,
        output_func: &F,
        cpixel: Cpixel,
    ) -> Result<(), VncError>
    where
        F: Fn(VncEvent) -> Fut,
        Fut: Future<Output = Result<(), VncError>>,
    {
        let bpp = cpixel.bpp;
        let mut palette = Vec::with_capacity(128 * bpp);

        let mut y = 0;
        while y < rect.height {
            let height = (rect.height - y).min(64);
            let mut x = 0;
            while x < rect.width {
                let width = (rect.width - x).min(64);
                let pixel_count = height as usize * width as usize;

                let control = reader.read_u8()?;
                let is_rle = control & 0x80 > 0;
                let palette_size = control & 0x7f;
                palette.clear();

                for _ in 0..palette_size {
                    cpixel.push(reader, &mut palette)?;
                }

                let mut pixels = Vec::with_capacity(pixel_count * bpp);
                match (is_rle, palette_size) {
                    (false, 0) => {
                        // True Color pixels
                        let wire = reader.take(pixel_count * cpixel.compressed)?;
                        if cpixel.compressed == 3 && bpp == 4 {
                            // The common case, unrolled: three bytes in, four out.
                            pixels.resize(pixel_count * 4, 255);
                            let at = cpixel.pad as usize;
                            let (out, _) = pixels.as_chunks_mut::<4>();
                            let (wire, _) = wire.as_chunks::<3>();
                            for (out, px) in out.iter_mut().zip(wire) {
                                out[at..at + 3].copy_from_slice(px);
                            }
                        } else {
                            let mut wire = Bytes { data: wire, pos: 0 };
                            for _ in 0..pixel_count {
                                cpixel.push(&mut wire, &mut pixels)?;
                            }
                        }
                    }
                    (false, 1) => {
                        // Color fill
                        repeat(&mut pixels, palette_entry(&palette, bpp, 0)?, pixel_count);
                    }
                    (false, 2..=16) => {
                        // Indexed pixels
                        let bits_per_index = match palette_size {
                            2 => 1,
                            3..=4 => 2,
                            5..=16 => 4,
                            _ => unreachable!(),
                        };
                        let mask = (1 << bits_per_index) - 1;
                        // Every row starts on a byte boundary.
                        let row_bytes = (width as usize * bits_per_index).div_ceil(8);
                        for _ in 0..height {
                            let row = reader.take(row_bytes)?;
                            for i in 0..width as usize {
                                let bit = i * bits_per_index;
                                let shift = 8 - bits_per_index - (bit % 8);
                                let idx = (row[bit / 8] >> shift) & mask;
                                pixels.extend_from_slice(palette_entry(&palette, bpp, idx)?);
                            }
                        }
                    }
                    (true, 0) => {
                        // True Color RLE
                        let mut count = 0;
                        while count < pixel_count {
                            let pixel = cpixel.read(reader)?;
                            let run_length = read_run_length(reader, pixel_count - count)?;
                            repeat(&mut pixels, &pixel[..bpp], run_length);
                            count += run_length;
                        }
                    }
                    (true, 2..=127) => {
                        // Indexed RLE
                        let mut count = 0;
                        while count < pixel_count {
                            let control = reader.read_u8()?;
                            let longer_than_one = control & 0x80 > 0;
                            let index = control & 0x7f;
                            let run_length = if longer_than_one {
                                read_run_length(reader, pixel_count - count)?
                            } else {
                                1
                            };
                            repeat(
                                &mut pixels,
                                palette_entry(&palette, bpp, index)?,
                                run_length,
                            );
                            count += run_length;
                        }
                    }
                    (x, y) => {
                        error!("ZRLE subencoding error {:?}", (x, y));
                        return Err(VncError::InvalidImageData);
                    }
                }
                output_func(VncEvent::RawImage(
                    Rect {
                        x: rect.x + x,
                        y: rect.y + y,
                        width,
                        height,
                    },
                    pixels,
                ))
                .await?;
                x += width;
            }
            y += height;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests;
