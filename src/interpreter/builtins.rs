//! Native functions and methods.
//!
//! Each builtin declares its signature: its positional parameters, keyword
//! arguments and the [`Schema`] of each. Calls are checked against the
//! signature before the builtin runs, so builtins only have to check what a
//! schema can't express.

use std::fmt;
use std::io::Write;
use std::rc::Rc;

use super::error::RuntimeError;
use super::option::{self, Options};
use super::schema::{ANY, Field, Mismatch, NUM, PathSegment, STR, Schema};
use super::target::{self, Build, ScopeId};
use super::value::{Dict, Type, Value, to_index};
use crate::ast::{Ident, Spanned};
use crate::source::Span;

pub type NativeFn = fn(&mut Context<'_>, Args) -> Result<Value, RuntimeError>;

/// How a builtin is run.
#[derive(Clone, Copy)]
pub enum Call {
    /// By calling the function.
    Native(NativeFn),
    /// By the interpreter itself, as it needs more than a [`Context`].
    Intrinsic(Intrinsic),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intrinsic {
    /// `subdir(dir, name = value, ...)`: runs the build file in `dir`.
    Subdir,
}

/// A function or method implemented in Rust.
pub struct Builtin {
    pub name: &'static str,
    /// Positional parameters, required ones first. A method's receiver is not
    /// one of them.
    pub params: &'static [Field],
    /// Further positional arguments, for variadic builtins. If it is required
    /// at least one must be given.
    pub rest: Option<Field>,
    /// Keyword arguments; any not listed are rejected, unless
    /// `other_keywords` is set.
    pub keywords: &'static [Field],
    /// The schema of keyword arguments of any other name, if they are
    /// allowed.
    pub other_keywords: Option<Schema>,
    pub call: Call,
}

impl Builtin {
    /// A builtin taking no arguments.
    pub const fn new(name: &'static str, call: NativeFn) -> Self {
        Self::with_call(name, Call::Native(call))
    }

    /// A builtin the interpreter runs itself, taking no arguments.
    pub const fn intrinsic(name: &'static str, intrinsic: Intrinsic) -> Self {
        Self::with_call(name, Call::Intrinsic(intrinsic))
    }

    const fn with_call(name: &'static str, call: Call) -> Self {
        Self {
            name,
            params: &[],
            rest: None,
            keywords: &[],
            other_keywords: None,
            call,
        }
    }

    pub const fn params(self, params: &'static [Field]) -> Self {
        Self { params, ..self }
    }

    pub const fn rest(self, rest: Field) -> Self {
        Self {
            rest: Some(rest),
            ..self
        }
    }

    pub const fn keywords(self, keywords: &'static [Field]) -> Self {
        Self { keywords, ..self }
    }

    pub const fn other_keywords(self, schema: Schema) -> Self {
        Self {
            other_keywords: Some(schema),
            ..self
        }
    }

    pub fn arity(&self) -> Arity {
        let required = self.params.iter().filter(|p| p.required).count();
        match self.rest {
            Some(rest) => Arity::at_least(required + usize::from(rest.required)),
            None => Arity::range(required, self.params.len()),
        }
    }

    /// Checks the arguments of a call against the signature.
    pub(super) fn bind(
        &'static self,
        span: Span,
        receiver: Option<Value>,
        positional: Vec<Spanned<Value>>,
        keywords: Vec<(Ident, Spanned<Value>)>,
    ) -> Result<Args, RuntimeError> {
        let arity = self.arity();
        if !arity.accepts(positional.len()) {
            return Err(RuntimeError::WrongArgumentCount {
                function: self.name,
                arity,
                found: positional.len(),
                span,
            });
        }

        for (i, arg) in positional.iter().enumerate() {
            let result = match self.params.get(i) {
                Some(param) => param.schema.check(&arg.node).map_err(|m| (param, m)),
                None => {
                    let rest = self.rest.as_ref().expect("the arity has been checked");
                    let index = PathSegment::Index(i - self.params.len());
                    rest.schema.check(&arg.node).map_err(|mut m| {
                        m.path.insert(0, index);
                        (rest, m)
                    })
                }
            };
            result.map_err(|(param, mismatch)| self.mismatch(param, mismatch, arg.span))?;
        }

        for (i, (keyword, arg)) in keywords.iter().enumerate() {
            let other;
            let field = match (
                self.keywords.iter().find(|f| f.name == keyword.name),
                self.other_keywords,
            ) {
                (Some(field), _) => field,
                (None, Some(schema)) => {
                    // Named `keyword` in messages, as the name isn't static.
                    other = Field::optional("keyword", schema);
                    &other
                }
                (None, None) => {
                    return Err(RuntimeError::UnknownKeyword {
                        function: self.name,
                        keyword: keyword.name.clone(),
                        span: keyword.span,
                    });
                }
            };
            if let Some((first, _)) = keywords[..i].iter().find(|(k, _)| k.name == keyword.name) {
                return Err(RuntimeError::DuplicateKeyword {
                    keyword: keyword.name.clone(),
                    span: keyword.span,
                    first: first.span,
                });
            }
            field
                .schema
                .check(&arg.node)
                .map_err(|mismatch| self.mismatch(field, mismatch, arg.span))?;
        }
        if let Some(missing) = self
            .keywords
            .iter()
            .find(|f| f.required && !keywords.iter().any(|(k, _)| k.name == f.name))
        {
            return Err(RuntimeError::MissingKeyword {
                function: self.name,
                keyword: missing.name,
                span,
            });
        }

        Ok(Args {
            span,
            receiver,
            positional,
            keywords,
        })
    }

    fn mismatch(&self, param: &Field, mismatch: Mismatch, span: Span) -> RuntimeError {
        RuntimeError::ArgumentMismatch {
            function: self.name,
            param: param.name,
            mismatch: Box::new(mismatch),
            span,
        }
    }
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
    pub build: &'a mut Build,
    pub options: &'a mut Options,
    /// The scope of the build file being run.
    pub scope: ScopeId,
}

/// The arguments of a call, already checked against the builtin's signature.
#[derive(Debug)]
pub struct Args {
    /// The whole call expression.
    pub span: Span,
    /// The value a method was looked up on, `None` for plain functions.
    pub receiver: Option<Value>,
    pub positional: Vec<Spanned<Value>>,
    pub keywords: Vec<(Ident, Spanned<Value>)>,
}

/// Accessors for arguments whose type the signature guarantees. They panic if
/// the signature doesn't, as that is a bug in the builtin.
impl Args {
    pub fn get(&self, i: usize) -> Option<&Spanned<Value>> {
        self.positional.get(i)
    }

    pub fn keyword(&self, name: &str) -> Option<&Spanned<Value>> {
        self.keywords
            .iter()
            .find(|(k, _)| k.name == name)
            .map(|(_, v)| v)
    }

    pub fn num(&self, i: usize) -> f64 {
        match self.positional[i].node {
            Value::Num(n) => n,
            ref other => unchecked(Type::Num, other),
        }
    }

    pub fn str(&self, i: usize) -> &Rc<str> {
        match &self.positional[i].node {
            Value::Str(s) => s,
            other => unchecked(Type::Str, other),
        }
    }

    pub fn receiver(&self) -> &Value {
        self.receiver
            .as_ref()
            .expect("methods are always called with a receiver")
    }

    pub fn receiver_str(&self) -> &Rc<str> {
        match self.receiver() {
            Value::Str(s) => s,
            other => unchecked(Type::Str, other),
        }
    }

    pub fn receiver_array(&self) -> &Rc<Vec<Value>> {
        match self.receiver() {
            Value::Array(items) => items,
            other => unchecked(Type::Array, other),
        }
    }

    pub fn receiver_dict(&self) -> &Rc<Dict> {
        match self.receiver() {
            Value::Dict(entries) => entries,
            other => unchecked(Type::Dict, other),
        }
    }
}

fn unchecked(expected: Type, found: &Value) -> ! {
    panic!(
        "the signature should guarantee a {expected}, found {}",
        found.ty()
    )
}

/// Functions available as global variables.
pub static FUNCTIONS: &[Builtin] = &[
    Builtin::new("println", println).rest(Field::optional("values", ANY)),
    Builtin::new("quoted", quoted).params(&[Field::required("text", STR)]),
    Builtin::new("option", option::option)
        .params(&[Field::required("name", STR)])
        .keywords(option::OPTION_KEYWORDS),
    Builtin::new("module", target::define_module)
        .params(&[Field::required("name", STR), Field::required("source", STR)])
        .keywords(target::MODULE_KEYWORDS),
    Builtin::new("program", target::define_program)
        .params(&[Field::required("name", STR)])
        .rest(Field::optional("sources", target::SOURCES))
        .keywords(target::PROGRAM_KEYWORDS),
    Builtin::new("service_program", target::define_service_program)
        .params(&[Field::required("name", STR)])
        .rest(Field::optional("sources", target::SOURCES))
        .keywords(target::SERVICE_PROGRAM_KEYWORDS),
    Builtin::new("bound_program", target::define_bound_program)
        .params(&[Field::required("name", STR), Field::required("source", STR)])
        .keywords(target::BOUND_PROGRAM_KEYWORDS),
    Builtin::new("command", target::define_command)
        .params(&[Field::required("name", STR), Field::required("source", STR)])
        .keywords(target::COMMAND_KEYWORDS),
    Builtin::new("display_file", target::define_display_file)
        .params(&[Field::required("name", STR), Field::required("source", STR)])
        .keywords(target::DISPLAY_FILE_KEYWORDS),
    Builtin::new("external_module", target::define_external_module)
        .params(&[Field::required("name", STR)])
        .keywords(target::EXTERNAL_KEYWORDS),
    Builtin::new(
        "external_service_program",
        target::define_external_service_program,
    )
    .params(&[Field::required("name", STR)])
    .keywords(target::EXTERNAL_KEYWORDS),
    Builtin::new("custom_target", target::define_custom_target)
        .params(&[
            Field::required("name", STR),
            Field::required("command", STR),
        ])
        .keywords(target::CUSTOM_TARGET_KEYWORDS),
    Builtin::new("custom_action", target::define_custom_action)
        .params(&[
            Field::required("name", STR),
            Field::required("command", STR),
        ])
        .keywords(target::CUSTOM_ACTION_KEYWORDS),
    Builtin::new("object", target::object)
        .params(&[Field::required("name", STR), Field::required("type", STR)])
        .keywords(target::OBJECT_KEYWORDS),
    Builtin::new("stream_file", target::stream_file).params(&[Field::required("path", STR)]),
    Builtin::new("defaults", target::defaults).keywords(target::DEFAULTS_KEYWORDS),
    Builtin::intrinsic("subdir", Intrinsic::Subdir)
        .params(&[Field::required("dir", STR)])
        .other_keywords(ANY),
];

/// Methods available on every value.
static ANY_METHODS: &[Builtin] = &[Builtin::new("type_name", type_name)];

static STRING_METHODS: &[Builtin] = &[
    Builtin::new("len", string_len),
    Builtin::new("substring", string_substring)
        .params(&[Field::required("start", NUM), Field::optional("count", NUM)]),
    Builtin::new("uppercase", string_uppercase),
    Builtin::new("lowercase", string_lowercase),
    Builtin::new("starts_with", string_starts_with).params(&[Field::required("prefix", STR)]),
    Builtin::new("ends_with", string_ends_with).params(&[Field::required("suffix", STR)]),
    Builtin::new("contains", string_contains).params(&[Field::required("text", STR)]),
    Builtin::new("replace", string_replace)
        .params(&[Field::required("from", STR), Field::required("to", STR)]),
    Builtin::new("split", string_split).params(&[Field::required("separator", STR)]),
];

static ARRAY_METHODS: &[Builtin] = &[
    Builtin::new("len", array_len),
    Builtin::new("join", array_join).params(&[Field::required("separator", STR)]),
];

static DICT_METHODS: &[Builtin] = &[
    Builtin::new("len", dict_len),
    Builtin::new("keys", dict_keys),
    Builtin::new("values", dict_values),
    Builtin::new("entries", dict_entries),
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

/// `quoted(s)`: `s` as a CL character string, for options such as TEXT.
fn quoted(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::Quoted(args.str(0).clone()))
}

fn type_name(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::str(args.receiver().ty().as_str()))
}

fn string_len(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::Num(args.receiver_str().chars().count() as f64))
}

