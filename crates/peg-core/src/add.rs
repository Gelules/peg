//! Additions on top of a page (text, ink, images), each drawn by a content stream appended to
//! the page.

use crate::document::Tx;
use crate::embed::Substitute;
use crate::kurbo::{Affine, Point};
use crate::lexer::{write_hex, write_name, write_num};
use crate::text::TextPage;
use crate::{Document, Error, Result};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, metadata::Orientation};
use lopdf::{Dictionary, Object, ObjectId, Stream, dictionary};

/// An RGB colour, components from 0 to 1.
pub type Color = [f32; 3];

/// Writes `text` in an installed sans-serif font, embedded. `matrix` maps text space (x along
/// the line, y up, in points) to the page's user space: its origin starts the baseline.
pub fn add_text(doc: &mut Document, page: usize, matrix: Affine, text: &str, size: f64, color: Color) -> Result<()> {
    let mut chars: Vec<char> = text.chars().collect();
    chars.sort_unstable();
    chars.dedup();
    let missing = || Error::MissingGlyphs { font: "sans-serif".into(), chars: chars.clone() };
    let mut font = Substitute::sans(&chars).ok_or_else(missing)?;
    let codes = font.encode(text).map_err(|_| missing())?;
    append(doc, page, |tx, page_id| {
        let font = font.write(tx)?;
        let name = tx.add_resource(page_id, b"Font", "PEGF", font)?;
        let mut c = b"q BT ".to_vec();
        write_name(&mut c, &name);
        c.push(b' ');
        write_num(&mut c, size);
        c.extend_from_slice(b" Tf 0 Tc 0 Tw 100 Tz 0 Ts 0 Tr ");
        write_color(&mut c, color, b"rg");
        write_matrix(&mut c, matrix);
        c.extend_from_slice(b"Tm ");
        write_hex(&mut c, &codes);
        c.extend_from_slice(b" Tj ET Q\n");
        Ok(c)
    })
}

/// Draws freehand strokes (points in user space) with round ends and joins.
pub fn add_ink(doc: &mut Document, page: usize, strokes: &[Vec<Point>], width: f64, color: Color) -> Result<()> {
    append(doc, page, |_, _| {
        let mut c = b"q ".to_vec();
        write_num(&mut c, width);
        c.extend_from_slice(b" w 1 J 1 j [] 0 d ");
        write_color(&mut c, color, b"RG");
        c.push(b'\n');
        let point = |c: &mut Vec<u8>, p: Point, op: &[u8]| {
            write_num(c, (p.x * 100.0).round() / 100.0);
            c.push(b' ');
            write_num(c, (p.y * 100.0).round() / 100.0);
            c.extend_from_slice(op);
        };
        for stroke in strokes.iter().filter(|s| !s.is_empty()) {
            point(&mut c, stroke[0], b" m ");
            // A single point still draws a dot, thanks to the round ends.
            for p in if stroke.len() == 1 { stroke } else { &stroke[1..] } {
                point(&mut c, *p, b" l ");
            }
            c.extend_from_slice(b"S\n");
        }
        c.extend_from_slice(b"Q\n");
        Ok(c)
    })
}

/// An image to place on pages. Plain JPEG files in gray or RGB go into the PDF unchanged; other
/// images as compressed pixels, with their transparency.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    image: DynamicImage,
    jpeg: Option<Vec<u8>>,
}

impl Picture {
    pub fn decode(bytes: &[u8]) -> Result<Picture> {
        let bad = |e: image::ImageError| Error::Unsupported(format!("unreadable image: {e}"));
        let reader = ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
        let format = reader.format();
        let mut decoder = reader.into_decoder().map_err(bad)?;
        // Photos are often stored sideways, with an EXIF orientation telling how to show them.
        let orientation = decoder.orientation().map_err(bad)?;
        let mut image = DynamicImage::from_decoder(decoder).map_err(bad)?;
        image.apply_orientation(orientation);
        // Baseline or progressive, 8 bits, gray or colour (the decoder turns CMYK into RGB).
        let plain = matches!(jpeg_frame(bytes), Some((0xC0..=0xC2, 8, 1 | 3)));
        let jpeg = (format == Some(ImageFormat::Jpeg) && plain && orientation == Orientation::NoTransforms).then(|| bytes.to_vec());
        Ok(Picture { width: image.width(), height: image.height(), image, jpeg })
    }

