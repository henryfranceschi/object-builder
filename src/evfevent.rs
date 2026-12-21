//! Reading the events files (EVFEVENT) that compilers write when given
//! `OPTION(*EVENTF)`, for the files a compile read.
//!
//! An events file is a series of records, one per line, each starting with
//! its type. The build only needs `FILEID` records, which name each source
//! file the compiler opened: the main source, then each included file.
//!
//! ```text
//! FILEID     0      001 000000 024 /home/me/proj/main.rpgle 20261128093000 0
//! ```
//!
//! The fields are: the record type, the revision, the source ID, the line
//! of the including file the include is on, the length of the file name,
//! the file name, its timestamp, and whether it's a temporary file (`1`),
//! such as the source the SQL precompiler generates. The length allows file
//! names with spaces.

use std::fmt::{self, Write as _};
use std::ops::Range;

/// A malformed record, with its line number (from 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub message: &'static str,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "events file line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

/// The files a compile read, as IFS paths, in the order the compiler opened
/// them, each once. Temporary files are left out.
///
/// Members of source physical files, which the compiler names
/// `LIB/FILE(MBR)`, are given as their `/QSYS.LIB/...` path, so they can be
/// checked like stream files.
pub fn files(events: &str) -> Result<Vec<String>, ParseError> {
    let mut files: Vec<String> = Vec::new();
    for (i, record) in events.lines().enumerate() {
        let error = |message| ParseError {
            line: i + 1,
            message,
        };
        let Some(rest) = record.strip_prefix("FILEID") else {
            continue;
        };
        let id = file_id(rest).ok_or_else(|| error("malformed FILEID record"))?;
        if id.temporary {
            continue;
        }
        let name = id.name(rest);
        let path = member_path(name).unwrap_or_else(|| name.to_owned());
        // Compilers also name their own copies in QTEMP, as `QTEMP/F(M)` or
        // by path, without marking them temporary, and nothing in QTEMP
        // outlives the job anyway.
        if is_in_qtemp(&path) {
            continue;
        }
        if !files.contains(&path) {
            files.push(path);
        }
    }
    Ok(files)
}

fn is_in_qtemp(path: &str) -> bool {
    const QTEMP: &str = "/QSYS.LIB/QTEMP.LIB/";
    path.get(..QTEMP.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(QTEMP))
}

/// Where the parts of a `FILEID` record, after its type, are in it.
struct FileId {
    /// The field giving the name's length.
    length: Range<usize>,
    name: Range<usize>,
    temporary: bool,
}

impl FileId {
    fn name<'a>(&self, fields: &'a str) -> &'a str {
        &fields[self.name.clone()]
    }
}

fn file_id(fields: &str) -> Option<FileId> {
    let offset = |rest: &str| fields.len() - rest.len();
    // The revision, source ID, line and name length.
    let mut rest = fields;
    let mut length = 0..0;
    for _ in 0..4 {
        rest = rest.trim_start();
        let end = rest.find(' ')?;
        length = offset(rest)..offset(rest) + end;
        rest = &rest[end..];
    }
    let count: usize = fields[length.clone()].parse().ok()?;
    let rest = rest.strip_prefix(' ')?;
    // The length counts characters, which in a UTF-8 copy may be wider.
    let end = rest
        .char_indices()
        .nth(count)
        .map_or(rest.len(), |(i, _)| i);
    if rest[..end].chars().count() != count {
        return None;
    }
    let name = offset(rest)..offset(rest) + end;
    let mut after = rest[end..].split_whitespace();
    let _timestamp = after.next()?;
    let temporary = after.next()? == "1";
    Some(FileId {
        length,
        name,
        temporary,
    })
}

/// Gives the file `from` the name `to` in each `FILEID` record of `events`,
/// leaving the rest as it is. `from` is an IFS path, as [`files`] gives
/// them, so a member is matched however the compiler named it.
///
/// That is for a compile of a copy of a source file, such as a member in
/// QTEMP for a command that can't read stream files: its events can then
/// name the file that was copied.
pub fn rename_file(events: &str, from: &str, to: &str) -> Result<String, ParseError> {
    let is_member = |path: &str| {
        path.get(..QSYS.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(QSYS))
    };
    let is_from = |path: &str| {
        if is_member(from) {
            path.eq_ignore_ascii_case(from)
        } else {
            path == from
        }
    };
    let mut out = String::with_capacity(events.len());
    for (i, record) in events.split_inclusive('\n').enumerate() {
        let Some(fields) = record.strip_prefix("FILEID") else {
            out.push_str(record);
            continue;
        };
        let id = file_id(fields).ok_or(ParseError {
            line: i + 1,
            message: "malformed FILEID record",
        })?;
        let name = id.name(fields);
        if !is_from(&member_path(name).unwrap_or_else(|| name.to_owned())) {
            out.push_str(record);
            continue;
        }
        let width = id.length.len();
        out.push_str("FILEID");
        out.push_str(&fields[..id.length.start]);
        write!(out, "{:0width$}", to.chars().count()).unwrap();
        out.push_str(&fields[id.length.end..id.name.start]);
        out.push_str(to);
        out.push_str(&fields[id.name.end..]);
    }
    Ok(out)
}

