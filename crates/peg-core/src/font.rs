//! Read side of PDF fonts (ISO 32000-1, 9.5 to 9.10): character codes, widths, Unicode text and
//! whether a code has a glyph, so that text can be extracted and new text encoded in the same font.

use crate::document::stream_data;
use crate::lexer::{self, Item, Operand};
use lopdf::{Dictionary, Document, Object};
use skrifa::GlyphId;
use skrifa::font::charmap::EncodingKind;
use skrifa::raw::ps::{PredefinedEncoding, agl};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Simple,
    Type3,
    Composite,
}

/// The glyph a code of a simple font selects according to /Encoding.
#[derive(Clone, Debug, Default)]
enum Glyph {
    #[default]
    None,
    Name(String),
    Char(char),
}

pub struct Font {
    pub base_font: String,
    pub kind: Kind,
    /// Vertical writing mode; such text is extracted as if horizontal and never edited.
    pub vertical: bool,
    /// Ascent and descent in thousandths of text space, for selection boxes.
    pub ascent: f64,
    pub descent: f64,
    /// The font program is in the file (otherwise viewers substitute a font).
    pub embedded: bool,
    /// FontDescriptor flags (1 FixedPitch, 2 Serif, 64 Italic, 1 << 18 ForceBold…).
    pub flags: u32,
    /// Composite fonts: (byte length, first code, last code) of each codespace range.
    codespace: Vec<(usize, u32, u32)>,
    /// Composite fonts whose CMap is not Identity: code to CID.
    cids: Option<HashMap<u32, u32>>,
    /// Advance widths in thousandths of text space, by code (simple fonts) or CID.
    widths: HashMap<u32, f64>,
    default_width: f64,
    unicode: HashMap<u32, String>,
    /// Simple fonts: what each of the 256 codes selects.
    glyphs: Vec<Glyph>,
    /// The embedded program or, for a simple font that is not embedded, the standard font
    /// viewers substitute for it.
    program: Option<skrifa::Font>,
    truetype: bool,
    cid_to_gid: Option<Vec<u16>>,
    type3_procs: HashSet<Vec<u8>>,
    reverse: OnceLock<HashMap<String, u32>>,
}

impl Font {
    /// Reads a font dictionary. Never fails: missing data gives defaults, and codes whose glyph
    /// cannot be checked are reported as not drawable.
    pub fn load(doc: &Document, dict: &Dictionary) -> Font {
        let kind = match name(dict, b"Subtype").as_str() {
            "Type0" => Kind::Composite,
            "Type3" => Kind::Type3,
            _ => Kind::Simple,
        };
        let cid_font = (kind == Kind::Composite)
            .then(|| get(doc, dict, b"DescendantFonts")?.as_array().ok()?.first().map(|o| deref(doc, o))?.as_dict().ok())
            .flatten();
        let descriptor = get(doc, cid_font.unwrap_or(dict), b"FontDescriptor").and_then(|o| o.as_dict().ok());
        let file = descriptor.and_then(|d| {
            [&b"FontFile"[..], b"FontFile2", b"FontFile3"].iter().find_map(|k| get(doc, d, k)?.as_stream().ok())
        });
        let mut font = Font {
            // The descendant has the PostScript name; a Type0 name may add "-Identity-H".
            base_font: cid_font.map(|d| name(d, b"BaseFont")).filter(|n| !n.is_empty()).unwrap_or_else(|| name(dict, b"BaseFont")),
            kind,
            vertical: false,
            ascent: descriptor.and_then(|d| get_num(doc, d, b"Ascent")).filter(|a| *a > 0.0).unwrap_or(750.0),
            descent: descriptor.and_then(|d| get_num(doc, d, b"Descent")).filter(|d| *d < 0.0).unwrap_or(-250.0),
            embedded: file.is_some(),
            flags: descriptor.and_then(|d| get_num(doc, d, b"Flags")).map_or(0, |f| f as u32),
            codespace: Vec::new(),
            cids: None,
            widths: HashMap::new(),
            default_width: 0.0,
            unicode: HashMap::new(),
            glyphs: Vec::new(),
            program: file.and_then(|s| stream_data(s).ok()).and_then(|data| skrifa::Font::new(data, 0)),
            truetype: false,
            cid_to_gid: None,
            type3_procs: HashSet::new(),
            reverse: OnceLock::new(),
        };
        match kind {
            Kind::Composite => font.load_composite(doc, dict, cid_font),
            _ => font.load_simple(doc, dict, descriptor),
        }
        if let Some(data) = get(doc, dict, b"ToUnicode").and_then(|o| o.as_stream().ok()).and_then(|s| stream_data(s).ok()) {
            font.unicode.extend(parse_cmap(&data).unicode);
        }
        for s in font.unicode.values_mut() {
            decompose_ligature(s);
        }
        font
    }

