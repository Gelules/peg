//! Edits of page content. Replacing text splices the bytes of one text-showing operation and
//! keeps every other byte of the content stream.

use crate::document::Tx;
use crate::embed::Substitute;
use crate::font::strip_subset;
use crate::kurbo::Point;
use crate::lexer::{Item, Op, Operand, write_hex, write_name, write_num};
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
    /// New text in the substitute font.
    Sub(Vec<u8>),
}

/// Characters the document's font has no glyph for, drawn with an installed font.
#[derive(Debug)]
pub struct Substitution {
    /// PostScript name of the installed font.
    pub font: String,
    /// The installed font is the document's font itself (same PostScript name).
    pub exact: bool,
    pub chars: Vec<char>,
}

/// Replaces the text drawn by `run` of `page` with `new_text`, in the run's own font.
///
/// Only the changed glyphs are re-encoded; the rest of the operation keeps its bytes and follows
/// the new text, like typing in a line. Characters the font has no glyph for (embedded fonts
/// are often subsets) come from an installed font, reported in the result.
pub fn replace_text(doc: &mut Document, page: &TextPage, run: usize, new_text: &str) -> Result<Option<Substitution>> {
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
        return Ok(None);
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
    let has = |c: char| r.font.encode(c.encode_utf8(&mut [0; 4])).is_ok();
    let mut missing: Vec<char> = insert.chars().filter(|&c| c != ' ' && !has(c)).collect();
    missing.sort_unstable();
    missing.dedup();
    let missing_glyphs = || Error::MissingGlyphs { font: strip_subset(&r.font.base_font).to_owned(), chars: missing.clone() };
    // Switching to another font and back needs the name the run's font was selected with.
    let mut substitute = match missing.is_empty() {
        true => None,
        // U+FFFD stands for a glyph of unknown Unicode, which no other font can draw.
        false if r.font_name.is_empty() || missing.contains(&'\u{FFFD}') => return Err(missing_glyphs()),
        false => Some(Substitute::find(&r.font, &missing).ok_or_else(missing_glyphs)?),
    };
    let space = r.font.encode(" ").ok();
    for (k, word) in insert.split(' ').enumerate() {
        if k > 0 {
            toks.push(match &space {
                Some(code) => Tok::Codes(code.clone()),
                None => Tok::Gap(space_gap(&slots, &items, &old, local)),
            });
        }
        if let Ok(codes) = r.font.encode(word) {
            if !codes.is_empty() {
                toks.push(Tok::Codes(codes));
            }
            continue;
        }
        // Alternate runs of characters the font has and characters it lacks.
        let mut rest = word;
        while let Some(first) = rest.chars().next() {
            let own = has(first);
            let (part, tail) = rest.split_at(rest.find(|c| has(c) != own).unwrap_or(rest.len()));
            toks.push(match (own, substitute.as_mut()) {
                (true, _) => Tok::Codes(r.font.encode(part).map_err(|_| missing_glyphs())?),
                (false, Some(sub)) => Tok::Sub(sub.encode(part).map_err(|_| missing_glyphs())?),
                (false, None) => return Err(missing_glyphs()),
            });
            rest = tail;
        }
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
        // The string operand of ' may follow the previous operator with no white space.
        code.extend_from_slice(b" T* ");
    }

    let (page_id, which, start) = (page.page, r.content, op.span.start);
    doc.edit(|tx| {
        let sub_name = match &substitute {
            Some(sub) => {
                let font = sub.write(tx)?;
                tx.add_resource(r.owner, b"Font", "PEGF", font)?
            }
            None => Vec::new(),
        };
        // Text in the substitute font goes in its own TJ, between a switch to it and back.
        let mut size = Vec::new();
        write_num(&mut size, r.size);
        let tf = |code: &mut Vec<u8>, name: &[u8]| {
            write_name(code, name);
            code.push(b' ');
            code.extend_from_slice(&size);
            code.extend_from_slice(b" Tf ");
        };
        let tj = |code: &mut Vec<u8>, toks: &[Tok]| {
            code.push(b'[');
            write_tokens(code, toks, &items, &glyphs, data);
            code.extend_from_slice(b"] TJ");
        };
        let mut from = 0;
        for (t, tok) in toks.iter().enumerate() {
            if let Tok::Sub(codes) = tok {
                if t > from {
                    tj(&mut code, &toks[from..t]);
                    code.push(b' ');
                }
                tf(&mut code, &sub_name);
                code.push(b'[');
                write_hex(&mut code, codes);
                code.extend_from_slice(b"] TJ ");
                tf(&mut code, &r.font_name);
                from = t + 1;
            }
        }
        if from < toks.len() || from == 0 {
            tj(&mut code, &toks[from..]);
        }
        let end = start + code.len();
        let mut edited = data.clone();
        edited.splice(op.span.clone(), code);
        write_content(tx, page_id, which, edited)?;

        // Read the result back: the new operations must show exactly the new text.
        let check = TextPage::extract_page(tx.pdf(), page_id)?;
        let Some(after) = check.contents.get(&which) else {
            return Err(Error::Unsupported("the edited content disappeared".into()));
        };
        let new_ops = after.ops.iter().filter(|o| (start..end).contains(&o.span.start)).count();
        let new_runs: Vec<usize> = (0..check.runs.len())
            .filter(|&k| check.runs[k].content == which && after.ops.get(check.runs[k].op).is_some_and(|o| (start..end).contains(&o.span.start)))
            .collect();
        let shown: String = new_runs.iter().flat_map(|&k| check.run_text(k)).map(|(c, _)| c).collect();
        if normalize(&shown) != normalize(new_text) {
            return Err(Error::Unsupported(format!("the edit could not be verified: the page would show {shown:?}")));
        }

        // Where the text now ends, along the line.
        let old_end = page.glyphs[r.glyphs.end - 1].quad[1];
        let new_end = new_runs
            .iter()
            .rev()
            .find_map(|&k| check.runs[k].glyphs.clone().last())
            .map_or(page.glyphs[r.glyphs.start].quad[0], |g| check.glyphs[g].quad[1]);
        let em = r.em();
        let shift = (new_end - old_end).dot(em / em.hypot());
        if let Some(data) = shift_following(page, run, &check, &after.data, new_ops, shift) {
            write_content(tx, page_id, which, data)?;
        }
        Ok(substitute.as_ref().map(|sub| Substitution {
            font: sub.name.clone(),
            exact: sub.name == strip_subset(&r.font.base_font),
            chars: missing.clone(),
        }))
    })
}

