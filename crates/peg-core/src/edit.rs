//! Edits of page content. Replacing text splices the bytes of one text-showing operation and
//! keeps every other byte of the content stream.

use crate::document::Tx;
use crate::font::strip_subset;
use crate::lexer::{Item, Operand, write_hex, write_num};
use crate::text::{Content, TextPage};
use crate::{Document, Error, Result};
use lopdf::{Dictionary, Object, ObjectId, Stream};

/// Piece of a rebuilt TJ array.
enum Tok {
    /// A glyph kept from the operation (index in the run).
    Glyph(usize),
    /// A number kept from the operation (index of the TJ element).
    Num(usize),
    /// New text, encoded.
    Codes(Vec<u8>),
    /// A space drawn as a gap, in thousandths of an em (a TJ number).
    Gap(f64),
}

/// Replaces the text drawn by `run` of `page` with `new_text`, in the run's own font.
///
/// Only the changed glyphs are re-encoded; the rest of the operation keeps its bytes and follows
/// the new text, like typing in a line.
pub fn replace_text(doc: &mut Document, page: &TextPage, run: usize, new_text: &str) -> Result<()> {
    if page.version != doc.version() {
        return Err(Error::Unsupported("the page changed since its text was read".into()));
    }
    let r = &page.runs[run];
    let content = &page.contents[&r.content];
    if content.errors > 0 {
        return Err(Error::Unsupported("the page content has syntax errors".into()));
    }
    if r.font.vertical {
        return Err(Error::Unsupported("vertical text cannot be edited".into()));
    }
    let op = &content.ops[r.op];
    let items: Vec<&Item> = match op.operator.as_slice() {
        b"TJ" => match op.operands.first().map(|o| &o.value) {
            Some(Operand::Array(a)) => a.iter().collect(),
            _ => vec![],
        },
        b"\"" => op.operands.get(2).into_iter().collect(),
        _ => op.operands.first().into_iter().collect(),
    };

    // The run as glyphs and the TJ numbers before each glyph ("slots"; slot n is after the last).
    let mut slots: Vec<Vec<usize>> = vec![Vec::new()];
    let mut glyphs: Vec<(usize, Vec<u8>)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match &item.value {
            Operand::Num(_) => slots.last_mut().unwrap().push(index),
            Operand::Str(bytes) => {
                let mut offset = 0;
                for (_, len) in r.font.codes(bytes) {
                    glyphs.push((index, bytes[offset..offset + len].to_vec()));
                    slots.push(Vec::new());
                    offset += len;
                }
            }
            _ => {}
        }
    }
    let n = glyphs.len();
    if n != r.glyphs.len() {
        return Err(Error::Unsupported("text operation not understood".into()));
    }

    // The changed characters, widened to whole glyphs (a ligature draws several characters).
    let old = page.run_text(run);
    let new: Vec<char> = new_text.chars().collect();
    let mut a = old.iter().zip(&new).take_while(|((o, _), c)| o == *c).count();
    let common_end = old.len().min(new.len()) - a;
    let suffix = old.iter().rev().zip(new.iter().rev()).take(common_end).take_while(|((o, _), c)| o == *c).count();
    if a + suffix == old.len() && old.len() == new.len() {
        return Ok(());
    }
    let mut b = old.len() - suffix;
    while a > 0 && a < old.len() && old[a - 1].1.is_some() && old[a - 1].1 == old[a].1 {
        a -= 1;
    }
    while b > 0 && b < old.len() && old[b].1.is_some() && old[b].1 == old[b - 1].1 {
        b += 1;
    }
    let insert: String = new[a..new.len() - (old.len() - b)].iter().collect();
    let local = |g: usize| g - r.glyphs.start;
    // Glyphs i..j are replaced.
    let i = old[..a].iter().filter_map(|c| c.1).last().map_or(0, |g| local(g) + 1);
    let j = old[b..].iter().find_map(|c| c.1).map_or(n, local);

    // A slot next to the change keeps its numbers only if it is a word gap left outside the
    // change; numbers between a kept and a replaced glyph are kerning that no longer applies.
    let space_at = |slot: usize| old.iter().enumerate().position(|(c, (_, g))| g.is_none() && next_glyph(&old, c).map(local) == Some(slot));
    let keep = |slot: usize, before: bool| match space_at(slot) {
        _ if slot == 0 => before,
        _ if slot == n => !before,
        Some(c) => if before { c < a } else { c >= b },
        None => false,
    };

    let mut toks = Vec::new();
    for k in 0..i {
        toks.extend(slots[k].iter().map(|&s| Tok::Num(s)));
        toks.push(Tok::Glyph(k));
    }
    if keep(i, true) {
        toks.extend(slots[i].iter().map(|&s| Tok::Num(s)));
    }
    let mut missing = Vec::new();
    let space = r.font.encode(" ").ok();
    for (k, word) in insert.split(' ').enumerate() {
        if k > 0 {
            toks.push(match &space {
                Some(code) => Tok::Codes(code.clone()),
                None => Tok::Gap(space_gap(&slots, &items, &old, local)),
            });
        }
        if !word.is_empty() {
            match r.font.encode(word) {
                Ok(codes) => toks.push(Tok::Codes(codes)),
                Err(m) => missing.extend(m),
            }
        }
    }
    if !missing.is_empty() {
        missing.dedup();
        return Err(Error::MissingGlyphs { font: strip_subset(&r.font.base_font).to_owned(), chars: missing });
    }
    if keep(j, false) && !(i == j && keep(i, true)) {
        toks.extend(slots[j].iter().map(|&s| Tok::Num(s)));
    }
    for k in j..n {
        toks.push(Tok::Glyph(k));
        toks.extend(slots[k + 1].iter().map(|&s| Tok::Num(s)));
    }

    // The new operation; ' and " become their equivalent operators followed by TJ (9.4.3).
    let data = &content.data;
    let mut code = Vec::new();
    if op.is("\"") {
        for (k, operator) in [(0, " Tw "), (1, " Tc ")] {
            code.extend_from_slice(&data[op.operands[k].span.clone()]);
            code.extend_from_slice(operator.as_bytes());
        }
    }
    if op.is("'") || op.is("\"") {
        code.extend_from_slice(b"T* ");
    }
    let tj_start = op.span.start + code.len();
    code.push(b'[');
    write_tokens(&mut code, &toks, &items, &glyphs, data);
    code.extend_from_slice(b"] TJ");
    let mut edited = data.clone();
    edited.splice(op.span.clone(), code);

    let (page_id, which) = (page.page, r.content);
    doc.edit(|tx| {
        write_content(tx, page_id, which, edited)?;
        // Read the result back: the run must now show exactly the new text.
        let check = TextPage::extract_page(tx.pdf(), page_id)?;
        let shown: String = check
            .runs
            .iter()
            .position(|x| x.content == which && check.contents[&which].ops[x.op].span.start == tj_start)
            .map(|k| check.run_text(k).into_iter().map(|(c, _)| c).collect())
            .unwrap_or_default();
        if normalize(&shown) != normalize(new_text) {
            return Err(Error::Unsupported(format!("the edit could not be verified: the page would show {shown:?}")));
        }
        Ok(())
    })
}

