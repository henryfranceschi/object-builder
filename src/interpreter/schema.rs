//! Declarative descriptions of the values builtins accept.
//!
//! Schemas only cover the shape of a value, which can be checked mechanically.
//! Anything more specific, such as a number having to be a whole number, is
//! left to the builtin itself.

use std::fmt;
use std::rc::Rc;

use super::target::TargetKind;
use super::value::{Type, Value};

/// The shape a value must have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schema {
    Any,
    /// A value of the given type, with any contents.
    Type(Type),
    /// An array whose elements all match the schema.
    Array(&'static Schema),
    /// A dict with exactly these fields: required fields must be present, and
    /// keys not listed are rejected.
    Dict(&'static [Field]),
    /// A dict with any keys, whose values all match the schema.
    Map(&'static Schema),
    /// A target of the given kind.
    Target(TargetKind),
    /// A value matching any of the schemas.
    Union(&'static [Schema]),
    /// A schema described by a name in messages, for schemas too long to
    /// spell out.
    Named(&'static str, &'static Schema),
}

/// A named slot with a schema: a parameter, a keyword argument or a field
/// of a [`Schema::Dict`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    pub name: &'static str,
    pub schema: Schema,
    pub required: bool,
}

impl Field {
    pub const fn required(name: &'static str, schema: Schema) -> Self {
        Self {
            name,
            schema,
            required: true,
        }
    }

    pub const fn optional(name: &'static str, schema: Schema) -> Self {
        Self {
            name,
            schema,
            required: false,
        }
    }
}

pub const ANY: Schema = Schema::Any;
pub const BOOL: Schema = Schema::Type(Type::Bool);
pub const NUM: Schema = Schema::Type(Type::Num);
pub const STR: Schema = Schema::Type(Type::Str);
pub const ARRAY: Schema = Schema::Type(Type::Array);
pub const DICT: Schema = Schema::Type(Type::Dict);
pub const QUOTED: Schema = Schema::Type(Type::Quoted);

/// Why a value doesn't match a schema, and where within the value.
#[derive(Debug, Clone, PartialEq)]
pub struct Mismatch {
    /// The location of the offending part of the value, outermost first.
    pub path: Vec<PathSegment>,
    pub kind: MismatchKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PathSegment {
    Index(usize),
    Key(Rc<str>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum MismatchKind {
    /// `found` describes the value: its type, or for a target its kind.
    Type {
        expected: Schema,
        found: &'static str,
    },
    MissingKey(&'static str),
    UnexpectedKey(Rc<str>),
}

impl Mismatch {
    fn new(kind: MismatchKind) -> Self {
        Self {
            path: Vec::new(),
            kind,
        }
    }

    fn within(mut self, segment: PathSegment) -> Self {
        self.path.insert(0, segment);
        self
    }

    /// The path in source syntax, e.g. `[1]["name"]`.
    pub fn path(&self) -> impl fmt::Display + '_ {
        Path(&self.path)
    }
}

impl Schema {
    pub fn check(&self, value: &Value) -> Result<(), Mismatch> {
        let mismatch = || {
            Mismatch::new(MismatchKind::Type {
                expected: *self,
                found: describe(value),
            })
        };
        match (self, value) {
            (Schema::Any, _) => Ok(()),
            (Schema::Type(ty), _) if *ty == value.ty() => Ok(()),
            (Schema::Array(element), Value::Array(items)) => {
                items.iter().enumerate().try_for_each(|(i, item)| {
                    element
                        .check(item)
                        .map_err(|m| m.within(PathSegment::Index(i)))
                })
            }
            (Schema::Dict(fields), Value::Dict(entries)) => {
                if let Some(key) = entries
                    .keys()
                    .find(|key| !fields.iter().any(|f| f.name == &***key))
                {
                    return Err(Mismatch::new(MismatchKind::UnexpectedKey(key.clone())));
                }
                for field in *fields {
                    match entries.get(field.name) {
                        Some(entry) => field
                            .schema
                            .check(entry)
                            .map_err(|m| m.within(PathSegment::Key(field.name.into())))?,
                        None if field.required => {
                            return Err(Mismatch::new(MismatchKind::MissingKey(field.name)));
                        }
                        None => {}
                    }
                }
                Ok(())
            }
            (Schema::Map(element), Value::Dict(entries)) => {
                entries.iter().try_for_each(|(key, entry)| {
                    element
                        .check(entry)
                        .map_err(|m| m.within(PathSegment::Key(key.clone())))
                })
            }
            (Schema::Target(kind), Value::Target(target)) if target.kind() == *kind => Ok(()),
            (Schema::Named(_, schema), _) => schema.check(value).map_err(|m| match m.kind {
                // Describe the whole value by the name, rather than spelling
                // out the schema.
                MismatchKind::Type { .. } if m.path.is_empty() => mismatch(),
                _ => m,
            }),
            (Schema::Union(options), _) => {
                if options.iter().any(|option| option.check(value).is_ok()) {
                    return Ok(());
                }
                // If only one option has the right type, its error says more
                // about what is wrong inside the value than listing every option.
                let mut candidates = options.iter().filter(|o| o.accepts_type(value.ty()));
                match (candidates.next(), candidates.next()) {
                    (Some(only), None) => only.check(value),
                    _ => Err(mismatch()),
                }
            }
            _ => Err(mismatch()),
        }
    }

    /// Whether values of type `ty` can match, ignoring their contents.
    fn accepts_type(&self, ty: Type) -> bool {
        match self {
            Schema::Any => true,
            Schema::Type(t) => *t == ty,
            Schema::Array(_) => ty == Type::Array,
            Schema::Dict(_) | Schema::Map(_) => ty == Type::Dict,
            Schema::Target(_) => ty == Type::Target,
            Schema::Union(options) => options.iter().any(|o| o.accepts_type(ty)),
            Schema::Named(_, schema) => schema.accepts_type(ty),
        }
    }
}

/// What a value is, in the terms schemas use: `module target` rather than just
/// `target`, as schemas can ask for a kind of target.
fn describe(value: &Value) -> &'static str {
    match (value, value.ty()) {
        (Value::Target(target), _) if target.is_external() => match target.kind() {
            TargetKind::Module => "external module",
            _ => "external service_program",
        },
        (Value::Target(target), _) => match target.kind() {
            TargetKind::Module => "module target",
            TargetKind::Program => "program target",
            TargetKind::ServiceProgram => "service_program target",
            TargetKind::BoundProgram => "bound_program target",
            TargetKind::Command => "command target",
            TargetKind::DisplayFile => "display_file target",
            TargetKind::CustomTarget => "custom_target target",
            TargetKind::CustomAction => "custom_action target",
        },
        (_, ty) => ty.as_str(),
    }
}

/// Reads as a description, e.g. "string or array of string".
impl fmt::Display for Schema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Schema::Any => f.write_str("any value"),
            Schema::Type(ty) => write!(f, "{ty}"),
            Schema::Array(element @ Schema::Union(_)) => write!(f, "array of ({element})"),
            Schema::Array(element) => write!(f, "array of {element}"),
            Schema::Dict(fields) => {
                f.write_str("{")?;
                for (i, field) in fields.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    let optional = if field.required { "" } else { "?" };
                    write!(f, "{:?}{optional}: {}", field.name, field.schema)?;
                }
                f.write_str("}")
            }
            Schema::Map(element @ Schema::Union(_)) => write!(f, "dict of ({element})"),
            Schema::Map(element) => write!(f, "dict of {element}"),
            Schema::Target(kind) => write!(f, "{kind} target"),
            Schema::Named(name, _) => f.write_str(name),
            Schema::Union(options) => {
                for (i, option) in options.iter().enumerate() {
                    if i > 0 {
                        f.write_str(" or ")?;
                    }
                    write!(f, "{option}")?;
                }
                Ok(())
            }
        }
    }
}

