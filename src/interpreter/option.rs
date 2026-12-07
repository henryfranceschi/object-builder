//! Build options: values given on the command line with `-D name=value`,
//! which the root build file declares and reads with `option`.
//!
//! An option's type comes from its default (or its choices): a string, a
//! bool or a number. One with no default must be given. Every name given
//! must be declared, so a misspelled `-D` fails instead of being ignored;
//! that check is left to whoever runs the build files, once they have run,
//! through [`Options::is_declared`].

use std::collections::BTreeMap;
use std::rc::Rc;

use super::builtins::{Args, Context};
use super::error::RuntimeError;
use super::schema::{BOOL, Field, NUM, STR, Schema};
use super::target::ScopeId;
use super::value::{Type, Value};
use crate::source::Span;

/// The values an option can have.
const SCALAR: Schema = Schema::Named("string, bool or number", &Schema::Union(&[STR, BOOL, NUM]));

pub static OPTION_KEYWORDS: &[Field] = &[
    Field::optional("default", SCALAR),
    Field::optional(
        "choices",
        Schema::Named(
            "array of strings or numbers",
            &Schema::Array(&Schema::Union(&[STR, NUM])),
        ),
    ),
    Field::optional("description", STR),
];

/// The options given to a build, and those its build files declare.
#[derive(Debug, Default)]
pub struct Options {
    /// The values given, by name, as written on the command line.
    given: BTreeMap<String, String>,
    declared: Vec<Declared>,
}

/// An option declared with `option`.
#[derive(Debug, Clone, PartialEq)]
pub struct Declared {
    pub name: String,
    /// What the build file gets: the given value, or else the default.
    pub value: Value,
    pub default: Option<Value>,
    pub choices: Vec<Value>,
    pub description: Option<String>,
    /// The `option` call.
    pub span: Span,
}

impl Declared {
    /// Whether the value is the one given rather than the default.
    pub fn is_given(&self) -> bool {
        self.default.as_ref() != Some(&self.value)
    }
}

impl Options {
    /// Options with these values given, by name.
    pub fn new(given: BTreeMap<String, String>) -> Self {
        Self {
            given,
            declared: Vec::new(),
        }
    }

    /// The options declared so far, in order.
    pub fn declared(&self) -> &[Declared] {
        &self.declared
    }

    /// Whether a build file declared the option `name`.
    pub fn is_declared(&self, name: &str) -> bool {
        self.declared.iter().any(|d| d.name == name)
    }
}

/// Whether `name` can name an option: the same rule as variable names.
pub fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The file in a build directory that keeps the values given there, so
/// they apply again when `build.ninja` is regenerated.
pub const STORED_FILE: &str = "ob.options";

/// Reads the values kept in a [`STORED_FILE`]: `name=value` lines, with
/// blank lines and `#` comments ignored.
pub fn parse_stored(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once('=') {
            Some((name, value)) if is_valid_name(name) => {
                values.insert(name.to_owned(), value.to_owned());
            }
            _ => return Err(format!("line {}: expected `name=value`", i + 1)),
        }
    }
    Ok(values)
}

/// The contents of a [`STORED_FILE`] keeping `values`.
pub fn format_stored(values: &BTreeMap<String, String>) -> String {
    let mut text = String::from(
        "# Build options given to this build directory with `ob -D name=value`;\n\
         # `ob -U name` goes back to the build file's default.\n",
    );
    for (name, value) in values {
        text.push_str(&format!("{name}={value}\n"));
    }
    text
}

