//! Installed fonts for characters that a document's font lacks: an embedded subset only carries
//! the glyphs the document used. The document's own font is looked up first (by PostScript
//! name, then family), then a metric-compatible font, then a common font of the same kind.

use crate::document::Tx;
use crate::font::{Font, strip_subset};
use crate::{Error, Result};
use lopdf::{Object, ObjectId, Stream, dictionary};
use skrifa::raw::TableProvider;
use skrifa::raw::types::{NameId, Tag};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

/// An installed font, subset to the glyphs used and embedded as a Type0 font with the
/// Identity-H encoding: a code is the 2-byte glyph id in the subset.
pub(crate) struct Substitute {
    /// PostScript name of the installed font.
    pub name: String,
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    index: u32,
    font: skrifa::Font,
    remapper: subsetter::GlyphRemapper,
    /// New glyph id → (original glyph id, character it draws).
    used: BTreeMap<u16, (u16, char)>,
}

/// Font folders that fontconfig often leaves out (TeX Live).
const EXTRA_DIRS: &[&str] = &[
    "/usr/share/texmf-dist/fonts/opentype",
    "/usr/share/texlive/texmf-dist/fonts/opentype",
    "/usr/local/share/texmf/fonts/opentype",
];

pub fn system_fonts() -> &'static fontdb::Database {
    static DB: OnceLock<fontdb::Database> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        for dir in EXTRA_DIRS {
            db.load_fonts_dir(dir);
        }
        db
    })
}

/// Metric-compatible families (fontconfig's 30-metric-aliases.conf), best first. Keys are
/// lowercase family names without spaces.
const METRIC_ALIASES: &[(&str, &[&str])] = &[
    ("helvetica", &["Nimbus Sans", "TeX Gyre Heros", "Liberation Sans", "Arimo"]),
    ("arial", &["Liberation Sans", "Arimo", "Nimbus Sans", "TeX Gyre Heros"]),
    ("helveticanarrow", &["Nimbus Sans Narrow", "TeX Gyre Heros Cn", "Liberation Sans Narrow"]),
    ("arialnarrow", &["Liberation Sans Narrow", "Nimbus Sans Narrow"]),
    ("times", &["Nimbus Roman", "TeX Gyre Termes", "Liberation Serif", "Tinos"]),
    ("timesnewroman", &["Liberation Serif", "Tinos", "Nimbus Roman", "TeX Gyre Termes"]),
    ("courier", &["Nimbus Mono PS", "TeX Gyre Cursor", "Liberation Mono", "Cousine"]),
    ("couriernew", &["Liberation Mono", "Cousine", "Nimbus Mono PS", "TeX Gyre Cursor"]),
    ("symbol", &["Standard Symbols PS"]),
    ("zapfdingbats", &["D050000L"]),
    ("calibri", &["Carlito"]),
    ("cambria", &["Caladea"]),
    ("georgia", &["Gelasio"]),
    ("palatino", &["P052", "TeX Gyre Pagella"]),
    ("palatinolinotype", &["P052", "TeX Gyre Pagella"]),
    ("bookman", &["URW Bookman", "TeX Gyre Bonum"]),
    ("newcenturyschoolbook", &["C059", "TeX Gyre Schola"]),
    ("centuryschoolbook", &["C059", "TeX Gyre Schola"]),
    ("avantgarde", &["URW Gothic", "TeX Gyre Adventor"]),
    ("zapfchancery", &["Z003", "TeX Gyre Chorus"]),
];

/// Common families of each kind, for fonts that are not installed at all.
const SERIF: &[&str] = &["Liberation Serif", "Tinos", "Nimbus Roman", "DejaVu Serif", "Noto Serif", "Times New Roman"];
const SANS: &[&str] = &["Liberation Sans", "Arimo", "Nimbus Sans", "DejaVu Sans", "Noto Sans", "Arial"];
const MONO: &[&str] = &["Liberation Mono", "Cousine", "Nimbus Mono PS", "DejaVu Sans Mono", "Noto Sans Mono", "Courier New"];

