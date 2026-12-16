//! Tree-walking interpreter.

pub mod builtins;
mod error;
pub mod option;
pub mod schema;
pub mod target;
mod value;

use std::collections::HashMap;
use std::io::{self, Write};
use std::mem;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

pub use error::RuntimeError;
pub use option::{Declared, Options};
pub use target::{Build, Scope, ScopeId, Target};
pub use value::{Dict, Method, Type, Value};

use crate::ast::{Arg, Ast, BinaryOp, Block, Expr, ExprKind, Spanned, Stmt, StmtKind, UnaryOp};
use crate::parser::parse_file;
use crate::source::{Source, Sources, Span};
use builtins::{Args, Call, Context, Intrinsic};
use target::TargetKind;
use value::to_index;

type Result<T, E = RuntimeError> = std::result::Result<T, E>;

/// The name of the build file in each directory included with `subdir`.
pub const BUILD_FILE: &str = "ob.build";

/// Reads a build file.
pub type ReadFile = Box<dyn Fn(&Path) -> io::Result<String>>;

/// Runs build files, writing their output to `out`.
///
/// Each build file has a single, global scope: variables assigned in blocks
/// remain defined after them. A file included with `subdir` starts with only
/// the builtins and the values passed to it.
pub struct Interpreter<W> {
    globals: HashMap<String, Value>,
    build: Build,
    /// The scope of the build file being run.
    scope: ScopeId,
    /// The directory of the root build file, which included directories are
    /// relative to.
    root: PathBuf,
    read: ReadFile,
    sources: Sources,
    /// The `subdir` call that included each directory, relative to `root`.
    subdirs: HashMap<PathBuf, Span>,
    options: Options,
    out: W,
}

impl<W: Write> Interpreter<W> {
    /// An interpreter for a root build file in the current directory, which
    /// reads included build files from the file system.
    pub fn new(out: W) -> Self {
        Self {
            globals: builtin_globals(),
            build: Build::default(),
            scope: ScopeId::ROOT,
            root: PathBuf::new(),
            read: Box::new(|path| std::fs::read_to_string(path)),
            sources: Sources::new(),
            subdirs: HashMap::new(),
            options: Options::default(),
            out,
        }
    }