/// `s.substring(start, count)`: up to `count` characters of `s` from `start`,
/// or all of them if `count` is omitted.
fn string_substring(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let s = args.receiver_str();
    let start = to_index(args.num(0), args.positional[0].span)?;
    let count = args
        .get(1)
        .map(|arg| to_index(args.num(1), arg.span))
        .transpose()?;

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

fn string_uppercase(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::str(args.receiver_str().to_uppercase()))
}

fn string_lowercase(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::str(args.receiver_str().to_lowercase()))
}

fn string_starts_with(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::Bool(args.receiver_str().starts_with(&**args.str(0))))
}

fn string_ends_with(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::Bool(args.receiver_str().ends_with(&**args.str(0))))
}

fn string_contains(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::Bool(args.receiver_str().contains(&**args.str(0))))
}

/// `s.replace(from, to)`: `s` with every `from` replaced by `to`.
fn string_replace(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let from = non_empty(&args, 0, "the text to replace")?;
    Ok(Value::str(args.receiver_str().replace(from, args.str(1))))
}

/// `s.split(separator)`: the parts of `s` between separators, which may be
/// empty. Without any separator in it, `s` is the only part.
fn string_split(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let separator = non_empty(&args, 0, "the separator")?;
    Ok(Value::array(
        args.receiver_str()
            .split(separator)
            .map(Value::str)
            .collect(),
    ))
}