/// Moves by `shift` (page space units, along the line) the text that closely follows the edited
/// run on its line but is placed on its own: LibreOffice starts a text block at each change of
/// formatting, Word often at each word. A gap wider than an em ends the flow, so that the next
/// column of a table stays put. `check` is the page after the edit, `data` its content and
/// `new_ops` the number of operations the edited one became. Returns the new content.
fn shift_following(page: &TextPage, run: usize, check: &TextPage, data: &[u8], new_ops: usize, shift: f64) -> Option<Vec<u8>> {
    let r = &page.runs[run];
    let em = r.em();
    let len = em.hypot();
    if len < 1e-6 || shift.abs() < 0.01 * len {
        return None;
    }
    let dir = em / len;
    let origin = page.glyphs[r.glyphs.start].quad[0];
    let along = |p: Point| (p - origin).dot(dir);
    let old_ops = &page.contents.get(&r.content)?.ops;
    let shown: Vec<usize> = page.runs.iter().filter(|x| x.content == r.content).map(|x| x.op).collect();

    // Runs of the same content on this line, by position.
    let mut line: Vec<(f64, f64, usize)> = page
        .runs
        .iter()
        .enumerate()
        .filter(|(k, x)| *k != run && x.content == r.content && !x.glyphs.is_empty())
        .filter_map(|(k, x)| {
            let (s, e) = (page.glyphs[x.glyphs.start].quad[0], page.glyphs[x.glyphs.end - 1].quad[1]);
            ((s - origin).cross(dir).abs() < 0.5 * len).then(|| (along(s), along(e), k))
        })
        .collect();
    line.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut end = along(page.glyphs[r.glyphs.end - 1].quad[1]);
    let mut flow = vec![r.op];
    let mut placed = Vec::new();
    for (s, e, k) in line {
        if s < end - 0.3 * len {
            continue;
        }
        if s > end + len {
            break;
        }
        let x = &page.runs[k];
        // Text drawn where the previous operation of the flow ended moves with it.
        if !chained(old_ops, x.op, &flow, &shown) {
            placed.push(k);
        }
        flow.push(x.op);
        end = end.max(e);
    }

    let ops = &check.contents.get(&r.content)?.ops;
    let mut splices = Vec::new();
    for k in placed {
        let index = match page.runs[k].op {
            i if i > r.op => i + new_ops - 1,
            i => i,
        };
        let (Some(op), Some(now)) = (ops.get(index), check.runs.iter().find(|c| c.content == r.content && c.op == index)) else {
            continue;
        };
        // A leading TJ number moves the pen by -n/1000 of the font size, in text space.
        let inverse = now.start.inverse();
        let v = dir * shift;
        let tx = (inverse * Point::new(v.x, v.y) - inverse * Point::ORIGIN).x;
        let scale = now.size * now.h_scale;
        if scale.abs() < 1e-9 {
            continue;
        }
        let mut n = Vec::new();
        write_num(&mut n, -tx * 1000.0 / scale);
        n.push(b' ');
        match (op.operator.as_slice(), op.operands.first()) {
            (b"TJ", Some(array)) => splices.push((array.span.start + 1..array.span.start + 1, n)),
            (b"Tj", Some(string)) => {
                let mut code = vec![b'['];
                code.extend(n);
                code.extend_from_slice(&data[string.span.clone()]);
                code.extend_from_slice(b"] TJ");
                splices.push((op.span.clone(), code));
            }
            // ' and " move to the next line first: left as they are.
            _ => {}
        }
    }
    if splices.is_empty() {
        return None;
    }
    splices.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut out = data.to_vec();
    for (range, code) in splices {
        out.splice(range, code);
    }
    Some(out)
}

