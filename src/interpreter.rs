//! Tree-walking interpreter.

pub mod builtins;
mod error;
mod value;

use std::collections::HashMap;
use std::io::Write;
use std::rc::Rc;

pub use error::RuntimeError;
pub use value::{Dict, Method, Type, Value};

use crate::ast::{
    Arg, Ast, BinaryOp, Block, Expr, ExprKind, Ident, Spanned, Stmt, StmtKind, UnaryOp,
};
use crate::source::Span;
use builtins::{Args, Context};
use value::to_index;

type Result<T, E = RuntimeError> = std::result::Result<T, E>;

/// Runs programs, writing their output to `out`.
///
/// There is a single, global scope: variables assigned in blocks remain
/// defined after them.
pub struct Interpreter<W> {
    globals: HashMap<String, Value>,
    out: W,
}

impl<W: Write> Interpreter<W> {
    pub fn new(out: W) -> Self {
        let globals = builtins::FUNCTIONS
            .iter()
            .map(|builtin| (builtin.name.to_owned(), Value::Function(builtin)))
            .collect();
        Self { globals, out }
    }

    /// Runs `ast`, stopping at the first error.
    pub fn run(&mut self, ast: &Ast) -> Result<()> {
        ast.stmts.iter().try_for_each(|stmt| self.exec(stmt))
    }

    /// The value of the global variable `name`.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.globals.get(name)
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
        let mut keywords: Vec<(Ident, Spanned<Value>)> = Vec::new();
        for arg in args {
            if let Some(keyword) = &arg.keyword {
                if !builtin.keywords.contains(&keyword.name.as_str()) {
                    return Err(RuntimeError::UnknownKeyword {
                        function: builtin.name,
                        keyword: keyword.name.clone(),
                        span: keyword.span,
                    });
                }
                if let Some((first, _)) = keywords.iter().find(|(k, _)| k.name == keyword.name) {
                    return Err(RuntimeError::DuplicateKeyword {
                        keyword: keyword.name.clone(),
                        span: keyword.span,
                        first: first.span,
                    });
                }
            }
            let value = Spanned::new(self.eval(&arg.value)?, arg.value.span);
            match &arg.keyword {
                Some(keyword) => keywords.push((keyword.clone(), value)),
                None => positional.push(value),
            }
        }

        if !builtin.arity.accepts(positional.len()) {
            return Err(RuntimeError::WrongArgumentCount {
                function: builtin.name,
                arity: builtin.arity,
                found: positional.len(),
                span,
            });
        }

        let mut ctx = Context { out: &mut self.out };
        let args = Args {
            span,
            receiver,
            positional,
            keywords,
        };
        (builtin.call)(&mut ctx, args)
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
}

impl Key {
    /// Arrays are indexed by numbers and dicts by strings; nothing else can
    /// be indexed.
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
            _ => Err(RuntimeError::TypeMismatch {
                expected: "array or dict",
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
        assert_eq!(error("1[0];"), "expected array or dict, found number");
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
    }
}