/// The string argument `i`, called `what` in the error if it is empty.
fn non_empty<'a>(args: &'a Args, i: usize, what: &str) -> Result<&'a str, RuntimeError> {
    let s = args.str(i);
    if s.is_empty() {
        return Err(RuntimeError::InvalidArgument {
            message: format!("{what} can't be empty"),
            span: args.positional[i].span,
        });
    }
    Ok(s)
}

/// `xs.join(separator)`: the strings of `xs` with `separator` between them.
fn array_join(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let strings: Vec<&str> = args
        .receiver_array()
        .iter()
        .enumerate()
        .map(|(i, item)| match item {
            Value::Str(s) => Ok(&**s),
            other => Err(RuntimeError::InvalidArgument {
                message: format!(
                    "`join` expects an array of strings, found {} at index {i}",
                    other.ty()
                ),
                span: args.span,
            }),
        })
        .collect::<Result<_, _>>()?;
    Ok(Value::str(strings.join(args.str(0))))
}

fn array_len(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::Num(args.receiver_array().len() as f64))
}

fn dict_len(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::Num(args.receiver_dict().len() as f64))
}

fn dict_keys(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let keys = args.receiver_dict().keys();
    Ok(Value::array(
        keys.map(|key| Value::Str(key.clone())).collect(),
    ))
}

