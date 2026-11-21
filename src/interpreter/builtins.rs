//! Native functions and methods.

use std::fmt;
use std::io::Write;

use super::error::RuntimeError;
use super::value::{Type, Value, to_index};
use crate::ast::{Ident, Spanned};
use crate::source::Span;

pub type NativeFn = fn(&mut Context<'_>, Args) -> Result<Value, RuntimeError>;

/// A function or method implemented in Rust.
pub struct Builtin {
    pub name: &'static str,
    /// The number of positional arguments, not counting a method's receiver.
    pub arity: Arity,
    /// The keyword arguments accepted; any others are an error.
    pub keywords: &'static [&'static str],
    pub call: NativeFn,
}

impl fmt::Debug for Builtin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builtin")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arity {
    pub min: usize,
    pub max: Option<usize>,
}

impl Arity {
    pub const fn exactly(n: usize) -> Self {
        Self {
            min: n,
            max: Some(n),
        }
    }

    pub const fn range(min: usize, max: usize) -> Self {
        Self {
            min,
            max: Some(max),
        }
    }

    pub const fn at_least(min: usize) -> Self {
        Self { min, max: None }
    }

    pub fn accepts(self, count: usize) -> bool {
        count >= self.min && self.max.is_none_or(|max| count <= max)
    }
}

impl fmt::Display for Arity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let noun = |n| if n == 1 { "argument" } else { "arguments" };
        match self.max {
            Some(max) if max == self.min => write!(f, "{max} {}", noun(max)),
            Some(max) => write!(f, "{} to {max} {}", self.min, noun(max)),
            None => write!(f, "at least {} {}", self.min, noun(self.min)),
        }
    }
}

/// What native functions can reach of the interpreter.
pub struct Context<'a> {
    pub out: &'a mut dyn Write,
}

/// The arguments of a call, already checked against the builtin's arity and
/// keywords.
#[derive(Debug)]
pub struct Args {
    /// The whole call expression.
    pub span: Span,
    /// The value a method was looked up on, `None` for plain functions.
    pub receiver: Option<Value>,
    pub positional: Vec<Spanned<Value>>,
    pub keywords: Vec<(Ident, Spanned<Value>)>,
}

impl Args {
    fn receiver(&self) -> &Value {
        self.receiver
            .as_ref()
            .expect("methods are always called with a receiver")
    }
}

fn expect_index(arg: &Spanned<Value>) -> Result<usize, RuntimeError> {
    match arg.node {
        Value::Num(n) => to_index(n, arg.span),
        ref other => Err(RuntimeError::TypeMismatch {
            expected: "number",
            found: other.ty(),
            span: arg.span,
        }),
    }
}

/// Functions available as global variables.
pub static FUNCTIONS: &[Builtin] = &[Builtin {
    name: "println",
    arity: Arity::at_least(0),
    keywords: &[],
    call: println,
}];

/// Methods available on every value.
static ANY_METHODS: &[Builtin] = &[Builtin {
    name: "type_name",
    arity: Arity::exactly(0),
    keywords: &[],
    call: type_name,
}];

static STRING_METHODS: &[Builtin] = &[
    Builtin {
        name: "len",
        arity: Arity::exactly(0),
        keywords: &[],
        call: string_len,
    },
    Builtin {
        name: "substring",
        arity: Arity::range(1, 2),
        keywords: &[],
        call: string_substring,
    },
];

static ARRAY_METHODS: &[Builtin] = &[Builtin {
    name: "len",
    arity: Arity::exactly(0),
    keywords: &[],
    call: array_len,
}];

static DICT_METHODS: &[Builtin] = &[
    Builtin {
        name: "len",
        arity: Arity::exactly(0),
        keywords: &[],
        call: dict_len,
    },
    Builtin {
        name: "keys",
        arity: Arity::exactly(0),
        keywords: &[],
        call: dict_keys,
    },
    Builtin {
        name: "values",
        arity: Arity::exactly(0),
        keywords: &[],
        call: dict_values,
    },
    Builtin {
        name: "entries",
        arity: Arity::exactly(0),
        keywords: &[],
        call: dict_entries,
    },
];

/// Finds the method `name` of values of type `ty`.
pub fn method(ty: Type, name: &str) -> Option<&'static Builtin> {
    let methods = match ty {
        Type::Str => STRING_METHODS,
        Type::Array => ARRAY_METHODS,
        Type::Dict => DICT_METHODS,
        _ => &[],
    };
    methods.iter().chain(ANY_METHODS).find(|m| m.name == name)
}

/// Prints its arguments separated by spaces, followed by a newline.
fn println(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let mut line = String::new();
    for (i, arg) in args.positional.iter().enumerate() {
        if i > 0 {
            line.push(' ');
        }
        line.push_str(&arg.node.to_string());
    }
    writeln!(ctx.out, "{line}").map_err(|err| RuntimeError::Io {
        message: format!("failed to write output: {err}"),
        span: args.span,
    })?;
    Ok(Value::Nil)
}

fn type_name(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::str(args.receiver().ty().as_str()))
}

fn string_len(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let Value::Str(s) = args.receiver() else {
        unreachable!("string method called on a non-string")
    };
    Ok(Value::Num(s.chars().count() as f64))
}

/// `s.substring(start, count)`: up to `count` characters of `s` from `start`,
/// or all of them if `count` is omitted.
fn string_substring(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let Value::Str(s) = args.receiver() else {
        unreachable!("string method called on a non-string")
    };
    let start = expect_index(&args.positional[0])?;
    let count = args.positional.get(1).map(expect_index).transpose()?;

    let len = s.chars().count();
    if start > len {
        return Err(RuntimeError::InvalidArgument {
            message: format!("start {start} is past the end of a string of length {len}"),
            span: args.positional[0].span,
        });
    }
    let substring: String = s
        .chars()
        .skip(start)
        .take(count.unwrap_or(usize::MAX))
        .collect();
    Ok(Value::str(substring))
}

fn array_len(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let Value::Array(items) = args.receiver() else {
        unreachable!("array method called on a non-array")
    };
    Ok(Value::Num(items.len() as f64))
}

fn dict_len(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let Value::Dict(entries) = args.receiver() else {
        unreachable!("dict method called on a non-dict")
    };
    Ok(Value::Num(entries.len() as f64))
}

fn dict_keys(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let Value::Dict(entries) = args.receiver() else {
        unreachable!("dict method called on a non-dict")
    };
    Ok(Value::array(
        entries.keys().map(|key| Value::Str(key.clone())).collect(),
    ))
}

fn dict_values(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let Value::Dict(entries) = args.receiver() else {
        unreachable!("dict method called on a non-dict")
    };
    Ok(Value::array(entries.values().cloned().collect()))
}

/// The entries of a dict as `[key, value]` pairs.
fn dict_entries(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let Value::Dict(entries) = args.receiver() else {
        unreachable!("dict method called on a non-dict")
    };
    Ok(Value::array(
        entries
            .iter()
            .map(|(key, value)| Value::array(vec![Value::Str(key.clone()), value.clone()]))
            .collect(),
    ))
}