/// `option(name, default =, choices =, description =)`: declares a build
/// option, and returns its value.
pub fn option(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let invalid = |message: String, span: Span| RuntimeError::InvalidArgument { message, span };
    if ctx.scope != ScopeId::ROOT {
        return Err(invalid(
            "options are declared in the root build file; pass the value to `subdir` instead"
                .to_owned(),
            args.span,
        ));
    }
    let name_arg = &args.positional[0];
    let Value::Str(name) = &name_arg.node else {
        unreachable!("the signature guarantees a string");
    };
    if !is_valid_name(name) {
        return Err(invalid(
            format!("`{name}` isn't a valid option name: use letters, digits and `_`"),
            name_arg.span,
        ));
    }
    if let Some(first) = ctx.options.declared.iter().find(|d| *d.name == **name) {
        return Err(RuntimeError::DuplicateOption {
            name: name.to_string(),
            span: name_arg.span,
            first: first.span,
        });
    }

    let default = args.keyword("default").map(|v| v.node.clone());
    let choices = match args.keyword("choices") {
        Some(arg) => {
            let Value::Array(items) = &arg.node else {
                unreachable!("the signature guarantees an array");
            };
            if items.is_empty() {
                return Err(invalid("`choices` can't be empty".to_owned(), arg.span));
            }
            items.to_vec()
        }
        None => Vec::new(),
    };
    // The type comes from the default, else from the choices, else it is a
    // string; the choices must all have it, and include the default.
    let ty = default
        .as_ref()
        .or(choices.first())
        .map_or(Type::Str, Value::ty);
    if let Some(arg) = args.keyword("choices") {
        if ty == Type::Bool {
            return Err(invalid(
                "a bool option can't have `choices`".to_owned(),
                arg.span,
            ));
        }
        if let Some(other) = choices.iter().find(|c| c.ty() != ty) {
            return Err(invalid(
                format!(
                    "the choices of a {ty} option must all be {ty}s, found {}",
                    other.repr()
                ),
                arg.span,
            ));
        }
        if let Some(default) = &default
            && !choices.contains(default)
        {
            return Err(invalid(
                format!("the default {} isn't one of the choices", default.repr()),
                args.keyword("default").expect("given").span,
            ));
        }
    }

    let value = match ctx.options.given.get(&**name) {
        Some(text) => {
            let value = parse(text, ty).ok_or_else(|| {
                invalid(
                    format!(
                        "`-D {name}={text}`: option `{name}` must be {}",
                        expected(ty)
                    ),
                    args.span,
                )
            })?;
            if !choices.is_empty() && !choices.contains(&value) {
                let list = choices
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(invalid(
                    format!("`-D {name}={text}`: option `{name}` must be one of {list}"),
                    args.span,
                ));
            }
            value
        }
        None => default.clone().ok_or_else(|| {
            invalid(
                format!("option `{name}` has no default, so it must be given with `-D {name}=...`"),
                args.span,
            )
        })?,
    };

    ctx.options.declared.push(Declared {
        name: name.to_string(),
        value: value.clone(),
        default,
        choices,
        description: args.keyword("description").map(|v| v.node.to_string()),
        span: args.span,
    });
    Ok(value)
}

/// `text` from the command line as a value of type `ty`.
fn parse(text: &str, ty: Type) -> Option<Value> {
    match ty {
        Type::Bool => match text {
            "true" => Some(Value::Bool(true)),
            "false" => Some(Value::Bool(false)),
            _ => None,
        },
        Type::Num => text
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(Value::Num),
        _ => Some(Value::Str(Rc::from(text))),
    }
}