/// Installed faces that could stand in for a font, best first.
fn candidates(db: &fontdb::Database, base_font: &str, flags: u32) -> Vec<fontdb::ID> {
    let ps = strip_subset(base_font);
    let mut ids: Vec<fontdb::ID> = db.faces().filter(|f| f.post_script_name == ps).map(|f| f.id).collect();
    // "TimesNewRomanPS-BoldItalicMT" → family key "timesnewroman".
    let family = ps.split(['-', ',']).next().unwrap_or(ps);
    let key = family.trim_end_matches("MT").trim_end_matches("PS").to_lowercase();
    let style = ps.to_lowercase();
    let bold = flags & (1 << 18) != 0 || ["bold", "black", "heavy", "demi"].iter().any(|s| style.contains(s));
    let italic = flags & 64 != 0 || ["italic", "oblique"].iter().any(|s| style.contains(s));
    let query = |name: &str| {
        db.query(&fontdb::Query {
            families: &[fontdb::Family::Name(name)],
            weight: if bold { fontdb::Weight::BOLD } else { fontdb::Weight::NORMAL },
            style: if italic { fontdb::Style::Italic } else { fontdb::Style::Normal },
            ..Default::default()
        })
    };
    let squash = |s: &str| s.replace(' ', "").to_lowercase();
    if let Some(name) = db.faces().flat_map(|f| f.families.iter().map(|(n, _)| n)).find(|n| squash(n) == key) {
        ids.extend(query(name));
    }
    if let Some((_, aliases)) = METRIC_ALIASES.iter().find(|(k, _)| *k == key) {
        ids.extend(aliases.iter().filter_map(|a| query(a)));
    }
    let serif = flags & 2 != 0 || ["roman", "serif", "times", "georgia", "garamond"].iter().any(|s| style.contains(s));
    let generic = if flags & 1 != 0 { MONO } else if serif && !style.contains("sans") { SERIF } else { SANS };
    ids.extend(generic.iter().filter_map(|a| query(a)));
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(*id));
    ids
}

impl Substitute {
    /// The best installed font with glyphs for all of `chars`, standing in for `font`.
    pub fn find(font: &Font, chars: &[char]) -> Option<Substitute> {
        Self::first(candidates(system_fonts(), &font.base_font, font.flags), chars)
    }

    /// A common sans-serif installed font with glyphs for all of `chars`.
    pub fn sans(chars: &[char]) -> Option<Substitute> {
        let db = system_fonts();
        let ids = SANS.iter().filter_map(|name| db.query(&fontdb::Query { families: &[fontdb::Family::Name(name)], ..Default::default() }));
        Self::first(ids.collect(), chars)
    }

    fn first(ids: Vec<fontdb::ID>, chars: &[char]) -> Option<Substitute> {
        let db = system_fonts();
        ids.into_iter().find_map(|id| {
            let s = db.with_face_data(id, |data, index| Substitute::new(data.to_vec(), index))??;
            (s.embeddable() && chars.iter().all(|&c| s.glyph(c).is_some())).then_some(s)
        })
    }

    fn new(data: Vec<u8>, index: u32) -> Option<Self> {
        let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(data);
        let font = skrifa::Font::new(data.clone(), index)?;
        let name = font
            .names()
            .get(NameId::POSTSCRIPT_NAME)
            .and_then(|n| n.english_or_first())
            .map(|l| l.name().chars().collect::<String>())
            .unwrap_or_else(|| "Unknown".into());
        // A PDF name: printable ASCII without delimiters.
        let name = name.chars().filter(|c| c.is_ascii_graphic() && !"()<>[]{}/%#".contains(*c)).collect();
        Some(Self { name, data, index, font, remapper: subsetter::GlyphRemapper::new(), used: BTreeMap::new() })
    }

    /// The license allows embedding a subset (OS/2 fsType: 2 = restricted, 0x100 = no
    /// subsetting, 0x200 = bitmap only).
    fn embeddable(&self) -> bool {
        let fs_type = self.font.tables().os2().map_or(0, |t| t.fs_type());
        fs_type & 0xF != 2 && fs_type & 0x300 == 0
    }

    fn glyph(&self, c: char) -> Option<u16> {
        let gid = self.font.charmap().map_unicode(c)?.to_u32();
        u16::try_from(gid).ok().filter(|g| *g != 0)
    }

    /// Encodes `text`, one glyph per character (no kerning or ligatures). Err: the first
    /// character the font cannot draw.
    pub fn encode(&mut self, text: &str) -> std::result::Result<Vec<u8>, char> {
        let mut out = Vec::with_capacity(text.len() * 2);
        for c in text.chars() {
            let gid = self.glyph(c).ok_or(c)?;
            let new = self.remapper.remap(gid);
            // shortcut: two characters sharing a glyph (e.g. U+0020/U+00A0) both extract as the first.
            self.used.entry(new).or_insert((gid, c));
            out.extend_from_slice(&new.to_be_bytes());
        }
        Ok(out)
    }

    /// Advance of an original glyph in thousandths of an em.
    fn width(&self, gid: u16) -> f32 {
        self.font.glyph_metrics().h_advance(skrifa::GlyphId::new(gid.into())) * 1000.0 / self.font.units_per_em() as f32
    }

    /// Six uppercase letters from the font name and its glyphs (FNV-1a), as subset fonts are named.
    fn subset_tag(&self) -> String {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in self.name.bytes().chain(self.remapper.remapped_gids().flat_map(u16::to_be_bytes)) {
            h = (h ^ b as u64).wrapping_mul(0x100000001b3);
        }
        (0..6).map(|i| (b'A' + ((h >> (i * 8)) % 26) as u8) as char).collect()
    }

