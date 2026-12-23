//! Stream an animated WebP to the private spool. libwebp compresses each covered rectangle
//! losslessly. Its animation encoder would combine identical frames and buffer the entire file.

use std::io::{self, Write};

use image::RgbaImage;
use image::imageops::crop_imm;
use image::math::Rect;
use image::metadata::LoopCount;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
use webp::{Encoder, WebPConfig};

use super::cover::CoverError;

/// WebP reserves the last two bytes of the 4 GiB RIFF address space.
pub(super) const MAX_BYTES: u64 = (1_u64 << 32) - 2;

const FILE_HEADER: &[u8] = b"RIFF\0\0\0\0WEBP";
const ANIMATION: u8 = 0x02;
const ALPHA: u8 = 0x10;
const REPLACE_PIXELS: u8 = 0x02;

/// Writes a separate frame for every delay, including zero. The pipe cannot seek, so the
/// receiving side completes the file header before hashing the spool.
pub(super) fn write_animation(
    frames: impl Iterator<Item = Result<(RgbaImage, u32), CoverError>>,
    loops: LoopCount,
    has_alpha: bool,
    output: &mut impl Write,
) -> Result<(), CoverError> {
    let mut config = WebPConfig::new().map_err(|()| CoverError::Webp)?;
    config.lossless = 1;
    config.exact = 1;
    let loops = match loops {
        LoopCount::Infinite => 0_u16,
        LoopCount::Finite(count) => count.get().try_into()?,
    };
    let mut previous = None;
    for frame in frames {
        let (image, delay) = frame?;
        let area = if let Some(previous) = &previous {
            changed_area(previous, &image)
        } else {
            output.write_all(FILE_HEADER)?;
            output.write_all(b"VP8X\x0a\0\0\0")?;
            let flags = if has_alpha {
                ANIMATION | ALPHA
            } else {
                ANIMATION
            };
            output.write_all(&[flags, 0, 0, 0])?;
            output.write_all(&(image.width() - 1).to_le_bytes()[..3])?;
            output.write_all(&(image.height() - 1).to_le_bytes()[..3])?;
            output.write_all(b"ANIM\x06\0\0\0\0\0\0\0")?;
            output.write_all(&loops.to_le_bytes())?;
            Rect {
                x: 0,
                y: 0,
                width: image.width(),
                height: image.height(),
            }
        };
        let cropped;
        let pixels = if (area.width, area.height) == image.dimensions() {
            &image
        } else {
            cropped = crop_imm(&image, area.x, area.y, area.width, area.height).to_image();
            &cropped
        };
        let encoded = Encoder::from_rgba(pixels, area.width, area.height)
            .encode_advanced(&config)
            .map_err(CoverError::AnimationFrame)?;
        // A lossless still from libwebp contains a single padded VP8L chunk after the header.
        let chunk = encoded
            .get(FILE_HEADER.len()..)
            .filter(|chunk| chunk.starts_with(b"VP8L"))
            .ok_or(CoverError::Webp)?;
        let length = u32::try_from(16 + chunk.len()).map_err(|_| CoverError::Webp)?;
        output.write_all(b"ANMF")?;
        output.write_all(&length.to_le_bytes())?;
        output.write_all(&(area.x / 2).to_le_bytes()[..3])?;
        output.write_all(&(area.y / 2).to_le_bytes()[..3])?;
        output.write_all(&(area.width - 1).to_le_bytes()[..3])?;
        output.write_all(&(area.height - 1).to_le_bytes()[..3])?;
        output.write_all(&delay.to_le_bytes()[..3])?;
        output.write_all(&[REPLACE_PIXELS])?;
        output.write_all(chunk)?;
        previous = Some(image);
    }
    if previous.is_none() {
        return Err(CoverError::Format);
    }
    Ok(())
}

/// Fills the RIFF length in both copies of the header once the last frame is on disk.
pub(super) async fn finish_animation(
    file: &mut tokio::fs::File,
    prefix: &mut [u8],
    size: u64,
) -> io::Result<()> {
    if !prefix.starts_with(FILE_HEADER) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let length = u32::try_from(size - 8).map_err(|_| io::ErrorKind::InvalidData)?;
    prefix[4..8].copy_from_slice(&length.to_le_bytes());
    file.seek(io::SeekFrom::Start(4)).await?;
    file.write_all(&prefix[4..8]).await?;
    file.flush().await
}

fn changed_area(previous: &RgbaImage, image: &RgbaImage) -> Rect {
    let (mut left, mut top) = image.dimensions();
    let (mut right, mut bottom) = (0, 0);
    for (before, (x, y, after)) in previous.pixels().zip(image.enumerate_pixels()) {
        if before != after {
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + 1);
            bottom = bottom.max(y + 1);
        }
    }
    // An unchanged frame still owns its delay. Repeating one pixel keeps that frame.
    if bottom == 0 {
        return Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
    }
    // WebP stores offsets in pairs of pixels. Include the preceding row or column if needed.
    let x = left & !1;
    let y = top & !1;
    Rect {
        x,
        y,
        width: right - x,
        height: bottom - y,
    }
}
