# PEG — PDF Editor by Gélules

A free desktop PDF editor written in Rust:

- replace existing text, keeping the document's own font;
- add text;
- draw freehand;
- insert images, e.g. a scanned signature.

## Build and run

```sh
cargo run --release -p peg -- file.pdf
```

## Layout

- `crates/peg-core`: the PDF engine (parsing, text, edits, rendering), no GUI code.
- `crates/peg`: the desktop application (egui).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
