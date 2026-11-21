//! Front end for the object build language: lexing, parsing and diagnostics.

pub mod ast;
pub mod diagnostic;
pub mod lexer;
pub mod parser;
pub mod source;
pub mod token;

pub use diagnostic::Diagnostic;
pub use parser::{Parsed, parse};
pub use source::{Source, Span};
