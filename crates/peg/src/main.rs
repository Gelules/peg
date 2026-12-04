//! PEG (PDF Editor by Gélules): a free PDF editor.

mod i18n;
mod worker;

use eframe::egui::{self, Color32, Key, KeyboardShortcut, Modifiers, Pos2, Rect, Sense, Stroke, Vec2, pos2, vec2};
use i18n::{Texts, fill};
use peg_core::kurbo::{Affine, Point};
use peg_core::render::Pages;
use peg_core::text::TextPage;
use peg_core::{Document, Error, edit};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

/// Screen points per PDF point at 100 % (PDF points are 1/72 in, screen points about 1/96 in).
const PT: f32 = 96.0 / 72.0;
const GAP: f32 = 16.0;
const HIGHLIGHT: Color32 = Color32::from_rgb(0, 120, 255);

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    Browse,
    EditText,
}

struct Open {
    doc: Document,
    path: PathBuf,
    pages: Arc<Pages>,
    /// The document version `pages` shows.
    generation: u64,
}

struct PageTexture {
    generation: u64,
    scale: f32,
    texture: egui::TextureHandle,
}

/// Text being typed over a run of the page.
struct Editing {
    page: usize,
    run: usize,
    text: String,
    focused: bool,
}

enum Ask {
    Open,
    SaveAs,
}

/// What to do once the user agrees to drop unsaved changes.
enum Then {
    Open(PathBuf),
    PickFile,
    Close,
}

struct Password {
    path: PathBuf,
    bytes: Vec<u8>,
    input: String,
    wrong: bool,
}

/// Maps between PDF user space of a page and the screen.
#[derive(Clone, Copy)]
struct PageView {
    rect: Rect,
    scale: f32,
    to_display: Affine,
}

impl PageView {
    fn screen(&self, p: Point) -> Pos2 {
        let d = self.to_display * p;
        self.rect.min + vec2(d.x as f32, d.y as f32) * self.scale
    }

    fn pdf(&self, pos: Pos2) -> Point {
        let d = (pos - self.rect.min) / self.scale;
        self.to_display.inverse() * Point::new(d.x as f64, d.y as f64)
    }
}

struct Peg {
    t: &'static Texts,
    worker: worker::Worker,
    doc: Option<Open>,
    zoom: f32,
    fit: bool,
    tool: Tool,
    status: String,
    title: String,
    page: usize,
    textures: HashMap<usize, PageTexture>,
    texts: HashMap<usize, Option<TextPage>>,
    editing: Option<Editing>,
    dialog: Option<(Ask, mpsc::Receiver<Option<PathBuf>>)>,
    password: Option<Password>,
    confirm: Option<Then>,
    closing: bool,
    /// The zoom, scroll offset and screen rectangle of the page view at the last frame.
    shown_zoom: f32,
    scroll: Vec2,
    view_rect: Rect,
    scroll_to: Option<Vec2>,
}

/// Where the pages sit in the scrolled content (origin at its top left) for a zoom level.
struct Layout {
    scale: f32,
    pages: Vec<Rect>,
    size: Vec2,
}

