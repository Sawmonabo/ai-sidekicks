//! Re-encode only the displayed pixels. No metadata, thumbnail or original frame is copied.

use std::io::{self, Cursor, Read, Write};

use image::codecs::gif::{GifDecoder, GifEncoder, Repeat};
use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::{WebPDecoder, WebPEncoder};
use image::metadata::{LoopCount, Orientation};
use image::{AnimationDecoder, DynamicImage, Frame, GenericImage, ImageDecoder, Rgba};
use sidekicks_contracts::session::draft::SessionAttachmentCoverBox;
use webp::{AnimEncoder, AnimFrame, WebPConfig};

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
    #[error("the WebP animation could not be written")]
    Webp,
    #[error("WebP encoding failed: {0:?}")]
    AnimationFrame(webp::AnimEncodeError),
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
                let control = png::Decoder::new(source)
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
            let decoder = GifDecoder::new(source)?;
            let mut encoder = GifEncoder::new(output);
            match decoder.loop_count() {
                LoopCount::Infinite => encoder.set_repeat(Repeat::Infinite)?,
                LoopCount::Finite(count) => {
                    encoder.set_repeat(Repeat::Finite(count.get().try_into()?))?
                }
            }
            for frame in decoder.into_frames() {
                let frame = frame?;
                let delay = frame.delay();
                let image = covered(
                    frame.into_buffer().into(),
                    Orientation::NoTransforms,
                    &boxes,
                )?;
                encoder.encode_frame(Frame::from_parts(image.into_rgba8(), 0, 0, delay))?;
            }
        }
        Some(PictureFormat::Webp) => {
            let mut decoder = WebPDecoder::new(source)?;
            let orientation = decoder.orientation()?;
            if decoder.has_animation() {
                write_webp(decoder, orientation, &boxes, output)?;
            } else {
                covered(DynamicImage::from_decoder(decoder)?, orientation, &boxes)?
                    .write_with_encoder(WebPEncoder::new_lossless(output))?;
            }
        }
        None => return Err(CoverError::Format),
    }
    Ok(())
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

fn write_webp(
    decoder: WebPDecoder<Cursor<&[u8]>>,
    orientation: Orientation,
    boxes: &[SessionAttachmentCoverBox],
    output: &mut impl Write,
) -> Result<(), CoverError> {
    let mut config = WebPConfig::new().map_err(|()| CoverError::Webp)?;
    config.lossless = 1;
    config.exact = 1;
    let loops = decoder.loop_count();
    let mut frames = Vec::new();
    let mut duration: i32 = 0;
    for frame in decoder.into_frames() {
        let frame = frame?;
        let (delay, _) = frame.delay().numer_denom_ms();
        let image = covered(frame.into_buffer().into(), orientation, boxes)?;
        frames.push((duration, image.into_rgba8()));
        duration = duration.wrapping_add(i32::try_from(delay)?);
    }
    let (_, first) = frames.first().ok_or(CoverError::Format)?;
    let mut encoder = AnimEncoder::new(first.width(), first.height(), &config);
    if let LoopCount::Finite(count) = loops {
        encoder.set_loop_count(count.get().try_into()?);
    }
    // The wrapper submits its end marker at zero. libwebp computes wrapping differences,
    // so count from minus the duration to preserve the last frame's own delay too.
    for (start, image) in &frames {
        encoder.add_frame(AnimFrame::from_rgba(
            image,
            image.width(),
            image.height(),
            start.wrapping_sub(duration),
        ));
    }
    let encoded = encoder.try_encode().map_err(CoverError::AnimationFrame)?;
    output.write_all(&encoded)?;
    Ok(())
}
