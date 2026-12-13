//! Runtime values.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::ptr;
use std::rc::Rc;

use super::builtins::Builtin;
use super::error::RuntimeError;
use super::target::{ObjectDecl, Target};
use crate::source::Span;

pub type Dict = BTreeMap<Rc<str>, Value>;

/// A runtime value.
///
/// Values are immutable, so they can share their contents freely: cloning one
/// is cheap, and the sharing can never be observed. "Modifying" a value, as in
/// `xs[0] = 1`, rebinds the variable to an updated copy, which is made without
/// copying when nothing else shares the contents.
///
/// Since a value can never come to contain itself there are no reference
/// cycles, which is why plain reference counting is enough.
#[derive(Debug, Clone)]
pub enum Value {
    Nil,
    Bool(bool),
    Num(f64),
    Str(Rc<str>),
    Array(Rc<Vec<Value>>),
    Dict(Rc<Dict>),
    /// A string to be passed to CL as a quoted character string, made by
    /// `quoted(s)`.
    Quoted(Rc<str>),
    Target(Rc<Target>),
    /// An object a custom target creates, made by `object(name, type)` for
    /// its `outputs`.
    Object(Rc<ObjectDecl>),
    /// One of the objects a custom target creates, by its position in
    /// `outputs`, as in `t[0]`.
    Output(Rc<Target>, usize),
    /// A stream file a custom target's command reads, made by
    /// `stream_file(path)`: the path relative to the root build file's
    /// directory, or absolute.
    StreamFile(Rc<Path>),
    Function(&'static Builtin),
    Method(Rc<Method>),
}

/// A method together with the value it was looked up on, e.g. `xs.len`.
#[derive(Debug)]
pub struct Method {
    pub receiver: Value,
    pub builtin: &'static Builtin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Type {
    Nil,
    Bool,
    Num,
    Str,
    Array,
    Dict,
    Quoted,
    Target,
    Object,
    Output,
    StreamFile,
    Function,
    Method,
}

impl Type {
    pub const fn as_str(self) -> &'static str {
        match self {
            Type::Nil => "nil",
            Type::Bool => "bool",
            Type::Num => "number",
            Type::Str => "string",
            Type::Array => "array",
            Type::Dict => "dict",
            Type::Quoted => "quoted",
            Type::Target => "target",
            Type::Object => "object",
            Type::Output => "output",
            Type::StreamFile => "stream_file",
            Type::Function => "function",
            Type::Method => "method",
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Value {
    pub fn str(s: impl Into<Rc<str>>) -> Self {
        Value::Str(s.into())
    }

    pub fn array(items: Vec<Value>) -> Self {
        Value::Array(Rc::new(items))
    }

    pub const fn ty(&self) -> Type {
        match self {
            Value::Nil => Type::Nil,
            Value::Bool(_) => Type::Bool,
            Value::Num(_) => Type::Num,
            Value::Str(_) => Type::Str,
            Value::Array(_) => Type::Array,
            Value::Dict(_) => Type::Dict,
            Value::Quoted(_) => Type::Quoted,
            Value::Target(_) => Type::Target,
            Value::Object(_) => Type::Object,
            Value::Output(..) => Type::Output,
            Value::StreamFile(_) => Type::StreamFile,
            Value::Function(_) => Type::Function,
            Value::Method(_) => Type::Method,
        }
    }

    /// Whether the value counts as true in a condition: everything except
    /// `nil`, `false`, zero and empty strings, arrays and dicts.
    pub fn is_truthy(&self) -> bool {
        match self {
            Value::Nil => false,
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0,
            Value::Str(s) | Value::Quoted(s) => !s.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Dict(entries) => !entries.is_empty(),
            Value::Target(_)
            | Value::Object(_)
            | Value::Output(..)
            | Value::StreamFile(_)
            | Value::Function(_)
            | Value::Method(_) => true,
        }
    }

    /// Displays the value as it would be written in source, with strings
    /// quoted. [`Display`](fmt::Display) differs only in leaving a top-level
    /// string unquoted.
    pub fn repr(&self) -> impl fmt::Display + '_ {
        Repr(self)
    }
}

/// Structural equality. Targets, their outputs, functions and methods are
/// equal only to themselves.
impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Nil, Value::Nil) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Num(a), Value::Num(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Array(a), Value::Array(b)) => a == b,
            (Value::Dict(a), Value::Dict(b)) => a == b,
            (Value::Quoted(a), Value::Quoted(b)) => a == b,
            (Value::Target(a), Value::Target(b)) => Rc::ptr_eq(a, b),
            (Value::Object(a), Value::Object(b)) => a == b,
            (Value::Output(a, i), Value::Output(b, j)) => Rc::ptr_eq(a, b) && i == j,
            (Value::StreamFile(a), Value::StreamFile(b)) => a == b,
            (Value::Function(a), Value::Function(b)) => ptr::eq(*a, *b),
            (Value::Method(a), Value::Method(b)) => {
                ptr::eq(a.builtin, b.builtin) && a.receiver == b.receiver
            }
            _ => false,
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Str(s) => f.write_str(s),
            _ => Repr(self).fmt(f),
        }
    }
}

struct Repr<'a>(&'a Value);

impl fmt::Display for Repr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Value::Nil => f.write_str("nil"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Num(n) => write!(f, "{n}"),
            Value::Str(s) => write!(f, "{s:?}"),
            Value::Array(items) => {
                f.write_str("[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}", item.repr())?;
                }
                f.write_str("]")
            }
            Value::Dict(entries) => {
                f.write_str("{")?;
                for (i, (key, value)) in entries.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{key:?}: {}", value.repr())?;
                }
                f.write_str("}")
            }
            Value::Quoted(s) => write!(f, "quoted({s:?})"),
            Value::Target(target) => write!(f, "<{target}>"),
            Value::Object(object) => write!(f, "{object}"),
            Value::Output(target, index) => write!(f, "<{target}>[{index}]"),
            Value::StreamFile(path) => write!(f, "stream_file({:?})", path.display().to_string()),
            Value::Function(builtin) => write!(f, "<function {}>", builtin.name),
            Value::Method(method) => {
                write!(
                    f,
                    "<method {}.{}>",
                    method.receiver.ty(),
                    method.builtin.name
                )
            }
        }
    }
}

/// Converts a number used as an index or count to a `usize`, rejecting
/// negative and fractional numbers.
pub fn to_index(n: f64, span: Span) -> Result<usize, RuntimeError> {
    // `usize::MAX as f64` rounds up, so this also rejects it, which is fine.
    if n >= 0.0 && n.fract() == 0.0 && n < usize::MAX as f64 {
        Ok(n as usize)
    } else {
        Err(RuntimeError::InvalidIndex { index: n, span })
    }
}
