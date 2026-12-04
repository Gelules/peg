//! The editable document: a lopdf object graph, an undo journal and the bytes handed to the
//! renderer or written to disk.

use crate::{Error, Result};
use lopdf::xref::XrefEntry;
use lopdf::{Dictionary, IncrementalDocument, LoadOptions, Object, ObjectId, Stream};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::sync::Arc;

/// One object before and after an edit (`None` = absent).
#[derive(Clone)]
struct Change {
    id: ObjectId,
    before: Option<Object>,
    after: Option<Object>,
}

pub struct Document {
    pdf: lopdf::Document,
    original: Arc<Vec<u8>>,
    password: Option<String>,
    /// Skeleton of the loaded revision (trailer, xref kind, encryption) for incremental updates.
    base: lopdf::Document,
    fragile: bool,
    pages: Vec<ObjectId>,
    /// Objects touched since loading: what an incremental update must contain.
    dirty: BTreeSet<ObjectId>,
    undo: Vec<Vec<Change>>,
    redo: Vec<Vec<Change>>,
    version: u64,
    saved_version: u64,
    bytes: Option<Arc<Vec<u8>>>,
}

impl Document {
    /// Opens a PDF. Fails with [`Error::PasswordRequired`] when a (correct) password is needed.
    pub fn open(bytes: Vec<u8>, password: Option<&str>) -> Result<Self> {
        let options = || {
            let mut o = LoadOptions::default();
            o.password = password.map(str::to_owned);
            o
        };
        let pdf = lopdf::Document::load_mem_with_options(&bytes, options()).map_err(|e| match e {
            lopdf::Error::InvalidPassword => Error::PasswordRequired,
            e => Error::Pdf(e),
        })?;
        if pdf.is_encrypted() {
            return Err(Error::PasswordRequired);
        }
        // Lenient loading can silently skip objects it cannot parse; saving such a document
        // in full would lose them, so it is only ever saved as an incremental update.
        let strict_ok = lopdf::Document::load_mem_with_options(&bytes, LoadOptions { strict: true, ..options() }).is_ok();
        let fragile = !strict_ok || lost_objects(&pdf) || (pdf.was_encrypted() && has_undecodable_flate(&pdf));

        let mut base = lopdf::Document::new();
        base.trailer = pdf.trailer.clone();
        base.reference_table.cross_reference_type = pdf.reference_table.cross_reference_type;
        base.max_id = pdf.max_id;
        base.xref_start = pdf.xref_start;
        base.encryption_state = pdf.encryption_state.clone();

        // Like the renderer: each page once, and only pages that exist.
        let mut seen = BTreeSet::new();
        let pages = pdf.page_iter().filter(|id| pdf.get_dictionary(*id).is_ok() && seen.insert(*id)).collect();
        Ok(Self {
            pdf,
            original: Arc::new(bytes),
            password: password.map(str::to_owned),
            base,
            fragile,
            pages,
            dirty: BTreeSet::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            version: 0,
            saved_version: 0,
            bytes: None,
        })
    }

    /// The password the document was opened with, needed again to render it.
    pub fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Incremented by every change, undo and redo.
    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn is_modified(&self) -> bool {
        self.version != self.saved_version
    }

    /// The file could not be read completely: it is saved as an incremental update, which keeps
    /// every original byte (and so the replaced text, recoverable by tools).
    pub fn is_fragile(&self) -> bool {
        self.fragile
    }

    /// Whether the document carries digital signatures, which any edit invalidates.
    pub fn is_signed(&self) -> bool {
        let root = self.pdf.trailer.get_deref(b"Root", &self.pdf).and_then(Object::as_dict);
        let form = root.and_then(|r| r.get_deref(b"AcroForm", &self.pdf)).and_then(Object::as_dict);
        form.and_then(|f| f.get_deref(b"SigFlags", &self.pdf)).and_then(Object::as_i64).is_ok_and(|f| f & 1 != 0)
    }

