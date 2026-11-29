//! Recursive descent parser, using Pratt parsing for expressions.
//!
//! Syntax errors are recovered from at the statement level: the offending
//! statement is reported and skipped up to the next `;`, and parsing continues.

use std::collections::VecDeque;
use std::fmt;
use std::mem;

use crate::ast::{
    Arg, AssignOp, Ast, BinaryOp, Block, DictEntry, Expr, ExprKind, Ident, IfBranch, Spanned, Stmt,
    StmtKind, UnaryOp,
};
use crate::diagnostic::Diagnostic;
use crate::lexer::{self, Lexer};
use crate::source::{FileId, Span};
use crate::token::{Token, TokenKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntaxError {
    UnexpectedToken { expected: TokenKind, found: Token },
    ExpectedExpression { found: Token },
    PositionalAfterKeyword { positional: Span, keyword: Span },
    InvalidAssignTarget { target: Span },
}

impl SyntaxError {
    pub fn span(&self) -> Span {
        match self {
            Self::UnexpectedToken { found, .. } | Self::ExpectedExpression { found } => found.span,
            Self::PositionalAfterKeyword { positional, .. } => *positional,
            Self::InvalidAssignTarget { target } => *target,
        }
    }
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedToken { expected, found } => {
                write!(f, "expected {expected}, found {}", found.kind)
            }
            Self::ExpectedExpression { found } => {
                write!(f, "expected an expression, found {}", found.kind)
            }
            Self::PositionalAfterKeyword { .. } => {
                f.write_str("positional argument after keyword argument")
            }
            Self::InvalidAssignTarget { .. } => {
                f.write_str("invalid assignment target, expected a variable, index or property")
            }
        }
    }
}

impl std::error::Error for SyntaxError {}

impl From<SyntaxError> for Diagnostic {
    fn from(err: SyntaxError) -> Self {
        let diagnostic = Diagnostic::error(err.span(), err.to_string());
        match err {
            SyntaxError::PositionalAfterKeyword { keyword, .. } => {
                diagnostic.with_label(keyword, "first keyword argument is here")
            }
            _ => diagnostic,
        }
    }
}

type PResult<T> = Result<T, SyntaxError>;

/// The result of parsing a source file. Malformed statements are left out of
/// the tree, and described in `diagnostics`, in the order they were found.
#[derive(Debug, Clone)]
pub struct Parsed {
    pub ast: Ast,
    pub diagnostics: Vec<Diagnostic>,
}

/// Parses `src` as the file with the default [`FileId`], which is the only
/// file when there is just one.
pub fn parse(src: &str) -> Parsed {
    parse_file(src, FileId::default())
}

/// Parses `src`, the text of `file`.
pub fn parse_file(src: &str, file: FileId) -> Parsed {
    Parser::new(src, file).parse()
}

pub struct Parser<'src> {
    src: &'src str,
    lexer: Lexer<'src>,
    current: Token,
    /// Tokens after `current` that have already been lexed.
    lookahead: VecDeque<Token>,
    diagnostics: Vec<Diagnostic>,
}

impl<'src> Parser<'src> {
    pub fn new(src: &'src str, file: FileId) -> Self {
        let mut parser = Self {
            src,
            lexer: Lexer::new(src, file),
            current: Token::new(TokenKind::Eof, Span::new(file, 0, 0)),
            lookahead: VecDeque::new(),
            diagnostics: Vec::new(),
        };
        parser.current = parser.lex();
        parser
    }

    pub fn parse(mut self) -> Parsed {
        let mut stmts = Vec::new();
        while !self.at(TokenKind::Eof) {
            stmts.extend(self.stmt());
        }

        Parsed {
            ast: Ast { stmts },
            diagnostics: self.diagnostics,
        }
    }

    // Token handling.

    /// Fetches the next token from the lexer, reporting it if it is invalid.
    fn lex(&mut self) -> Token {
        self.lexer.next_token().unwrap_or_else(|err| {
            self.diagnostics.push(err.into());
            Token::new(TokenKind::Error, err.span)
        })
    }

