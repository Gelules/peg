//! The text of a page (ISO 32000-1, 9.4): what is drawn where, and which bytes of which content
//! stream draw it.

use crate::document::{inherited, page_content, stream_data};
use crate::font::{self, Font};
use crate::kurbo::{Affine, Point, Vec2};
use crate::lexer::{self, Op, Operand};
use crate::{Document, Result};
use lopdf::{Dictionary, Object, ObjectId};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

/// A content stream: the page's (all of /Contents joined) or a form XObject's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Content {
    Page,
    Form(ObjectId),
}

pub struct ContentData {
    pub data: Vec<u8>,
    pub ops: Vec<Op>,
    /// Syntax errors in the stream: it must not be rewritten.
    pub errors: usize,
}

pub struct Glyph {
    pub run: usize,
    /// Unicode text, U+FFFD when unknown.
    pub text: String,
    pub code: u32,
    /// Corners in page space: baseline start, baseline end, top end, top start.
    pub quad: [Point; 4],
    /// Element of the TJ array (0 for the other operators) and bytes of the code in its string.
    pub item: usize,
    pub bytes: Range<usize>,
}

/// The glyphs drawn by one text-showing operation.
pub struct Run {
    pub content: Content,
    /// Index of the operation in [`ContentData::ops`].
    pub op: usize,
    /// The page or form whose resources hold the font.
    pub owner: ObjectId,
    pub font_name: Vec<u8>,
    pub font: Arc<Font>,
    pub size: f64,
    pub h_scale: f64,
    pub char_spacing: f64,
    pub word_spacing: f64,
    pub render_mode: i64,
    /// Text space to page space when the operation starts (Tm × CTM).
    pub start: Affine,
    pub glyphs: Range<usize>,
}

impl Run {
    /// One em along the baseline, in page space.
    pub fn em(&self) -> Vec2 {
        let m = self.start * Affine::new([self.size * self.h_scale, 0.0, 0.0, self.size, 0.0, 0.0]);
        m * Point::new(1.0, 0.0) - m * Point::ORIGIN
    }
}

pub struct TextPage {
    pub page: ObjectId,
    /// [`Document::version`] it was read from: edits refuse a stale page.
    pub version: u64,
    pub glyphs: Vec<Glyph>,
    pub runs: Vec<Run>,
    pub contents: HashMap<Content, ContentData>,
    /// Content appended to the page starts from the initial graphics state: the page content
    /// ends outside any `q` and changes no transformation, clipping or extended graphics state
    /// outside one (colours, line and text state are set by whatever is appended).
    pub clean_end: bool,
    /// `q` left open at the end of the page content.
    pub open_q: usize,
}

impl TextPage {
    pub fn extract(doc: &Document, index: usize) -> Result<TextPage> {
        let mut page = Self::extract_page(doc.pdf(), doc.page_id(index)?)?;
        page.version = doc.version();
        Ok(page)
    }

    pub(crate) fn extract_page(pdf: &lopdf::Document, page: ObjectId) -> Result<TextPage> {
        let data = page_content(pdf, page)?;
        let resources = inherited(pdf, page, b"Resources").and_then(|o| font::deref(pdf, o).as_dict().ok());
        let mut interp = Interp {
            pdf,
            fonts: HashMap::new(),
            forms: Vec::new(),
            form_budget: FORM_BUDGET,
            out: TextPage { page, version: 0, glyphs: Vec::new(), runs: Vec::new(), contents: HashMap::new(), clean_end: false, open_q: 0 },
        };
        interp.content(Content::Page, data, resources, page, State::default());
        Ok(interp.out)
    }

    /// The run with a glyph at `p` (page space).
    pub fn run_at(&self, p: Point) -> Option<usize> {
        self.glyphs.iter().find(|g| in_quad(&g.quad, p)).map(|g| g.run)
    }

    /// The text of a run, with a space where a gap stands for one (TeX, for one, draws no space
    /// glyphs). Each character comes with its glyph, `None` for those spaces.
    pub fn run_text(&self, run: usize) -> Vec<(char, Option<usize>)> {
        let r = &self.runs[run];
        let em = r.em();
        let (len, dir) = (em.hypot(), em.normalize());
        let mut out = Vec::new();
        for i in r.glyphs.clone() {
            let g = &self.glyphs[i];
            if i > r.glyphs.start {
                let prev = &self.glyphs[i - 1];
                let gap = (g.quad[0] - prev.quad[1]).dot(dir) / len;
                let blank = |s: &str| s.chars().all(char::is_whitespace);
                if gap > WORD_GAP && !blank(&prev.text) && !blank(&g.text) {
                    out.push((' ', None));
                }
            }
            out.extend(g.text.chars().map(|c| (c, Some(i))));
        }
        out
    }