    fn load_simple(&mut self, doc: &Document, dict: &Dictionary, descriptor: Option<&Dictionary>) {
        self.truetype = name(dict, b"Subtype") == "TrueType";
        if !self.embedded && self.kind == Kind::Simple {
            let serif = descriptor.and_then(|d| get_num(doc, d, b"Flags")).is_some_and(|f| f as i64 & 2 != 0);
            let (data, index) = standard_font(&self.base_font, serif).get_font_data();
            self.program = skrifa::Font::new((*data).as_ref().to_vec(), index);
            self.truetype = false;
        }
        let mut scale = 1.0;
        if self.kind == Kind::Type3 {
            let matrix = get(doc, dict, b"FontMatrix").and_then(|o| o.as_array().ok());
            scale = matrix.and_then(|m| num(deref(doc, m.first()?))).unwrap_or(0.001) * 1000.0;
            if let Some(procs) = get(doc, dict, b"CharProcs").and_then(|o| o.as_dict().ok()) {
                self.type3_procs = procs.iter().map(|(k, _)| k.clone()).collect();
            }
        }

        let encoding = get(doc, dict, b"Encoding");
        let base = match encoding {
            Some(Object::Name(n)) => Some(n.as_slice()),
            Some(Object::Dictionary(d)) => d.get(b"BaseEncoding").and_then(Object::as_name).ok(),
            _ => None,
        };
        self.glyphs = (0..=255u8).map(|code| self.base_glyph(base, code)).collect();
        if let Some(Object::Dictionary(d)) = encoding
            && let Some(diffs) = get(doc, d, b"Differences").and_then(|o| o.as_array().ok())
        {
            let mut code = 0i64;
            for o in diffs {
                match deref(doc, o) {
                    Object::Integer(i) => code = *i,
                    Object::Name(n) => {
                        if let Some(g) = usize::try_from(code).ok().and_then(|c| self.glyphs.get_mut(c)) {
                            *g = Glyph::Name(String::from_utf8_lossy(n).into_owned());
                        }
                        code = code.saturating_add(1);
                    }
                    _ => {}
                }
            }
        }

        let first = get_num(doc, dict, b"FirstChar").unwrap_or(0.0) as u32;
        if let Some(ws) = get(doc, dict, b"Widths").and_then(|o| o.as_array().ok()) {
            for (i, w) in ws.iter().enumerate() {
                if let Some(w) = num(deref(doc, w)) {
                    self.widths.insert(first.saturating_add(i as u32), w * scale);
                }
            }
        } else if let Some(p) = &self.program {
            // Old files may omit /Widths for the standard fonts: use the program's advances.
            let upem = p.units_per_em().max(1) as f64;
            for code in 0..256 {
                if let Some(g) = self.gid(code) {
                    let advance = p.glyph_metrics().h_advance(g) as f64 * 1000.0 / upem;
                    self.widths.insert(code, advance);
                }
            }
        }
        self.default_width = descriptor.and_then(|d| get_num(doc, d, b"MissingWidth")).unwrap_or(0.0) * scale;

        for code in 0..256 {
            let text = match &self.glyphs[code as usize] {
                Glyph::Char(c) => Some(c.to_string()),
                Glyph::Name(n) => name_to_text(n),
                Glyph::None => {
                    let g = self.gid(code);
                    g.and_then(|g| self.program.as_ref()?.glyph_name(g)).and_then(|n| name_to_text(n.as_str()))
                }
            };
            if let Some(t) = text {
                self.unicode.insert(code, t);
            }
        }
    }