    /// Moves to the next token, returning the one that was current.
    fn advance(&mut self) -> Token {
        let next = self.lookahead.pop_front().unwrap_or_else(|| self.lex());
        mem::replace(&mut self.current, next)
    }

    /// The `n`th token after the current one, counting from zero.
    fn peek_nth(&mut self, n: usize) -> Token {
        while self.lookahead.len() <= n {
            let token = self.lex();
            self.lookahead.push_back(token);
        }
        self.lookahead[n]
    }

    fn peek(&mut self) -> Token {
        self.peek_nth(0)
    }

    fn at(&self, kind: TokenKind) -> bool {
        self.current.kind == kind
    }

    fn eat(&mut self, kind: TokenKind) -> bool {
        let matched = self.at(kind);
        if matched {
            self.advance();
        }
        matched
    }

    fn expect(&mut self, expected: TokenKind) -> PResult<Token> {
        if self.at(expected) {
            Ok(self.advance())
        } else {
            Err(SyntaxError::UnexpectedToken {
                expected,
                found: self.current,
            })
        }
    }

    fn text(&self, span: Span) -> &'src str {
        &self.src[span.range()]
    }

    fn report(&mut self, err: SyntaxError) {
        self.diagnostics.push(err.into());
    }

    /// Skips tokens up to and including the next `;`, so that one mistake doesn't
    /// cause a cascade of errors.
    fn synchronize(&mut self) {
        while !self.at(TokenKind::Eof) {
            if self.advance().kind == TokenKind::Semicolon {
                return;
            }
        }
    }

    // Statements.

    /// Parses a statement, or reports why it is malformed and skips past it.
    fn stmt(&mut self) -> Option<Stmt> {
        let kind = self.current.kind;
        let result = match kind {
            TokenKind::LBrace if !self.at_dict() => self.block().map(|block| Stmt {
                span: block.span,
                kind: StmtKind::Block(block),
            }),
            TokenKind::If => self.if_stmt(),
            TokenKind::For => self.for_stmt(),
            _ => self.expr_or_assign_stmt(),
        };

        result
            .inspect_err(|err| {
                // The lexer has already reported invalid tokens.
                if !self.at(TokenKind::Error) {
                    self.report(err.clone());
                }
                self.synchronize();
            })
            .ok()
    }

    /// Whether the current `{` opens a dict (`{ "key": ...`) rather than a block.
    fn at_dict(&mut self) -> bool {
        self.peek().kind == TokenKind::Str && self.peek_nth(1).kind == TokenKind::Colon
    }

    fn block(&mut self) -> PResult<Block> {
        let open = self.expect(TokenKind::LBrace)?;
        let mut stmts = Vec::new();
        while !self.at(TokenKind::Eof) && !self.at(TokenKind::RBrace) {
            stmts.extend(self.stmt());
        }
        let close = self.expect(TokenKind::RBrace)?;

        Ok(Block {
            stmts,
            span: open.span.merge(close.span),
        })
    }

    fn if_stmt(&mut self) -> PResult<Stmt> {
        let start = self.expect(TokenKind::If)?.span;
        let mut branches = vec![self.if_branch()?];
        while self.eat(TokenKind::Elif) {
            branches.push(self.if_branch()?);
        }
        let else_branch = if self.eat(TokenKind::Else) {
            Some(self.block()?)
        } else {
            None
        };

        let last_branch = &branches
            .last()
            .expect("there is always an `if` branch")
            .body;
        let end = else_branch.as_ref().unwrap_or(last_branch).span;
        Ok(Stmt {
            span: start.merge(end),
            kind: StmtKind::If {
                branches,
                else_branch,
            },
        })
    }

    /// A condition and the block run if it holds.
    fn if_branch(&mut self) -> PResult<IfBranch> {
        Ok(IfBranch {
            condition: self.expr()?,
            body: self.block()?,
        })
    }

    fn for_stmt(&mut self) -> PResult<Stmt> {
        let start = self.expect(TokenKind::For)?.span;
        let var = self.ident()?;
        self.expect(TokenKind::In)?;
        let iterable = self.expr()?;
        let body = self.block()?;

        Ok(Stmt {
            span: start.merge(body.span),
            kind: StmtKind::For {
                var,
                iterable,
                body,
            },
        })
    }

    fn expr_or_assign_stmt(&mut self) -> PResult<Stmt> {
        let expr = self.expr()?;
        let start = expr.span;

        let kind = match assign_op(self.current.kind) {
            Some(op) => {
                if !expr.is_assignable() {
                    // Not fatal, so the value can still be checked.
                    self.report(SyntaxError::InvalidAssignTarget { target: expr.span });
                }
                let op = Spanned::new(op, self.advance().span);
                let value = self.expr()?;
                StmtKind::Assign {
                    target: expr,
                    op,
                    value,
                }
            }
            None => StmtKind::Expr(expr),
        };
        let end = self.expect(TokenKind::Semicolon)?.span;

        Ok(Stmt {
            kind,
            span: start.merge(end),
        })
    }

    // Expressions.

    fn expr(&mut self) -> PResult<Expr> {
        self.expr_bp(0)
    }

    /// Parses an expression containing only operators that bind at least as
    /// tightly as `min_bp`.
    fn expr_bp(&mut self, min_bp: u8) -> PResult<Expr> {
        let mut lhs = self.prefix_expr()?;

        loop {
            let kind = self.current.kind;

            if let Some(bp) = postfix_bp(kind) {
                if bp < min_bp {
                    break;
                }
                lhs = match kind {
                    TokenKind::LParen => self.call(lhs)?,
                    TokenKind::LBracket => self.index(lhs)?,
                    TokenKind::Dot => self.property(lhs)?,
                    _ => unreachable!("{kind:?} has a postfix binding power"),
                };
            } else if let Some(op) = binary_op(kind) {
                let (left_bp, right_bp) = infix_bp(op);
                if left_bp < min_bp {
                    break;
                }
                let op = Spanned::new(op, self.advance().span);
                let rhs = self.expr_bp(right_bp)?;
                let span = lhs.span.merge(rhs.span);
                let kind = ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
                lhs = Expr::new(kind, span);
            } else {
                // The end of the expression; whatever follows is for the caller to handle.
                break;
            }
        }

        Ok(lhs)
    }

    fn prefix_expr(&mut self) -> PResult<Expr> {
        let token = self.current;
        let kind = match token.kind {
            TokenKind::LParen => {
                self.advance();
                let inner = self.expr()?;
                let close = self.expect(TokenKind::RParen)?;
                return Ok(Expr {
                    span: token.span.merge(close.span),
                    ..inner
                });
            }
            TokenKind::LBracket => return self.array(),
            TokenKind::LBrace => return self.dict(),
            TokenKind::Ident => ExprKind::Ident(self.text(token.span).to_owned()),
            TokenKind::Str => ExprKind::Str(self.string_value(token)),
            TokenKind::Num => ExprKind::Num(
                self.text(token.span)
                    .parse()
                    .expect("number literals are ASCII digits with an optional fractional part"),
            ),
            TokenKind::True => ExprKind::Bool(true),
            TokenKind::False => ExprKind::Bool(false),
            TokenKind::Nil => ExprKind::Nil,
            kind => {
                let Some(op) = unary_op(kind) else {
                    return Err(SyntaxError::ExpectedExpression { found: token });
                };
                self.advance();
                let operand = self.expr_bp(prefix_bp(op))?;
                let span = token.span.merge(operand.span);
                let kind = ExprKind::Unary {
                    op: Spanned::new(op, token.span),
                    operand: Box::new(operand),
                };
                return Ok(Expr::new(kind, span));
            }
        };

        self.advance();
        Ok(Expr::new(kind, token.span))
    }

    fn array(&mut self) -> PResult<Expr> {
        let open = self.expect(TokenKind::LBracket)?;
        let (elements, close) = self.comma_list(TokenKind::RBracket, Self::expr)?;
        Ok(Expr::new(ExprKind::Array(elements), open.span.merge(close)))
    }

    fn dict(&mut self) -> PResult<Expr> {
        let open = self.expect(TokenKind::LBrace)?;
        let (entries, close) = self.comma_list(TokenKind::RBrace, |p| {
            let key = p.expect(TokenKind::Str)?;
            let key = Spanned::new(p.string_value(key), key.span);
            p.expect(TokenKind::Colon)?;
            let value = p.expr()?;
            Ok(DictEntry { key, value })
        })?;
        Ok(Expr::new(ExprKind::Dict(entries), open.span.merge(close)))
    }

    fn call(&mut self, callee: Expr) -> PResult<Expr> {
        self.expect(TokenKind::LParen)?;

        let mut first_keyword: Option<Span> = None;
        let (args, close) = self.comma_list(TokenKind::RParen, |p| {
            let keyword = if p.at(TokenKind::Ident) && p.peek().kind == TokenKind::Eq {
                let keyword = p.ident()?;
                p.advance();
                Some(keyword)
            } else {
                None
            };
            let arg = Arg {
                keyword,
                value: p.expr()?,
            };

            match (&arg.keyword, first_keyword) {
                (Some(_), None) => first_keyword = Some(arg.span()),
                // Not fatal, so the rest of the call can still be checked.
                (None, Some(keyword)) => p.report(SyntaxError::PositionalAfterKeyword {
                    positional: arg.span(),
                    keyword,
                }),
                _ => {}
            }
            Ok(arg)
        })?;

        let span = callee.span.merge(close);
        let kind = ExprKind::Call {
            callee: Box::new(callee),
            args,
        };
        Ok(Expr::new(kind, span))
    }

    fn index(&mut self, target: Expr) -> PResult<Expr> {
        self.expect(TokenKind::LBracket)?;
        let index = self.expr()?;
        let close = self.expect(TokenKind::RBracket)?;
        let span = target.span.merge(close.span);
        let kind = ExprKind::Index {
            target: Box::new(target),
            index: Box::new(index),
        };
        Ok(Expr::new(kind, span))
    }

    fn property(&mut self, target: Expr) -> PResult<Expr> {
        self.expect(TokenKind::Dot)?;
        let name = self.ident()?;
        let span = target.span.merge(name.span);
        let kind = ExprKind::Property {
            target: Box::new(target),
            name,
        };
        Ok(Expr::new(kind, span))
    }

    /// Parses `item (',' item)* ','? close`, where the opening delimiter has
    /// already been consumed. Returns the items and the span of `close`.
    fn comma_list<T>(
        &mut self,
        close: TokenKind,
        mut item: impl FnMut(&mut Self) -> PResult<T>,
    ) -> PResult<(Vec<T>, Span)> {
        let mut items = Vec::new();
        while !self.at(TokenKind::Eof) && !self.at(close) {
            items.push(item(self)?);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let close = self.expect(close)?;
        Ok((items, close.span))
    }

    fn ident(&mut self) -> PResult<Ident> {
        let token = self.expect(TokenKind::Ident)?;
        Ok(Ident {
            name: self.text(token.span).to_owned(),
            span: token.span,
        })
    }

    /// The value of a string literal token.
    fn string_value(&self, token: Token) -> String {
        let text = self.text(token.span);
        lexer::unescape(&text[1..text.len() - 1])
    }
}