    /// Size and straight RGBA pixels of a copy no larger than `max_side`, for previews.
    pub fn preview(&self, max_side: u32) -> (u32, u32, Vec<u8>) {
        let small = if self.width.max(self.height) > max_side { self.image.thumbnail(max_side, max_side) } else { self.image.clone() };
        let rgba = small.to_rgba8();
        (rgba.width(), rgba.height(), rgba.into_raw())
    }
}

/// The frame header of a JPEG file: start-of-frame marker, sample precision, component count.
fn jpeg_frame(data: &[u8]) -> Option<(u8, u8, u8)> {
    let mut i = 2;
    loop {
        let (&[0xFF, marker], rest) = (data.get(i..i + 2)?, &data[i + 2..]) else { return None };
        match marker {
            0xFF => i += 1,
            0x01 | 0xD0..=0xD7 => i += 2,
            0xD8..=0xDA => return None,
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => return Some((marker, *rest.get(2)?, *rest.get(7)?)),
            _ => i += 2 + usize::from(u16::from_be_bytes([*rest.first()?, *rest.get(1)?])),
        }
    }
}

/// Places `picture` on a page. `matrix` maps the unit square (the image, bottom left at the
/// origin) to user space.
pub fn add_image(doc: &mut Document, page: usize, matrix: Affine, picture: &Picture) -> Result<()> {
    append(doc, page, |tx, page_id| {
        let (w, h) = (i64::from(picture.width), i64::from(picture.height));
        let gray = !picture.image.color().has_color();
        let mut dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => w,
            "Height" => h,
            "ColorSpace" => if gray { "DeviceGray" } else { "DeviceRGB" },
            "BitsPerComponent" => 8,
        };
        let image = match &picture.jpeg {
            Some(data) => {
                dict.set("Filter", "DCTDecode");
                Stream::new(dict, data.clone())
            }
            None => {
                let rgba = picture.image.to_rgba8();
                if rgba.pixels().any(|p| p[3] < 255) {
                    let alpha = rgba.pixels().map(|p| p[3]).collect();
                    let mask = dictionary! {
                        "Type" => "XObject",
                        "Subtype" => "Image",
                        "Width" => w,
                        "Height" => h,
                        "ColorSpace" => "DeviceGray",
                        "BitsPerComponent" => 8,
                    };
                    let mut mask = Stream::new(mask, alpha);
                    mask.compress()?;
                    dict.set("SMask", tx.add(mask));
                }
                let pixels = match gray {
                    true => picture.image.to_luma8().into_raw(),
                    false => rgba.pixels().flat_map(|p| [p[0], p[1], p[2]]).collect(),
                };
                let mut stream = Stream::new(dict, pixels);
                stream.compress()?;
                stream
            }
        };
        let image = tx.add(image);
        let name = tx.add_resource(page_id, b"XObject", "PEGIm", image)?;
        let mut c = b"q ".to_vec();
        write_matrix(&mut c, matrix);
        c.extend_from_slice(b"cm ");
        write_name(&mut c, &name);
        c.extend_from_slice(b" Do Q\n");
        Ok(c)
    })
}