    /// Sets the directory of the root build file.
    pub fn root(self, root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            ..self
        }
    }

    /// Sets how included build files are read.
    pub fn read_with(self, read: impl Fn(&Path) -> io::Result<String> + 'static) -> Self {
        Self {
            read: Box::new(read),
            ..self
        }
    }

    /// Sets the build options given.
    pub fn with_options(self, options: Options) -> Self {
        Self { options, ..self }
    }

    /// The build options given, and those declared so far.
    pub fn options(&self) -> &Options {
        &self.options
    }

    pub fn into_options(self) -> Options {
        self.options
    }

    /// Runs `ast` as the root build file, stopping at the first error.
    pub fn run(&mut self, ast: &Ast) -> Result<()> {
        ast.stmts.iter().try_for_each(|stmt| self.exec(stmt))
    }

    /// The files read so far. The root build file is added by whoever parses
    /// it, before running it, so its spans can be rendered too.
    pub fn sources(&self) -> &Sources {
        &self.sources
    }

    pub fn sources_mut(&mut self) -> &mut Sources {
        &mut self.sources
    }

    /// The value of the global variable `name`.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.globals.get(name)
    }

    /// What the build files have defined so far.
    pub fn build(&self) -> &Build {
        &self.build
    }

    /// Runs the build file in the directory `args` names, relative to the
    /// current build file's, in a scope of its own. Returns its variables
    /// as a dict.
    fn subdir(&mut self, args: Args) -> Result<Value> {
        let arg = &args.positional[0];
        let Value::Str(given) = &arg.node else {
            unreachable!("the signature guarantees a string");
        };
        let invalid = |message| RuntimeError::InvalidArgument {
            message,
            span: arg.span,
        };
        let current = &self.build.scope(self.scope).dir;
        let dir = normalize(&current.join(&**given)).ok_or_else(|| {
            invalid(format!(
                "`{given}` must be a relative path to a directory within the root \
                 build file's directory"
            ))
        })?;
        if dir.as_os_str().is_empty() {
            return Err(invalid(format!(
                "`{given}` is the root build file's directory"
            )));
        }
        if let Some(&first) = self.subdirs.get(&dir) {
            return Err(RuntimeError::DuplicateSubdir {
                dir: dir.display().to_string(),
                span: arg.span,
                first,
            });
        }

        let path = self.root.join(&dir).join(BUILD_FILE);
        let name = path.display().to_string();
        let text = (self.read)(&path).map_err(|err| RuntimeError::Io {
            message: format!("failed to read `{name}`: {err}"),
            span: arg.span,
        })?;
        let file = self.sources.add(Source::new(name.clone(), text));
        let parsed = parse_file(self.sources.get(file).text(), file);
        if !parsed.diagnostics.is_empty() {
            return Err(RuntimeError::SyntaxErrors {
                path: name,
                diagnostics: parsed.diagnostics,
                span: arg.span,
            });
        }
        self.subdirs.insert(dir.clone(), arg.span);

        let mut predefined = builtin_globals();
        for (keyword, value) in &args.keywords {
            predefined.insert(keyword.name.clone(), value.node.clone());
        }
        let scope = self.build.add_scope(dir, self.scope);
        let outer_scope = mem::replace(&mut self.scope, scope);
        let outer_globals = mem::replace(&mut self.globals, predefined.clone());
        let result = self.run(&parsed.ast);
        let globals = mem::replace(&mut self.globals, outer_globals);
        self.scope = outer_scope;
        result?;

        // Builtins and values passed in that are left as they were aren't
        // the file's own.
        let variables = globals
            .into_iter()
            .filter(|(name, value)| predefined.get(name) != Some(value))
            .map(|(name, value)| (name.into(), value))
            .collect();
        Ok(Value::Dict(Rc::new(variables)))
    }

    fn exec(&mut self, stmt: &Stmt) -> Result<()> {
        match &stmt.kind {
            StmtKind::Expr(expr) => self.eval(expr).map(drop),
            StmtKind::Assign { target, op, value } => {
                let place = self.place(target)?;
                let rhs = self.eval(value)?;
                let new = match op.node.binary_op() {
                    None => rhs,
                    Some(bin) => {
                        let current = Spanned::new(self.read(&place)?, target.span);
                        let rhs = Spanned::new(rhs, value.span);
                        binary(Spanned::new(bin, op.span), current, rhs)?
                    }
                };
                self.write(place, new)
            }
            StmtKind::Block(block) => self.exec_block(block),
            StmtKind::If {
                branches,
                else_branch,
            } => {
                for branch in branches {
                    if self.eval(&branch.condition)?.is_truthy() {
                        return self.exec_block(&branch.body);
                    }
                }
                match else_branch {
                    Some(block) => self.exec_block(block),
                    None => Ok(()),
                }
            }
            StmtKind::For {
                var,
                iterable,
                body,
            } => {
                // The loop runs over the array as it was when the loop started,
                // whatever the body assigns.
                let items = match self.eval(iterable)? {
                    Value::Array(items) => items,
                    other => {
                        return Err(RuntimeError::TypeMismatch {
                            expected: "array",
                            found: other.ty(),
                            span: iterable.span,
                        });
                    }
                };
                for item in items.iter() {
                    self.globals.insert(var.name.clone(), item.clone());
                    self.exec_block(body)?;
                }
                Ok(())
            }
        }
    }

    fn exec_block(&mut self, block: &Block) -> Result<()> {
        block.stmts.iter().try_for_each(|stmt| self.exec(stmt))
    }

    fn eval(&mut self, expr: &Expr) -> Result<Value> {
        Ok(match &expr.kind {
            ExprKind::Nil => Value::Nil,
            ExprKind::Num(n) => Value::Num(*n),
            ExprKind::Bool(b) => Value::Bool(*b),
            ExprKind::Str(s) => Value::str(s.as_str()),
            ExprKind::Ident(name) => self.lookup(name, expr.span)?.clone(),
            ExprKind::Array(elements) => Value::array(
                elements
                    .iter()
                    .map(|element| self.eval(element))
                    .collect::<Result<_>>()?,
            ),
            // A repeated key keeps the last value given for it.
            ExprKind::Dict(entries) => Value::Dict(Rc::new(
                entries
                    .iter()
                    .map(|entry| Ok((entry.key.node.as_str().into(), self.eval(&entry.value)?)))
                    .collect::<Result<_>>()?,
            )),
            ExprKind::Unary { op, operand } => match op.node {
                UnaryOp::Neg => match self.eval(operand)? {
                    Value::Num(n) => Value::Num(-n),
                    other => {
                        return Err(RuntimeError::TypeMismatch {
                            expected: "number",
                            found: other.ty(),
                            span: operand.span,
                        });
                    }
                },
                UnaryOp::Not => Value::Bool(!self.eval(operand)?.is_truthy()),
            },
            // `and` and `or` evaluate to whichever operand decided the result.
            ExprKind::Binary { op, lhs, rhs } if op.node.is_logical() => {
                let lhs = self.eval(lhs)?;
                let short_circuit = match op.node {
                    BinaryOp::And => !lhs.is_truthy(),
                    _ => lhs.is_truthy(),
                };
                if short_circuit { lhs } else { self.eval(rhs)? }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let lhs = Spanned::new(self.eval(lhs)?, lhs.span);
                let rhs = Spanned::new(self.eval(rhs)?, rhs.span);
                binary(op.clone(), lhs, rhs)?
            }
            ExprKind::Call { callee, args } => self.call(expr.span, callee, args)?,
            ExprKind::Index { target, index } => {
                let container = self.eval(target)?;
                let key = self.eval(index)?;
                let key = Key::new(&container, target.span, &key, index.span)?;
                element(&container, key, index.span)?
            }
            ExprKind::Property { target, name } => {
                let receiver = self.eval(target)?;
                if let Some(value) = target::field(&self.build, &receiver, name)? {
                    return Ok(value);
                }
                let Some(builtin) = builtins::method(receiver.ty(), &name.name) else {
                    return Err(RuntimeError::UndefinedProperty {
                        ty: receiver.ty(),
                        name: name.name.clone(),
                        span: name.span,
                    });
                };
                Value::Method(Rc::new(Method { receiver, builtin }))
            }
        })
    }

    fn lookup(&self, name: &str, span: Span) -> Result<&Value> {
        self.globals
            .get(name)
            .ok_or_else(|| RuntimeError::UndefinedVariable {
                name: name.to_owned(),
                span,
            })
    }

    fn call(&mut self, span: Span, callee: &Expr, args: &[Arg]) -> Result<Value> {
        let (builtin, receiver) = match self.eval(callee)? {
            Value::Function(builtin) => (builtin, None),
            Value::Method(method) => (method.builtin, Some(method.receiver.clone())),
            other => {
                return Err(RuntimeError::NotCallable {
                    ty: other.ty(),
                    span: callee.span,
                });
            }
        };

        let mut positional = Vec::new();
        let mut keywords = Vec::new();
        for arg in args {
            let value = Spanned::new(self.eval(&arg.value)?, arg.value.span);
            match &arg.keyword {
                Some(keyword) => keywords.push((keyword.clone(), value)),
                None => positional.push(value),
            }
        }
        let args = builtin.bind(span, receiver, positional, keywords)?;
        match builtin.call {
            Call::Native(call) => {
                let mut ctx = Context {
                    out: &mut self.out,
                    build: &mut self.build,
                    options: &mut self.options,
                    scope: self.scope,
                };
                call(&mut ctx, args)
            }
            Call::Intrinsic(Intrinsic::Subdir) => self.subdir(args),
        }
    }

    /// Resolves an assignment target, evaluating its indices left to right.
    fn place<'e>(&mut self, target: &'e Expr) -> Result<Place<'e>> {
        match &target.kind {
            ExprKind::Ident(name) => Ok(Place {
                name,
                span: target.span,
                path: Vec::new(),
            }),
            ExprKind::Index {
                target: container,
                index,
            } => {
                let mut place = self.place(container)?;
                place.path.push(Step {
                    key: self.eval(index)?,
                    key_span: index.span,
                    container_span: container.span,
                });
                Ok(place)
            }
            _ => Err(RuntimeError::InvalidAssignTarget { span: target.span }),
        }
    }

    fn read(&self, place: &Place<'_>) -> Result<Value> {
        let mut value = self.lookup(place.name, place.span)?.clone();
        for step in &place.path {
            let key = Key::new(&value, step.container_span, &step.key, step.key_span)?;
            value = element(&value, key, step.key_span)?;
        }
        Ok(value)
    }

    /// Rebinds the variable at the root of `place` to a copy of its value with
    /// the element at `place` replaced by `value`. Nothing is copied unless the
    /// contents are shared with another value.
    fn write(&mut self, place: Place<'_>, value: Value) -> Result<()> {
        let Some((last, steps)) = place.path.split_last() else {
            self.globals.insert(place.name.to_owned(), value);
            return Ok(());
        };
        let mut slot =
            self.globals
                .get_mut(place.name)
                .ok_or_else(|| RuntimeError::UndefinedVariable {
                    name: place.name.to_owned(),
                    span: place.span,
                })?;
        for step in steps {
            slot = element_mut(slot, step, false)?;
        }
        *element_mut(slot, last, true)? = value;
        Ok(())
    }
}

