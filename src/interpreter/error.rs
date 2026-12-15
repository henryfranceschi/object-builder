use std::fmt;
use std::rc::Rc;

use super::builtins::Arity;
use super::schema::{Mismatch, MismatchKind};
use super::value::Type;
use crate::ast::BinaryOp;
use crate::diagnostic::Diagnostic;
use crate::source::Span;

/// An error that stops the program, raised while running it.
#[derive(Debug, Clone, PartialEq)]
pub enum RuntimeError {
    UndefinedVariable {
        name: String,
        span: Span,
    },
    TypeMismatch {
        expected: &'static str,
        found: Type,
        span: Span,
    },
    UnsupportedOperands {
        op: BinaryOp,
        lhs: Type,
        rhs: Type,
        span: Span,
    },
    DivisionByZero {
        span: Span,
    },
    UndefinedProperty {
        ty: Type,
        name: String,
        span: Span,
    },
    /// A number used as an index that is negative or not a whole number.
    InvalidIndex {
        index: f64,
        span: Span,
    },
    IndexOutOfBounds {
        index: usize,
        len: usize,
        span: Span,
    },
    MissingKey {
        key: Rc<str>,
        span: Span,
    },
    NotCallable {
        ty: Type,
        span: Span,
    },
    WrongArgumentCount {
        function: &'static str,
        arity: Arity,
        found: usize,
        span: Span,
    },
    MissingKeyword {
        function: &'static str,
        keyword: &'static str,
        span: Span,
    },
    /// An argument that doesn't match the builtin's signature.
    ArgumentMismatch {
        function: &'static str,
        param: &'static str,
        mismatch: Box<Mismatch>,
        span: Span,
    },
    UnknownKeyword {
        function: &'static str,
        keyword: String,
        span: Span,
    },
    DuplicateKeyword {
        keyword: String,
        span: Span,
        first: Span,
    },
    /// Assigning to something other than a variable or an element of one,
    /// e.g. `f()[0] = 1` or `x.y = 1`.
    InvalidAssignTarget {
        span: Span,
    },
    /// A target defined with the same kind, name and library as an earlier one.
    DuplicateTarget {
        /// What it is, such as `module`, or for one of a custom target's
        /// objects, its type, such as `file`.
        what: Rc<str>,
        name: Rc<str>,
        lib: Option<Rc<str>>,
        span: Span,
        first: Span,
    },
    /// A build-wide default set by more than one call to `defaults`.
    DuplicateDefault {
        keyword: String,
        span: Span,
        first: Span,
    },
    /// A call to `defaults` after a target they would apply to.
    LateDefaults {
        span: Span,
        /// The first such target.
        target: Span,
    },
    /// An argument of the right type but an unacceptable value.
    InvalidArgument {
        message: String,
        span: Span,
    },
    /// An option declared by more than one call to `option`.
    DuplicateOption {
        name: String,
        span: Span,
        first: Span,
    },
    /// A directory included by more than one call to `subdir`.
    DuplicateSubdir {
        dir: String,
        span: Span,
        first: Span,
    },
    /// The build file of a directory included by `subdir` doesn't parse.
    /// `diagnostics` describe the errors in it.
    SyntaxErrors {
        path: String,
        diagnostics: Vec<Diagnostic>,
        span: Span,
    },
    Io {
        message: String,
        span: Span,
    },
}

