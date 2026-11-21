use std::fmt;

use crate::source::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Colon,
    Semicolon,
    Dot,

    Lt,
    Gt,
    Le,
    Ge,
    EqEq,
    BangEq,

    Eq,
    Plus,
    PlusEq,
    Minus,
    MinusEq,
    Star,
    StarEq,
    Slash,
    SlashEq,

    Ident,
    Str,
    Num,

    Not,
    And,
    Or,
    True,
    False,
    Nil,
    If,
    Elif,
    Else,
    For,
    In,

    Eof,
    /// An invalid token; the lexer has already reported why.
    Error,
}

impl TokenKind {
    /// The text of tokens which are always spelled the same way.
    pub const fn fixed_text(self) -> Option<&'static str> {
        use TokenKind::*;
        Some(match self {
            LParen => "(",
            RParen => ")",
            LBrace => "{",
            RBrace => "}",
            LBracket => "[",
            RBracket => "]",
            Comma => ",",
            Colon => ":",
            Semicolon => ";",
            Dot => ".",
            Lt => "<",
            Gt => ">",
            Le => "<=",
            Ge => ">=",
            EqEq => "==",
            BangEq => "!=",
            Eq => "=",
            Plus => "+",
            PlusEq => "+=",
            Minus => "-",
            MinusEq => "-=",
            Star => "*",
            StarEq => "*=",
            Slash => "/",
            SlashEq => "/=",
            Not => "not",
            And => "and",
            Or => "or",
            True => "true",
            False => "false",
            Nil => "nil",
            If => "if",
            Elif => "elif",
            Else => "else",
            For => "for",
            In => "in",
            Ident | Str | Num | Eof | Error => return None,
        })
    }

    pub fn keyword(ident: &str) -> Option<Self> {
        use TokenKind::*;
        Some(match ident {
            "not" => Not,
            "and" => And,
            "or" => Or,
            "true" => True,
            "false" => False,
            "nil" => Nil,
            "if" => If,
            "elif" => Elif,
            "else" => Else,
            "for" => For,
            "in" => In,
            _ => return None,
        })
    }
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(text) = self.fixed_text() {
            return write!(f, "`{text}`");
        }

        f.write_str(match self {
            TokenKind::Ident => "identifier",
            TokenKind::Str => "string literal",
            TokenKind::Num => "number literal",
            TokenKind::Eof => "end of file",
            _ => "invalid token",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

impl Token {
    pub const fn new(kind: TokenKind, span: Span) -> Self {
        Self { kind, span }
    }
}