// Operator tables. Higher binding powers bind more tightly; an infix operator's
// right power being higher than its left makes it left associative.

fn unary_op(kind: TokenKind) -> Option<UnaryOp> {
    match kind {
        TokenKind::Minus => Some(UnaryOp::Neg),
        TokenKind::Not => Some(UnaryOp::Not),
        _ => None,
    }
}

fn prefix_bp(op: UnaryOp) -> u8 {
    match op {
        // Looser than comparisons, so `not a == b` is `not (a == b)`.
        UnaryOp::Not => 5,
        UnaryOp::Neg => 15,
    }
}

fn binary_op(kind: TokenKind) -> Option<BinaryOp> {
    Some(match kind {
        TokenKind::Plus => BinaryOp::Add,
        TokenKind::Minus => BinaryOp::Sub,
        TokenKind::Star => BinaryOp::Mul,
        TokenKind::Slash => BinaryOp::Div,
        TokenKind::EqEq => BinaryOp::Eq,
        TokenKind::BangEq => BinaryOp::Ne,
        TokenKind::Lt => BinaryOp::Lt,
        TokenKind::Le => BinaryOp::Le,
        TokenKind::Gt => BinaryOp::Gt,
        TokenKind::Ge => BinaryOp::Ge,
        TokenKind::And => BinaryOp::And,
        TokenKind::Or => BinaryOp::Or,
        _ => return None,
    })
}