    /// Corners of a run like those of a glyph.
    pub fn run_quad(&self, run: usize) -> [Point; 4] {
        let r = &self.runs[run];
        let (first, last) = (&self.glyphs[r.glyphs.start].quad, &self.glyphs[r.glyphs.end - 1].quad);
        [first[0], last[1], last[2], first[3]]
    }
}

/// A gap wider than this many ems reads as a space.
pub const WORD_GAP: f64 = 0.15;

fn in_quad(q: &[Point; 4], p: Point) -> bool {
    let (u, v, d) = (q[1] - q[0], q[3] - q[0], p - q[0]);
    let det = u.cross(v);
    if det.abs() < 1e-9 {
        return false;
    }
    let (s, t) = (d.cross(v) / det, u.cross(d) / det);
    (0.0..=1.0).contains(&s) && (0.0..=1.0).contains(&t)
}

/// Graphics state parameters that matter for text (8.4, 9.3).
#[derive(Clone)]
struct State {
    ctm: Affine,
    char_spacing: f64,
    word_spacing: f64,
    h_scale: f64,
    leading: f64,
    font: Option<(Vec<u8>, Arc<Font>)>,
    size: f64,
    rise: f64,
    render_mode: i64,
}

impl Default for State {
    fn default() -> Self {
        State {
            ctm: Affine::IDENTITY,
            char_spacing: 0.0,
            word_spacing: 0.0,
            h_scale: 1.0,
            leading: 0.0,
            font: None,
            size: 0.0,
            rise: 0.0,
            render_mode: 0,
        }
    }
}

struct Interp<'a> {
    pdf: &'a lopdf::Document,
    fonts: HashMap<ObjectId, Arc<Font>>,
    /// Forms being interpreted, against reference cycles.
    forms: Vec<ObjectId>,
    /// Bytes of form content still to interpret: forms drawing forms many times would
    /// otherwise take exponential time and memory.
    form_budget: usize,
    out: TextPage,
}

const FORM_BUDGET: usize = 4 << 20;

fn matrix(op: &Op) -> Option<Affine> {
    let mut m = [0.0; 6];
    for (i, v) in m.iter_mut().enumerate() {
        *v = op.num(i)?;
    }
    Some(Affine::new(m))
}

impl<'a> Interp<'a> {
    fn content(&mut self, content: Content, data: Vec<u8>, resources: Option<&'a Dictionary>, owner: ObjectId, mut gs: State) {
        let parsed = lexer::parse(&data);
        let mut saved = Vec::new();
        let (mut tm, mut tlm) = (Affine::IDENTITY, Affine::IDENTITY);
        let mut changed = false;
        for (i, op) in parsed.ops.iter().enumerate() {
            let n = |k: usize| op.num(k);
            // Text render modes 4 to 7 add the text to the clipping path.
            let clip = op.is("Tr") && n(0).is_some_and(|m| m >= 4.0);
            changed |= saved.is_empty() && (clip || matches!(op.operator.as_slice(), b"cm" | b"W" | b"W*" | b"gs"));
            match op.operator.as_slice() {
                b"q" => saved.push(gs.clone()),
                b"Q" => gs = saved.pop().unwrap_or(gs),
                b"cm" => gs.ctm = gs.ctm * matrix(op).unwrap_or(Affine::IDENTITY),
                b"BT" => (tm, tlm) = (Affine::IDENTITY, Affine::IDENTITY),
                b"Tc" => gs.char_spacing = n(0).unwrap_or(gs.char_spacing),
                b"Tw" => gs.word_spacing = n(0).unwrap_or(gs.word_spacing),
                b"Tz" => gs.h_scale = n(0).map_or(gs.h_scale, |v| v / 100.0),
                b"TL" => gs.leading = n(0).unwrap_or(gs.leading),
                b"Ts" => gs.rise = n(0).unwrap_or(gs.rise),
                b"Tr" => gs.render_mode = n(0).map_or(gs.render_mode, |v| v as i64),
                b"Tf" => {
                    if let (Some(name), Some(size)) = (op.name(0), n(1)) {
                        gs.font = self.font(resources, name).map(|f| (name.to_vec(), f));
                        gs.size = size;
                    }
                }
                b"Td" | b"TD" => {
                    if let (Some(x), Some(y)) = (n(0), n(1)) {
                        if op.is("TD") {
                            gs.leading = -y;
                        }
                        tlm = tlm * Affine::translate((x, y));
                        tm = tlm;
                    }
                }
                b"Tm" => {
                    if let Some(m) = matrix(op) {
                        (tm, tlm) = (m, m);
                    }
                }
                b"T*" => {
                    tlm = tlm * Affine::translate((0.0, -gs.leading));
                    tm = tlm;
                }
                b"Tj" | b"TJ" | b"'" | b"\"" => {
                    if op.is("\"") {
                        gs.word_spacing = n(0).unwrap_or(gs.word_spacing);
                        gs.char_spacing = n(1).unwrap_or(gs.char_spacing);
                    }
                    if op.is("'") || op.is("\"") {
                        tlm = tlm * Affine::translate((0.0, -gs.leading));
                        tm = tlm;
                    }
                    self.show(content, i, op, &gs, &mut tm, owner);
                }
                b"Do" => {
                    if let Some(name) = op.name(0) {
                        self.form(resources, name, &gs, owner);
                    }
                }
                _ => {}
            }
        }
        if content == Content::Page {
            self.out.clean_end = saved.is_empty() && !changed && parsed.errors == 0;
            self.out.open_q = saved.len();
        }
        self.out.contents.insert(content, ContentData { data, ops: parsed.ops, errors: parsed.errors });
    }