    /// The glyph a code selects before /Differences (9.6.6).
    fn base_glyph(&self, base: Option<&[u8]>, code: u8) -> Glyph {
        let decode = |enc: &'static encoding_rs::Encoding| {
            let byte = [code];
            let (s, _) = enc.decode_without_bom_handling(&byte);
            s.chars().next().filter(|c| *c != '\u{FFFD}' && !c.is_control()).map_or(Glyph::None, Glyph::Char)
        };
        let predefined = |enc: PredefinedEncoding| match enc.name(code) {
            ".notdef" => Glyph::None,
            n => Glyph::Name(n.to_owned()),
        };
        match base {
            Some(b"WinAnsiEncoding") => decode(encoding_rs::WINDOWS_1252),
            Some(b"MacRomanEncoding") => decode(encoding_rs::MACINTOSH),
            Some(b"MacExpertEncoding") => predefined(PredefinedEncoding::Expert),
            Some(b"StandardEncoding") => predefined(PredefinedEncoding::Standard),
            // The font's built-in encoding: in its program for Type 1 and CFF, the cmap for TrueType.
            _ if self.truetype => Glyph::None,
            _ => match self.program.as_ref().and_then(|p| Some((p, builtin_gid(p, code as u32)?))) {
                Some((p, g)) => p.glyph_name(g).map_or(Glyph::None, |n| Glyph::Name(n.as_str().to_owned())),
                None => predefined(PredefinedEncoding::Standard),
            },
        }
    }

    fn load_composite(&mut self, doc: &Document, dict: &Dictionary, cid_font: Option<&Dictionary>) {
        self.default_width = 1000.0;
        match get(doc, dict, b"Encoding") {
            // shortcut: predefined CMaps other than Identity (CJK files) are read as Identity,
            // so their widths and text are wrong; parse the CMap resources hayro bundles if needed.
            Some(Object::Name(n)) => self.vertical = n.ends_with(b"-V"),
            Some(Object::Stream(s)) => {
                self.vertical = s.dict.get(b"WMode").and_then(Object::as_i64).is_ok_and(|m| m == 1);
                if let Ok(data) = stream_data(s) {
                    let cmap = parse_cmap(&data);
                    self.codespace = cmap.codespace;
                    self.cids = Some(cmap.cids);
                }
            }
            _ => {}
        }
        if self.codespace.is_empty() {
            self.codespace = vec![(2, 0, 0xFFFF)];
        }
        let Some(cid_font) = cid_font else { return };
        self.truetype = name(cid_font, b"Subtype") == "CIDFontType2";
        if let Some(dw) = get_num(doc, cid_font, b"DW") {
            self.default_width = dw;
        }
        if let Some(w) = get(doc, cid_font, b"W").and_then(|o| o.as_array().ok()) {
            let mut i = 0;
            let mut left = MAX_RANGE_CODES;
            while let Some(first) = w.get(i).and_then(|o| num(deref(doc, o))) {
                let first = first as u32;
                match w.get(i + 1).map(|o| deref(doc, o)) {
                    Some(Object::Array(ws)) => {
                        for (k, x) in ws.iter().enumerate() {
                            if let Some(x) = num(deref(doc, x)) {
                                self.widths.insert(first.saturating_add(k as u32), x);
                            }
                        }
                        i += 2;
                    }
                    Some(last) => {
                        let (Some(last), Some(x)) = (num(last), w.get(i + 2).and_then(|o| num(deref(doc, o)))) else { break };
                        for c in (first..=(last as u32).min(first.saturating_add(0xFFFF))).take(left) {
                            left -= 1;
                            self.widths.insert(c, x);
                        }
                        i += 3;
                    }
                    None => break,
                }
            }
        }
        if let Some(Object::Stream(s)) = get(doc, cid_font, b"CIDToGIDMap")
            && let Ok(map) = stream_data(s)
        {
            self.cid_to_gid = Some(map.chunks_exact(2).map(|b| u16::from_be_bytes([b[0], b[1]])).collect());
        }

        // Text from the program's own Unicode cmap, for codes that ToUnicode does not cover.
        let Some(p) = &self.program else { return };
        let gid_to_cid: Option<HashMap<u32, u32>> = if self.truetype {
            self.cid_to_gid.as_ref().map(|m| m.iter().enumerate().map(|(cid, g)| (*g as u32, cid as u32)).collect())
        } else if p.is_cid_keyed() {
            let max = p.max_cid().unwrap_or(0).min(0xFFFF);
            Some((0..=max).filter_map(|cid| Some((p.glyph_by_cid(cid)?.to_u32(), cid))).collect())
        } else {
            None
        };
        let cid_to_code: Option<HashMap<u32, u32>> = self.cids.as_ref().map(|m| m.iter().map(|(code, cid)| (*cid, *code)).collect());
        for (u, g) in p.charmap().unicodes() {
            let g = g.to_u32();
            let cid = gid_to_cid.as_ref().map_or(Some(g), |m| m.get(&g).copied());
            let code = cid.and_then(|cid| cid_to_code.as_ref().map_or(Some(cid), |m| m.get(&cid).copied()));
            if let (Some(code), Some(c)) = (code, char::from_u32(u)) {
                self.unicode.entry(code).or_insert_with(|| c.to_string());
            }
        }
    }

    /// Splits string bytes into character codes: (code, byte length).
    pub fn codes(&self, bytes: &[u8]) -> Vec<(u32, usize)> {
        if self.kind != Kind::Composite {
            return bytes.iter().map(|b| (*b as u32, 1)).collect();
        }
        let shortest = self.codespace.iter().map(|c| c.0).min().unwrap_or(1);
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let fits = |n: usize| {
                let v = be(&bytes[i..i + n]);
                self.codespace.iter().any(|&(len, lo, hi)| len == n && lo <= v && v <= hi)
            };
            let len = (1..=4.min(bytes.len() - i)).find(|&n| fits(n)).unwrap_or(shortest.min(bytes.len() - i));
            out.push((be(&bytes[i..i + len]), len));
            i += len;
        }
        out
    }

    fn cid(&self, code: u32) -> u32 {
        self.cids.as_ref().map_or(code, |m| m.get(&code).copied().unwrap_or(0))
    }

    /// Advance width in thousandths of text space.
    pub fn width(&self, code: u32) -> f64 {
        let key = if self.kind == Kind::Composite { self.cid(code) } else { code };
        self.widths.get(&key).copied().unwrap_or(self.default_width)
    }

    pub fn unicode(&self, code: u32) -> Option<&str> {
        self.unicode.get(&code).map(String::as_str)
    }

    /// The glyph of `code` in [`Font::program`] (9.6.5, 9.6.6.4, 9.7.4.2).
    fn gid(&self, code: u32) -> Option<GlyphId> {
        let p = self.program.as_ref()?;
        if self.kind == Kind::Composite {
            let cid = self.cid(code);
            return if self.truetype {
                match &self.cid_to_gid {
                    Some(m) => m.get(cid as usize).map(|g| GlyphId::new(*g as u32)),
                    None => Some(GlyphId::new(cid)),
                }
            } else if p.is_cid_keyed() {
                p.glyph_by_cid(cid)
            } else {
                Some(GlyphId::new(cid))
            };
        }
        let glyph = self.glyphs.get(code as usize)?;
        if self.truetype {
            let cmap = p.charmap();
            let c = match glyph {
                Glyph::Char(c) => Some(*c),
                Glyph::Name(n) => agl::name_to_char(n),
                Glyph::None => None,
            };
            if let Some(g) = c.and_then(|c| cmap.map_unicode(c)) {
                return Some(g);
            }
            for enc in cmap.encodings() {
                let g = match enc.sfnt_ids() {
                    Some((3, 0)) => cmap.map_code(enc, 0xF000 + code).or_else(|| cmap.map_code(enc, code)),
                    Some((1, 0)) => cmap.map_code(enc, code),
                    _ => None,
                };
                if g.is_some() {
                    return g;
                }
            }
            return match glyph {
                Glyph::Name(n) => p.glyph_by_name(n),
                _ => None,
            };
        }
        match glyph {
            Glyph::Name(n) => p.glyph_by_name(n),
            Glyph::Char(c) => char_names(*c).iter().find_map(|n| p.glyph_by_name(n)),
            Glyph::None => builtin_gid(p, code),
        }
    }

    /// Whether `code` draws a real glyph: a "used in this document" test is not enough, as subset
    /// fonts keep codes (in ToUnicode, /Widths, the cmap) whose glyph was dropped.
    pub fn can_draw(&self, code: u32) -> bool {
        if self.width(code) <= 0.0 {
            return false;
        }
        let blank = self.unicode(code).is_some_and(|s| s.chars().all(char::is_whitespace));
        if self.kind == Kind::Type3 {
            return matches!(self.glyphs.get(code as usize), Some(Glyph::Name(n)) if self.type3_procs.contains(n.as_bytes()));
        }
        match (&self.program, self.gid(code)) {
            (None, _) => !self.embedded && self.unicode(code).is_some(),
            (Some(p), Some(g)) => {
                let inked = || {
                    let extents = p.outline_glyphs().get(g).and_then(|o| o.extents().ok());
                    extents.is_some_and(|e| e.width > 0.0 || e.height > 0.0)
                };
                g.to_u32() != 0 && g.to_u32() < p.num_glyphs() && (blank || inked())
            }
            (Some(_), None) => false,
        }
    }

    fn reverse(&self) -> &HashMap<String, u32> {
        self.reverse.get_or_init(|| {
            let mut codes: Vec<u32> = self.unicode.keys().copied().collect();
            codes.sort_unstable();
            let mut map = HashMap::new();
            for code in codes.into_iter().filter(|c| self.can_draw(*c)) {
                let text = self.unicode[&code].clone();
                // Word spacing (Tw) only applies to the single-byte code 32: prefer it for spaces.
                if text == " " && code == 32 && self.kind != Kind::Composite {
                    map.insert(text, code);
                } else {
                    map.entry(text).or_insert(code);
                }
            }
            map
        })
    }

    /// Encodes `text` with codes whose glyphs this font has, using ligatures where it has them.
    /// On failure returns the characters that cannot be drawn.
    pub fn encode(&self, text: &str) -> Result<Vec<u8>, Vec<char>> {
        let reverse = self.reverse();
        let chars: Vec<char> = text.chars().collect();
        let (mut out, mut missing) = (Vec::new(), Vec::new());
        let mut i = 0;
        while i < chars.len() {
            let longest = (1..=4.min(chars.len() - i)).rev().find_map(|n| {
                let s: String = chars[i..i + n].iter().collect();
                reverse.get(&s).map(|code| (*code, n))
            });
            let found = longest.or_else(|| equivalent(chars[i]).and_then(|e| reverse.get(&e.to_string())).map(|code| (*code, 1)));
            match found {
                Some((code, n)) => {
                    out.extend_from_slice(&code.to_be_bytes()[4 - self.code_len(code)..]);
                    i += n;
                }
                None => {
                    missing.push(chars[i]);
                    i += 1;
                }
            }
        }
        if missing.is_empty() { Ok(out) } else { Err(missing) }
    }

    pub fn code_len(&self, code: u32) -> usize {
        match self.kind {
            Kind::Composite => self.codespace.iter().find(|&&(_, lo, hi)| lo <= code && code <= hi).map_or(2, |c| c.0),
            _ => 1,
        }
    }
}

