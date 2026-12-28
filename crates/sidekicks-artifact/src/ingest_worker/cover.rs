//! Re-encode only the displayed pixels. No metadata, thumbnail or original frame is copied.

use std::io::{self, Cursor, Read, Write};

use image::codecs::gif::GifDecoder;
use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::{WebPDecoder, WebPEncoder};
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, GenericImage, ImageDecoder, Rgba, RgbaImage};
use sidekicks_contracts::session::draft::SessionAttachmentCoverBox;

use super::webp::write_animation;
use crate::detection::detect_media_type;
use crate::picture_size::PictureFormat;

const BLACK: Rgba<u8> = Rgba([0, 0, 0, 255]);
// The source has already been compressed once. Avoid a second reduction in quality.
const JPEG_QUALITY: u8 = 100;

#[derive(Debug, thiserror::Error)]
pub(super) enum CoverError {
    #[error("the picture format cannot be covered")]
    Format,
    #[error("the selection is outside the picture")]
    Selection,
    #[error("the picture could not be read or written")]
    Picture(#[from] image::ImageError),
    #[error("the animation header could not be read")]
    Header(#[from] png::DecodingError),
    #[error("the animation could not be written")]
    Animation(#[from] png::EncodingError),
    #[error("the GIF header could not be read")]
    GifHeader(#[from] gif::DecodingError),
    #[error("the GIF could not be written")]
    Gif(#[from] gif::EncodingError),
    #[error("the WebP animation could not be written")]
    Webp,
    #[error("the WebP animation could not be written")]
    WebpLength(#[source] std::num::TryFromIntError),
    #[error("the animation timing is invalid")]
    Timing(#[from] std::num::TryFromIntError),
    #[error("the selection could not be read")]
    Boxes(#[from] serde_json::Error),
    #[error("the picture could not be written")]
    Output(#[from] io::Error),
}

/// Accepts only formats for which every frame can be rewritten. A failed decode emits no result.
pub(super) fn rewrite(
    bytes: &[u8],
    input: impl Read,
    output: &mut impl Write,
) -> Result<(), CoverError> {
    let boxes: Vec<SessionAttachmentCoverBox> = serde_json::from_reader(input)?;
    if boxes.is_empty() {
        return Err(CoverError::Selection);
    }
    let source = Cursor::new(bytes);
    match detect_media_type(bytes).and_then(PictureFormat::from_file_format) {
        Some(PictureFormat::Jpeg) => {
            let mut decoder = JpegDecoder::new(source)?;
            let orientation = decoder.orientation()?;
            let picture = covered(DynamicImage::from_decoder(decoder)?, orientation, &boxes)?;
            JpegEncoder::new_with_quality(output, JPEG_QUALITY)
                .encode_image(&picture.into_rgb8())?;
        }
        Some(PictureFormat::Png) => {
            let mut decoder = PngDecoder::new(source)?;
            let orientation = decoder.orientation()?;
            if decoder.is_apng()? {
                let control = png::Decoder::new(Cursor::new(bytes))
                    .read_info()?
                    .info()
                    .animation_control
                    .ok_or(CoverError::Format)?;
                let mut frames = decoder.apng()?.into_frames();
                let first = frames.next().ok_or(CoverError::Format)??;
                let delay = first.delay();
                let picture = covered(first.into_buffer().into(), orientation, &boxes)?;
                let mut encoder = png::Encoder::new(output, picture.width(), picture.height());
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.set_animated(control.num_frames, control.num_plays)?;
                encoder.validate_sequence(true);
                let mut writer = encoder.write_header()?;
                write_png_frame(&mut writer, &picture, delay)?;
                drop(picture);
                for frame in frames {
                    let frame = frame?;
                    let delay = frame.delay();
                    let image = covered(frame.into_buffer().into(), orientation, &boxes)?;
                    write_png_frame(&mut writer, &image, delay)?;
                }
                writer.finish()?;
            } else {
                covered(DynamicImage::from_decoder(decoder)?, orientation, &boxes)?
                    .write_with_encoder(PngEncoder::new(output))?;
            }
        }
        Some(PictureFormat::Gif) => {
            // The image wrapper treats an absent repeat extension as an infinite loop.
            let repeat = gif::DecodeOptions::new()
                .read_info(source.clone())?
                .repeat();
            let decoder = GifDecoder::new(source)?;
            let (width, height) = decoder.dimensions();
            let mut encoder =
                gif::Encoder::new(output, width.try_into()?, height.try_into()?, &[])?;
            encoder.set_repeat(repeat)?;
            let mut wrote_frame = false;
            for frame in decoder.into_frames() {
                let frame = frame?;
                let (delay, _) = frame.delay().numer_denom_ms();
                let image = covered(
                    frame.into_buffer().into(),
                    Orientation::NoTransforms,
                    &boxes,
                )?;
                let mut frame = gif_frame(image.into_rgba8())?;
                frame.delay = (delay / 10).try_into()?;
                encoder.write_frame(&frame)?;
                wrote_frame = true;
            }
            if !wrote_frame {
                return Err(CoverError::Format);
            }
            encoder.into_inner()?;
        }
        Some(PictureFormat::Webp) => {
            let mut decoder = WebPDecoder::new(source)?;
            let orientation = decoder.orientation()?;
            if decoder.has_animation() {
                let loops = decoder.loop_count();
                let has_alpha = decoder.color_type().has_alpha();
                let frames = decoder.into_frames().map(|frame| {
                    let frame = frame?;
                    // WebP durations are whole milliseconds.
                    let (delay, _) = frame.delay().numer_denom_ms();
                    let image = covered(frame.into_buffer().into(), orientation, &boxes)?;
                    Ok((image.into_rgba8(), delay))
                });
                write_animation(frames, loops, has_alpha, output)?;
            } else {
                covered(DynamicImage::from_decoder(decoder)?, orientation, &boxes)?
                    .write_with_encoder(WebPEncoder::new_lossless(output))?;
            }
        }
        None => return Err(CoverError::Format),
    }
    Ok(())
}

// A composited GIF frame can have more colors than its palette holds. Keep the cover
// opaque black even when the encoder approximates colors or picks a transparent index.
fn gif_frame(mut image: RgbaImage) -> Result<gif::Frame<'static>, CoverError> {
    let mut frame = gif::Frame::from_rgba(
        image.width().try_into()?,
        image.height().try_into()?,
        &mut image,
    );
    frame.dispose = gif::DisposalMethod::Background;
    let palette = frame.palette.as_mut().ok_or(CoverError::Format)?;
    let (black, color) = (0_u8..=u8::MAX)
        .zip(palette.as_chunks_mut::<3>().0)
        .filter(|(index, _)| Some(*index) != frame.transparent)
        .min_by_key(|(_, color)| color.iter().copied().map(u16::from).sum::<u16>())
        .ok_or(CoverError::Format)?;
    color.fill(0);
    for (pixel, index) in image.pixels().zip(frame.buffer.to_mut()) {
        if *pixel == BLACK {
            *index = black;
        }
    }
    Ok(frame)
}

fn write_png_frame(
    writer: &mut png::Writer<impl Write>,
    image: &DynamicImage,
    delay: image::Delay,
) -> Result<(), CoverError> {
    // APNG stores seconds. Reduce the decoder's rational milliseconds back to that unit.
    let (numerator, denominator) = delay.numer_denom_ms();
    let seconds = image::Delay::from_numer_denom_ms(numerator, denominator * 1000);
    let (num, den) = seconds.numer_denom_ms();
    writer.set_frame_delay(num.try_into()?, den.try_into()?)?;
    writer.write_image_data(image.as_bytes())?;
    Ok(())
}

fn covered(
    mut image: DynamicImage,
    orientation: Orientation,
    boxes: &[SessionAttachmentCoverBox],
) -> Result<DynamicImage, CoverError> {
    image.apply_orientation(orientation);
    for area in boxes {
        let right = area.x.get() + area.width.get();
        let bottom = area.y.get() + area.height.get();
        if right > u64::from(image.width()) || bottom > u64::from(image.height()) {
            return Err(CoverError::Selection);
        }
        let left = u32::try_from(area.x.get()).expect("within the image width");
        for y in u32::try_from(area.y.get()).expect("within the image height")
            ..u32::try_from(bottom).expect("within the image height")
        {
            for x in left..u32::try_from(right).expect("within the image width") {
                image.put_pixel(x, y, BLACK);
            }
        }
    }
    Ok(image)
}
