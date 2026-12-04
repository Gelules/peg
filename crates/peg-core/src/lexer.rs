//! Tokenizer for PDF content streams (ISO 32000-1, 7.2 and 7.8) that keeps the byte span of
//! every operand and operation. Edits splice one operation and leave every other byte as is.

use std::ops::Range;

#[derive(Debug, Clone, PartialEq)]
pub enum Operand {
    Num(f64),
    /// Name without the leading `/`, `#xx` escapes decoded.
    Name(Vec<u8>),
    /// Decoded bytes of a literal or hexadecimal string.
    Str(Vec<u8>),
    Bool(bool),
    Null,
    Array(Vec<Item>),
    Dict(Vec<(Vec<u8>, Item)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub value: Operand,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Op {
    /// Operator keyword, e.g. `TJ`. A whole inline image is one op named `BI`.
    pub operator: Vec<u8>,
    pub operands: Vec<Item>,
    /// From the first operand to the end of the operator.
    pub span: Range<usize>,
}

impl Op {
    pub fn is(&self, operator: &str) -> bool {
        self.operator == operator.as_bytes()
    }

    pub fn num(&self, i: usize) -> Option<f64> {
        match self.operands.get(i)?.value {
            Operand::Num(n) => Some(n),
            _ => None,
        }
    }

    pub fn name(&self, i: usize) -> Option<&[u8]> {
        match &self.operands.get(i)?.value {
            Operand::Name(n) => Some(n),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Parsed {
    pub ops: Vec<Op>,
    /// Number of syntax errors that were skipped. A stream with errors must not be rewritten.
    pub errors: usize,
}

fn is_ws(b: u8) -> bool {
    matches!(b, 0 | b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn is_delim(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

fn is_regular(b: u8) -> bool {
    !is_ws(b) && !is_delim(b)
}

enum Tok {
    Num(f64),
    Name(Vec<u8>),
    Str(Vec<u8>),
    ArrayOpen,
    ArrayClose,
    DictOpen,
    DictClose,
    Keyword,
    Error,
}

struct Lexer<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Lexer<'_> {
    fn skip_ws_and_comments(&mut self) {
        while let Some(&b) = self.data.get(self.pos) {
            if is_ws(b) {
                self.pos += 1;
            } else if b == b'%' {
                while self.data.get(self.pos).is_some_and(|&b| b != b'\n' && b != b'\r') {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    /// Next token and its span, or None at the end of data.
    fn next(&mut self) -> Option<(Tok, Range<usize>)> {
        self.skip_ws_and_comments();
        let start = self.pos;
        let b = *self.data.get(start)?;
        self.pos += 1;
        let tok = match b {
            b'(' => self.literal_string(),
            b'<' if self.data.get(self.pos) == Some(&b'<') => {
                self.pos += 1;
                Tok::DictOpen
            }
            b'<' => self.hex_string(),
            b'>' if self.data.get(self.pos) == Some(&b'>') => {
                self.pos += 1;
                Tok::DictClose
            }
            b'[' => Tok::ArrayOpen,
            b']' => Tok::ArrayClose,
            b'/' => Tok::Name(self.name()),
            b')' | b'>' | b'{' | b'}' => Tok::Error,
            _ => {
                while self.data.get(self.pos).copied().is_some_and(is_regular) {
                    self.pos += 1;
                }
                match parse_number(&self.data[start..self.pos]) {
                    Some(n) => Tok::Num(n),
                    None => Tok::Keyword,
                }
            }
        };
        Some((tok, start..self.pos))
    }

    fn literal_string(&mut self) -> Tok {
        let mut out = Vec::new();
        let mut depth = 1;
        while let Some(&b) = self.data.get(self.pos) {
            self.pos += 1;
            match b {
                b'\\' => {
                    let Some(&e) = self.data.get(self.pos) else { break };
                    self.pos += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'0'..=b'7' => {
                            let mut v = (e - b'0') as u32;
                            for _ in 0..2 {
                                match self.data.get(self.pos) {
                                    Some(&d @ b'0'..=b'7') => {
                                        v = v * 8 + (d - b'0') as u32;
                                        self.pos += 1;
                                    }
                                    _ => break,
                                }
                            }
                            out.push(v as u8);
                        }
                        // Line continuation.
                        b'\r' => {
                            if self.data.get(self.pos) == Some(&b'\n') {
                                self.pos += 1;
                            }
                        }
                        b'\n' => {}
                        _ => out.push(e),
                    }
                }
                b'(' => {
                    depth += 1;
                    out.push(b);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Tok::Str(out);
                    }
                    out.push(b);
                }
                // An unescaped end of line is read as a single \n.
                b'\r' => {
                    if self.data.get(self.pos) == Some(&b'\n') {
                        self.pos += 1;
                    }
                    out.push(b'\n');
                }
                _ => out.push(b),
            }
        }
        Tok::Error
    }

    fn hex_string(&mut self) -> Tok {
        let mut out = Vec::new();
        let mut high: Option<u8> = None;
        while let Some(&b) = self.data.get(self.pos) {
            self.pos += 1;
            let v = match b {
                b'>' => {
                    if let Some(h) = high {
                        out.push(h << 4);
                    }
                    return Tok::Str(out);
                }
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ if is_ws(b) => continue,
                _ => return Tok::Error,
            };
            match high.take() {
                Some(h) => out.push(h << 4 | v),
                None => high = Some(v),
            }
        }
        Tok::Error
    }

    fn name(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(&b) = self.data.get(self.pos) {
            if !is_regular(b) {
                break;
            }
            self.pos += 1;
            if b == b'#' {
                let hex = self.data.get(self.pos..self.pos + 2);
                if let Some(v) = hex.and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    out.push(v);
                    self.pos += 2;
                    continue;
                }
            }
            out.push(b);
        }
        out
    }

    /// After `ID`: skips the image data and returns the end offset of `EI`, or None.
    fn inline_image_data(&mut self, dict: &[(Vec<u8>, Item)]) -> Option<usize> {
        // One white-space byte separates ID from the data.
        self.pos += 1;
        let data_start = self.pos;
        if let Some(mut p) = unfiltered_image_len(dict).and_then(|len| data_start.checked_add(len)).filter(|&p| p <= self.data.len()) {
            while self.data.get(p).copied().is_some_and(is_ws) {
                p += 1;
            }
            if self.data.get(p..p + 2) == Some(b"EI") && self.data.get(p + 2).is_none_or(|&b| !is_regular(b)) {
                self.pos = p + 2;
                return Some(self.pos);
            }
        }
        // Filtered data: find "EI" between white space and a non-regular byte (pdf.js does the same).
        let mut p = data_start;
        while p + 2 <= self.data.len() {
            if &self.data[p..p + 2] == b"EI"
                && p > data_start
                && is_ws(self.data[p - 1])
                && self.data.get(p + 2).is_none_or(|&b| !is_regular(b))
            {
                self.pos = p + 2;
                return Some(self.pos);
            }
            p += 1;
        }
        None
    }
}

/// Byte length of an inline image without filter, if it can be computed from its dictionary.
fn unfiltered_image_len(dict: &[(Vec<u8>, Item)]) -> Option<usize> {
    let get = |short: &[u8], long: &[u8]| dict.iter().find(|(k, _)| k == short || k == long).map(|(_, v)| &v.value);
    if get(b"F", b"Filter").is_some() {
        return None;
    }
    let num = |short: &[u8], long: &[u8]| match get(short, long) {
        Some(Operand::Num(n)) if *n >= 0.0 => Some(*n as usize),
        _ => None,
    };
    let (w, h) = (num(b"W", b"Width")?, num(b"H", b"Height")?);
    let mask = matches!(get(b"IM", b"ImageMask"), Some(Operand::Bool(true)));
    let (comps, bpc) = if mask {
        (1, 1)
    } else {
        let comps = match get(b"CS", b"ColorSpace")? {
            Operand::Name(n) => match n.as_slice() {
                b"G" | b"DeviceGray" => 1,
                b"RGB" | b"DeviceRGB" => 3,
                b"CMYK" | b"DeviceCMYK" => 4,
                _ => return None,
            },
            Operand::Array(a) if matches!(a.first().map(|i| &i.value), Some(Operand::Name(n)) if n == b"I" || n == b"Indexed") => 1,
            _ => return None,
        };
        (comps, num(b"BPC", b"BitsPerComponent")?)
    };
    h.checked_mul(w.checked_mul(comps)?.checked_mul(bpc)?.div_ceil(8))
}

fn parse_number(s: &[u8]) -> Option<f64> {
    // Some writers emit doubled signs ("--5"); read them as one.
    let neg = s.first() == Some(&b'-');
    let digits = &s[s.iter().position(|&b| b != b'-' && b != b'+').unwrap_or(s.len())..];
    let dots = digits.iter().filter(|&&b| b == b'.').count();
    if digits.is_empty() || digits == b"." || dots > 1 || !digits.iter().all(|&b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let v: f64 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    Some(if neg { -v } else { v })
}

/// Arrays and dictionaries nested deeper than this are syntax errors.
const MAX_DEPTH: usize = 64;

/// Parses a content stream into operations.
pub fn parse(data: &[u8]) -> Parsed {
    let mut lx = Lexer { data, pos: 0 };
    let mut parsed = Parsed::default();
    let mut operands: Vec<Item> = Vec::new();
    // Open arrays and dictionaries: (start offset, items, is_dict).
    let mut stack: Vec<(usize, Vec<Item>, bool)> = Vec::new();

    while let Some((tok, span)) = lx.next() {
        let value = match tok {
            Tok::Num(n) => Operand::Num(n),
            Tok::Name(n) => Operand::Name(n),
            Tok::Str(s) => Operand::Str(s),
            Tok::ArrayOpen | Tok::DictOpen => {
                // Deeper nesting is malformed, and dropping a deep tree would overflow the stack.
                if stack.len() >= MAX_DEPTH {
                    parsed.errors += 1;
                    continue;
                }
                stack.push((span.start, Vec::new(), matches!(tok, Tok::DictOpen)));
                continue;
            }
            Tok::ArrayClose | Tok::DictClose => {
                let closes_dict = matches!(tok, Tok::DictClose);
                match stack.pop() {
                    Some((start, items, is_dict)) if is_dict == closes_dict => {
                        let value = if is_dict {
                            match pairs(items) {
                                Some(d) => Operand::Dict(d),
                                None => {
                                    parsed.errors += 1;
                                    continue;
                                }
                            }
                        } else {
                            Operand::Array(items)
                        };
                        push(&mut stack, &mut operands, Item { value, span: start..span.end });
                    }
                    other => {
                        parsed.errors += 1;
                        stack.extend(other);
                    }
                }
                continue;
            }
            Tok::Error => {
                parsed.errors += 1;
                continue;
            }
            Tok::Keyword => match &data[span.clone()] {
                b"true" => Operand::Bool(true),
                b"false" => Operand::Bool(false),
                b"null" => Operand::Null,
                word => {
                    if !stack.is_empty() {
                        // An operator inside an array or a dictionary: drop the open containers.
                        parsed.errors += 1;
                        stack.clear();
                    }
                    if word == b"BI" {
                        match inline_image(&mut lx, span.start) {
                            Some(op) => parsed.ops.push(op),
                            None => parsed.errors += 1,
                        }
                        operands.clear();
                    } else {
                        let start = operands.first().map_or(span.start, |o| o.span.start);
                        parsed.ops.push(Op { operator: word.to_vec(), operands: std::mem::take(&mut operands), span: start..span.end });
                    }
                    continue;
                }
            },
        };
        push(&mut stack, &mut operands, Item { value, span });
    }
    if !stack.is_empty() || !operands.is_empty() {
        parsed.errors += 1;
    }
    parsed
}

fn push(stack: &mut [(usize, Vec<Item>, bool)], operands: &mut Vec<Item>, item: Item) {
    match stack.last_mut() {
        Some((_, items, _)) => items.push(item),
        None => operands.push(item),
    }
}

fn pairs(items: Vec<Item>) -> Option<Vec<(Vec<u8>, Item)>> {
    if items.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut it = items.into_iter();
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        let Operand::Name(k) = k.value else { return None };
        out.push((k, v));
    }
    Some(out)
}

/// `BI <key value>... ID <data> EI` as one op whose operands are the dictionary entries.
fn inline_image(lx: &mut Lexer<'_>, start: usize) -> Option<Op> {
    let mut entries: Vec<Item> = Vec::new();
    let mut stack: Vec<(usize, Vec<Item>, bool)> = Vec::new();
    loop {
        let (tok, span) = lx.next()?;
        let value = match tok {
            Tok::Keyword if stack.is_empty() && &lx.data[span.clone()] == b"ID" => break,
            Tok::Keyword => match &lx.data[span.clone()] {
                b"true" => Operand::Bool(true),
                b"false" => Operand::Bool(false),
                b"null" => Operand::Null,
                _ => return None,
            },
            Tok::Num(n) => Operand::Num(n),
            Tok::Name(n) => Operand::Name(n),
            Tok::Str(s) => Operand::Str(s),
            Tok::ArrayOpen | Tok::DictOpen if stack.len() >= MAX_DEPTH => return None,
            Tok::ArrayOpen | Tok::DictOpen => {
                stack.push((span.start, Vec::new(), matches!(tok, Tok::DictOpen)));
                continue;
            }
            Tok::ArrayClose | Tok::DictClose => {
                let (s, items, is_dict) = stack.pop()?;
                let value = if is_dict { Operand::Dict(pairs(items)?) } else { Operand::Array(items) };
                push(&mut stack, &mut entries, Item { value, span: s..span.end });
                continue;
            }
            Tok::Error => return None,
        };
        push(&mut stack, &mut entries, Item { value, span });
    }
    let dict = pairs(entries.clone())?;
    let end = lx.inline_image_data(&dict)?;
    Some(Op { operator: b"BI".to_vec(), operands: entries, span: start..end })
}

/// Appends a PDF number. PDF has no exponent notation, so never let Rust print one.
pub fn write_num(out: &mut Vec<u8>, v: f64) {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        out.extend_from_slice((v as i64).to_string().as_bytes());
        return;
    }
    let s = format!("{v:.5}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    out.extend_from_slice(if s == "-0" { "0" } else { s }.as_bytes());
}

pub fn write_hex(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'<');
    for b in bytes {
        out.extend_from_slice(format!("{b:02X}").as_bytes());
    }
    out.push(b'>');
}

pub fn write_name(out: &mut Vec<u8>, name: &[u8]) {
    out.push(b'/');
    for &b in name {
        if is_regular(b) && b != b'#' && (b'!'..=b'~').contains(&b) {
            out.push(b);
        } else {
            out.extend_from_slice(format!("#{b:02X}").as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_nesting_and_image_sizes() {
        // Dropping a deep tree of operands would overflow the stack.
        let deep = [b"[".repeat(100_000), b"]".repeat(100_000)].concat();
        assert!(parse(&deep).errors > 0);
        // Sizes that overflow are not used to skip image data.
        for data in [&b"BI /W 99999999999999999999 /H 1 /CS /G /BPC 8 ID x EI Q"[..], b"BI /W 1 /H 1 /CS /G /BPC 8 ID x EI BI /W 2765 /H 6671516844017921 /CS /G /BPC 8 ID zz EI Q"] {
            let ops = parse(data).ops;
            assert_eq!(ops.last().map(|o| o.operator.as_slice()), Some(&b"Q"[..]));
        }
    }

    fn ops(data: &[u8]) -> Vec<Op> {
        let p = parse(data);
        assert_eq!(p.errors, 0, "unexpected syntax errors in {:?}", String::from_utf8_lossy(data));
        p.ops
    }

    #[test]
    fn spans_cover_whole_operations() {
        let data = b"BT /F1 12 Tf 72 712 Td [(Hel) -20.5 (lo)] TJ ET";
        let ops = ops(data);
        let text: Vec<&[u8]> = ops.iter().map(|o| &data[o.span.clone()]).collect();
        assert_eq!(text, [&b"BT"[..], b"/F1 12 Tf", b"72 712 Td", b"[(Hel) -20.5 (lo)] TJ", b"ET"]);
        let Operand::Array(items) = &ops[3].operands[0].value else { panic!() };
        assert_eq!(items.len(), 3);
        assert_eq!(&data[items[1].span.clone()], b"-20.5");
        assert_eq!(items[1].value, Operand::Num(-20.5));
    }

    #[test]
    fn literal_string_escapes_and_nesting() {
        let ops = ops(b"(a\\(b\\)c (nested) \\101\\0\\\\ \\\nx\r\ny) Tj");
        assert_eq!(ops[0].operands[0].value, Operand::Str(b"a(b)c (nested) A\0\\ x\ny".to_vec()));
    }

    #[test]
    fn hex_strings_and_names() {
        let ops = ops(b"<48 65 6C 6C 6F 2> Tj /F#231 1 Tf");
        assert_eq!(ops[0].operands[0].value, Operand::Str(b"Hello ".to_vec()));
        assert_eq!(ops[1].name(0), Some(&b"F#1"[..]));
    }

    #[test]
    fn dict_operands_comments_and_quotes() {
        let data = b"/Span <</ActualText (x) /MCID 3>> BDC % comment\n1 2 (s) \" EMC";
        let ops = ops(data);
        assert_eq!(ops.len(), 3);
        assert!(matches!(&ops[0].operands[1].value, Operand::Dict(d) if d.len() == 2));
        assert!(ops[1].is("\""));
        assert_eq!(ops[1].operands.len(), 3);
    }

    #[test]
    fn inline_images() {
        // Unfiltered 2x2 gray image whose data contains "EI".
        let data = b"q BI /W 2 /H 2 /CS /G /BPC 8 ID \nE I EI Q";
        let ops = ops(data);
        assert_eq!(ops.len(), 3);
        assert!(ops[1].is("BI"));
        assert_eq!(&data[ops[1].span.clone()], &b"BI /W 2 /H 2 /CS /G /BPC 8 ID \nE I EI"[..]);
        // Filtered: scan for EI.
        let filtered = super::parse(b"BI /W 1 /H 1 /CS /RGB /BPC 8 /F /AHx ID 00FF00> EI 1 0 0 rg").ops;
        assert_eq!(filtered.len(), 2);
        assert!(filtered[1].is("rg"));
    }

    #[test]
    fn errors_are_counted_not_fatal() {
        let p = parse(b"q ] 1 0 0 rg (unterminated");
        assert!(p.errors > 0);
        assert!(p.ops.iter().any(|o| o.is("rg")));
    }

    #[test]
    fn number_formatting_has_no_exponent() {
        let mut out = Vec::new();
        for v in [1.0, -2.5, 1e-7, 0.123456789, 1e20, -0.000001] {
            write_num(&mut out, v);
            out.push(b' ');
        }
        assert_eq!(String::from_utf8(out).unwrap(), "1 -2.5 0 0.12346 100000000000000000000 0 ");
    }
}