    fn font(&mut self, resources: Option<&'a Dictionary>, name: &[u8]) -> Option<Arc<Font>> {
        let fonts = font::get(self.pdf, resources?, b"Font")?.as_dict().ok()?;
        match fonts.get(name).ok()? {
            Object::Reference(id) => {
                if let Some(f) = self.fonts.get(id) {
                    return Some(f.clone());
                }
                let f = Arc::new(Font::load(self.pdf, self.pdf.get_dictionary(*id).ok()?));
                self.fonts.insert(*id, f.clone());
                Some(f)
            }
            Object::Dictionary(d) => Some(Arc::new(Font::load(self.pdf, d))),
            _ => None,
        }
    }

    fn show(&mut self, content: Content, op_index: usize, op: &Op, gs: &State, tm: &mut Affine, owner: ObjectId) {
        let Some((font_name, font)) = &gs.font else { return };
        let elements: Vec<(usize, &Operand)> = match op.operator.as_slice() {
            b"TJ" => match op.operands.first().map(|o| &o.value) {
                Some(Operand::Array(items)) => items.iter().map(|i| &i.value).enumerate().collect(),
                _ => return,
            },
            b"\"" => op.operands.get(2).map(|o| (0, &o.value)).into_iter().collect(),
            _ => op.operands.first().map(|o| (0, &o.value)).into_iter().collect(),
        };
        let run = self.out.runs.len();
        let first = self.out.glyphs.len();
        let start = gs.ctm * *tm;
        let (ascent, descent) = (font.ascent / 1000.0, font.descent / 1000.0);
        for (item, element) in elements {
            match element {
                Operand::Str(bytes) => {
                    let mut offset = 0;
                    for (code, len) in font.codes(bytes) {
                        let w0 = font.width(code) / 1000.0;
                        let trm = gs.ctm * *tm * Affine::new([gs.size * gs.h_scale, 0.0, 0.0, gs.size, 0.0, gs.rise]);
                        let quad = [Point::new(0.0, descent), Point::new(w0, descent), Point::new(w0, ascent), Point::new(0.0, ascent)];
                        self.out.glyphs.push(Glyph {
                            run,
                            text: font.unicode(code).unwrap_or("\u{FFFD}").to_owned(),
                            code,
                            quad: quad.map(|p| trm * p),
                            item,
                            bytes: offset..offset + len,
                        });
                        // Word spacing applies to the single-byte code 32 only (9.3.3).
                        let tw = if len == 1 && code == 32 { gs.word_spacing } else { 0.0 };
                        *tm = *tm * Affine::translate(((w0 * gs.size + gs.char_spacing + tw) * gs.h_scale, 0.0));
                        offset += len;
                    }
                }
                Operand::Num(adjust) => *tm = *tm * Affine::translate((-adjust / 1000.0 * gs.size * gs.h_scale, 0.0)),
                _ => {}
            }
        }
        if self.out.glyphs.len() == first {
            return;
        }
        self.out.runs.push(Run {
            content,
            op: op_index,
            owner,
            font_name: font_name.clone(),
            font: font.clone(),
            size: gs.size,
            h_scale: gs.h_scale,
            char_spacing: gs.char_spacing,
            word_spacing: gs.word_spacing,
            render_mode: gs.render_mode,
            start,
            glyphs: first..self.out.glyphs.len(),
        });
    }

