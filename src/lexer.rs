use std::fmt;

use crate::diagnostic::Diagnostic;
use crate::source::{FileId, Span};
use crate::token::{Token, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LexErrorKind {
    UnterminatedString,
    UnknownEscape(char),
    UnexpectedChar(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LexError {
    pub kind: LexErrorKind,
    pub span: Span,
}

impl fmt::Display for LexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            LexErrorKind::UnterminatedString => f.write_str("unterminated string literal"),
            LexErrorKind::UnknownEscape(c) => write!(f, "unknown escape sequence `\\{c}`"),
            LexErrorKind::UnexpectedChar(c) => write!(f, "unexpected character `{c}`"),
        }
    }
}

impl std::error::Error for LexError {}

impl From<LexError> for Diagnostic {
    fn from(err: LexError) -> Self {
        Diagnostic::error(err.span, err.to_string())
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_ident_continue(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The character an escape sequence `\\c` stands for.
fn unescape_char(c: char) -> Option<char> {
    Some(match c {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        '0' => '\0',
        '\\' => '\\',
        '"' => '"',
        _ => return None,
    })
}

/// The value of a string literal's contents (without the quotes), with escape
/// sequences replaced. The lexer has already rejected unknown escapes.
pub(crate) fn unescape(raw: &str) -> String {
    let mut value = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let escaped = chars.next().and_then(unescape_char);
            value.push(escaped.expect("string literals only contain valid escapes"));
        } else {
            value.push(c);
        }
    }
    value
}

/// Splits source text into tokens. Once the input is exhausted every call
/// returns an [`TokenKind::Eof`] token.
#[derive(Debug, Clone)]
pub struct Lexer<'src> {
    src: &'src str,
    /// The file `src` is the text of, which spans refer to.
    file: FileId,
    pos: usize,
}

impl<'src> Lexer<'src> {
    pub fn new(src: &'src str, file: FileId) -> Self {
        Self { src, file, pos: 0 }
    }

    fn span(&self, start: usize, end: usize) -> Span {
        Span::new(self.file, start, end)
    }

    pub fn next_token(&mut self) -> Result<Token, LexError> {
        use TokenKind::*;

        self.skip_trivia();
        let start = self.pos;
        let Some(c) = self.bump() else {
            return Ok(Token::new(Eof, self.span(start, start)));
        };

        let kind = match c {
            '(' => LParen,
            ')' => RParen,
            '{' => LBrace,
            '}' => RBrace,
            '[' => LBracket,
            ']' => RBracket,
            ',' => Comma,
            ':' => Colon,
            ';' => Semicolon,
            '.' => Dot,
            '<' => self.with_eq(Le, Lt),
            '>' => self.with_eq(Ge, Gt),
            '=' => self.with_eq(EqEq, Eq),
            '+' => self.with_eq(PlusEq, Plus),
            '-' => self.with_eq(MinusEq, Minus),
            '*' => self.with_eq(StarEq, Star),
            '/' => self.with_eq(SlashEq, Slash),
            '!' if self.eat('=') => BangEq,
            '"' => self.string(start)?,
            c if c.is_ascii_digit() => {
                self.number();
                Num
            }
            c if is_ident_start(c) => {
                self.eat_while(is_ident_continue);
                TokenKind::keyword(&self.src[start..self.pos]).unwrap_or(Ident)
            }
            c => {
                return Err(LexError {
                    kind: LexErrorKind::UnexpectedChar(c),
                    span: self.span(start, self.pos),
                });
            }
        };

        Ok(Token::new(kind, self.span(start, self.pos)))
    }

    /// Lexes a string literal, checking its escape sequences are valid. On an
    /// invalid escape the rest of the literal is still consumed, so lexing can
    /// carry on after it.
    fn string(&mut self, start: usize) -> Result<TokenKind, LexError> {
        let mut unknown_escape = None;
        loop {
            match self.bump() {
                Some('"') => break,
                Some('\\') => {
                    let escape_start = self.pos - 1;
                    if let Some(c) = self.bump()
                        && unescape_char(c).is_none()
                    {
                        unknown_escape.get_or_insert(LexError {
                            kind: LexErrorKind::UnknownEscape(c),
                            span: self.span(escape_start, self.pos),
                        });
                    }
                }
                Some(_) => {}
                None => {
                    return Err(LexError {
                        kind: LexErrorKind::UnterminatedString,
                        span: self.span(start, self.pos),
                    });
                }
            }
        }

        unknown_escape.map_or(Ok(TokenKind::Str), Err)
    }

