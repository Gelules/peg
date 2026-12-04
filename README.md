# PEG — PDF Editor by Gélules

A free desktop PDF editor written in Rust:

- replace existing text, keeping the document's own font;
- add text;
- draw freehand;
- insert images, e.g. a scanned signature.

The interface follows the system language (English or French).

## Build and run

Rust 1.95 or later:

```sh
cargo run --release -p peg -- file.pdf
```

On Linux, file dialogs go through the XDG desktop portal, or `zenity` when no portal runs.

## Use

| Tool | |
|---|---|
| Browse | Scroll with the wheel, zoom with Ctrl+wheel or a pinch. |
| Edit text | Click a line of text, change it, Enter applies, Escape cancels. |
| Add text | Click where the text starts, type it, Enter. Colour and size are in the toolbar. |
| Draw | Drag on the page. Colour and width are in the toolbar. |
| Image | Choose a PNG or JPEG file, then drag a rectangle on the page, or click to place it 150 pt wide. The image stays ready for other pages; choose Image again to pick another file. |

Shortcuts: Ctrl+O open, Ctrl+S save, Ctrl+Shift+S save as, Ctrl+Z undo, Ctrl+Shift+Z or
Ctrl+Y redo, Ctrl+plus and Ctrl+minus zoom, Ctrl+0 fits the width. A PDF dropped on the
window opens.

## How changes are written

- Replaced text uses the font already in the document. Embedded fonts are often subsets
  lacking some characters: those are taken from a similar installed font, embedded as a
  subset too, and the status bar says so. Text after the change on the same line moves to
  follow the new end.
- Added text uses an installed sans-serif font (Liberation Sans, Arimo, Nimbus Sans,
  DejaVu Sans, Noto Sans or Arial), embedded as a subset.
- Text, drawings and images are added on top of the page and keep their place on rotated
  pages. Each change can be undone.
- Saving rewrites the whole file, so replaced text does not stay hidden in it. A damaged file
  that cannot be read completely is saved by appending the changes instead; the status bar
  warns about it. Encrypted documents stay encrypted. Digitally signed documents can be
  edited, but the change invalidates the signature (the status bar warns about it).

## Limits

- Only installed fonts that allow embedding are used for missing characters.
- Text inside a form drawn more than once on a page (a repeated stamp or letterhead) cannot be
  edited.
- A file whose list of pages is damaged can be viewed but not edited.
- At high zoom, pages are rendered at most 8192 pixels wide and get blurry.

## Development

- `cargo test -p peg-core` runs the engine tests on the documents in
  `crates/peg-core/tests/fixtures` (their sources are in `src/`). Tests that need installed
  fonts skip when there are none.
- `crates/peg-core`: the PDF engine (parsing, text, edits, additions, rendering), no GUI code.
- `crates/peg`: the desktop application (egui).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