/// A Type 1 or CFF program's built-in encoding.
fn builtin_gid(p: &skrifa::Font, code: u32) -> Option<GlyphId> {
    let cmap = p.charmap();
    cmap.encodings()
        .filter(|e| {
            matches!(e.kind(), EncodingKind::AdobeStandard | EncodingKind::AdobeCustom | EncodingKind::AdobeExpert | EncodingKind::AdobeLatin1)
        })
        .find_map(|e| cmap.map_code(e, code))
}

/// Glyph names a font may use for `c`.
fn char_names(c: char) -> Vec<String> {
    let mut buf = [0u8; 64];
    let mut names: Vec<String> = (0..).map_while(|n| agl::char_to_nth_name(c, n, &mut buf).map(str::to_owned)).collect();
    names.push(format!("uni{:04X}", c as u32));
    names
}

fn name_to_text(name: &str) -> Option<String> {
    let s: String = agl::name_to_chars(name).collect();
    (!s.is_empty()).then_some(s)
}

/// Ligature characters are shown and matched as their letters.
fn decompose_ligature(s: &mut String) {
    let letters = match s.as_str() {
        "\u{FB00}" => "ff",
        "\u{FB01}" => "fi",
        "\u{FB02}" => "fl",
        "\u{FB03}" => "ffi",
        "\u{FB04}" => "ffl",
        "\u{FB05}" | "\u{FB06}" => "st",
        _ => return,
    };
    *s = letters.to_owned();
}