impl RuntimeError {
    pub const fn span(&self) -> Span {
        match self {
            Self::UndefinedVariable { span, .. }
            | Self::TypeMismatch { span, .. }
            | Self::UnsupportedOperands { span, .. }
            | Self::DivisionByZero { span }
            | Self::UndefinedProperty { span, .. }
            | Self::InvalidIndex { span, .. }
            | Self::IndexOutOfBounds { span, .. }
            | Self::MissingKey { span, .. }
            | Self::NotCallable { span, .. }
            | Self::WrongArgumentCount { span, .. }
            | Self::MissingKeyword { span, .. }
            | Self::ArgumentMismatch { span, .. }
            | Self::UnknownKeyword { span, .. }
            | Self::DuplicateKeyword { span, .. }
            | Self::DuplicateOption { span, .. }
            | Self::DuplicateSubdir { span, .. }
            | Self::SyntaxErrors { span, .. }
            | Self::InvalidAssignTarget { span }
            | Self::DuplicateTarget { span, .. }
            | Self::DuplicateDefault { span, .. }
            | Self::LateDefaults { span, .. }
            | Self::InvalidArgument { span, .. }
            | Self::Io { span, .. } => *span,
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UndefinedVariable { name, .. } => write!(f, "undefined variable `{name}`"),
            Self::TypeMismatch {
                expected, found, ..
            } => write!(f, "expected {expected}, found {found}"),
            Self::UnsupportedOperands { op, lhs, rhs, .. } => {
                write!(f, "unsupported operand types for `{op}`: {lhs} and {rhs}")
            }
            Self::DivisionByZero { .. } => f.write_str("division by zero"),
            Self::UndefinedProperty { ty, name, .. } => {
                write!(f, "{ty} has no property `{name}`")
            }
            Self::InvalidIndex { index, .. } => {
                write!(
                    f,
                    "index must be a non-negative whole number, found {index}"
                )
            }
            Self::IndexOutOfBounds { index, len, .. } => {
                write!(
                    f,
                    "index {index} is out of bounds for an array of length {len}"
                )
            }
            Self::MissingKey { key, .. } => write!(f, "no entry with key {key:?}"),
            Self::NotCallable { ty, .. } => write!(f, "{ty} is not callable"),
            Self::WrongArgumentCount {
                function,
                arity,
                found,
                ..
            } => write!(
                f,
                "`{function}` takes {arity}, but {found} {} given",
                if *found == 1 { "was" } else { "were" }
            ),
            Self::MissingKeyword {
                function, keyword, ..
            } => write!(f, "`{function}` requires the keyword argument `{keyword}`"),
            Self::ArgumentMismatch {
                function,
                param,
                mismatch,
                ..
            } => {
                let path = mismatch.path();
                match &mismatch.kind {
                    MismatchKind::Type { expected, found } => write!(
                        f,
                        "`{function}` expects `{param}{path}` to be {expected}, found {found}"
                    ),
                    MismatchKind::MissingKey(key) => write!(
                        f,
                        "`{function}` expects `{param}{path}` to have the key {key:?}"
                    ),
                    MismatchKind::UnexpectedKey(key) => write!(
                        f,
                        "`{function}` does not accept the key {key:?} in `{param}{path}`"
                    ),
                }
            }
            Self::UnknownKeyword {
                function, keyword, ..
            } => write!(f, "`{function}` has no keyword argument `{keyword}`"),
            Self::DuplicateKeyword { keyword, .. } => {
                write!(f, "keyword argument `{keyword}` given more than once")
            }
            Self::InvalidAssignTarget { .. } => {
                f.write_str("can only assign to a variable or an element of one")
            }
            Self::DuplicateTarget {
                what, name, lib, ..
            } => match lib {
                Some(lib) => write!(f, "{what} `{lib}/{name}` is already defined"),
                None => write!(f, "{what} `{name}` is already defined"),
            },
            Self::DuplicateDefault { keyword, .. } => {
                write!(f, "the default `{keyword}` is already set")
            }
            Self::LateDefaults { .. } => {
                f.write_str("`defaults` must be called before the targets it applies to")
            }
            Self::DuplicateOption { name, .. } => write!(f, "option `{name}` is already declared"),
            Self::DuplicateSubdir { dir, .. } => write!(f, "`{dir}` is already included"),
            Self::SyntaxErrors { path, .. } => write!(f, "`{path}` has syntax errors"),
            Self::InvalidArgument { message, .. } | Self::Io { message, .. } => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for RuntimeError {}

impl RuntimeError {
    /// The diagnostics to report: those of the included file for syntax
    /// errors in one, otherwise just this error's.
    pub fn into_diagnostics(self) -> Vec<Diagnostic> {
        match self {
            RuntimeError::SyntaxErrors { diagnostics, .. } => diagnostics,
            err => vec![err.into()],
        }
    }
}

impl From<RuntimeError> for Diagnostic {
    fn from(err: RuntimeError) -> Self {
        let diagnostic = Diagnostic::error(err.span(), err.to_string());
        match err {
            RuntimeError::DuplicateKeyword { first, .. } => {
                diagnostic.with_label(first, "first given here")
            }
            RuntimeError::DuplicateTarget { first, .. } => {
                diagnostic.with_label(first, "first defined here")
            }
            RuntimeError::DuplicateDefault { first, .. } => {
                diagnostic.with_label(first, "first set here")
            }
            RuntimeError::LateDefaults { target, .. } => {
                diagnostic.with_label(target, "already defined here")
            }
            RuntimeError::DuplicateOption { first, .. } => {
                diagnostic.with_label(first, "first declared here")
            }
            RuntimeError::DuplicateSubdir { first, .. } => {
                diagnostic.with_label(first, "first included here")
            }
            _ => diagnostic,
        }
    }
}