fn infix_bp(op: BinaryOp) -> (u8, u8) {
    match op {
        BinaryOp::Or => (1, 2),
        BinaryOp::And => (3, 4),
        BinaryOp::Eq | BinaryOp::Ne => (7, 8),
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => (9, 10),
        BinaryOp::Add | BinaryOp::Sub => (11, 12),
        BinaryOp::Mul | BinaryOp::Div => (13, 14),
    }
}

/// Binding power of property access, indexing and calls.
fn postfix_bp(kind: TokenKind) -> Option<u8> {
    match kind {
        TokenKind::Dot => Some(17),
        TokenKind::LBracket => Some(19),
        TokenKind::LParen => Some(21),
        _ => None,
    }
}

fn assign_op(kind: TokenKind) -> Option<AssignOp> {
    match kind {
        TokenKind::Eq => Some(AssignOp::Assign),
        TokenKind::PlusEq => Some(AssignOp::Add),
        TokenKind::MinusEq => Some(AssignOp::Sub),
        TokenKind::StarEq => Some(AssignOp::Mul),
        TokenKind::SlashEq => Some(AssignOp::Div),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Renders an expression as an S-expression, to make the tree's shape easy to check.
    fn sexpr(expr: &Expr) -> String {
        let join = |exprs: &mut dyn Iterator<Item = String>| exprs.collect::<Vec<_>>().join(" ");
        match &expr.kind {
            ExprKind::Nil => "nil".to_owned(),
            ExprKind::Num(n) => n.to_string(),
            ExprKind::Bool(b) => b.to_string(),
            ExprKind::Str(s) => format!("{s:?}"),
            ExprKind::Ident(name) => name.clone(),
            ExprKind::Array(elements) => format!("[{}]", join(&mut elements.iter().map(sexpr))),
            ExprKind::Dict(entries) => format!(
                "{{{}}}",
                join(
                    &mut entries
                        .iter()
                        .map(|e| format!("{:?}:{}", e.key.node, sexpr(&e.value)))
                )
            ),
            ExprKind::Unary { op, operand } => format!("({} {})", op.node, sexpr(operand)),
            ExprKind::Binary { op, lhs, rhs } => {
                format!("({} {} {})", op.node, sexpr(lhs), sexpr(rhs))
            }
            ExprKind::Call { callee, args } => {
                let args = args.iter().map(|arg| match &arg.keyword {
                    Some(keyword) => format!("{}={}", keyword.name, sexpr(&arg.value)),
                    None => sexpr(&arg.value),
                });
                format!("(call {} {})", sexpr(callee), join(&mut args.into_iter()))
                    .replace(" )", ")")
            }
            ExprKind::Index { target, index } => {
                format!("(index {} {})", sexpr(target), sexpr(index))
            }
            ExprKind::Property { target, name } => format!("(. {} {})", sexpr(target), name.name),
        }
    }

    fn parse_ok(src: &str) -> Ast {
        let parsed = parse(src);
        assert_eq!(parsed.diagnostics, [], "unexpected diagnostics for {src:?}");
        parsed.ast
    }

    fn expr(src: &str) -> String {
        let ast = parse_ok(&format!("{src};"));
        match &ast.stmts[..] {
            [
                Stmt {
                    kind: StmtKind::Expr(expr),
                    ..
                },
            ] => sexpr(expr),
            stmts => panic!("expected a single expression statement, got {stmts:?}"),
        }
    }

    fn messages(src: &str) -> Vec<String> {
        parse(src)
            .diagnostics
            .into_iter()
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn literals() {
        assert_eq!(expr("42"), "42");
        assert_eq!(expr("true"), "true");
        assert_eq!(expr("nil"), "nil");
        assert_eq!(expr("1.5"), "1.5");
        assert_eq!(expr(r#""a b""#), r#""a b""#);
        assert_eq!(expr("[1, [2], ]"), "[1 [2]]");
        assert_eq!(expr("[]"), "[]");
        assert_eq!(expr(r#"{"a": 1, "b": x}"#), r#"{"a":1 "b":x}"#);
        assert_eq!(expr(r#"{"a": 1}.keys()"#), r#"(call (. {"a":1} keys))"#);
        assert_eq!(expr(r#""tab\t \"q\" \\""#), r#""tab\t \"q\" \\""#);
    }

    #[test]
    fn block_or_dict() {
        let ast = parse_ok(r#"{} { "a"; } { "a": 1 };"#);
        let kinds: Vec<_> = ast
            .stmts
            .iter()
            .map(|s| match &s.kind {
                StmtKind::Block(_) => "block",
                StmtKind::Expr(_) => "expr",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["block", "block", "expr"]);
    }

    #[test]
    fn precedence() {
        assert_eq!(expr("1 + 2 * 3"), "(+ 1 (* 2 3))");
        assert_eq!(expr("(1 + 2) * 3"), "(* (+ 1 2) 3)");
        assert_eq!(expr("a - b - c"), "(- (- a b) c)");
        assert_eq!(expr("a or b and c"), "(or a (and b c))");
        assert_eq!(expr("a < b == c >= d"), "(== (< a b) (>= c d))");
        assert_eq!(expr("- -a * b"), "(* (- (- a)) b)");
        assert_eq!(expr("not a and b"), "(and (not a) b)");
        assert_eq!(expr("not a == b"), "(not (== a b))");
        assert_eq!(expr("not a < b + 1 or c"), "(or (not (< a (+ b 1))) c)");
        assert_eq!(expr("not not a"), "(not (not a))");
        assert_eq!(expr("-a == b"), "(== (- a) b)");
    }

    #[test]
    fn postfix() {
        assert_eq!(expr("-a.b[0](x)"), "(- (call (index (. a b) 0) x))");
        assert_eq!(expr("a.type_name()"), "(call (. a type_name))");
        assert_eq!(expr("f(1)(2)[3]"), "(index (call (call f 1) 2) 3)");
    }

    #[test]
    fn call_arguments() {
        assert_eq!(
            expr("pgm(stem(src), src, rpg_args = [], bind_to = x,)"),
            "(call pgm (call stem src) src rpg_args=[] bind_to=x)"
        );
        // `==` is a comparison, not a keyword argument.
        assert_eq!(expr("f(a == b)"), "(call f (== a b))");
    }

    #[test]
    fn positional_after_keyword() {
        let src = "f(a = 1, 2, b = 3, 4);";
        let parsed = parse(src);
        let [first, second] = &parsed.diagnostics[..] else {
            panic!("expected two diagnostics, got {:?}", parsed.diagnostics);
        };
        assert_eq!(first.message, "positional argument after keyword argument");
        assert_eq!(&src[first.span.range()], "2");
        assert_eq!(&src[first.labels[0].span.range()], "a = 1");
        assert_eq!(&src[second.span.range()], "4");
        // The call itself is still parsed.
        assert_eq!(parsed.ast.stmts.len(), 1);
    }

    #[test]
    fn statements() {
        let ast = parse_ok(
            "x = 1; y[0] += 2; a.b = 3; { f(); } if x { } else { g(); } for i in xs { } \
             if a { } elif b { } elif c { } _x = 1;",
        );
        let kinds: Vec<_> = ast
            .stmts
            .iter()
            .map(|s| match &s.kind {
                StmtKind::Expr(_) => "expr".to_owned(),
                StmtKind::Assign { op, .. } => format!("assign {}", op.node),
                StmtKind::Block(b) => format!("block {}", b.stmts.len()),
                StmtKind::If {
                    branches,
                    else_branch,
                } => format!("if {} else={}", branches.len(), else_branch.is_some()),
                StmtKind::For { var, .. } => format!("for {}", var.name),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "assign =",
                "assign +=",
                "assign =",
                "block 1",
                "if 1 else=true",
                "for i",
                "if 3 else=false",
                "assign =",
            ]
        );
    }

    #[test]
    fn spans() {
        let src = "foo(1) + (2);";
        let ast = parse_ok(src);
        let stmt = &ast.stmts[0];
        assert_eq!(&src[stmt.span.range()], src);
        let StmtKind::Expr(Expr {
            kind: ExprKind::Binary { lhs, rhs, .. },
            span,
        }) = &stmt.kind
        else {
            panic!("expected a binary expression");
        };
        assert_eq!(&src[span.range()], "foo(1) + (2)");
        assert_eq!(&src[lhs.span.range()], "foo(1)");
        assert_eq!(&src[rhs.span.range()], "(2)");
    }

    #[test]
    fn recovers_at_next_statement() {
        let parsed = parse("x = ; y = 1;\nz = )");
        assert_eq!(parsed.ast.stmts.len(), 1);
        let messages: Vec<_> = parsed.diagnostics.iter().map(|d| &d.message).collect();
        assert_eq!(
            messages,
            [
                "expected an expression, found `;`",
                "expected an expression, found `)`",
            ]
        );
    }

    #[test]
    fn errors_inside_blocks() {
        let parsed = parse("if x { a = ; b(); }");
        assert_eq!(parsed.diagnostics.len(), 1);
        let [
            Stmt {
                kind: StmtKind::If { branches, .. },
                ..
            },
        ] = &parsed.ast.stmts[..]
        else {
            panic!("expected an if statement, got {:?}", parsed.ast.stmts);
        };
        assert_eq!(branches[0].body.stmts.len(), 1);
    }

    #[test]
    fn invalid_tokens_are_reported_once() {
        assert_eq!(messages("x = $;"), ["unexpected character `$`"]);
        assert_eq!(messages("x = \"abc"), ["unterminated string literal"]);
        assert_eq!(
            messages(r#"x = "a\qb"; y = 1;"#),
            ["unknown escape sequence `\\q`"]
        );
    }

    #[test]
    fn assignment_targets() {
        parse_ok("x = 1; x[0] = 1; x.y = 1; (x) = 1; f().y[0] += 1;");
        let expected = "invalid assignment target, expected a variable, index or property";
        for src in ["1 = 2;", "f() = 1;", "a + b += 1;", r#""s" = 1;"#] {
            assert_eq!(messages(src), [expected], "for {src:?}");
        }
    }

    #[test]
    fn unexpected_tokens() {
        assert_eq!(messages("x"), ["expected `;`, found end of file"]);
        assert_eq!(
            messages("for 1 in x {}"),
            ["expected identifier, found number literal"]
        );
        assert_eq!(
            messages("a.1;"),
            ["expected identifier, found number literal"]
        );
        assert_eq!(messages("if x { y;"), ["expected `}`, found end of file"]);
        assert_eq!(messages("+x;"), ["expected an expression, found `+`"]);
        assert_eq!(
            messages("if a { } elif { }"),
            ["expected `{`, found end of file"]
        );
    }

    #[test]
    fn example_file() {
        let ast = parse_ok(include_str!("../examples/ob.build"));
        assert_eq!(ast.stmts.len(), 15);
    }
}