/// Characters typed on a keyboard that fonts often only have in another form.
fn equivalent(c: char) -> Option<char> {
    Some(match c {
        '\'' => '’',
        '’' => '\'',
        '"' => '”',
        '\u{a0}' => ' ',
        _ => return None,
    })
}

/// The standard font viewers substitute for a font that is not embedded (hayro's choice).
fn standard_font(base_font: &str, serif: bool) -> hayro_font::StandardFont {
    use hayro_font::StandardFont::*;
    let lower = strip_subset(base_font).to_ascii_lowercase();
    if lower.starts_with("symbol") {
        return Symbol;
    }
    if lower.contains("dingbats") {
        return ZapfDingBats;
    }
    let bold = ["bold", "black", "heavy", "demi"].iter().any(|w| lower.contains(w));
    let italic = lower.contains("italic") || lower.contains("oblique");
    let family = if lower.contains("courier") || lower.contains("mono") {
        2
    } else if lower.contains("times") || (serif && !lower.contains("sans")) || (lower.contains("serif") && !lower.contains("sans")) {
        1
    } else {
        0
    };
    match (family, bold, italic) {
        (0, false, false) => Helvetica,
        (0, true, false) => HelveticaBold,
        (0, false, true) => HelveticaOblique,
        (0, true, true) => HelveticaBoldOblique,
        (1, false, false) => TimesRoman,
        (1, true, false) => TimesBold,
        (1, false, true) => TimesItalic,
        (1, true, true) => TimesBoldItalic,
        (_, false, false) => Courier,
        (_, true, false) => CourierBold,
        (_, false, true) => CourierOblique,
        (_, true, true) => CourierBoldOblique,
    }
}

