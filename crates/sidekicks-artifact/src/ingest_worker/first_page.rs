//! A PDF's first page read and drawn with `PDFium`, bound from the folder of the running program.

use std::io::{self, Cursor};
use std::path::PathBuf;

use image::ImageFormat;
use pdfium_render::prelude::{PdfRenderConfig, Pdfium, PdfiumError};

use crate::ingest_worker::drawn_pixels;

/// A PDF's page count and page 1's size in points, the answer of the measure step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FirstPageMeasure {
    /// How many pages the PDF holds.
    pub page_count: u32,
    /// Page 1's width in points.
    pub width_points: f32,
    /// Page 1's height in points.
    pub height_points: f32,
}

/// A PDF's page count and page 1 drawn as a PNG at twice its point size, the answer of the draw
/// step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawnFirstPage {
    /// How many pages the PDF holds.
    pub page_count: u32,
    /// Page 1's picture as PNG bytes.
    pub png_bytes: Vec<u8>,
}

/// Why a PDF's first page could not be read or drawn.
#[derive(Debug, thiserror::Error)]
pub enum FirstPageError {
    /// The folder of the running program could not be read, so `PDFium` could not be found.
    #[error("the program's folder could not be read: {0}")]
    ProgramFolder(#[source] io::Error),
    /// `PDFium` could not be loaded, or it refused the file or the drawing.
    #[error("PDFium failed: {0}")]
    Pdfium(#[from] PdfiumError),
    /// The PDF holds no page.
    #[error("the PDF holds no page")]
    NoPage,
    /// The drawn page could not be written as a PNG.
    #[error("the drawn page could not be written as a PNG: {0}")]
    Png(#[from] image::ImageError),
}

/// Reads the PDF in `file_bytes` and answers its page count and page 1's size in points.
pub fn measure_first_page(file_bytes: &[u8]) -> Result<FirstPageMeasure, FirstPageError> {
    let pdfium = bind_pdfium()?;
    let document = pdfium.load_pdf_from_byte_slice(file_bytes, None)?;
    let page_count = page_count(document.pages().len())?;
    let page = document.pages().first()?;
    Ok(FirstPageMeasure {
        page_count,
        width_points: page.width().value,
        height_points: page.height().value,
    })
}

/// Reads the PDF in `file_bytes` and answers its page count and page 1 drawn at twice its point
/// size as PNG bytes.
pub fn draw_first_page(file_bytes: &[u8]) -> Result<DrawnFirstPage, FirstPageError> {
    let pdfium = bind_pdfium()?;
    let document = pdfium.load_pdf_from_byte_slice(file_bytes, None)?;
    let page_count = page_count(document.pages().len())?;
    let page = document.pages().first()?;
    let config = PdfRenderConfig::new().set_fixed_size(
        pixel_length(page.width().value),
        pixel_length(page.height().value),
    );
    let picture = page.render_with_config(&config)?.as_image()?;
    let mut png_bytes = Cursor::new(Vec::new());
    picture.write_to(&mut png_bytes, ImageFormat::Png)?;
    Ok(DrawnFirstPage {
        page_count,
        png_bytes: png_bytes.into_inner(),
    })
}

/// Loads `PDFium` from beside the running program, as the shipped layout places it.
fn bind_pdfium() -> Result<Pdfium, FirstPageError> {
    let program = std::env::current_exe().map_err(FirstPageError::ProgramFolder)?;
    let folder = program.parent().map_or_else(PathBuf::new, PathBuf::from);
    let bindings = Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(&folder))?;
    Ok(Pdfium::new(bindings))
}

fn page_count(pages: i32) -> Result<u32, FirstPageError> {
    u32::try_from(pages)
        .ok()
        .filter(|count| *count > 0)
        .ok_or(FirstPageError::NoPage)
}

/// The drawn length in `PDFium`'s pixel type; a page is far below `i32::MAX` pixels long.
fn pixel_length(points: f32) -> i32 {
    i32::try_from(drawn_pixels(points)).unwrap_or(i32::MAX)
}