    /// Writes the subset font and returns its Type0 font dictionary.
    pub fn write(&self, tx: &mut Tx<'_>) -> Result<ObjectId> {
        let failed = |e: String| Error::Unsupported(format!("cannot embed {}: {e}", self.name));
        // shortcut: default instance of variable fonts (a Bold query may return the Regular face).
        let subset = subsetter::subset_with_variations((*self.data).as_ref(), self.index, &[], &self.remapper)
            .map_err(|e| failed(e.to_string()))?;
        let cff = self.font.tables().cff().is_ok();
        let ps = format!("{}+{}", self.subset_tag(), self.name);
        let font_file = if cff {
            let sfnt = skrifa::raw::FontRef::new(&subset).map_err(|e| failed(e.to_string()))?;
            let bare = sfnt.table_data(Tag::new(b"CFF ")).ok_or_else(|| failed("no CFF table".into()))?;
            Stream::new(dictionary! { "Subtype" => "CIDFontType0C" }, bare.as_bytes().to_vec())
        } else {
            let len = subset.len() as i64;
            Stream::new(dictionary! { "Length1" => len }, subset)
        };
        let font_file = tx.add(compressed(font_file));

        let scale = 1000.0 / self.font.units_per_em() as f32;
        let m = self.font.metrics();
        let line = m.h_line();
        let ascent = line.map_or(m.bounds.y_max.to_f32(), |l| l.ascender.to_f32());
        let descent = line.map_or(m.bounds.y_min.to_f32(), |l| l.descender.to_f32());
        let cap = m.cap_height.map_or(ascent, |c| c.to_f32());
        let bounds = [m.bounds.x_min, m.bounds.y_min, m.bounds.x_max, m.bounds.y_max].map(|v| v.to_f32());
        let style = self.font.style_metrics();
        let italic = style.italic_angle.map_or(0.0, |a| a.to_f32());
        let weight = self.font.default_attributes().weight.value();
        // Symbolic, plus FixedPitch and Italic.
        let flags = 4 | if style.is_fixed_pitch.unwrap_or(false) { 1 } else { 0 } | if italic != 0.0 { 64 } else { 0 };
        let r = |v: f32| Object::Integer((v * scale).round() as i64);
        let descriptor = tx.add(dictionary! {
            "Type" => "FontDescriptor",
            "FontName" => Object::Name(ps.clone().into_bytes()),
            "Flags" => flags,
            "FontBBox" => bounds.iter().map(|v| r(*v)).collect::<Vec<_>>(),
            "ItalicAngle" => Object::Real(italic),
            "Ascent" => r(ascent),
            "Descent" => r(descent),
            "CapHeight" => r(cap),
            // The usual estimate from the weight class.
            "StemV" => Object::Integer((10.0 + 0.244 * (weight - 50.0)).round() as i64),
            if cff { "FontFile3" } else { "FontFile2" } => font_file,
        });

        let mut widths = Vec::new();
        for (&new, &(gid, _)) in &self.used {
            widths.push(Object::Integer(new.into()));
            widths.push(Object::Array(vec![Object::Integer(self.width(gid).round() as i64)]));
        }
        let mut cid_font = dictionary! {
            "Type" => "Font",
            "Subtype" => if cff { "CIDFontType0" } else { "CIDFontType2" },
            "BaseFont" => Object::Name(ps.clone().into_bytes()),
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal("Adobe"),
                "Ordering" => Object::string_literal("Identity"),
                "Supplement" => 0,
            },
            "FontDescriptor" => descriptor,
            "DW" => self.width(0).round() as i64,
            "W" => widths,
        };
        if !cff {
            cid_font.set("CIDToGIDMap", "Identity");
        }
        let cid_font = tx.add(cid_font);
        let to_unicode = tx.add(compressed(Stream::new(dictionary! {}, self.to_unicode())));
        Ok(tx.add(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => Object::Name(if cff { format!("{ps}-Identity-H") } else { ps }.into_bytes()),
            "Encoding" => "Identity-H",
            "DescendantFonts" => vec![Object::Reference(cid_font)],
            "ToUnicode" => to_unicode,
        }))
    }

    /// ToUnicode CMap: 2-byte codes to UTF-16BE, at most 100 entries per block.
    fn to_unicode(&self) -> Vec<u8> {
        let mut s = String::from(
            "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
             /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
             /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n\
             1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
        );
        let entries: Vec<_> = self.used.iter().collect();
        for chunk in entries.chunks(100) {
            s += &format!("{} beginbfchar\n", chunk.len());
            for (new, (_, c)) in chunk {
                let utf16: String = c.encode_utf16(&mut [0; 2]).iter().map(|u| format!("{u:04X}")).collect();
                s += &format!("<{new:04X}> <{utf16}>\n");
            }
            s += "endbfchar\n";
        }
        s += "endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n";
        s.into_bytes()
    }
}

fn compressed(mut s: Stream) -> Stream {
    // Stays uncompressed when Flate does not help.
    let _ = s.compress();
    s
}