/// `ABCDEF+Name` → `Name`.
pub fn strip_subset(name: &str) -> &str {
    match name.split_once('+') {
        Some((tag, rest)) if tag.len() == 6 && tag.bytes().all(|b| b.is_ascii_uppercase()) => rest,
        _ => name,
    }
}

#[derive(Default)]
struct CMap {
    codespace: Vec<(usize, u32, u32)>,
    unicode: HashMap<u32, String>,
    cids: HashMap<u32, u32>,
}

/// Reads the mappings of a CMap (9.7.5) or ToUnicode CMap (9.10.3) with the content lexer:
/// the entries of each `begin...`/`end...` section become the operands of the `end...` keyword.
/// Codes that the ranges of one CMap or one W array may cover in all: a few bytes of ranges
/// could otherwise ask for millions of entries.
const MAX_RANGE_CODES: usize = 1 << 17;

fn parse_cmap(data: &[u8]) -> CMap {
    fn code(item: &Item) -> Option<(u32, usize)> {
        match &item.value {
            Operand::Str(b) if (1..=4).contains(&b.len()) => Some((be(b), b.len())),
            _ => None,
        }
    }
    fn text(o: &Operand) -> Option<String> {
        match o {
            Operand::Str(b) => Some(utf16(b)),
            Operand::Name(n) => name_to_text(&String::from_utf8_lossy(n)),
            _ => None,
        }
    }
    let number = |item: &Item| match item.value {
        Operand::Num(n) if n >= 0.0 => Some(n as u32),
        _ => None,
    };
    let mut cmap = CMap::default();
    let mut left = MAX_RANGE_CODES;
    for op in lexer::parse(data).ops {
        let v = &op.operands;
        match op.operator.as_slice() {
            b"endcodespacerange" => {
                for p in v.chunks_exact(2) {
                    if let (Some((lo, len)), Some((hi, _))) = (code(&p[0]), code(&p[1])) {
                        cmap.codespace.push((len, lo, hi));
                    }
                }
            }
            b"endbfchar" => {
                for p in v.chunks_exact(2) {
                    if let (Some((c, _)), Some(t)) = (code(&p[0]), text(&p[1].value)) {
                        cmap.unicode.insert(c, t);
                    }
                }
            }
            b"endbfrange" => {
                for p in v.chunks_exact(3) {
                    let (Some((lo, _)), Some((hi, _))) = (code(&p[0]), code(&p[1])) else { continue };
                    let range = lo..=hi.min(lo.saturating_add(0xFFFF));
                    match &p[2].value {
                        Operand::Array(items) => {
                            for (c, item) in range.zip(items) {
                                if let Some(t) = text(&item.value) {
                                    cmap.unicode.insert(c, t);
                                }
                            }
                        }
                        Operand::Str(dst) => {
                            let units = utf16_units(dst);
                            for (i, c) in range.enumerate().take(left) {
                                left -= 1;
                                let mut u = units.clone();
                                if let Some(last) = u.last_mut() {
                                    *last = last.wrapping_add(i as u16);
                                }
                                cmap.unicode.insert(c, String::from_utf16_lossy(&u));
                            }
                        }
                        _ => {}
                    }
                }
            }
            b"endcidchar" => {
                for p in v.chunks_exact(2) {
                    if let (Some((c, _)), Some(cid)) = (code(&p[0]), number(&p[1])) {
                        cmap.cids.insert(c, cid);
                    }
                }
            }
            b"endcidrange" => {
                for p in v.chunks_exact(3) {
                    if let (Some((lo, _)), Some((hi, _)), Some(cid)) = (code(&p[0]), code(&p[1]), number(&p[2])) {
                        for (i, c) in (lo..=hi.min(lo.saturating_add(0xFFFF))).enumerate().take(left) {
                            left -= 1;
                            cmap.cids.insert(c, cid.saturating_add(i as u32));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    cmap
}

fn utf16_units(b: &[u8]) -> Vec<u16> {
    if b.len() == 1 {
        return vec![b[0] as u16];
    }
    b.chunks(2).map(|c| u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])).collect()
}

fn utf16(b: &[u8]) -> String {
    String::from_utf16_lossy(&utf16_units(b))
}

fn be(b: &[u8]) -> u32 {
    b.iter().fold(0, |a, &x| a << 8 | x as u32)
}

pub(crate) fn deref<'a>(doc: &'a Document, o: &'a Object) -> &'a Object {
    doc.dereference(o).map_or(o, |(_, o)| o)
}

pub(crate) fn get<'a>(doc: &'a Document, d: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    d.get(key).ok().map(|o| deref(doc, o))
}

pub(crate) fn num(o: &Object) -> Option<f64> {
    o.as_float().ok().map(f64::from)
}

fn get_num(doc: &Document, d: &Dictionary, key: &[u8]) -> Option<f64> {
    num(get(doc, d, key)?)
}

fn name(d: &Dictionary, key: &[u8]) -> String {
    d.get(key).and_then(Object::as_name).map(|n| String::from_utf8_lossy(n).into_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::tests::fixture;

    #[test]
    fn cmap_ranges_are_bounded() {
        let mut data = String::from("1 begincodespacerange <00000000> <FFFFFFFF> endcodespacerange\n20 beginbfrange\n");
        for k in 0..20 {
            data += &format!("<{k:04X}0000> <{k:04X}FFFF> <0041>\n");
        }
        data += "endbfrange\n";
        assert_eq!(parse_cmap(data.as_bytes()).unicode.len(), MAX_RANGE_CODES);
        let cmap = parse_cmap(b"1 begincidrange <0000> <0001> 4294967295 endcidrange");
        assert_eq!(cmap.cids.get(&1), Some(&u32::MAX));
    }

    #[test]
    fn composite_fonts_are_named_after_their_descendant() {
        let mut doc = Document::new();
        let cid = doc.add_object(lopdf::dictionary! { "Type" => "Font", "Subtype" => "CIDFontType0", "BaseFont" => "ABCDEF+Foo" });
        let dict = lopdf::dictionary! { "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "ABCDEF+Foo-Identity-H", "DescendantFonts" => vec![cid.into()] };
        assert_eq!(Font::load(&doc, &dict).base_font, "ABCDEF+Foo");
    }

    /// The font named `base` (without subset tag) on the first page of a fixture that can
    /// encode `sample`: pdfTeX makes one font dictionary per encoding of the same program.
    fn font(file: &str, base: &str, sample: &str) -> Font {
        let doc = Document::load_mem(&fixture(file)).unwrap();
        let page = doc.page_iter().next().unwrap();
        let fonts = doc.get_page_fonts(page).unwrap();
        fonts
            .into_values()
            .map(|d| Font::load(&doc, d))
            .find(|f| strip_subset(&f.base_font) == base && f.encode(sample).is_ok())
            .unwrap_or_else(|| panic!("no {base} in {file} encodes {sample:?}"))
    }

    fn roundtrip(font: &Font, text: &str) -> String {
        let bytes = font.encode(text).unwrap_or_else(|m| panic!("{}: cannot encode {m:?}", font.base_font));
        font.codes(&bytes).iter().map(|(c, _)| font.unicode(*c).unwrap()).collect()
    }

    #[test]
    fn cmap_sections() {
        let cmap = parse_cmap(
            b"1 begincodespacerange <0000> <FFFF> endcodespacerange\n\
              2 beginbfchar <0003> <0020> <0011> <00660069> endbfchar\n\
              2 beginbfrange <0020> <0022> <0041> <0030> <0031> [<0061> <D835DC00>] endbfrange\n\
              1 begincidrange <0100> <0102> 7 endcidrange",
        );
        assert_eq!(cmap.codespace, [(2, 0, 0xFFFF)]);
        assert_eq!(cmap.unicode[&3], " ");
        assert_eq!(cmap.unicode[&0x11], "fi");
        assert_eq!(cmap.unicode[&0x22], "C");
        assert_eq!(cmap.unicode[&0x31], "\u{1D400}");
        assert_eq!(cmap.cids[&0x102], 9);
    }

    #[test]
    fn type1_subset_from_pdftex() {
        let f = &font("latex_type1.pdf", "LMRoman10-Regular", "Dupont");
        assert_eq!(f.kind, Kind::Simple);
        assert_eq!(roundtrip(f, "l’Église"), "l’Église");
        // 'z' has a code in the encoding but its glyph is not in the subset.
        assert_eq!(f.encode("Duzont"), Err(vec!['z']));
    }

    #[test]
    fn truetype_from_libreoffice() {
        let f = &font("libreoffice.pdf", "LiberationSans", "L");
        assert_eq!(roundtrip(f, "Lefèvre"), "Lefèvre");
        assert!(f.width(f.encode("L").unwrap()[0] as u32) > 400.0);
    }

    #[test]
    fn composite_fonts() {
        for (file, name, text) in [("lualatex_otf.pdf", "LiberationSerif", "Contrat signé"), ("lualatex_cff.pdf", "LMRoman10-Regular", "décembre")] {
            let f = &font(file, name, &text[..1]);
            assert_eq!(f.kind, Kind::Composite);
            assert_eq!(roundtrip(f, text), text, "{file}");
        }
    }

    #[test]
    fn standard_fonts_without_program() {
        let f = &font("std14_nonembedded.pdf", "Helvetica", "C");
        assert!(!f.embedded);
        assert_eq!(roundtrip(f, "Contrat"), "Contrat");
        assert!((f.width(b'C' as u32) - 722.0).abs() < 1.0);
    }
}