fn next_glyph(text: &[(char, Option<usize>)], from: usize) -> Option<usize> {
    text[from..].iter().find_map(|c| c.1)
}

/// The TJ number for a space in a font without space glyph: the run's usual word gap.
fn space_gap(slots: &[Vec<usize>], items: &[&Item], old: &[(char, Option<usize>)], local: impl Fn(usize) -> usize) -> f64 {
    let mut gaps: Vec<f64> = old
        .iter()
        .enumerate()
        .filter(|(_, (_, g))| g.is_none())
        .filter_map(|(c, _)| next_glyph(old, c).map(&local))
        .map(|slot| slots[slot].iter().map(|&s| if let Operand::Num(v) = items[s].value { v } else { 0.0 }).sum::<f64>())
        .filter(|v| *v < 0.0)
        .collect();
    gaps.sort_by(f64::total_cmp);
    gaps.get(gaps.len() / 2).copied().unwrap_or(-333.0)
}

/// Writes TJ elements. Glyphs kept with their whole string keep its original bytes; other
/// glyphs and new text go in hexadecimal strings, merged when adjacent.
fn write_tokens(out: &mut Vec<u8>, toks: &[Tok], items: &[&Item], glyphs: &[(usize, Vec<u8>)], data: &[u8]) {
    enum Piece<'a> {
        Bytes(&'a [u8]),
        Hex(Vec<u8>),
        Number(Vec<u8>),
    }
    let mut pieces: Vec<Piece> = Vec::new();
    let mut hex = |pieces: &mut Vec<Piece>, bytes: &[u8]| match pieces.last_mut() {
        Some(Piece::Hex(h)) => h.extend_from_slice(bytes),
        _ => pieces.push(Piece::Hex(bytes.to_vec())),
    };
    let mut t = 0;
    while t < toks.len() {
        match &toks[t] {
            Tok::Glyph(k) => {
                let item = glyphs[*k].0;
                let mut bytes = Vec::new();
                let mut count = 0;
                while let Some(Tok::Glyph(g)) = toks.get(t)
                    && glyphs[*g].0 == item
                {
                    bytes.extend_from_slice(&glyphs[*g].1);
                    count += 1;
                    t += 1;
                }
                if count == glyphs.iter().filter(|g| g.0 == item).count() {
                    pieces.push(Piece::Bytes(&data[items[item].span.clone()]));
                } else {
                    hex(&mut pieces, &bytes);
                }
                continue;
            }
            Tok::Num(s) => pieces.push(Piece::Number(data[items[*s].span.clone()].to_vec())),
            Tok::Codes(codes) => hex(&mut pieces, codes),
            Tok::Gap(v) => {
                let mut n = Vec::new();
                write_num(&mut n, *v);
                pieces.push(Piece::Number(n));
            }
        }
        t += 1;
    }
    // Strings delimit themselves: only two numbers in a row need a space between them.
    let mut after_number = false;
    for piece in pieces {
        match piece {
            Piece::Bytes(b) => out.extend_from_slice(b),
            Piece::Hex(h) => write_hex(out, &h),
            Piece::Number(n) => {
                if after_number {
                    out.push(b' ');
                }
                out.extend_from_slice(&n);
                after_number = true;
                continue;
            }
        }
        after_number = false;
    }
}