fn dict_values(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    Ok(Value::array(
        args.receiver_dict().values().cloned().collect(),
    ))
}

/// The entries of a dict as `[key, value]` pairs.
fn dict_entries(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let entries = args.receiver_dict().iter();
    Ok(Value::array(
        entries
            .map(|(key, value)| Value::array(vec![Value::Str(key.clone()), value.clone()]))
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interpreter::schema::BOOL;

    #[test]
    fn signatures_are_well_formed() {
        let tables = [
            FUNCTIONS,
            ANY_METHODS,
            STRING_METHODS,
            ARRAY_METHODS,
            DICT_METHODS,
        ];
        for builtin in tables.into_iter().flatten() {
            let name = builtin.name;
            assert!(
                builtin.params.is_sorted_by_key(|p| !p.required),
                "`{name}` has a required parameter after an optional one"
            );
            assert!(
                builtin
                    .rest
                    .is_none_or(|_| builtin.params.iter().all(|p| p.required)),
                "`{name}` has both optional and rest parameters"
            );
            let mut names: Vec<_> = builtin
                .params
                .iter()
                .chain(builtin.rest.as_ref())
                .chain(builtin.keywords)
                .map(|f| f.name)
                .collect();
            names.sort_unstable();
            let len = names.len();
            names.dedup();
            assert_eq!(names.len(), len, "`{name}` has duplicate parameter names");
        }
    }

    /// Exercises the checks with a signature none of the real builtins have yet.
    #[test]
    fn bind() {
        static TARGET: Builtin = Builtin::new("target", |_, _| Ok(Value::Nil))
            .params(&[Field::required("name", STR)])
            .rest(Field::required(
                "sources",
                Schema::Union(&[STR, Schema::Array(&STR)]),
            ))
            .keywords(&[
                Field::required("library", STR),
                Field::optional("debug", BOOL),
            ]);

        let span = Span::default();
        let arg = |value| Spanned::new(value, span);
        let kw = |name: &str, value| {
            (
                Ident {
                    name: name.to_owned(),
                    span,
                },
                arg(value),
            )
        };
        let bind = |positional, keywords| {
            TARGET
                .bind(span, None, positional, keywords)
                .map(drop)
                .map_err(|err| err.to_string())
        };
        let library = || kw("library", Value::str("lib"));

        assert_eq!(
            bind(
                vec![
                    arg(Value::str("t")),
                    arg(Value::str("a.c")),
                    arg(Value::array(vec![]))
                ],
                vec![library(), kw("debug", Value::Bool(true))],
            ),
            Ok(())
        );
        assert_eq!(
            bind(vec![arg(Value::str("t"))], vec![library()]),
            Err("`target` takes at least 2 arguments, but 1 was given".into())
        );
        assert_eq!(
            bind(
                vec![arg(Value::Num(1.0)), arg(Value::str("a.c"))],
                vec![library()]
            ),
            Err("`target` expects `name` to be string, found number".into())
        );
        assert_eq!(
            bind(
                vec![
                    arg(Value::str("t")),
                    arg(Value::str("a.c")),
                    arg(Value::array(vec![Value::str("b.c"), Value::Nil])),
                ],
                vec![library()],
            ),
            Err("`target` expects `sources[1][1]` to be string, found nil".into())
        );
        assert_eq!(
            bind(vec![arg(Value::str("t")), arg(Value::str("a.c"))], vec![]),
            Err("`target` requires the keyword argument `library`".into())
        );
        assert_eq!(
            bind(
                vec![arg(Value::str("t")), arg(Value::str("a.c"))],
                vec![library(), kw("debug", Value::Nil)],
            ),
            Err("`target` expects `debug` to be bool, found nil".into())
        );
    }
}