    /// Current state as PDF bytes, for rendering: the original file plus an incremental update.
    pub fn bytes(&mut self) -> Result<Arc<Vec<u8>>> {
        if let Some(b) = &self.bytes {
            return Ok(b.clone());
        }
        let b = if self.dirty.is_empty() { self.original.clone() } else { Arc::new(self.incremental()?) };
        self.bytes = Some(b.clone());
        Ok(b)
    }

    /// Bytes to write to disk: a full rewrite without unreferenced objects (so replaced text is
    /// really gone), or an incremental update for fragile documents. Call
    /// [`Document::mark_saved`] once they are safely written.
    pub fn save(&mut self) -> Result<Vec<u8>> {
        let out = if self.fragile {
            self.bytes()?.as_ref().clone()
        } else {
            let mut doc = self.pdf.clone();
            doc.prune_objects();
            if let Some(state) = doc.encryption_state.clone() {
                doc.encrypt(&state)?;
            }
            let mut out = Vec::new();
            doc.save_to(&mut out)?;
            out
        };
        Ok(out)
    }

    pub fn mark_saved(&mut self) {
        self.saved_version = self.version;
    }

    fn incremental(&self) -> Result<Vec<u8>> {
        let mut inc = IncrementalDocument::create_from(self.original.as_ref().clone(), self.base.clone());
        for id in &self.dirty {
            if let Some(obj) = self.pdf.objects.get(id) {
                inc.new_document.objects.insert(*id, obj.clone());
            }
        }
        inc.new_document.max_id = self.pdf.max_id;
        let mut out = Vec::new();
        inc.save_to(&mut out)?;
        Ok(out)
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(changes) = self.undo.pop() else { return false };
        for c in changes.iter().rev() {
            self.put(c.id, c.before.clone());
        }
        self.redo.push(changes);
        self.changed();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(changes) = self.redo.pop() else { return false };
        for c in &changes {
            self.put(c.id, c.after.clone());
        }
        self.undo.push(changes);
        self.changed();
        true
    }

    fn put(&mut self, id: ObjectId, obj: Option<Object>) {
        match obj {
            Some(o) => self.pdf.objects.insert(id, o),
            None => self.pdf.objects.remove(&id),
        };
    }

    fn changed(&mut self) {
        self.version += 1;
        self.bytes = None;
    }

    /// Runs an edit as one undoable step. On error every change is rolled back.
    pub(crate) fn edit<R>(&mut self, f: impl FnOnce(&mut Tx<'_>) -> Result<R>) -> Result<R> {
        let mut tx = Tx { pdf: &mut self.pdf, before: BTreeMap::new() };
        let result = f(&mut tx);
        let before = tx.before;
        if result.is_err() {
            for (id, obj) in before {
                self.put(id, obj);
            }
            return result;
        }
        let changes: Vec<Change> = before
            .into_iter()
            .map(|(id, before)| Change { id, after: self.pdf.objects.get(&id).cloned(), before })
            .filter(|c| c.before != c.after)
            .collect();
        if !changes.is_empty() {
            self.dirty.extend(changes.iter().map(|c| c.id));
            self.undo.push(changes);
            self.redo.clear();
            self.changed();
        }
        result
    }

    pub(crate) fn pdf(&self) -> &lopdf::Document {
        &self.pdf
    }

    pub(crate) fn page_id(&self, index: usize) -> Result<ObjectId> {
        self.pages.get(index).copied().ok_or_else(|| Error::Unsupported(format!("no page {}", index + 1)))
    }
}

/// Journaled access to the objects during an edit: the first touch of an object records its
/// previous value.
pub(crate) struct Tx<'a> {
    pdf: &'a mut lopdf::Document,
    before: BTreeMap<ObjectId, Option<Object>>,
}

