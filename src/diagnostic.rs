use std::fmt;

use crate::source::{Source, Sources, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Note,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Note => "note",
        })
    }
}

/// A secondary span of source code relevant to a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub span: Span,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub span: Span,
    pub message: String,
    pub labels: Vec<Label>,
}

impl Diagnostic {
    pub fn error(span: Span, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            span,
            message: message.into(),
            labels: Vec::new(),
        }
    }

    pub fn with_label(mut self, span: Span, message: impl Into<String>) -> Self {
        self.labels.push(Label {
            span,
            message: message.into(),
        });
        self
    }

    /// Renders the diagnostic against the files its spans refer to.
    pub fn display<'a>(&'a self, sources: &'a Sources) -> impl fmt::Display + 'a {
        Rendered {
            diagnostic: self,
            sources,
        }
    }
}

struct Rendered<'a> {
    diagnostic: &'a Diagnostic,
    sources: &'a Sources,
}

impl fmt::Display for Rendered<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            diagnostic,
            sources,
        } = self;
        let primary = sources.get(diagnostic.span.file);
        let location = primary.location(diagnostic.span.start);

        let gutter = std::iter::once(diagnostic.span)
            .chain(diagnostic.labels.iter().map(|l| l.span))
            .map(|span| {
                let source = sources.get(span.file);
                source.location(span.start).line.to_string().len()
            })
            .max()
            .unwrap_or(1);

        writeln!(
            f,
            "{}:{location}: {}: {}",
            primary.name(),
            diagnostic.severity,
            diagnostic.message
        )?;
        write_snippet(f, primary, diagnostic.span, gutter, None)?;
        for label in &diagnostic.labels {
            let source = sources.get(label.span.file);
            // A label in another file says which.
            if label.span.file != diagnostic.span.file {
                let location = source.location(label.span.start);
                writeln!(f, "{:gutter$} --> {}:{location}", "", source.name())?;
            }
            write_snippet(f, source, label.span, gutter, Some(&label.message))?;
        }
        Ok(())
    }
}

/// Writes the line containing the start of `span`, and underlines the part of it
/// covered by `span`.
fn write_snippet(
    f: &mut fmt::Formatter<'_>,
    source: &Source,
    span: Span,
    gutter: usize,
    message: Option<&str>,
) -> fmt::Result {
    let text = source.text();
    let line = source.line_range(span.start);
    let number = source.location(span.start).line;
    writeln!(f, "{number:>gutter$} | {}", &text[line.clone()])?;

    // Keep tabs so the underline lines up with the text above it.
    let indent: String = text[line.start..span.start]
        .chars()
        .map(|c| if c == '\t' { '\t' } else { ' ' })
        .collect();
    let end = span.end.clamp(span.start, line.end.max(span.start));
    let width = text[span.start..end].chars().count().max(1);
    write!(f, "{:gutter$} | {indent}^{}", "", "~".repeat(width - 1))?;
    if let Some(message) = message {
        write!(f, " {message}")?;
    }
    writeln!(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::FileId;

    #[test]
    fn render() {
        let sources = Sources::from(Source::new("ob.build", "x = 1;\n\tfoo(a = 1, 2);\n"));
        let file = FileId::default();
        let diagnostic = Diagnostic::error(Span::new(file, 19, 20), "positional after keyword")
            .with_label(Span::new(file, 12, 17), "keyword here");

        assert_eq!(
            diagnostic.display(&sources).to_string(),
            "ob.build:2:13: error: positional after keyword\n\
             2 | \tfoo(a = 1, 2);\n  \
               | \t           ^\n\
             2 | \tfoo(a = 1, 2);\n  \
               | \t    ^~~~~ keyword here\n"
        );
    }

    #[test]
    fn render_at_end_of_file() {
        let sources = Sources::from(Source::new("f", "x"));
        let diagnostic = Diagnostic::error(Span::new(FileId::default(), 1, 1), "expected `;`");
        assert_eq!(
            diagnostic.display(&sources).to_string(),
            "f:1:2: error: expected `;`\n1 | x\n  |  ^\n"
        );
    }

    #[test]
    fn label_in_another_file() {
        let mut sources = Sources::new();
        let root = sources.add(Source::new("ob.build", "module(\"a\", \"a.c\");\n"));
        let child = sources.add(Source::new("pw/ob.build", "\n\nmodule(\"a\", \"b.c\");\n"));
        let diagnostic =
            Diagnostic::error(Span::new(child, 2, 21), "module `A` is already defined")
                .with_label(Span::new(root, 0, 19), "first defined here");
        assert_eq!(
            diagnostic.display(&sources).to_string(),
            "pw/ob.build:3:1: error: module `A` is already defined\n\
             3 | module(\"a\", \"b.c\");\n  \
               | ^~~~~~~~~~~~~~~~~~~\n  \
              --> ob.build:1:1\n\
             1 | module(\"a\", \"a.c\");\n  \
               | ^~~~~~~~~~~~~~~~~~~ first defined here\n"
        );
    }
}
