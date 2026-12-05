//! The object build language: lexing, parsing, diagnostics and interpretation.

pub mod ast;
pub mod cl;
pub mod diagnostic;
pub mod evfevent;
pub mod formats;
pub mod interpreter;
pub mod lexer;
pub mod lower;
pub mod ninja;
pub mod parser;
pub mod signatures;
pub mod source;
pub mod stamp;
pub mod step;
pub mod token;

pub use diagnostic::Diagnostic;
pub use interpreter::{Interpreter, RuntimeError, Value};
pub use parser::{Parsed, parse, parse_file};
pub use source::{FileId, Source, Sources, Span};