fn layout(pages: &Pages, zoom: f32, view_width: f32) -> Layout {
    let scale = zoom * PT;
    let sizes: Vec<Vec2> = (0..pages.len()).map(|i| Vec2::from(pages.size(i)) * scale).collect();
    let width = sizes.iter().map(|s| s.x).fold(0.0, f32::max) + 2.0 * GAP;
    let x0 = ((view_width - width) / 2.0).max(0.0);
    let mut y = GAP;
    let rects = sizes
        .iter()
        .map(|s| {
            let r = Rect::from_min_size(pos2(x0 + (width - s.x) / 2.0, y), *s);
            y += s.y + GAP;
            r
        })
        .collect();
    Layout { scale, pages: rects, size: vec2(x0 + width, y) }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

impl Peg {
    fn new(cc: &eframe::CreationContext<'_>, file: Option<PathBuf>) -> Self {
        cc.egui_ctx.set_theme(egui::Theme::Light);
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let t = i18n::texts();
        let mut peg = Peg {
            t,
            worker: worker::Worker::new(cc.egui_ctx.clone()),
            doc: None,
            zoom: 1.0,
            fit: true,
            tool: Tool::Browse,
            status: t.start_hint.to_owned(),
            title: String::new(),
            page: 0,
            textures: HashMap::new(),
            texts: HashMap::new(),
            editing: None,
            dialog: None,
            password: None,
            confirm: None,
            closing: false,
            shown_zoom: 1.0,
            scroll: Vec2::ZERO,
            view_rect: Rect::ZERO,
            scroll_to: None,
        };
        if let Some(path) = file {
            peg.open(path);
        }
        peg
    }

    fn modified(&self) -> bool {
        self.doc.as_ref().is_some_and(|o| o.doc.is_modified())
    }

    /// Opens a file, after asking about unsaved changes.
    fn open(&mut self, path: PathBuf) {
        if self.modified() {
            self.confirm = Some(Then::Open(path));
            return;
        }
        match std::fs::read(&path) {
            Ok(bytes) => self.load(path, bytes, None),
            Err(e) => self.status = fill(self.t.cannot_open, &[&file_name(&path), &e.to_string()]),
        }
    }

    fn load(&mut self, path: PathBuf, bytes: Vec<u8>, password: Option<&str>) {
        let name = file_name(&path);
        let opened = Document::open(bytes.clone(), password).and_then(|mut doc| {
            let pages = Pages::new(doc.bytes()?, password)?;
            Ok((doc, pages))
        });
        match opened {
            Ok((doc, pages)) => {
                self.status = if doc.is_signed() {
                    self.t.signed.to_owned()
                } else if doc.is_fragile() {
                    self.t.fragile.to_owned()
                } else {
                    fill(self.t.opened, &[&name])
                };
                let generation = doc.version();
                let pages = Arc::new(pages);
                self.worker.set_doc(generation, pages.clone());
                self.doc = Some(Open { doc, path, pages, generation });
                self.textures.clear();
                self.texts.clear();
                self.editing = None;
                self.fit = true;
                self.page = 0;
                self.scroll_to = Some(Vec2::ZERO);
            }
            Err(Error::PasswordRequired) => {
                self.password = Some(Password { path, bytes, input: String::new(), wrong: password.is_some() });
            }
            Err(e) => self.status = fill(self.t.cannot_open, &[&name, &e.to_string()]),
        }
    }

    /// Shows the document's current version after an edit, undo or redo.
    fn refresh(&mut self) {
        let Some(open) = &mut self.doc else { return };
        let pages = open.doc.bytes().and_then(|b| Pages::new(b, open.doc.password()));
        match pages {
            Ok(pages) => {
                open.pages = Arc::new(pages);
                open.generation = open.doc.version();
                self.worker.set_doc(open.generation, open.pages.clone());
            }
            Err(e) => self.status = fill(self.t.cannot_edit, &[&e.to_string()]),
        }
        self.texts.clear();
        self.editing = None;
    }

    fn undo(&mut self, redo: bool) {
        let Some(open) = &mut self.doc else { return };
        if if redo { open.doc.redo() } else { open.doc.undo() } {
            self.refresh();
        }
    }

    fn save(&mut self, path: Option<PathBuf>) {
        let Some(open) = &mut self.doc else { return };
        let path = path.unwrap_or_else(|| open.path.clone());
        // Write next to the target, then rename: a failed save never destroys the file.
        let tmp = path.with_extension("pdf.peg-tmp");
        let result = open.doc.save().and_then(|bytes| {
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        });
        match result {
            Ok(()) => {
                open.doc.mark_saved();
                self.status = fill(self.t.saved, &[&file_name(&path)]);
                open.path = path;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                self.status = fill(self.t.cannot_save, &[&e.to_string()]);
            }
        }
    }

    fn ask(&mut self, frame: &eframe::Frame, ctx: &egui::Context, ask: Ask) {
        let mut dialog = rfd::FileDialog::new().add_filter(self.t.pdf_files, &["pdf", "PDF"]).set_parent(frame);
        if let Some(open) = &self.doc {
            if let Some(dir) = open.path.parent() {
                dialog = dialog.set_directory(dir);
            }
            if matches!(ask, Ask::SaveAs) {
                dialog = dialog.set_file_name(file_name(&open.path));
            }
        }
        let save = matches!(ask, Ask::SaveAs);
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        // The dialog blocks: run it off the UI thread so the window keeps repainting.
        std::thread::spawn(move || {
            let _ = tx.send(if save { dialog.save_file() } else { dialog.pick_file() });
            ctx.request_repaint();
        });
        self.dialog = Some((ask, rx));
    }

    fn shortcuts(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let key = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(m, k)));
        let command_shift = Modifiers::COMMAND | Modifiers::SHIFT;
        if key(command_shift, Key::S) {
            self.ask(frame, ctx, Ask::SaveAs);
        } else if key(Modifiers::COMMAND, Key::S) {
            self.save(None);
        }
        if key(Modifiers::COMMAND, Key::O) {
            self.pick_file(frame, ctx);
        }
        if key(Modifiers::COMMAND, Key::Plus) || key(Modifiers::COMMAND, Key::Equals) {
            self.zoom = (self.zoom * 1.25).min(8.0);
        }
        if key(Modifiers::COMMAND, Key::Minus) {
            self.zoom = (self.zoom / 1.25).max(0.1);
        }
        if key(Modifiers::COMMAND, Key::Num0) {
            self.fit = true;
        }
        // While text is being typed, Ctrl+Z belongs to the text field.
        if !ctx.egui_wants_keyboard_input() {
            if key(command_shift, Key::Z) || key(Modifiers::COMMAND, Key::Y) {
                self.undo(true);
            } else if key(Modifiers::COMMAND, Key::Z) {
                self.undo(false);
            }
        }
        let zoom = ctx.input(|i| i.zoom_delta());
        if zoom != 1.0 {
            self.zoom = (self.zoom * zoom).clamp(0.1, 8.0);
        }
    }

    fn pick_file(&mut self, frame: &eframe::Frame, ctx: &egui::Context) {
        if self.modified() {
            self.confirm = Some(Then::PickFile);
        } else {
            self.ask(frame, ctx, Ask::Open);
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let ctx = ui.ctx().clone();
        let t = self.t;
        ui.horizontal_wrapped(|ui| {
            if ui.button(t.open).clicked() {
                self.pick_file(frame, &ctx);
            }
            let has_doc = self.doc.is_some();
            if ui.add_enabled(self.modified(), egui::Button::new(t.save)).clicked() {
                self.save(None);
            }
            if ui.add_enabled(has_doc, egui::Button::new(t.save_as)).clicked() {
                self.ask(frame, &ctx, Ask::SaveAs);
            }
            ui.separator();
            let (can_undo, can_redo) = self.doc.as_ref().map_or((false, false), |o| (o.doc.can_undo(), o.doc.can_redo()));
            if ui.add_enabled(can_undo, egui::Button::new(t.undo)).clicked() {
                self.undo(false);
            }
            if ui.add_enabled(can_redo, egui::Button::new(t.redo)).clicked() {
                self.undo(true);
            }
            ui.separator();
            if ui.button("−").on_hover_text(t.zoom_out).clicked() {
                self.zoom = (self.zoom / 1.25).max(0.1);
            }
            ui.label(format!("{:.0} %", self.zoom * 100.0));
            if ui.button("+").on_hover_text(t.zoom_in).clicked() {
                self.zoom = (self.zoom * 1.25).min(8.0);
            }
            if ui.button(t.fit_width).clicked() {
                self.fit = true;
            }
            ui.separator();
            for (tool, label) in [(Tool::Browse, t.browse), (Tool::EditText, t.edit_text)] {
                if ui.selectable_label(self.tool == tool, label).clicked() {
                    self.tool = tool;
                    self.editing = None;
                    self.status = match tool {
                        Tool::Browse => String::new(),
                        Tool::EditText => t.edit_text_hint.to_owned(),
                    };
                }
            }
        });
    }

    fn view(&mut self, ui: &mut egui::Ui) {
        let Some(open) = &self.doc else {
            ui.centered_and_justified(|ui| ui.label(self.t.start_hint));
            return;
        };
        let n = open.pages.len();
        if self.fit {
            let widest = (0..n).map(|i| open.pages.size(i).0).fold(1.0, f32::max);
            self.zoom = ((ui.available_width() - 2.0 * GAP - 20.0) / (widest * PT)).clamp(0.1, 8.0);
            self.fit = false;
        }
        let view_width = ui.available_width();
        let lay = layout(&open.pages, self.zoom, view_width);
        let mut offset = self.scroll_to.take();
        if offset.is_none() && self.zoom != self.shown_zoom && n > 0 {
            // Keep the spot under the pointer (or the middle of the view) in place while zooming.
            let old = layout(&open.pages, self.shown_zoom, view_width);
            let pointer = ui.input(|i| i.pointer.hover_pos()).filter(|p| self.view_rect.contains(*p));
            let anchor = pointer.unwrap_or(self.view_rect.center()) - self.view_rect.min;
            let spot = (self.scroll + anchor).to_pos2();
            let i = old.pages.iter().rposition(|r| r.min.y - GAP <= spot.y).unwrap_or(0);
            let fraction = (spot - old.pages[i].min) / old.pages[i].size();
            offset = Some(lay.pages[i].min.to_vec2() + fraction * lay.pages[i].size() - anchor);
        }
        self.shown_zoom = self.zoom;
        let scale = lay.scale;
        let px_scale = scale * ui.ctx().pixels_per_point();

        enum Action {
            None,
            StartEdit(usize, usize),
            Commit,
            Cancel,
        }
        let mut action = Action::None;
        let (textures, texts, worker, editing, tool) = (&mut self.textures, &mut self.texts, &mut self.worker, &mut self.editing, self.tool);
        let mut current = self.page;
        let mut area = egui::ScrollArea::both().auto_shrink(false);
        if let Some(offset) = offset {
            area = area.scroll_offset(offset.max(Vec2::ZERO));
        }
        let output = area.show_viewport(ui, |ui, viewport| {
            let origin = ui.max_rect().min;
            let response = ui.allocate_rect(Rect::from_min_size(origin, lay.size), Sense::click_and_drag());
            let view = |i: usize| PageView { rect: lay.pages[i].translate(origin.to_vec2()), scale, to_display: open.pages.to_display(i) };
            let visible: Vec<usize> = (0..n).filter(|&i| lay.pages[i].intersects(viewport)).collect();
            if let Some(&i) = visible.iter().find(|&&i| lay.pages[i].max.y > viewport.center().y) {
                current = i;
            }

            // Only visible pages keep a texture; the others are freed.
            textures.retain(|i, _| visible.contains(i));
            worker.keep_pending(open.generation, px_scale);
            let painter = ui.painter().clone();
            let full = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            for &i in &visible {
                let rect = view(i).rect;
                painter.rect_filled(rect.expand(1.0), 0.0, Color32::from_gray(170));
                painter.rect_filled(rect, 0.0, Color32::WHITE);
                // A stale texture is shown until the new one arrives.
                let fresh = textures.get(&i).is_some_and(|t| t.generation == open.generation && t.scale == px_scale);
                if let Some(t) = textures.get(&i) {
                    painter.image(t.texture.id(), rect, full, Color32::WHITE);
                }
                if !fresh {
                    worker.request(open.generation, i, px_scale);
                }
            }

            if tool == Tool::EditText
                && editing.is_none()
                && let Some(pos) = response.hover_pos()
                && let Some(&i) = visible.iter().find(|&&i| view(i).rect.contains(pos))
                && let Some(page) = texts.entry(i).or_insert_with(|| TextPage::extract(&open.doc, i).ok())
                && let Some(run) = page.run_at(view(i).pdf(pos))
            {
                let quad = page.run_quad(run).map(|p| view(i).screen(p)).to_vec();
                painter.add(egui::Shape::convex_polygon(quad, HIGHLIGHT.gamma_multiply(0.15), Stroke::new(1.0, HIGHLIGHT)));
                ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
                if response.clicked() {
                    action = Action::StartEdit(i, run);
                }
            }

            if let Some(e) = editing
                && let Some(Some(page)) = texts.get(&e.page)
            {
                let v = view(e.page);
                let r = &page.runs[e.run];
                let quad = page.run_quad(e.run).map(|p| v.screen(p));
                let size = (v.screen(r.start * Point::ORIGIN + r.em()) - v.screen(r.start * Point::ORIGIN)).length().max(8.0);
                let bounds = Rect::from_points(&quad);
                let rect = Rect::from_min_size(bounds.left_top() - vec2(4.0, size * 0.2), vec2(bounds.width() + size * 4.0, size * 1.5));
                let output = egui::TextEdit::singleline(&mut e.text)
                    .font(egui::FontId::proportional(size))
                    .background_color(Color32::WHITE)
                    .text_color(Color32::BLACK)
                    .desired_width(rect.width())
                    .show(&mut ui.new_child(egui::UiBuilder::new().max_rect(rect)));
                if !e.focused {
                    output.response.request_focus();
                    e.focused = true;
                } else if output.response.lost_focus() {
                    action = if ui.input(|i| i.key_pressed(Key::Escape)) { Action::Cancel } else { Action::Commit };
                }
            }
        });
        self.scroll = output.state.clamped_offset();
        self.view_rect = output.inner_rect;
        self.page = current;

        match action {
            Action::None => {}
            Action::StartEdit(page, run) => {
                if let Some(Some(text)) = self.texts.get(&page) {
                    let text = text.run_text(run).into_iter().map(|(c, _)| c).collect();
                    self.editing = Some(Editing { page, run, text, focused: false });
                }
            }
            Action::Cancel => self.editing = None,
            Action::Commit => {
                let Some(e) = self.editing.take() else { return };
                let (Some(open), Some(Some(page))) = (&mut self.doc, self.texts.get(&e.page)) else { return };
                match edit::replace_text(&mut open.doc, page, e.run, &e.text) {
                    Ok(substitution) => {
                        self.status = match substitution {
                            Some(s) if !s.exact => {
                                let font = peg_core::font::strip_subset(&page.runs[e.run].font.base_font).to_owned();
                                let chars: String = s.chars.iter().flat_map(|c| [*c, ' ']).collect();
                                fill(self.t.substituted, &[&font, chars.trim_end(), &s.font])
                            }
                            _ => self.t.edit_text_hint.to_owned(),
                        };
                        self.refresh();
                        return;
                    }
                    Err(Error::MissingGlyphs { font, chars }) => {
                        let chars: String = chars.iter().flat_map(|c| [*c, ' ']).collect();
                        self.status = fill(self.t.missing_glyphs, &[&font, chars.trim_end()]);
                    }
                    Err(err) => self.status = fill(self.t.cannot_edit, &[&err.to_string()]),
                }
                // Keep the typed text so that it can be fixed; Escape gives up.
                self.editing = Some(Editing { focused: false, ..e });
            }
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let t = self.t;
        if let Some((_, rx)) = &self.dialog
            && let Ok(path) = rx.try_recv()
        {
            let (ask, _) = self.dialog.take().unwrap();
            match (ask, path) {
                (Ask::Open, Some(path)) => self.open(path),
                (Ask::SaveAs, Some(path)) => self.save(Some(path)),
                (_, None) => {}
            }
        }

        if let Some(p) = &mut self.password {
            let mut submit = None;
            egui::Modal::new(egui::Id::unique("password")).show(ctx, |ui| {
                ui.heading(t.password_title);
                ui.label(fill(t.password_prompt, &[&file_name(&p.path)]));
                if p.wrong {
                    ui.colored_label(Color32::RED, t.wrong_password);
                }
                let field = ui.add(egui::TextEdit::singleline(&mut p.input).password(true));
                field.request_focus();
                ui.horizontal(|ui| {
                    if ui.button(t.ok).clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                        submit = Some(true);
                    }
                    if ui.button(t.cancel).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        submit = Some(false);
                    }
                });
            });
            if let Some(ok) = submit {
                let p = self.password.take().unwrap();
                if ok {
                    self.load(p.path, p.bytes, Some(&p.input));
                }
            }
        }

        if self.confirm.is_some() {
            let name = self.doc.as_ref().map(|o| file_name(&o.path)).unwrap_or_default();
            let mut choice = None;
            egui::Modal::new(egui::Id::unique("unsaved")).show(ctx, |ui| {
                ui.heading(t.unsaved_title);
                ui.label(fill(t.unsaved_prompt, &[&name]));
                ui.horizontal(|ui| {
                    if ui.button(t.discard).clicked() {
                        choice = Some(true);
                    }
                    if ui.button(t.cancel).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        choice = Some(false);
                    }
                });
            });
            if let Some(discard) = choice {
                let then = self.confirm.take().unwrap();
                if discard {
                    // Forget the document so the next step does not ask again.
                    self.doc = None;
                    match then {
                        Then::Open(path) => self.open(path),
                        Then::PickFile => self.ask(frame, ctx, Ask::Open),
                        Then::Close => {
                            self.closing = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                }
            }
        }
    }
}

