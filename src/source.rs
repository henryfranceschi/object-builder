use std::fmt;
use std::ops::Range;

/// Identifies a file in [`Sources`]. The default is the first file added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct FileId(u32);

/// A half-open byte range `start..end` into the text of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub file: FileId,
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(file: FileId, start: usize, end: usize) -> Self {
        debug_assert!(start <= end);
        Self { file, start, end }
    }

    /// The smallest span covering both `self` and `other`, which must be in
    /// the same file.
    pub fn merge(self, other: Span) -> Span {
        debug_assert_eq!(self.file, other.file);
        Span::new(
            self.file,
            self.start.min(other.start),
            self.end.max(other.end),
        )
    }

    pub const fn len(self) -> usize {
        self.end - self.start
    }

    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    pub const fn range(self) -> Range<usize> {
        self.start..self.end
    }
}

impl From<Span> for Range<usize> {
    fn from(span: Span) -> Self {
        span.range()
    }
}

/// A 1-based line and column, with the column counted in characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location {
    pub line: usize,
    pub column: usize,
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

/// A named source file along with an index for mapping byte offsets to lines.
#[derive(Debug, Clone)]
pub struct Source {
    name: String,
    text: String,
    /// Byte offset of the first character of every line.
    line_starts: Vec<usize>,
}

impl Source {
    pub fn new(name: impl Into<String>, text: impl Into<String>) -> Self {
        let text = text.into();
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();

        Self {
            name: name.into(),
            text,
            line_starts,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The line and column of the byte at `offset`.
    pub fn location(&self, offset: usize) -> Location {
        let line = self.line_of(offset);
        let column = self.text[self.line_starts[line]..offset].chars().count() + 1;
        Location {
            line: line + 1,
            column,
        }
    }

    /// The byte range of the line containing `offset`, excluding its line
    /// ending.
    pub fn line_range(&self, offset: usize) -> Range<usize> {
        let line = self.line_of(offset);
        let start = self.line_starts[line];
        let end = self
            .line_starts
            .get(line + 1)
            .map_or(self.text.len(), |&next| next - 1);
        let text = &self.text[start..end];
        let end = start + text.strip_suffix('\r').unwrap_or(text).len();
        start..end
    }

    /// The 0-based index of the line containing `offset`.
    fn line_of(&self, offset: usize) -> usize {
        // `line_starts[0] == 0`, so this is never zero.
        self.line_starts.partition_point(|&start| start <= offset) - 1
    }
}

/// Every file read for a build, so that spans can be mapped back to text.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    files: Vec<Source>,
}

impl Sources {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, source: Source) -> FileId {
        let id = u32::try_from(self.files.len()).expect("fewer than 2^32 files");
        self.files.push(source);
        FileId(id)
    }

    pub fn get(&self, file: FileId) -> &Source {
        &self.files[file.0 as usize]
    }

    /// The files in the order they were added.
    pub fn iter(&self) -> impl Iterator<Item = &Source> {
        self.files.iter()
    }
}

/// A single file, which gets the default [`FileId`].
impl From<Source> for Sources {
    fn from(source: Source) -> Self {
        Self {
            files: vec![source],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations() {
        let src = Source::new("t", "ab\ncd\r\n\nxé");
        assert_eq!(src.location(0), Location { line: 1, column: 1 });
        assert_eq!(src.location(2), Location { line: 1, column: 3 });
        assert_eq!(src.location(3), Location { line: 2, column: 1 });
        assert_eq!(src.location(8), Location { line: 4, column: 1 });
        // Columns count characters, not bytes.
        assert_eq!(src.location(11), Location { line: 4, column: 3 });
    }

    #[test]
    fn line_spans() {
        let src = Source::new("t", "ab\ncd\r\n\nx");
        assert_eq!(&src.text()[src.line_range(1)], "ab");
        assert_eq!(&src.text()[src.line_range(4)], "cd");
        assert_eq!(&src.text()[src.line_range(7)], "");
        assert_eq!(&src.text()[src.line_range(9)], "x");
    }
}