    fn form(&mut self, resources: Option<&'a Dictionary>, name: &[u8], gs: &State, owner: ObjectId) {
        let Some(Ok(Object::Reference(id))) = resources
            .and_then(|r| font::get(self.pdf, r, b"XObject"))
            .and_then(|x| x.as_dict().ok())
            .map(|x| x.get(name))
        else {
            return;
        };
        let id = *id;
        let Ok(Object::Stream(s)) = self.pdf.get_object(id) else { return };
        if s.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Form") || self.forms.contains(&id) || self.forms.len() > 16 {
            return;
        }
        let Ok(data) = stream_data(s) else { return };
        let Some(left) = self.form_budget.checked_sub(data.len()) else { return };
        self.form_budget = left;
        let m = s.dict.get(b"Matrix").and_then(Object::as_array).ok().filter(|a| a.len() == 6);
        let m = m.map_or(Affine::IDENTITY, |a| Affine::new(std::array::from_fn(|i| font::num(&a[i]).unwrap_or(0.0))));
        let own = font::get(self.pdf, &s.dict, b"Resources").and_then(|o| o.as_dict().ok());
        let mut inner = gs.clone();
        inner.ctm = gs.ctm * m;
        self.forms.push(id);
        self.content(Content::Form(id), data, own.or(resources), if own.is_some() { id } else { owner }, inner);
        self.forms.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::tests::{fixture, one_page, pdf_file, stream};

    #[test]
    fn forms_drawing_forms_are_bounded() {
        // Objects 5 to 12 are forms, each drawing the next ten times: 10^7 copies of the text
        // without a budget.
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /XObject << /X 5 0 R >> >> /Contents 13 0 R >>".to_owned(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        ];
        for k in 5..=12 {
            let (resources, data) = match k {
                12 => ("/Font << /F1 4 0 R >>".to_owned(), "BT /F1 1 Tf (x) Tj ET".to_owned()),
                _ => (format!("/XObject << /X {} 0 R >>", k + 1), "/X Do ".repeat(10)),
            };
            objects.push(stream(&format!("/Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << {resources} >>"), &data));
        }
        objects.push(stream("", "/X Do"));
        let doc = Document::open(pdf_file(&objects.iter().map(String::as_str).collect::<Vec<_>>()), None).unwrap();
        let page = TextPage::extract(&doc, 0).unwrap();
        assert!(!page.runs.is_empty() && page.runs.len() < 1_000_000, "{}", page.runs.len());
    }

    #[test]
    fn what_the_page_leaves_open() {
        let doc = Document::open(one_page("BT /F1 48 Tf 7 Tr 72 100 Td (Clip) Tj ET"), None).unwrap();
        assert!(!TextPage::extract(&doc, 0).unwrap().clean_end, "text clipping");
        let doc = Document::open(one_page("2 0 0 2 0 0 cm q q BT /F1 12 Tf (x) Tj ET"), None).unwrap();
        let page = TextPage::extract(&doc, 0).unwrap();
        assert!(!page.clean_end && page.open_q == 2);
    }

    fn texts(file: &str) -> (TextPage, Vec<String>) {
        let doc = Document::open(fixture(file), None).unwrap();
        let page = TextPage::extract(&doc, 0).unwrap();
        let texts = (0..page.runs.len()).map(|r| page.run_text(r).into_iter().map(|(c, _)| c).collect()).collect();
        (page, texts)
    }

    #[test]
    fn text_of_fixtures() {
        for (file, expected) in [
            ("latex_type1.pdf", &["Monsieur Jean Dupont", "rue de l’Église", "Contrat de location"][..]),
            ("libreoffice.pdf", &["Facture n° 2026-042", "Bérénice Lefèvre", "Total TTC : 1 500,00 €"]),
            ("lualatex_otf.pdf", &["Contrat signé à Paris", "Œuvre, garçon, à", "Ça marche très bien !"]),
            ("lualatex_cff.pdf", &["contrat du 4 décembre 2026"]),
            ("std14_nonembedded.pdf", &["Times-Roman: Le montant est de 250 euros."]),
        ] {
            let (_, texts) = texts(file);
            let all = texts.join("|");
            for e in expected {
                assert!(texts.iter().any(|t| t.contains(e)), "{file}: {e:?} not in {all:?}");
            }
        }
    }

    #[test]
    fn positions() {
        let (page, texts) = texts("std14_nonembedded.pdf");
        let run = texts.iter().position(|t| t.starts_with("Contrat")).unwrap();
        let r = &page.runs[run];
        let first = &page.glyphs[r.glyphs.start];
        // "/Helvetica 14 ... 72 720 moveto": baseline at y = 720 from x = 72.
        assert!((first.quad[0].x - 72.0).abs() < 0.01, "{:?}", first.quad);
        assert!((first.quad[0].y - (720.0 + 14.0 * r.font.descent / 1000.0)).abs() < 0.01);
        // Glyphs follow each other along the baseline with Helvetica widths (C = 722).
        let second = &page.glyphs[r.glyphs.start + 1];
        assert!((second.quad[0].x - (72.0 + 14.0 * 0.722)).abs() < 0.01);
        assert_eq!(page.run_at(Point::new(75.0, 723.0)), Some(run));
    }
}