/// Appends a content stream to a page, as one undoable step. The page's own content is put
/// inside `q` … `Q` first if it leaves the graphics state changed (closing the `q` it leaves
/// open too), so that `content` draws in user space; once wrapped, it is never wrapped again.
fn append(doc: &mut Document, page: usize, content: impl FnOnce(&mut Tx<'_>, ObjectId) -> Result<Vec<u8>>) -> Result<()> {
    let page_id = doc.page_id(page)?;
    doc.edit(|tx| {
        let text = TextPage::extract_page(tx.pdf(), page_id)?;
        let clean = text.clean_end;
        // Streams of a page are read as one: start on a new token.
        let mut data = b"\n".to_vec();
        if !clean {
            data.extend(b"Q\n".repeat(text.open_q + 1));
        }
        data.extend(content(tx, page_id)?);
        let mut list = match tx.pdf().get_dictionary(page_id)?.get(b"Contents") {
            Ok(Object::Reference(id)) => match tx.pdf().get_object(*id)? {
                Object::Array(a) => a.clone(),
                _ => vec![Object::Reference(*id)],
            },
            Ok(Object::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        if !clean {
            list.insert(0, Object::Reference(tx.add(Stream::new(Dictionary::new(), b"q\n".to_vec()))));
        }
        let mut stream = Stream::new(Dictionary::new(), data);
        stream.compress()?;
        list.push(Object::Reference(tx.add(stream)));
        tx.get_mut(page_id)?.as_dict_mut()?.set("Contents", list);
        Ok(())
    })
}

fn write_color(c: &mut Vec<u8>, color: Color, operator: &[u8]) {
    for v in color {
        write_num(c, (f64::from(v.clamp(0.0, 1.0)) * 1000.0).round() / 1000.0);
        c.push(b' ');
    }
    c.extend_from_slice(operator);
    c.push(b' ');
}

fn write_matrix(c: &mut Vec<u8>, m: Affine) {
    for v in m.as_coeffs() {
        write_num(c, (v * 10000.0).round() / 10000.0);
        c.push(b' ');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::tests::fixture;
    use crate::render::Pages;

    /// Pixels darker than mid-gray in a user space rectangle, rendered at 1 pixel per point.
    fn dark_pixels(doc: &mut Document, (x0, y0, x1, y1): (f64, f64, f64, f64)) -> usize {
        let pages = Pages::new(doc.bytes().unwrap(), None).unwrap();
        let image = pages.renderer().render(0, 1.0);
        let (a, b) = (pages.to_display(0) * Point::new(x0, y0), pages.to_display(0) * Point::new(x1, y1));
        let (xs, ys) = (a.x.min(b.x) as usize..a.x.max(b.x) as usize, a.y.min(b.y) as usize..a.y.max(b.y) as usize);
        ys.flat_map(|y| xs.clone().map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let p = &image.rgba[(y * image.width + x) * 4..][..3];
                p.iter().map(|&v| u32::from(v)).sum::<u32>() < 3 * 128
            })
            .count()
    }

    fn contents_len(doc: &Document) -> usize {
        let page = doc.pdf().get_dictionary(doc.page_id(0).unwrap()).unwrap();
        page.get(b"Contents").unwrap().as_array().map_or(1, Vec::len)
    }

    #[test]
    fn jpeg_data_is_kept_only_when_readers_show_it_as_is() {
        let mut jpeg = Vec::new();
        image::RgbImage::from_pixel(8, 8, image::Rgb([200, 0, 0])).write_to(&mut std::io::Cursor::new(&mut jpeg), ImageFormat::Jpeg).unwrap();
        assert_eq!(jpeg_frame(&jpeg), Some((0xC0, 8, 3)));
        assert!(Picture::decode(&jpeg).unwrap().jpeg.is_some());
        // A CMYK frame header after an Adobe segment.
        let cmyk = [0xFF, 0xD8, 0xFF, 0xEE, 0, 4, 0, 0, 0xFF, 0xC0, 0, 20, 8, 0, 8, 0, 8, 4];
        assert_eq!(jpeg_frame(&cmyk), Some((0xC0, 8, 4)));
        assert_eq!(jpeg_frame(&cmyk[..12]), None);
    }

    #[test]
    fn additions_are_drawn_in_user_space() {
        if Substitute::sans(&['L']).is_none() {
            eprintln!("skipped: no installed sans-serif font");
            return;
        }
        let mut doc = Document::open(fixture("libreoffice.pdf"), None).unwrap();
        // Make the page content leave its transformation changed.
        let page_id = doc.page_id(0).unwrap();
        doc.edit(|tx| {
            let old = tx.pdf().get_dictionary(page_id)?.get(b"Contents")?.clone();
            // A `q` left open after the change, to be closed as well.
            let scale = tx.add(Stream::new(Dictionary::new(), b"2 0 0 2 0 0 cm q\n".to_vec()));
            tx.get_mut(page_id)?.as_dict_mut()?.set("Contents", vec![Object::Reference(scale), old]);
            Ok(())
        })
        .unwrap();
        assert!(!TextPage::extract(&doc, 0).unwrap().clean_end);
        let before = contents_len(&doc);

        let text = "Lu et approuvé — Gélules";
        add_text(&mut doc, 0, Affine::translate((72.0, 100.0)), text, 12.0, [0.0, 0.0, 0.5]).unwrap();
        let page = TextPage::extract(&doc, 0).unwrap();
        assert!(page.clean_end);
        let run = (0..page.runs.len()).find(|&r| page.run_text(r).into_iter().map(|(c, _)| c).collect::<String>() == text).unwrap();
        // The first glyph starts at the origin, its box going down to the descent.
        let corner = page.glyphs[page.runs[run].glyphs.start].quad[0];
        assert!((corner.x - 72.0).abs() < 0.01 && corner.y < 100.0 && corner.y > 95.0, "{corner:?}");
        // The page content was wrapped once: a `q` stream before it, the text after it.
        assert_eq!(contents_len(&doc), before + 2);

        add_ink(&mut doc, 0, &[vec![Point::new(300.0, 100.0), Point::new(400.0, 150.0)]], 3.0, [1.0, 0.0, 0.0]).unwrap();
        assert_eq!(contents_len(&doc), before + 3);
        let picture = Picture::decode(&fixture("src/sig.png")).unwrap();
        assert_eq!((picture.width, picture.height), (300, 120));
        add_image(&mut doc, 0, Affine::new([150.0, 0.0, 0.0, 60.0, 300.0, 300.0]), &picture).unwrap();
        // Over the added text: an opaque black left half, a transparent right half.
        let mut rgba = image::RgbaImage::from_pixel(20, 10, image::Rgba([255, 255, 255, 0]));
        (0..10).for_each(|x| (0..10).for_each(|y| rgba.put_pixel(x, y, image::Rgba([0, 0, 0, 255]))));
        let mut png = Vec::new();
        rgba.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        add_image(&mut doc, 0, Affine::new([160.0, 0.0, 0.0, 16.0, 72.0, 96.0]), &Picture::decode(&png).unwrap()).unwrap();

        // Colour space and soft mask of the images of a given width.
        let images = |width: i64| {
            let streams = doc.pdf().objects.values().filter_map(|o| o.as_stream().ok());
            let mut v: Vec<_> = streams
                .filter(|s| s.dict.get(b"Width").and_then(Object::as_i64).ok() == Some(width))
                .map(|s| (s.dict.get(b"ColorSpace").unwrap().as_name().unwrap().to_vec(), s.dict.has(b"SMask")))
                .collect();
            v.sort();
            v
        };
        assert_eq!(images(300), [(b"DeviceGray".to_vec(), false)]);
        // The colour image and its soft mask.
        assert_eq!(images(20), [(b"DeviceGray".to_vec(), false), (b"DeviceRGB".to_vec(), true)]);
        assert!(dark_pixels(&mut doc, (74.0, 97.0, 150.0, 111.0)) > 900, "opaque half");
        assert!(dark_pixels(&mut doc, (156.0, 98.0, 200.0, 110.0)) > 20, "text through the transparent half");
        assert!(dark_pixels(&mut doc, (300.0, 100.0, 400.0, 150.0)) > 50, "ink");
        assert!(dark_pixels(&mut doc, (300.0, 300.0, 450.0, 360.0)) > 50, "image");
        let saved = doc.save().unwrap();
        assert!(lopdf::Document::load_mem(&saved).is_ok());
        for _ in 0..4 {
            assert!(doc.undo());
        }
        assert_eq!(dark_pixels(&mut doc, (300.0, 300.0, 450.0, 360.0)), 0);
        assert_eq!(contents_len(&doc), before);
    }
}