const QSYS: &str = "/QSYS.LIB/";

/// `/QSYS.LIB/LIB.LIB/FILE.FILE/MBR.MBR` for a name of the form
/// `LIB/FILE(MBR)`.
fn member_path(name: &str) -> Option<String> {
    let (lib, rest) = name.split_once('/')?;
    let (file, member) = rest.strip_suffix(')')?.split_once('(')?;
    let is_name = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "$#@_".contains(c))
    };
    (is_name(lib) && is_name(file) && is_name(member))
        .then(|| format!("/QSYS.LIB/{lib}.LIB/{file}.FILE/{member}.MBR"))
}

/// Writes a Makefile-style dependency file saying `target` depends on
/// `files`, as ninja reads with `deps = gcc`.
pub fn depfile(target: &str, files: &[String]) -> String {
    let mut out = escape(target);
    out.push(':');
    for file in files {
        out.push_str(" \\\n  ");
        out.push_str(&escape(file));
    }
    out.push('\n');
    out
}

/// Escapes a path for a depfile, the way ninja's depfile parser reads it.
fn escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            ' ' | '#' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '$' => out.push_str("$$"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENTS: &str = "\
TIMESTAMP  0 20261128093000
PROCESSOR  0 000 1
FILEID     0      001 000000 024 /home/me/proj/main.rpgle 20261128093000 0
FILEID     0      002 000012 034 /home/me/proj/inc/my file.rpgleinc 20261127100000 0
FILEEND    0      002 000040
FILEID     0      003 000013 021 PWLIB/QRPGLESRC(COPY) 20200101000000 0
FILEEND    0      003 000005
FILEID     0      004 000014 034 /home/me/proj/inc/my file.rpgleinc 20261127100000 0
FILEEND    0      004 000040
ERROR      0 001 1 000020 000001 000020 000005 RNF7031 S 30 049 The name or indicator is not referenced.
FILEEND    0      001 000120
PROCESSOR  0 000 1
FILEID     0      001 000000 025 QTEMP/QSQLTEMP1(MAIN_RPG) 20261128093001 1
FILEEND    0      001 000300
PROCESSOR  0 000 1
FILEID     0 999 000000 022 QTEMP/QCLTEMPSRC(MAIN) 20261130212848 0
FILEID     0 001 000000 043 /QSYS.LIB/QTEMP.LIB/QSQLTEMP1.FILE/MAIN.MBR 20261130213503 0
";

    #[test]
    fn files_read() {
        assert_eq!(
            files(EVENTS).unwrap(),
            [
                "/home/me/proj/main.rpgle",
                "/home/me/proj/inc/my file.rpgleinc",
                "/QSYS.LIB/PWLIB.LIB/QRPGLESRC.FILE/COPY.MBR",
            ]
        );
    }

    #[test]
    fn malformed() {
        assert_eq!(
            files("PROCESSOR 0 000 1\nFILEID     0      001 000000 099 /short 2026 0\n"),
            Err(ParseError {
                line: 2,
                message: "malformed FILEID record"
            })
        );
        assert!(files("FILEID 0 001\n").is_err());
    }

    #[test]
    fn renames_a_file() {
        let events = "\
TIMESTAMP  0 20261205101500\r
FILEID     0      001 000000 021 QTEMP/QDDSSRC(SCREEN) 20261205101500 0\r
ERROR      0 001 1 000003 000001 000003 000001 CPD7812 E 30 018 Keyword not valid.\r
FILEID     0      002 000000 021 QTEMP/QDDSSRC(OTHER1) 20261205101500 0\r
FILEEND    0      001 000010\r
";
        assert_eq!(
            rename_file(
                events,
                "/QSYS.LIB/QTEMP.LIB/QDDSSRC.FILE/screen.MBR",
                "/home/me/proj/écran.dspf"
            )
            .unwrap(),
            events.replace("021 QTEMP/QDDSSRC(SCREEN)", "024 /home/me/proj/écran.dspf")
        );
        assert_eq!(
            rename_file(events, "/home/me/x.dspf", "/y").unwrap(),
            events
        );
        assert!(rename_file("FILEID 0 001\n", "/a", "/b").is_err());
    }

    #[test]
    fn depfile_escapes() {
        assert_eq!(
            depfile(
                "/QSYS.LIB/L.LIB/A$1.MODULE",
                &[
                    "/src/my file.rpgle".into(),
                    "/QSYS.LIB/L.LIB/Q.FILE/#X.MBR".into()
                ]
            ),
            "/QSYS.LIB/L.LIB/A$$1.MODULE: \\\n  /src/my\\ file.rpgle \\\n  \
             /QSYS.LIB/L.LIB/Q.FILE/\\#X.MBR\n"
        );
    }
}