impl Tx<'_> {
    pub fn pdf(&self) -> &lopdf::Document {
        self.pdf
    }

    pub fn get_mut(&mut self, id: ObjectId) -> Result<&mut Object> {
        self.touch(id);
        Ok(self.pdf.get_object_mut(id)?)
    }

    pub fn add(&mut self, obj: impl Into<Object>) -> ObjectId {
        let id = self.pdf.add_object(obj);
        self.before.entry(id).or_insert(None);
        id
    }

    fn touch(&mut self, id: ObjectId) {
        if !self.before.contains_key(&id) {
            self.before.insert(id, self.pdf.objects.get(&id).cloned());
        }
    }

    /// Registers `target` under a fresh `prefix<n>` name in the `category` (Font, XObject,
    /// ExtGState) of `owner`'s resources and returns the name. `owner` is a page or a form
    /// XObject. Only a new key is added, so a resource dictionary shared with other pages
    /// can be extended in place.
    pub fn add_resource(&mut self, owner: ObjectId, category: &[u8], prefix: &str, target: ObjectId) -> Result<Vec<u8>> {
        let is_page = matches!(self.pdf.get_object(owner)?, Object::Dictionary(_));
        // Make sure `owner` has its own /Resources entry (pages may inherit it).
        if !owner_dict(self.pdf.get_object(owner)?)?.has(b"Resources") {
            if !is_page {
                return Err(Error::Unsupported("form XObject without resources".into()));
            }
            let inherited = inherited(self.pdf, owner, b"Resources").cloned().unwrap_or(Object::Dictionary(Dictionary::new()));
            let inherited = match inherited {
                Object::Reference(id) => Object::Reference(id),
                other => other,
            };
            owner_dict_mut(self.get_mut(owner)?)?.set("Resources", inherited);
        }
        // Follow references down to the category dictionary, creating it inline if missing.
        let res_holder = match owner_dict(self.pdf.get_object(owner)?)?.get(b"Resources")? {
            Object::Reference(id) => *id,
            _ => owner,
        };
        let cat_ref = {
            let res = resources_of(self.pdf.get_object(res_holder)?, res_holder == owner)?;
            match res.get(category) {
                Ok(Object::Reference(id)) => Some(*id),
                _ => None,
            }
        };
        let name = {
            let cat: Option<&Dictionary> = match cat_ref {
                Some(id) => Some(self.pdf.get_dictionary(id)?),
                None => resources_of(self.pdf.get_object(res_holder)?, res_holder == owner)?.get(category).and_then(Object::as_dict).ok(),
            };
            (1..).map(|n| format!("{prefix}{n}").into_bytes()).find(|n| cat.is_none_or(|c| !c.has(n))).unwrap()
        };
        match cat_ref {
            Some(id) => self.get_mut(id)?.as_dict_mut()?.set(name.clone(), Object::Reference(target)),
            None => {
                let res = resources_of_mut(self.get_mut(res_holder)?, res_holder == owner)?;
                if !res.get(category).is_ok_and(|c| c.as_dict().is_ok()) {
                    res.set(category.to_vec(), Dictionary::new());
                }
                res.get_mut(category)?.as_dict_mut()?.set(name.clone(), Object::Reference(target));
            }
        }
        Ok(name)
    }
}

/// The dictionary of a page (a dictionary) or of a form XObject (a stream).
fn owner_dict(obj: &Object) -> Result<&Dictionary> {
    match obj {
        Object::Dictionary(d) => Ok(d),
        Object::Stream(s) => Ok(&s.dict),
        _ => Err(Error::Unsupported("not a page or form".into())),
    }
}

fn owner_dict_mut(obj: &mut Object) -> Result<&mut Dictionary> {
    match obj {
        Object::Dictionary(d) => Ok(d),
        Object::Stream(s) => Ok(&mut s.dict),
        _ => Err(Error::Unsupported("not a page or form".into())),
    }
}

/// The resource dictionary held by `obj`: its /Resources entry when `obj` is the page or form
/// itself, else `obj` is the referenced resource dictionary.
fn resources_of(obj: &Object, is_owner: bool) -> Result<&Dictionary> {
    if is_owner { Ok(owner_dict(obj)?.get(b"Resources")?.as_dict()?) } else { Ok(obj.as_dict()?) }
}