/// The variables a build file starts with: the builtin functions.
fn builtin_globals() -> HashMap<String, Value> {
    builtins::FUNCTIONS
        .iter()
        .map(|builtin| (builtin.name.to_owned(), Value::Function(builtin)))
        .collect()
}

/// `path` with `.` and `..` resolved, or `None` if it is absolute or `..`
/// goes above where it starts.
fn normalize(path: &Path) -> Option<PathBuf> {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normal.pop() {
                    return None;
                }
            }
            Component::Normal(name) => normal.push(name),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(normal)
}

/// An assignment target: a variable, followed by the indices of the element
/// within it, e.g. `x`, `["a"]`, `[0]` for `x["a"][0]`.
struct Place<'e> {
    name: &'e str,
    span: Span,
    path: Vec<Step>,
}

struct Step {
    key: Value,
    key_span: Span,
    container_span: Span,
}

/// An index checked to be of the right type for the container it indexes.
enum Key {
    Index(usize),
    Name(Rc<str>),
    /// One of a custom target's objects.
    Output(usize),
}

impl Key {
    /// Arrays and custom targets are indexed by numbers, and dicts by
    /// strings; nothing else can be indexed.
    fn new(container: &Value, container_span: Span, key: &Value, key_span: Span) -> Result<Self> {
        let mismatch = |expected| RuntimeError::TypeMismatch {
            expected,
            found: key.ty(),
            span: key_span,
        };
        match (container, key) {
            (Value::Array(_), Value::Num(n)) => to_index(*n, key_span).map(Key::Index),
            (Value::Array(_), _) => Err(mismatch("number")),
            (Value::Dict(_), Value::Str(name)) => Ok(Key::Name(name.clone())),
            (Value::Dict(_), _) => Err(mismatch("string")),
            (Value::Target(target), Value::Num(n)) if target.kind() == TargetKind::CustomTarget => {
                to_index(*n, key_span).map(Key::Output)
            }
            (Value::Target(target), _) if target.kind() == TargetKind::CustomTarget => {
                Err(mismatch("number"))
            }
            _ => Err(RuntimeError::TypeMismatch {
                expected: "array, dict or custom_target",
                found: container.ty(),
                span: container_span,
            }),
        }
    }
}

