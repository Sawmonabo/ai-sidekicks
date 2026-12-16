//! Measures or draws page one in the worker, loading `PDFium` beside the program.

use std::io::{self, Write};

use image::codecs::png::PngEncoder;
use pdfium_render::prelude::{PdfRenderConfig, Pdfium, PdfiumError};

/// Why the worker could not return a first page.
#[derive(Debug, thiserror::Error)]
pub(super) enum FirstPageError {
    /// The running executable has no readable absolute directory.
    #[error("the program's folder could not be read: {0}")]
    ProgramFolder(#[source] io::Error),
    /// The PDF library could not load, open or render the document.
    #[error("PDFium failed: {0}")]
    Pdfium(#[from] PdfiumError),
    /// The document has no first page.
    #[error("the PDF holds no page")]
    NoPage,
    /// A dimension would not fit a positive pixel count.
    #[error("the page cannot be drawn at twice its point size")]
    InvalidSize,
    /// The output stream failed.
    #[error("the page measurement could not be written: {0}")]
    Output(#[from] io::Error),
    /// The encoder could not write the picture.
    #[error("the drawn page could not be written as a PNG: {0}")]
    Png(#[from] image::ImageError),
}

/// Writes the page count with either dimensions in points or a PNG. A failed step exits the child.
pub(super) fn render_first_page(
    bytes: &[u8],
    draw: bool,
    output: &mut impl Write,
) -> Result<(), FirstPageError> {
    let pdfium = bind_pdfium()?;
    let document = pdfium.load_pdf_from_byte_slice(bytes, None)?;
    let page_count = document.pages().len();
    if page_count <= 0 {
        return Err(FirstPageError::NoPage);
    }
    let page = document.pages().first()?;
    let width = page.width().value;
    let height = page.height().value;
    if !draw {
        writeln!(output, "{page_count} {width} {height}")?;
        return Ok(());
    }
    // PDFium reports the displayed width and height, including the page's own rotation.
    let config = PdfRenderConfig::new().set_fixed_size(pixel_length(width)?, pixel_length(height)?);
    let picture = page.render_with_config(&config)?.as_image()?;
    writeln!(output, "{page_count}")?;
    picture.write_with_encoder(PngEncoder::new(output))?;
    Ok(())
}

fn bind_pdfium() -> Result<Pdfium, FirstPageError> {
    let program = std::env::current_exe().map_err(FirstPageError::ProgramFolder)?;
    let folder = program
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            FirstPageError::ProgramFolder(io::Error::other("missing absolute program folder"))
        })?;
    let library = Pdfium::pdfium_platform_library_name_at_path(folder);
    Ok(Pdfium::new(Pdfium::bind_to_library(library)?))
}

/// Converts points at twice their size, rejecting a dimension the renderer cannot represent.
#[expect(
    clippy::cast_possible_truncation,
    reason = "rounded and checked against the pixel type"
)]
pub(super) fn pixel_length(points: f32) -> Result<i32, FirstPageError> {
    let pixels = (points * 2.0).round();
    if !(1.0..=f64::from(i32::MAX)).contains(&f64::from(pixels)) {
        return Err(FirstPageError::InvalidSize);
    }
    Ok(pixels as i32)
}