fn resources_of_mut(obj: &mut Object, is_owner: bool) -> Result<&mut Dictionary> {
    if is_owner { Ok(owner_dict_mut(obj)?.get_mut(b"Resources")?.as_dict_mut()?) } else { Ok(obj.as_dict_mut()?) }
}

/// An attribute of a page node, looked up through /Parent (Resources, MediaBox, CropBox, Rotate).
pub(crate) fn inherited<'a>(pdf: &'a lopdf::Document, page: ObjectId, key: &[u8]) -> Option<&'a Object> {
    let mut node = pdf.get_dictionary(page).ok()?;
    for _ in 0..64 {
        if let Ok(v) = node.get(key) {
            return Some(v);
        }
        node = node.get_deref(b"Parent", pdf).and_then(Object::as_dict).ok()?;
    }
    None
}

/// Decoded data of a stream. Flate is decoded strictly: a corrupt stream is an error instead of
/// lopdf's silent truncation, so an edit never rewrites a stream that was only partly read.
pub(crate) fn stream_data(stream: &Stream) -> Result<Vec<u8>> {
    let filters: Vec<&[u8]> = match stream.dict.get(b"Filter") {
        Ok(Object::Name(n)) => vec![n.as_slice()],
        Ok(Object::Array(a)) => a.iter().filter_map(|o| o.as_name().ok()).collect(),
        _ => vec![],
    };
    if filters.is_empty() {
        return Ok(stream.content.clone());
    }
    let predictor = stream.dict.get(b"DecodeParms").is_ok();
    if filters == [b"FlateDecode".as_slice()] && !predictor {
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(stream.content.as_slice())
            .read_to_end(&mut out)
            .map_err(|e| Error::Unsupported(format!("damaged stream: {e}")))?;
        return Ok(out);
    }
    Ok(stream.decompressed_content()?)
}

/// Whether some Flate stream fails to inflate (lopdf leaves undecryptable data in place).
fn has_undecodable_flate(pdf: &lopdf::Document) -> bool {
    pdf.objects.values().filter_map(|o| o.as_stream().ok()).any(|s| {
        s.filters().is_ok_and(|f| f.first() == Some(&&b"FlateDecode"[..]))
            // A wrong key fails at the zlib header: the first MiB tells, and nothing is kept.
            && std::io::copy(&mut flate2::read::ZlibDecoder::new(s.content.as_slice()).take(1 << 20), &mut std::io::sink()).is_err()
    })
}

/// Whether lopdf dropped objects that the cross-reference table lists, or left a stream unread
/// (a /Length that does not resolve). It does so silently, even in strict mode, for encrypted
/// files.
fn lost_objects(pdf: &lopdf::Document) -> bool {
    let loaded: BTreeSet<u32> = pdf.objects.keys().map(|id| id.0).collect();
    let encrypt = pdf.encryption_state.as_ref().and_then(|s| s.encrypt_object_id()).map(|id| id.0);
    let listed = |(n, e): (&u32, &XrefEntry)| matches!(e, XrefEntry::Normal { .. } | XrefEntry::Compressed { .. }) && Some(*n) != encrypt;
    pdf.reference_table.entries.iter().any(|entry| listed(entry) && !loaded.contains(entry.0))
        || pdf.objects.values().any(|o| o.as_stream().is_ok_and(|s| s.start_position.is_some() && s.content.is_empty()))
}