struct Path<'a>(&'a [PathSegment]);

impl fmt::Display for Path<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for segment in self.0 {
            match segment {
                PathSegment::Index(i) => write!(f, "[{i}]")?,
                PathSegment::Key(key) => write!(f, "[{key:?}]")?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STR_OR_STRS: Schema = Schema::Union(&[STR, Schema::Array(&STR)]);
    const OPTIONS: Schema = Schema::Dict(&[
        Field::required("name", STR),
        Field::optional("args", Schema::Array(&STR)),
    ]);

    fn strs(items: &[&str]) -> Value {
        Value::array(items.iter().map(|s| Value::str(*s)).collect())
    }

    fn dict(entries: &[(&str, Value)]) -> Value {
        Value::Dict(Rc::new(
            entries
                .iter()
                .map(|(k, v)| ((*k).into(), v.clone()))
                .collect(),
        ))
    }

    /// The error message parts: the path and what went wrong.
    fn error(schema: Schema, value: &Value) -> String {
        let mismatch = schema.check(value).unwrap_err();
        let kind = match &mismatch.kind {
            MismatchKind::Type { expected, found } => format!("expected {expected}, found {found}"),
            MismatchKind::MissingKey(key) => format!("missing {key:?}"),
            MismatchKind::UnexpectedKey(key) => format!("unexpected {key:?}"),
        };
        format!("{}: {kind}", mismatch.path())
    }

    #[test]
    fn matches() {
        assert!(ANY.check(&Value::Nil).is_ok());
        assert!(STR_OR_STRS.check(&Value::str("a")).is_ok());
        assert!(STR_OR_STRS.check(&strs(&["a", "b"])).is_ok());
        assert!(STR_OR_STRS.check(&strs(&[])).is_ok());
        assert!(OPTIONS.check(&dict(&[("name", Value::str("x"))])).is_ok());
        assert!(
            OPTIONS
                .check(&dict(&[("name", Value::str("x")), ("args", strs(&["a"]))]))
                .is_ok()
        );
    }

    #[test]
    fn mismatches() {
        assert_eq!(
            error(STR_OR_STRS, &Value::Num(1.0)),
            ": expected string or array of string, found number"
        );
        // Only the array option fits, so the error points inside the array.
        assert_eq!(
            error(
                STR_OR_STRS,
                &Value::array(vec![Value::str("a"), Value::Nil])
            ),
            "[1]: expected string, found nil"
        );
        assert_eq!(error(OPTIONS, &dict(&[])), r#": missing "name""#);
        assert_eq!(
            error(
                OPTIONS,
                &dict(&[("name", Value::str("x")), ("nmae", Value::Nil)])
            ),
            r#": unexpected "nmae""#
        );
        assert_eq!(
            error(
                OPTIONS,
                &dict(&[
                    ("name", Value::str("x")),
                    ("args", Value::array(vec![Value::Bool(true)]))
                ])
            ),
            r#"["args"][0]: expected string, found bool"#
        );
    }

    #[test]
    fn display() {
        assert_eq!(
            Schema::Array(&Schema::Union(&[STR, NUM])).to_string(),
            "array of (string or number)"
        );
        assert_eq!(
            OPTIONS.to_string(),
            r#"{"name": string, "args"?: array of string}"#
        );
    }
}