/// Whether operation `op` starts where an operation of `flow` left the pen: no positioning
/// operator comes between them. `shown` lists the operations that have a run.
fn chained(ops: &[Op], op: usize, flow: &[usize], shown: &[usize]) -> bool {
    if ops[op].is("'") || ops[op].is("\"") {
        return false;
    }
    for k in (0..op).rev() {
        match ops[k].operator.as_slice() {
            // Showing no glyph (an empty string, only numbers) moves the pen along the line.
            b"Tj" | b"TJ" if !shown.contains(&k) => {}
            b"Tj" | b"TJ" | b"'" | b"\"" => return flow.contains(&k),
            b"BT" | b"Td" | b"TD" | b"Tm" | b"T*" => return false,
            _ => {}
        }
    }
    false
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
    let hex = |pieces: &mut Vec<Piece>, bytes: &[u8]| match pieces.last_mut() {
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
            Tok::Sub(_) => unreachable!("text in the substitute font is written by the caller"),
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

/// Text as compared after an edit: typographic quotes are not told apart (fonts may only have
/// one form), and spaces are left out (they may be gaps, which split text between operations).
fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '’' => '\'',
            '“' | '”' => '"',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::tests::{fixture, one_page};

    fn run_text(page: &TextPage, r: usize) -> String {
        page.run_text(r).into_iter().map(|(c, _)| c).collect()
    }

    fn find_run(page: &TextPage, text: &str) -> usize {
        (0..page.runs.len()).find(|&r| run_text(page, r) == text).unwrap()
    }

    #[test]
    fn quote_operator_right_after_another_operator() {
        let mut doc = Document::open(one_page("BT /F1 12 Tf 14 TL 72 700 Td (First line)'(Second line)' ET"), None).unwrap();
        let page = TextPage::extract(&doc, 0).unwrap();
        replace_text(&mut doc, &page, find_run(&page, "Second line"), "Second LINE").unwrap();
        let after = TextPage::extract(&doc, 0).unwrap();
        let y = |text: &str| after.glyphs[after.runs[find_run(&after, text)].glyphs.start].quad[0].y;
        assert!((y("First line") - y("Second LINE") - 14.0).abs() < 0.01);
    }

    #[test]
    fn text_after_a_string_showing_nothing_moves_once() {
        let mut doc = Document::open(one_page("BT /F1 12 Tf 72 700 Td (Name:) Tj () Tj (Value) Tj ET"), None).unwrap();
        let page = TextPage::extract(&doc, 0).unwrap();
        replace_text(&mut doc, &page, find_run(&page, "Name:"), "Name and surname:").unwrap();
        let after = TextPage::extract(&doc, 0).unwrap();
        let end = after.glyphs[after.runs[find_run(&after, "Name and surname:")].glyphs.end - 1].quad[1].x;
        let start = after.glyphs[after.runs[find_run(&after, "Value")].glyphs.start].quad[0].x;
        assert!((start - end).abs() < 0.01, "Value starts at {start}, the edited text ends at {end}");
    }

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
        // An unassigned code point: no font has it.
        let err = replace_text(&mut doc, &page, run, &text.replace("Dupont", "Du\u{378}ont")).unwrap_err();
        assert!(matches!(err, Error::MissingGlyphs { ref chars, .. } if chars == &['\u{378}']), "{err}");
        assert!(!doc.is_modified());
    }

    #[test]
    fn missing_glyphs_come_from_installed_fonts() {
        if crate::embed::system_fonts().is_empty() {
            eprintln!("skipped: no installed fonts");
            return;
        }
        // 'z' and 'e' are not in these subsets: a CFF (LM Roman) and a TrueType (Liberation) font.
        for (file, old, new, missing) in [
            ("latex_type1.pdf", "Jean Dupont", "Jean Duzont", 'z'),
            ("libreoffice.pdf", "Dupont & Fils", "Dupente & Fils", 'e'),
        ] {
            let mut doc = Document::open(fixture(file), None).unwrap();
            let page = TextPage::extract(&doc, 0).unwrap();
            let run = (0..page.runs.len()).find(|&r| page.run_text(r).iter().map(|(c, _)| c).collect::<String>().contains(old)).unwrap();
            let text: String = page.run_text(run).into_iter().map(|(c, _)| c).collect();
            let sub = replace_text(&mut doc, &page, run, &text.replace(old, new)).unwrap().expect("a substitute font");
            assert_eq!(sub.chars, [missing]);
            eprintln!("{file}: {missing} from {} (exact: {})", sub.font, sub.exact);
            // The substituted characters are separate operations.
            let shown = page_text(&doc).replace('|', "");
            assert!(shown.contains(new), "{file}: {shown}");
            let bytes = doc.save().unwrap();
            let pages = crate::render::Pages::new(std::sync::Arc::new(bytes), None).unwrap();
            pages.renderer().render(0, 0.5);
            // Undo removes the font with the text.
            assert!(doc.undo());
            assert!(page_text(&doc).contains(old));
        }
    }

    #[test]
    fn following_text_on_the_line_moves_with_the_new_end() {
        let text = |page: &TextPage, r: usize| page.run_text(r).into_iter().map(|(c, _)| c).collect::<String>();
        let find = |page: &TextPage, s: &str| (0..page.runs.len()).find(|&r| text(page, r).contains(s)).unwrap();
        // The gap before ", à l'attention" (its own text block) and where the next line starts.
        let layout = |page: &TextPage| {
            let next = &page.glyphs[page.runs[find(page, "attention")].glyphs.start];
            let y = next.quad[0].y;
            let before = page.glyphs.iter().filter(|g| (g.quad[0].y - y).abs() < 1.0 && g.quad[0].x < next.quad[0].x - 0.1);
            let end = before.map(|g| g.quad[1].x).fold(f64::MIN, f64::max);
            (next.quad[0].x - end, page.glyphs[page.runs[find(page, "Total")].glyphs.start].quad[0])
        };
        let doc = Document::open(fixture("libreoffice.pdf"), None).unwrap();
        let (gap, total) = layout(&TextPage::extract(&doc, 0).unwrap());
        // Longer (with characters from an installed font when there is one), then shorter.
        let longer = if crate::embed::system_fonts().is_empty() { "Dupont & Fils et Cie" } else { "Duquesne & Filles" };
        for new in [longer, "D&F"] {
            let mut doc = Document::open(fixture("libreoffice.pdf"), None).unwrap();
            let page = TextPage::extract(&doc, 0).unwrap();
            let run = find(&page, "Dupont & Fils");
            replace_text(&mut doc, &page, run, &text(&page, run).replace("Dupont & Fils", new)).unwrap();
            let (gap_after, total_after) = layout(&TextPage::extract(&doc, 0).unwrap());
            assert!((gap_after - gap).abs() < 0.5, "{new}: gap {gap} became {gap_after}");
            assert!((total_after - total).hypot() < 0.01, "{new}: the next line moved");
        }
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