/// Replaces a content stream. A page gets a new stream (its old ones may be shared); a form
/// is changed in place, so every use of it changes.
fn write_content(tx: &mut Tx<'_>, page: ObjectId, content: Content, data: Vec<u8>) -> Result<()> {
    match content {
        Content::Page => {
            let mut stream = Stream::new(Dictionary::new(), data);
            stream.compress()?;
            let id = tx.add(stream);
            tx.get_mut(page)?.as_dict_mut()?.set("Contents", Object::Reference(id));
        }
        Content::Form(id) => {
            let stream = tx.get_mut(id)?.as_stream_mut()?;
            stream.set_plain_content(data);
            stream.compress()?;
        }
    }
    Ok(())
}

/// Text as compared after an edit: typographic quotes, no-break spaces and runs of spaces are
/// not told apart (fonts may only have one form, and spaces may be gaps).
fn normalize(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| match c {
            '’' => '\'',
            '“' | '”' => '"',
            c if c.is_whitespace() => ' ',
            c => c,
        })
        .collect();
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::tests::fixture;

    /// Replaces `old` (part of a run's text) by `new` and returns the edited document.
    fn replace(file: &str, old: &str, new: &str) -> Document {
        let mut doc = Document::open(fixture(file), None).unwrap();
        let page = TextPage::extract(&doc, 0).unwrap();
        let (run, text) = (0..page.runs.len())
            .map(|r| (r, page.run_text(r).into_iter().map(|(c, _)| c).collect::<String>()))
            .find(|(_, t)| t.contains(old))
            .unwrap_or_else(|| panic!("{old:?} not in {file}"));
        replace_text(&mut doc, &page, run, &text.replacen(old, new, 1)).unwrap();
        doc
    }

    fn page_text(doc: &Document) -> String {
        let page = TextPage::extract(doc, 0).unwrap();
        (0..page.runs.len()).map(|r| page.run_text(r).into_iter().map(|(c, _)| c).collect::<String>()).collect::<Vec<_>>().join("|")
    }

    #[test]
    fn replaces_in_each_kind_of_font() {
        for (file, old, new) in [
            ("latex_type1.pdf", "Jean Dupont", "Jules Dumont"),
            ("latex_type1.pdf", "Monsieur", "Madame"),
            ("libreoffice.pdf", "Mme Bérénice", "Mme Lucie"),
            ("libreoffice.pdf", "1 500,00", "2 600,00"),
            ("lualatex_otf.pdf", "Paris", "Pacé"),
            ("lualatex_cff.pdf", "750", "570"),
            ("std14_nonembedded.pdf", "250 euros", "300 euros"),
        ] {
            let mut doc = replace(file, old, new);
            let text = page_text(&doc);
            assert!(text.contains(new) && !text.contains(old), "{file}: {text}");
            // The result renders and saves.
            let bytes = doc.save().unwrap();
            let pages = crate::render::Pages::new(std::sync::Arc::new(bytes), None).unwrap();
            pages.renderer().render(0, 0.5);
        }
    }

    #[test]
    fn missing_glyphs_are_reported() {
        let mut doc = Document::open(fixture("latex_type1.pdf"), None).unwrap();
        let page = TextPage::extract(&doc, 0).unwrap();
        let run = (0..page.runs.len()).find(|&r| page.run_text(r).iter().any(|(c, _)| *c == 'D')).unwrap();
        let text: String = page.run_text(run).into_iter().map(|(c, _)| c).collect();
        let err = replace_text(&mut doc, &page, run, &text.replace("Dupont", "Duzont")).unwrap_err();
        assert!(matches!(err, Error::MissingGlyphs { ref chars, .. } if chars == &['z']), "{err}");
        assert!(!doc.is_modified());
    }

    #[test]
    fn untouched_bytes_are_kept() {
        let mut doc = Document::open(fixture("latex_type1.pdf"), None).unwrap();
        let page = TextPage::extract(&doc, 0).unwrap();
        let run = (0..page.runs.len()).find(|&r| page.run_text(r).iter().any(|(c, _)| *c == 'M')).unwrap();
        let text: String = page.run_text(run).into_iter().map(|(c, _)| c).collect();
        replace_text(&mut doc, &page, run, &text.replace("Jean", "Jules")).unwrap();
        let after = TextPage::extract(&doc, 0).unwrap();
        let data = &after.contents[&Content::Page].data;
        let s = String::from_utf8_lossy(data);
        // The strings before and after the change are copied as they were.
        assert!(s.contains("[(En)28(tre)-350(les)-350(soussign\\351s)-350(:)-478(Monsieur)-350<4A756C6573>-350(Dup)"), "{s}");
        assert!(s.contains("-350(Dup)-28(on)28(t,)-355(demeur)1(an)27(t)"), "{s}");
    }
}