fn expected(ty: Type) -> &'static str {
    match ty {
        Type::Bool => "`true` or `false`",
        Type::Num => "a number",
        _ => "a string",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Interpreter, parse};

    fn run(src: &str, given: &[(&str, &str)]) -> Result<(String, Options), RuntimeError> {
        let parsed = parse(src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let given = given
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let mut out = Vec::new();
        let mut interpreter = Interpreter::new(&mut out).with_options(Options::new(given));
        interpreter.run(&parsed.ast)?;
        let options = interpreter.into_options();
        Ok((String::from_utf8(out).unwrap(), options))
    }

    fn output(src: &str, given: &[(&str, &str)]) -> String {
        run(src, given).unwrap().0
    }

    fn error(src: &str, given: &[(&str, &str)]) -> String {
        run(src, given).unwrap_err().to_string()
    }

    #[test]
    fn stored() {
        let values = BTreeMap::from([
            ("lib".to_owned(), "hdev".to_owned()),
            ("text".to_owned(), "a = b # c".to_owned()),
            ("empty".to_owned(), String::new()),
        ]);
        assert_eq!(parse_stored(&format_stored(&values)), Ok(values));
        assert_eq!(
            parse_stored("\n# x\nlib=a\nbad line\n"),
            Err("line 4: expected `name=value`".to_owned())
        );
    }

    #[test]
    fn values() {
        let src = r#"
            println(option("lib", default = "rsm"));
            println(option("debug", default = false));
            println(option("level", default = 1));
            println(option("rel", choices = ["*current", "V7R5M0"]));
        "#;
        assert_eq!(output(src, &[("rel", "V7R5M0")]), "rsm\nfalse\n1\nV7R5M0\n");
        assert_eq!(
            output(
                src,
                &[
                    ("lib", "hdev"),
                    ("debug", "true"),
                    ("level", "2.5"),
                    ("rel", "*current")
                ]
            ),
            "hdev\ntrue\n2.5\n*current\n"
        );
        // Without a default or choices it is a string.
        assert_eq!(
            output(r#"println(option("x").type_name());"#, &[("x", "1")]),
            "string\n"
        );
    }

    #[test]
    fn declared() {
        let (_, options) = run(
            r#"option("lib", default = "rsm", description = "Library"); option("debug", default = false);"#,
            &[("debug", "true"), ("typo", "x")],
        )
        .unwrap();
        let [lib, debug] = options.declared() else {
            panic!("{:?}", options.declared());
        };
        assert_eq!(lib.name, "lib");
        assert!(!lib.is_given());
        assert_eq!(lib.description.as_deref(), Some("Library"));
        assert!(debug.is_given());
        assert!(options.is_declared("lib"));
        assert!(!options.is_declared("typo"));
    }

    #[test]
    fn given_values_are_checked() {
        assert_eq!(
            error(r#"option("debug", default = false);"#, &[("debug", "yes")]),
            "`-D debug=yes`: option `debug` must be `true` or `false`"
        );
        assert_eq!(
            error(r#"option("n", default = 1);"#, &[("n", "one")]),
            "`-D n=one`: option `n` must be a number"
        );
        assert_eq!(
            error(r#"option("n", default = 1);"#, &[("n", "inf")]),
            "`-D n=inf`: option `n` must be a number"
        );
        assert_eq!(
            error(r#"option("rel", choices = ["a", "b"]);"#, &[("rel", "c")]),
            "`-D rel=c`: option `rel` must be one of a, b"
        );
        assert_eq!(
            error(r#"option("lib");"#, &[]),
            "option `lib` has no default, so it must be given with `-D lib=...`"
        );
    }

    #[test]
    fn declarations_are_checked() {
        assert_eq!(
            error(r#"option("a-b");"#, &[]),
            "`a-b` isn't a valid option name: use letters, digits and `_`"
        );
        assert_eq!(
            error(
                r#"option("a", default = 1); option("a", default = 2);"#,
                &[]
            ),
            "option `a` is already declared"
        );
        assert_eq!(
            error(r#"option("a", default = "x", choices = ["y"]);"#, &[]),
            r#"the default "x" isn't one of the choices"#
        );
        assert_eq!(
            error(r#"option("a", default = "x", choices = ["x", 1]);"#, &[]),
            "the choices of a string option must all be strings, found 1"
        );
        assert_eq!(
            error(r#"option("a", default = true, choices = [1]);"#, &[]),
            "a bool option can't have `choices`"
        );
        assert_eq!(
            error(r#"option("a", choices = []);"#, &[]),
            "`choices` can't be empty"
        );
        assert_eq!(
            error(r#"option("a", default = [1]);"#, &[]),
            "`option` expects `default` to be string, bool or number, found array"
        );
    }
}