    /// Lexes the rest of a number literal after its first digit: more digits,
    /// optionally followed by a fractional part. A `.` only starts a fractional
    /// part when a digit follows it, so `1.foo` is still `1` `.` `foo`.
    fn number(&mut self) {
        self.eat_while(|c| c.is_ascii_digit());
        let mut rest = self.src[self.pos..].chars();
        if rest.next() == Some('.') && rest.next().is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
            self.eat_while(|c| c.is_ascii_digit());
        }
    }

    /// Skips whitespace and `#` comments.
    fn skip_trivia(&mut self) {
        loop {
            self.eat_while(|c| c.is_ascii_whitespace());
            if !self.eat('#') {
                break;
            }
            self.eat_while(|c| c != '\n');
        }
    }

    /// Returns `with` if the next character is `=` (consuming it), otherwise `without`.
    fn with_eq(&mut self, with: TokenKind, without: TokenKind) -> TokenKind {
        if self.eat('=') { with } else { without }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, expected: char) -> bool {
        let matched = self.peek() == Some(expected);
        if matched {
            self.pos += expected.len_utf8();
        }
        matched
    }

    fn eat_while(&mut self, pred: impl Fn(char) -> bool) {
        let rest = &self.src[self.pos..];
        self.pos += rest.find(|c| !pred(c)).unwrap_or(rest.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TokenKind::*;

    /// Lexes `src` to the end, returning each token's kind, or the error.
    fn lex(src: &str) -> Vec<Result<TokenKind, LexErrorKind>> {
        let mut lexer = Lexer::new(src, FileId::default());
        let mut out = Vec::new();
        loop {
            match lexer.next_token() {
                Ok(t) if t.kind == Eof => return out,
                Ok(t) => out.push(Ok(t.kind)),
                Err(e) => out.push(Err(e.kind)),
            }
        }
    }

    fn kinds(src: &str) -> Vec<TokenKind> {
        lex(src).into_iter().map(Result::unwrap).collect()
    }

    #[test]
    fn punctuation_and_operators() {
        assert_eq!(
            kinds("(){}[],:;. < > <= >= == != = + += - -= * *= / /="),
            [
                LParen, RParen, LBrace, RBrace, LBracket, RBracket, Comma, Colon, Semicolon, Dot,
                Lt, Gt, Le, Ge, EqEq, BangEq, Eq, Plus, PlusEq, Minus, MinusEq, Star, StarEq,
                Slash, SlashEq,
            ]
        );
    }

    #[test]
    fn keywords_and_identifiers() {
        assert_eq!(
            kinds("not and or true false nil if elif else for in iffy for_x x1 _ _a"),
            [
                Not, And, Or, True, False, Nil, If, Elif, Else, For, In, Ident, Ident, Ident,
                Ident, Ident,
            ]
        );
    }

    #[test]
    fn literals() {
        assert_eq!(kinds(r#"123 "a b" "" "\"\\\n""#), [Num, Str, Str, Str]);
    }

    #[test]
    fn numbers() {
        let spans = |src| {
            let mut lexer = Lexer::new(src, FileId::default());
            let mut spans = Vec::new();
            loop {
                let token = lexer.next_token().unwrap();
                if token.kind == Eof {
                    return spans;
                }
                spans.push((token.kind, &src[token.span.range()]));
            }
        };
        assert_eq!(spans("1.5 007.25"), [(Num, "1.5"), (Num, "007.25")]);
        // A `.` without a digit after it is property access.
        assert_eq!(spans("1.len"), [(Num, "1"), (Dot, "."), (Ident, "len")]);
        assert_eq!(spans("1."), [(Num, "1"), (Dot, ".")]);
        assert_eq!(spans("1.2.3"), [(Num, "1.2"), (Dot, "."), (Num, "3")]);
    }

    #[test]
    fn unescaping() {
        assert_eq!(unescape(r#"a\tb\n\r\0\\\"c"#), "a\tb\n\r\0\\\"c");
        assert_eq!(unescape("plain 'text'"), "plain 'text'");
    }

    #[test]
    fn comments_and_whitespace() {
        assert_eq!(kinds("# c\n\ta # trailing\r\n# x\nb"), [Ident, Ident]);
    }

    #[test]
    fn spans() {
        let mut lexer = Lexer::new("  foo <= \"x\"", FileId::default());
        let spans: Vec<_> = (0..4).map(|_| lexer.next_token().unwrap().span).collect();
        assert_eq!(
            spans,
            [
                Span::new(FileId::default(), 2, 5),
                Span::new(FileId::default(), 6, 8),
                Span::new(FileId::default(), 9, 12),
                Span::new(FileId::default(), 12, 12)
            ]
        );
    }

    #[test]
    fn errors() {
        assert_eq!(lex("\"abc"), [Err(LexErrorKind::UnterminatedString)]);
        assert_eq!(lex(r#""abc\""#), [Err(LexErrorKind::UnterminatedString)]);
        // The rest of a literal with an unknown escape is skipped, not lexed.
        assert_eq!(
            lex(r#""a\qb" x"#),
            [Err(LexErrorKind::UnknownEscape('q')), Ok(Ident)]
        );
        assert_eq!(
            lex("a ! b"),
            [Ok(Ident), Err(LexErrorKind::UnexpectedChar('!')), Ok(Ident)]
        );

        // Non-ASCII characters produce a single error spanning the whole character.
        let err = Lexer::new("é", FileId::default()).next_token().unwrap_err();
        assert_eq!(err.span, Span::new(FileId::default(), 0, 2));
    }
}
