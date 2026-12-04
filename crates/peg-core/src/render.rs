//! Page rendering with hayro.

use crate::{Error, Result};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_syntax::Pdf;
use hayro::kurbo::Affine;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use std::sync::Arc;

/// Largest rendered side in pixels (the usual GPU texture limit).
// shortcut: whole pages are rendered, so past ~10x zoom on A4 the image is upscaled and blurry;
// render only the visible part with hayro::render_into if that matters.
pub const MAX_SIDE: f32 = 8192.0;

/// One revision of a document parsed for display. Parse again after every edit: hayro caches
/// objects by id, so nothing rendered from older bytes may be reused.
pub struct Pages {
    pdf: Pdf,
}

impl Pages {
    pub fn new(bytes: Arc<Vec<u8>>, password: Option<&str>) -> Result<Self> {
        let pdf = Pdf::new_with_password(bytes, password.unwrap_or(""))
            .map_err(|e| Error::Unsupported(format!("cannot display this PDF: {e:?}")))?;
        Ok(Self { pdf })
    }

    pub fn len(&self) -> usize {
        self.pdf.pages().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Displayed size in points (crop box, with /Rotate applied).
    pub fn size(&self, page: usize) -> (f32, f32) {
        self.pdf.pages()[page].render_dimensions()
    }

    /// Maps PDF user space of `page` to displayed points: origin at the top left, y down.
    pub fn to_display(&self, page: usize) -> Affine {
        self.pdf.pages()[page].initial_transform(true).to_kurbo()
    }

    pub fn renderer(&self) -> Renderer<'_> {
        Renderer { pdf: &self.pdf, cache: RenderCache::new() }
    }
}

pub struct Image {
    pub width: usize,
    pub height: usize,
    /// Premultiplied RGBA8, rows top to bottom.
    pub rgba: Vec<u8>,
}

/// Renders the pages of one [`Pages`], reusing decoded fonts and images between calls.
pub struct Renderer<'a> {
    pdf: &'a Pdf,
    cache: RenderCache<'a>,
}

impl Renderer<'_> {
    /// Renders at `scale` pixels per point, reduced if a side would exceed [`MAX_SIDE`].
    pub fn render(&self, page: usize, scale: f32) -> Image {
        let p = &self.pdf.pages()[page];
        let (w, h) = p.render_dimensions();
        let scale = scale.min(MAX_SIDE / w.max(h).max(1.0));
        // Each side from 1 to MAX_SIDE pixels, even for degenerate pages (the image is stretched
        // over the page anyway).
        let fit = |side: f32| scale.max(1.01 / side.max(1e-3)).min(MAX_SIDE / side.max(1e-3));
        let settings = RenderSettings { force_image_interpolation: true, ..Default::default() };
        let pixmap = PixmapSettings { x_scale: fit(w), y_scale: fit(h), bg_color: WHITE };
        let pix = hayro::render(p, &self.cache, &InterpreterSettings::default(), &settings, &pixmap);
        let (width, height) = (pix.width() as usize, pix.height() as usize);
        Image { width, height, rgba: pix.take_rgba8(ImageAlphaType::AlphaPremultiplied) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::tests::{fixture, pdf_file};
    use hayro::kurbo::Point;

    #[test]
    fn degenerate_pages_stay_within_texture_limits() {
        for media in ["0 0 20000 1", "0 0 100000 1", "0 0 1 70000"] {
            let file = pdf_file(&[
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
                &format!("<< /Type /Page /Parent 2 0 R /MediaBox [{media}] >>"),
            ]);
            let pages = Pages::new(Arc::new(file), None).unwrap();
            for scale in [0.05, 1.0, 8.0] {
                let image = pages.renderer().render(0, scale);
                let fits = |side: usize| (1..=MAX_SIDE as usize).contains(&side);
                assert!(fits(image.width) && fits(image.height), "{media} at {scale}: {}x{}", image.width, image.height);
            }
        }
    }

    #[test]
    fn renders_a_page() {
        let pages = Pages::new(Arc::new(fixture("std14_nonembedded.pdf")), None).unwrap();
        assert_eq!(pages.len(), 1);
        let (w, h) = pages.size(0);
        let img = pages.renderer().render(0, 1.0);
        assert_eq!((img.width, img.height), (w as usize, h as usize));
        assert_eq!(img.rgba.len(), img.width * img.height * 4);
        // Some text was drawn in black-ish ink near the top left (Helvetica at 72, 720).
        assert!(img.rgba.chunks(4).any(|p| p[0] < 100));
        let top = pages.to_display(0) * Point::new(72.0, 720.0);
        assert!((top.x - 72.0).abs() < 1.0 && (top.y - (h as f64 - 720.0)).abs() < 1.0);
    }
}