impl eframe::App for Peg {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        for done in self.worker.poll() {
            let Some(open) = &self.doc else { continue };
            if done.generation != open.generation {
                continue;
            }
            let options = egui::TextureOptions::LINEAR;
            match self.textures.get_mut(&done.page) {
                Some(t) => {
                    t.texture.set(done.image, options);
                    (t.generation, t.scale) = (done.generation, done.scale);
                }
                None => {
                    let texture = ctx.load_texture(format!("page{}", done.page), done.image, options);
                    self.textures.insert(done.page, PageTexture { generation: done.generation, scale: done.scale, texture });
                }
            }
        }
        if let Some(path) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf())) {
            self.open(path);
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.modified() && !self.closing {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm = Some(Then::Close);
        }
        if self.password.is_none() && self.confirm.is_none() {
            self.shortcuts(&ctx, frame);
        }

        let title = match &self.doc {
            Some(o) => format!("{}{} — PEG", if o.doc.is_modified() { "• " } else { "" }, file_name(&o.path)),
            None => "PEG — PDF Editor by Gélules".to_owned(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }

        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui, frame));
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(&self.status);
                if let Some(open) = &self.doc {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(fill(self.t.page_of, &[&(self.page + 1).to_string(), &open.pages.len().to_string()]));
                    });
                }
            });
        });
        egui::CentralPanel::default().show(ui, |ui| self.view(ui));
        self.dialogs(&ctx, frame);
    }
}

fn main() -> eframe::Result {
    let file = std::env::args_os().nth(1).map(PathBuf::from);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("peg")
            .with_title("PEG — PDF Editor by Gélules")
            .with_inner_size([1100.0, 850.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native("PEG", options, Box::new(|cc| Ok(Box::new(Peg::new(cc, file)))))
}
