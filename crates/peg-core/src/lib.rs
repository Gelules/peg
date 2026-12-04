//! PDF editing engine of PEG (PDF Editor by Gélules).

pub mod add;
pub mod document;
pub mod edit;
mod embed;
pub mod font;
pub mod lexer;
pub mod render;
pub mod text;

pub use hayro::kurbo;

pub use document::Document;

#[derive(Debug)]
pub enum Error {
    /// The document is encrypted and the password is missing or wrong.
    PasswordRequired,
    Pdf(lopdf::Error),
    Io(std::io::Error),
    /// The font has no glyph for these characters.
    MissingGlyphs { font: String, chars: Vec<char> },
    /// Something valid that the editor cannot handle; the message is shown to the user.
    Unsupported(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::PasswordRequired => write!(f, "password required"),
            Error::Pdf(e) => write!(f, "{e}"),
            Error::Io(e) => write!(f, "{e}"),
            Error::MissingGlyphs { font, chars } => write!(f, "{font} has no glyph for {}", chars.iter().collect::<String>()),
            Error::Unsupported(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<lopdf::Error> for Error {
    fn from(e: lopdf::Error) -> Self {
        Error::Pdf(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}