/// A page's content streams decoded and joined with a newline (ISO 32000-1, 7.8.2).
pub(crate) fn page_content(pdf: &lopdf::Document, page: ObjectId) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for id in pdf.get_page_contents(page) {
        out.extend(stream_data(pdf.get_object(id)?.as_stream()?)?);
        out.push(b'\n');
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// A PDF file of these objects, numbered from 1; the first one is the catalog.
    pub(crate) fn pdf_file(objects: &[&str]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).bytes());
        }
        let (xref, size) = (out.len(), objects.len() + 1);
        out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
        for o in offsets {
            out.extend(format!("{o:010} 00000 n \n").bytes());
        }
        out.extend(format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").bytes());
        out
    }

    pub(crate) fn stream(dict: &str, data: &str) -> String {
        format!("<< {dict} /Length {} >>\nstream\n{data}\nendstream", data.len())
    }

    /// A one-page PDF with this content, where /F1 is Helvetica (not embedded).
    pub(crate) fn one_page(content: &str) -> Vec<u8> {
        pdf_file(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
            &stream("", content),
        ])
    }

    #[test]
    fn damaged_files_are_saved_incrementally() {
        for name in ["image_only.pdf", "latex_type1.pdf", "libreoffice.pdf", "lualatex_cff.pdf", "lualatex_otf.pdf", "std14_nonembedded.pdf"] {
            assert!(!Document::open(fixture(name), None).unwrap().is_fragile(), "{name}");
        }
        // The content's /Length is an object that does not exist: lopdf leaves the stream empty.
        let file = pdf_file(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>",
            "<< /Length 99 0 R >>\nstream\n0 0 100 100 re f\nendstream",
        ]);
        assert!(Document::open(file, None).unwrap().is_fragile());
    }

    #[test]
    fn pages_are_listed_once_and_only_if_they_exist() {
        for kids in ["3 0 R 3 0 R 4 0 R", "3 0 R 99 0 R 4 0 R"] {
            let file = pdf_file(&[
                "<< /Type /Catalog /Pages 2 0 R >>",
                &format!("<< /Type /Pages /Kids [{kids}] /Count 3 >>"),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] >>",
            ]);
            let doc = Document::open(file.clone(), None).unwrap();
            // The same pages as the renderer shows.
            assert_eq!(doc.page_count(), crate::render::Pages::new(Arc::new(file), None).unwrap().len(), "{kids}");
            assert_eq!(doc.page_id(1).unwrap(), (4, 0), "{kids}");
        }
    }

    #[test]
    fn edit_undo_redo_and_bytes() {
        let mut doc = Document::open(fixture("libreoffice.pdf"), None).unwrap();
        assert!(!doc.is_fragile());
        let original = doc.bytes().unwrap();
        let page = doc.page_id(0).unwrap();
        let id = doc.edit(|tx| Ok(tx.add(Stream::new(Dictionary::new(), b"q Q".to_vec())))).unwrap();
        doc.edit(|tx| tx.add_resource(page, b"XObject", "PEGX", id)).unwrap();
        assert!(doc.is_modified());
        let edited = doc.bytes().unwrap();
        assert!(edited.len() > original.len() && edited.starts_with(&original));
        // The incremental update parses and carries the new resource.
        let reread = lopdf::Document::load_mem(&edited).unwrap();
        let (inline, ids) = reread.get_page_resources(reread.page_iter().next().unwrap()).unwrap();
        let has = |d: &Dictionary| d.get(b"XObject").and_then(Object::as_dict).is_ok_and(|x| x.has(b"PEGX1"));
        assert!(inline.is_some_and(has) || ids.iter().any(|id| reread.get_dictionary(*id).is_ok_and(has)));

        assert!(doc.undo() && doc.undo());
        assert!(doc.pdf().get_object(id).is_err());
        assert!(doc.redo());
        assert!(doc.pdf().get_object(id).is_ok());
        let saved = doc.save().unwrap();
        assert!(doc.is_modified());
        doc.mark_saved();
        assert!(!doc.is_modified());
        assert!(lopdf::Document::load_mem(&saved).is_ok());
    }

    #[test]
    fn failed_edit_rolls_back() {
        let mut doc = Document::open(fixture("libreoffice.pdf"), None).unwrap();
        let before = doc.pdf().objects.len();
        let r: Result<()> = doc.edit(|tx| {
            tx.add(Object::Null);
            Err(Error::Unsupported("test".into()))
        });
        assert!(r.is_err());
        assert_eq!(doc.pdf().objects.len(), before);
        assert!(!doc.can_undo() && !doc.is_modified());
    }
}