fn element(container: &Value, key: Key, span: Span) -> Result<Value> {
    match (container, key) {
        (Value::Array(items), Key::Index(index)) => {
            items
                .get(index)
                .cloned()
                .ok_or(RuntimeError::IndexOutOfBounds {
                    index,
                    len: items.len(),
                    span,
                })
        }
        (Value::Dict(entries), Key::Name(key)) => entries
            .get(&key)
            .cloned()
            .ok_or(RuntimeError::MissingKey { key, span }),
        (Value::Target(target), Key::Output(index)) => {
            let len = target.outputs().len();
            if index < len {
                Ok(Value::Output(target.clone(), index))
            } else {
                let objects = if len == 1 { "object" } else { "objects" };
                Err(RuntimeError::InvalidArgument {
                    message: format!(
                        "index {index} is out of bounds for {target}, which creates {len} {objects}"
                    ),
                    span,
                })
            }
        }
        _ => unreachable!("`Key::new` checks the container type"),
    }
}

/// The element at `step` of `container`, made unshared so it can be replaced.
/// With `insert`, a missing dict entry is added rather than being an error.
fn element_mut<'v>(container: &'v mut Value, step: &Step, insert: bool) -> Result<&'v mut Value> {
    let key = Key::new(container, step.container_span, &step.key, step.key_span)?;
    match (container, key) {
        (Value::Array(items), Key::Index(index)) => {
            if index >= items.len() {
                return Err(RuntimeError::IndexOutOfBounds {
                    index,
                    len: items.len(),
                    span: step.key_span,
                });
            }
            Ok(&mut Rc::make_mut(items)[index])
        }
        (Value::Dict(entries), Key::Name(key)) => {
            if !insert && !entries.contains_key(&key) {
                return Err(RuntimeError::MissingKey {
                    key,
                    span: step.key_span,
                });
            }
            Ok(Rc::make_mut(entries).entry(key).or_insert(Value::Nil))
        }
        (container, Key::Output(_)) => Err(RuntimeError::TypeMismatch {
            expected: "array or dict",
            found: container.ty(),
            span: step.container_span,
        }),
        _ => unreachable!("`Key::new` checks the container type"),
    }
}

/// Applies a non-logical binary operator.
fn binary(op: Spanned<BinaryOp>, lhs: Spanned<Value>, rhs: Spanned<Value>) -> Result<Value> {
    use Value::{Array, Bool, Num, Str};

    let unsupported = || RuntimeError::UnsupportedOperands {
        op: op.node,
        lhs: lhs.node.ty(),
        rhs: rhs.node.ty(),
        span: op.span,
    };
    Ok(match (op.node, &lhs.node, &rhs.node) {
        (BinaryOp::Eq, a, b) => Bool(a == b),
        (BinaryOp::Ne, a, b) => Bool(a != b),
        (BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge, a, b) => {
            let ordering = match (a, b) {
                (Num(a), Num(b)) => a.partial_cmp(b),
                (Str(a), Str(b)) => Some(a.cmp(b)),
                _ => return Err(unsupported()),
            };
            // Comparisons involving NaN are all false.
            Bool(ordering.is_some_and(|ordering| match op.node {
                BinaryOp::Lt => ordering.is_lt(),
                BinaryOp::Le => ordering.is_le(),
                BinaryOp::Gt => ordering.is_gt(),
                _ => ordering.is_ge(),
            }))
        }
        (BinaryOp::Add, Num(a), Num(b)) => Num(a + b),
        (BinaryOp::Add, Str(a), Str(b)) => Value::str(format!("{a}{b}")),
        (BinaryOp::Add, Array(a), Array(b)) => {
            Value::array(a.iter().chain(b.iter()).cloned().collect())
        }
        (BinaryOp::Sub, Num(a), Num(b)) => Num(a - b),
        (BinaryOp::Mul, Num(a), Num(b)) => Num(a * b),
        (BinaryOp::Div, Num(_), Num(b)) if *b == 0.0 => {
            return Err(RuntimeError::DivisionByZero { span: rhs.span });
        }
        (BinaryOp::Div, Num(a), Num(b)) => Num(a / b),
        (BinaryOp::And | BinaryOp::Or, ..) => unreachable!("logical operators short-circuit"),
        _ => return Err(unsupported()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    fn run(src: &str) -> Result<String> {
        let parsed = parse(src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let mut out = Vec::new();
        Interpreter::new(&mut out).run(&parsed.ast)?;
        Ok(String::from_utf8(out).unwrap())
    }

    /// The printed value of `expr`.
    fn eval(expr: &str) -> String {
        let out = run(&format!("println({expr});")).unwrap();
        out.strip_suffix('\n').unwrap().to_owned()
    }

    fn error(src: &str) -> String {
        run(src).unwrap_err().to_string()
    }

    #[test]
    fn arithmetic() {
        assert_eq!(eval("1 + 2 * 3"), "7");
        assert_eq!(eval("(1 + 2) * 3 - -1"), "10");
        assert_eq!(eval("7 / 2"), "3.5");
        assert_eq!(eval(r#""ab" + "cd""#), "abcd");
        assert_eq!(eval("[1] + [2, 3]"), "[1, 2, 3]");
    }

    #[test]
    fn comparison_and_equality() {
        assert_eq!(eval("1 < 2"), "true");
        assert_eq!(eval("2 <= 1"), "false");
        assert_eq!(eval(r#""a" < "b""#), "true");
        assert_eq!(eval(r#"[1, {"a": "b"}] == [1, {"a": "b"}]"#), "true");
        assert_eq!(eval(r#"1 == "1""#), "false");
        assert_eq!(eval("println == println"), "true");
    }

    #[test]
    fn logic() {
        assert_eq!(eval("not 0"), "true");
        assert_eq!(eval(r#""" or "x""#), "x");
        assert_eq!(eval("[] and undefined"), "[]");
        assert_eq!(eval("1 and 2"), "2");
    }

    #[test]
    fn display() {
        // Top-level strings are printed unquoted.
        assert_eq!(eval(r#""top", "level""#), "top level");
        assert_eq!(eval(r#"[nil, "s"]"#), r#"[nil, "s"]"#);
        assert_eq!(eval("println() == nil"), "\ntrue");
        assert_eq!(eval("0.25 + 1.5"), "1.75");
        assert_eq!(eval(r#"{"b": 1, "a": [true]}"#), r#"{"a": [true], "b": 1}"#);
        assert_eq!(eval("println"), "<function println>");
        assert_eq!(eval(r#""s".len"#), "<method string.len>");
    }

    #[test]
    fn control_flow() {
        let src = "
            for n in [1, 2, 3] {
                if n == 1 { println(\"one\"); }
                elif n == 2 { println(\"two\"); }
                else { println(n); }
            }
            println(n);
        ";
        assert_eq!(run(src).unwrap(), "one\ntwo\n3\n3\n");
    }

    #[test]
    fn methods() {
        assert_eq!(eval(r#""héllo".len()"#), "5");
        assert_eq!(eval(r#""héllo".substring(1, 3)"#), "éll");
        assert_eq!(eval(r#""héllo".substring(2)"#), "llo");
        assert_eq!(eval(r#""ab".substring(1, 10)"#), "b");
        assert_eq!(eval("[1, 2].len()"), "2");
        assert_eq!(eval(r#"{"a": 1, "b": 2}.keys()"#), r#"["a", "b"]"#);
        assert_eq!(eval(r#"{"a": 1, "b": 2}.values()"#), "[1, 2]");
        assert_eq!(eval(r#"{"a": 1}.entries()"#), r#"[["a", 1]]"#);
        assert_eq!(eval("{}.type_name()"), "dict");
        // A bound method remembers its receiver.
        assert_eq!(run("f = [1, 2, 3].len; println(f());").unwrap(), "3\n");
    }

    #[test]
    fn string_helpers() {
        assert_eq!(eval(r#""Pw_Srv".uppercase()"#), "PW_SRV");
        assert_eq!(eval(r#""PW_SRV".lowercase()"#), "pw_srv");
        assert_eq!(eval(r#""pw_srv".starts_with("pw_")"#), "true");
        assert_eq!(eval(r#""pw_srv".starts_with("PW_")"#), "false");
        assert_eq!(eval(r#""pw_srv".ends_with("_srv")"#), "true");
        assert_eq!(eval(r#""pw_srv".ends_with("pw")"#), "false");
        assert_eq!(eval(r#""pw_srv".contains("w_s")"#), "true");
        assert_eq!(eval(r#""pw_srv".contains("x")"#), "false");
        assert_eq!(eval(r#""a.b.c".replace(".", "")"#), "abc");
        assert_eq!(eval(r#""a,b,,c".split(",")"#), r#"["a", "b", "", "c"]"#);
        assert_eq!(eval(r#""a".split(", ")"#), r#"["a"]"#);
        assert_eq!(eval(r#"["a", "b", "c"].join("/")"#), "a/b/c");
        assert_eq!(eval(r#"[].join("/") == """#), "true");

        assert_eq!(error(r#""a".split("");"#), "the separator can't be empty");
        assert_eq!(
            error(r#""a".replace("", "b");"#),
            "the text to replace can't be empty"
        );
        assert_eq!(
            error(r#"["a", 1].join(",");"#),
            "`join` expects an array of strings, found number at index 1"
        );
    }

    #[test]
    fn assignment_rebinds() {
        let src = r#"
            y = [1, [2, 3]];
            alias = y;
            y[1][0] = "a";
            y[0] += 10;
            println(y, alias);

            z = {"a": {"n": 1}};
            z["a"]["n"] *= 5;
            z["b"] = 2;
            println(z);

            xs = [];
            for i in [1, 2] { xs += [i]; }
            println(xs);
        "#;
        assert_eq!(
            run(src).unwrap(),
            "[11, [\"a\", 3]] [1, [2, 3]]\n\
             {\"a\": {\"n\": 5}, \"b\": 2}\n\
             [1, 2]\n"
        );
    }

    #[test]
    fn loop_iterates_original_array() {
        let src = "xs = [1, 2]; for x in xs { xs += [x]; } println(xs);";
        assert_eq!(run(src).unwrap(), "[1, 2, 1, 2]\n");
    }

    /// Runs `root` as the build file in `/r`, with `files` as the other
    /// build files, by path relative to `/r`.
    fn run_files(root: &str, files: &[(&str, &str)]) -> Result<String> {
        let files: HashMap<PathBuf, String> = files
            .iter()
            .map(|(path, text)| (Path::new("/r").join(path), (*text).to_owned()))
            .collect();
        let parsed = parse(root);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let mut out = Vec::new();
        let mut interpreter = Interpreter::new(&mut out)
            .root("/r")
            .read_with(move |path| {
                files
                    .get(path)
                    .cloned()
                    .ok_or(io::ErrorKind::NotFound.into())
            });
        interpreter
            .sources_mut()
            .add(Source::new("/r/ob.build", root));
        interpreter.run(&parsed.ast)?;
        drop(interpreter);
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn stream_file_is_relative_to_its_build_file() {
        let out = run_files(
            r#"println(subdir("a")["f"], stream_file("./b/../c.sql"));"#,
            &[("a/ob.build", r#"f = stream_file("sql/x.sql");"#)],
        );
        assert_eq!(
            out.unwrap(),
            "stream_file(\"a/sql/x.sql\") stream_file(\"b/../c.sql\")\n"
        );
    }

    #[test]
    fn subdir() {
        // A build file starts with only the builtins and what is passed in.
        let out = run_files(r#"x = 1; subdir("a");"#, &[("a/ob.build", "println(x);")]);
        assert_eq!(out.unwrap_err().to_string(), "undefined variable `x`");

        let out = run_files(
            r#"core = subdir("core");
               println(core);
               pw = subdir("./products/../pw", core = core, x = "given");
               println(pw);"#,
            &[
                ("core/ob.build", r#"n = 1; helper = [n];"#),
                // Values passed in are left out of the result unless they are
                // reassigned, as are builtins unless they are shadowed.
                (
                    "pw/ob.build",
                    r#"seen = [core["n"], x]; println = 1; y = 2; y = core;"#,
                ),
            ],
        )
        .unwrap();
        assert_eq!(
            out,
            "{\"helper\": [1], \"n\": 1}\n\
             {\"println\": 1, \"seen\": [1, \"given\"], \"y\": {\"helper\": [1], \"n\": 1}}\n"
        );
    }

    #[test]
    fn subdir_nests_relative_to_the_includer() {
        let out = run_files(
            r#"println(subdir("a")["b"]);"#,
            &[
                ("a/ob.build", r#"b = subdir("b")["v"];"#),
                ("a/b/ob.build", r#"v = "from a/b";"#),
            ],
        );
        assert_eq!(out.unwrap(), "from a/b\n");
    }

    #[test]
    fn target_fields() {
        // As the build uses them: uppercased, with the default library.
        let out = run(r#"defaults(library = "l");
               a = module("a", "a.c");
               b = program("b", bind = [a], library = "x");
               println(a.name, a.library, b.name, b.library, a.type_name());
               e = external_service_program("qc2io", library = "qsys");
               println(e.name, e.library);
               t = custom_target("t", "runsqlstm",
                                 outputs = [object("f", "file"), object("g", "file", library = "y")]);
               println(t.name, t.library, t[0].name, t[0].library, t[1].name, t[1].library);
               c = custom_action("c", "dltsplf");
               println(c.name, c.library);"#)
        .unwrap();
        assert_eq!(out, "A L B X target\nQC2IO QSYS\nT L F L G Y\nC L\n");

        // An included file's default library comes before its includer's.
        let files = [
            ("a/ob.build", r#"m = module("m", "m.c");"#),
            (
                "b/ob.build",
                r#"defaults(library = "b"); m = module("n", "n.c");"#,
            ),
        ];
        let out = run_files(
            r#"defaults(library = "l");
               println(subdir("a")["m"].library, subdir("b")["m"].library);"#,
            &files,
        )
        .unwrap();
        assert_eq!(out, "L B\n");
    }

    #[test]
    fn same_object_name_in_different_default_libraries() {
        let m = r#"module("m", "m.c");"#;
        let (a, b) = (
            format!(r#"defaults(library = "a"); {m}"#),
            format!(r#"defaults(library = "b"); {m}"#),
        );
        let files = [("a/ob.build", a.as_str()), ("b/ob.build", b.as_str())];
        run_files(r#"subdir("a"); subdir("b");"#, &files).unwrap();

        let files = [("a/ob.build", a.as_str()), ("b/ob.build", m)];
        assert_eq!(
            run_files(
                r#"defaults(library = "a"); subdir("a"); subdir("b");"#,
                &files
            )
            .unwrap_err()
            .to_string(),
            "module `A/M` is already defined"
        );
    }

    #[test]
    fn target_field_errors() {
        assert_eq!(
            error(r#"module("a", "a.c").library;"#),
            "module `A` has no library: give it one with `library = ...`, or set a default with \
             `defaults(library = ...)`"
        );
        assert_eq!(
            error(r#"module("a", "a.c").source;"#),
            "target has no property `source`"
        );
        assert_eq!(
            error(r#"a = module("a", "a.c"); a.name = "b";"#),
            "can only assign to a variable or an element of one"
        );
    }

    #[test]
    fn defaults_come_before_subdir_targets() {
        // The includer's defaults apply to the included file's targets.
        let target = [("a/ob.build", r#"module("m", "m.c");"#)];
        assert_eq!(
            run_files(r#"subdir("a"); defaults(library = "l");"#, &target)
                .unwrap_err()
                .to_string(),
            "`defaults` must be called before the targets it applies to"
        );
        // The included file's don't apply to the includer's, and a file with
        // no targets has none to affect.
        let own = [("a/ob.build", r#"defaults(library = "l");"#)];
        run_files(r#"module("m", "m.c"); subdir("a");"#, &own).unwrap();
        run_files(r#"subdir("a"); defaults(library = "x");"#, &own).unwrap();
    }

    #[test]
    fn subdir_errors() {
        let error = |root: &str, files: &[(&str, &str)]| run_files(root, files).unwrap_err();
        let a = [("a/ob.build", "")];
        assert_eq!(
            error(r#"subdir("a"); subdir("./a/");"#, &a).to_string(),
            "`a` is already included"
        );
        assert_eq!(
            error(r#"subdir("../a");"#, &a).to_string(),
            "`../a` must be a relative path to a directory within the root build file's directory"
        );
        assert_eq!(
            error(r#"subdir("/r/a");"#, &a).to_string(),
            "`/r/a` must be a relative path to a directory within the root build file's directory"
        );
        assert_eq!(
            error(r#"subdir(".");"#, &a).to_string(),
            "`.` is the root build file's directory"
        );
        assert_eq!(
            error(r#"subdir("b");"#, &a).to_string(),
            format!(
                "failed to read `/r/b/ob.build`: {}",
                io::Error::from(io::ErrorKind::NotFound)
            )
        );
        // A file including itself is caught as a duplicate.
        assert_eq!(
            error(r#"subdir("a");"#, &[("a/ob.build", r#"subdir("../a");"#)]).to_string(),
            "`a` is already included"
        );
        let err = error(r#"subdir("a");"#, &[("a/ob.build", "x = ;")]);
        assert_eq!(err.to_string(), "`/r/a/ob.build` has syntax errors");
        let diagnostics = err.into_diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].message, "expected an expression, found `;`");
        assert_ne!(diagnostics[0].span.file, Default::default());
        assert_eq!(
            error(
                r#"subdir("a"); module("m", "m.c");"#,
                &[("a/ob.build", r#"module("m", "n.c");"#)]
            )
            .to_string(),
            "module `M` is already defined"
        );
    }

    #[test]
    fn errors() {
        assert_eq!(error("x;"), "undefined variable `x`");
        assert_eq!(error("-\"a\";"), "expected number, found string");
        assert_eq!(
            error("1 + \"a\";"),
            "unsupported operand types for `+`: number and string"
        );
        assert_eq!(error("1 / 0;"), "division by zero");
        assert_eq!(
            error("[1][1];"),
            "index 1 is out of bounds for an array of length 1"
        );
        assert_eq!(
            error("[1][0.5];"),
            "index must be a non-negative whole number, found 0.5"
        );
        assert_eq!(error(r#"x = {}; x["k"];"#), r#"no entry with key "k""#);
        assert_eq!(
            error("1[0];"),
            "expected array, dict or custom_target, found number"
        );
        assert_eq!(error(r#"[1]["a"];"#), "expected number, found string");
        assert_eq!(error("1();"), "number is not callable");
        assert_eq!(error("(1).foo;"), "number has no property `foo`");
        assert_eq!(
            error("\"a\".substring();"),
            "`substring` takes 1 to 2 arguments, but 0 were given"
        );
        assert_eq!(
            error("[].len(1);"),
            "`len` takes 0 arguments, but 1 was given"
        );
        assert_eq!(
            error("println(end = 1);"),
            "`println` has no keyword argument `end`"
        );
        assert_eq!(
            error("\"ab\".substring(3);"),
            "start 3 is past the end of a string of length 2"
        );
        assert_eq!(
            error("x = [1]; x.len()[0] = 1;"),
            "can only assign to a variable or an element of one"
        );
        assert_eq!(
            error("x = {}; x.y = 1;"),
            "can only assign to a variable or an element of one"
        );
        assert_eq!(
            error(r#"x = {}; x["a"]["b"] = 1;"#),
            r#"no entry with key "a""#
        );
        assert_eq!(error("y[0] = 1;"), "undefined variable `y`");
        assert_eq!(
            error(r#""ab".substring("1");"#),
            "`substring` expects `start` to be number, found string"
        );
    }
}
