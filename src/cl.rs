//! What the build knows about IBM i CL: the commands it runs, the parameters
//! it manages itself, and how parameter values are written.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::rc::Rc;

/// CL parameters given by a target, keyed by uppercased parameter name.
pub type Options = BTreeMap<Rc<str>, ClValue>;

/// A CL parameter value.
#[derive(Debug, Clone, PartialEq)]
pub enum ClValue {
    /// Written as is, e.g. `*YES` or `V7R4M0`. Checked by [`check_raw`].
    Raw(Rc<str>),
    /// A character string, written in apostrophes with any apostrophe doubled.
    Quoted(Rc<str>),
    /// A non-empty list, written as its elements separated by spaces. Lists
    /// within lists are parenthesized.
    List(Vec<ClValue>),
}

impl ClValue {
    /// Whether `value` appears as a raw value, ignoring case.
    pub fn contains_raw(&self, value: &str) -> bool {
        match self {
            ClValue::Raw(raw) => raw.eq_ignore_ascii_case(value),
            ClValue::Quoted(_) => false,
            ClValue::List(items) => items.iter().any(|item| item.contains_raw(value)),
        }
    }
}

/// Writes the value as it goes between the parentheses of `PARAM(...)`.
impl fmt::Display for ClValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClValue::Raw(raw) => f.write_str(raw),
            ClValue::Quoted(text) => write!(f, "'{}'", text.replace('\'', "''")),
            ClValue::List(items) => {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(" ")?;
                    }
                    match item {
                        ClValue::List(_) => write!(f, "({item})")?,
                        _ => write!(f, "{item}")?,
                    }
                }
                Ok(())
            }
        }
    }
}

/// Checks that a raw value can't escape its parameter: it must have no
/// whitespace, which would separate it into several values, and balanced
/// parentheses and apostrophes, which could otherwise close the parameter and
/// start another.
pub fn check_raw(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() {
        return Err("is empty");
    }
    if raw.chars().any(char::is_whitespace) {
        return Err("contains whitespace; use quoted(...) for text, or an array for a list");
    }
    let mut depth = 0usize;
    let mut quoted = false;
    for c in raw.chars() {
        match c {
            // A doubled apostrophe within a string toggles twice, as it should.
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth = depth.checked_sub(1).ok_or("has an unmatched `)`")?,
            _ => {}
        }
    }
    if quoted {
        Err("has an unterminated `'`; use quoted(...) for text")
    } else if depth > 0 {
        Err("has an unmatched `(`")
    } else {
        Ok(())
    }
}

/// Uppercases an object or library name, checking that it is a valid
/// (unquoted) system name.
pub fn object_name(name: &str) -> Result<Rc<str>, &'static str> {
    let name = name.to_ascii_uppercase();
    let mut chars = name.chars();
    match chars.next() {
        None => return Err("it is empty"),
        Some(c) if !(c.is_ascii_uppercase() || "$#@".contains(c)) => {
            return Err("it must start with a letter, `$`, `#` or `@`");
        }
        Some(_) => {}
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || "$#@_".contains(c)) {
        return Err("it may only contain letters, digits, `$`, `#`, `@` and `_`");
    }
    // Only ASCII is left, so bytes are characters.
    if name.len() > 10 {
        return Err("it is longer than 10 characters");
    }
    Ok(name.into())
}

/// Uppercases a parameter name, checking that it looks like one.
pub fn param_name(name: &str) -> Result<Rc<str>, &'static str> {
    let name = name.to_ascii_uppercase();
    if !name.starts_with(|c: char| c.is_ascii_uppercase()) {
        return Err("it must start with a letter");
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("it may only contain letters and digits");
    }
    if name.len() > 10 {
        return Err("it is longer than 10 characters");
    }
    Ok(name.into())
}

/// A CL command the build runs.
#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    pub name: &'static str,
    /// Parameters the build sets itself, with the reason, so options can't
    /// set them.
    reserved: &'static [(&'static str, &'static str)],
    /// Whether the command compiles source, in which case the build adds
    /// `*EVENTF` to its OPTION parameter and reads the events file.
    pub compiles: bool,
    /// Whether the command takes include directories (INCDIR), which the
    /// build sets from `include_dirs`.
    pub include_dirs: bool,
    /// Whether the command is a precompiler whose COMPILEOPT parameter is
    /// passed on to the compiler, in which case the build adds the include
    /// directories to it as `INCDIR(...)`, rather than to its own INCDIR.
    pub compileopt_include_dirs: bool,
}

impl Command {
    /// Why `param` (uppercased) can't be set in options, if it can't.
    pub fn reserved(&self, param: &str) -> Option<&'static str> {
        self.reserved
            .iter()
            .find(|(name, _)| *name == param)
            .map(|(_, reason)| *reason)
    }

    /// Checks a value of the parameter `param` (uppercased) that the build
    /// adds to.
    pub fn check(&self, param: &str, value: &ClValue) -> Result<(), &'static str> {
        if self.compiles && param == "OPTION" && value.contains_raw("*NOEVENTF") {
            return Err(
                "*NOEVENTF is not allowed, because the build reads the *EVENTF \
                        output to find included files",
            );
        }
        if self.compileopt_include_dirs && param == "COMPILEOPT" {
            match value {
                ClValue::Raw(raw) if raw.eq_ignore_ascii_case("*NONE") => {}
                ClValue::Raw(_) | ClValue::List(_) => {
                    return Err("COMPILEOPT must be *NONE or quoted(...)");
                }
                ClValue::Quoted(text) if text.to_ascii_uppercase().contains("INCDIR") => {
                    return Err(
                        "INCDIR can't be given in COMPILEOPT: the build adds the module's \
                         include directories to it",
                    );
                }
                ClValue::Quoted(_) => {}
            }
        }
        Ok(())
    }
}

const MODULE_NAME: &str = "the module's name and library come from the target";
const SOURCE: &str = "the source comes from the target";
const STREAM_FILES: &str = "sources must be IFS stream files, given as the target's source";
const INCLUDE_DIRS: &str = "include directories are given with `include_dirs`, so the build can resolve them \
     against the build file's directory";

const MODULE_RESERVED: &[(&str, &str)] = &[
    ("MODULE", MODULE_NAME),
    ("SRCSTMF", SOURCE),
    ("SRCFILE", STREAM_FILES),
    ("SRCMBR", STREAM_FILES),
    ("INCDIR", INCLUDE_DIRS),
];

const fn compiler(name: &'static str) -> Command {
    Command {
        name,
        reserved: MODULE_RESERVED,
        compiles: true,
        include_dirs: true,
        compileopt_include_dirs: false,
    }
}

pub static CRTRPGMOD: Command = compiler("CRTRPGMOD");
pub static CRTCLMOD: Command = compiler("CRTCLMOD");
pub static CRTCMOD: Command = compiler("CRTCMOD");
pub static CRTCPPMOD: Command = compiler("CRTCPPMOD");
pub static CRTCBLMOD: Command = compiler("CRTCBLMOD");

pub static CRTSQLRPGI: Command = Command {
    name: "CRTSQLRPGI",
    reserved: &[
        ("OBJ", MODULE_NAME),
        ("OBJTYPE", "the object type comes from the target"),
        ("SRCSTMF", SOURCE),
        ("SRCFILE", STREAM_FILES),
        ("SRCMBR", STREAM_FILES),
    ],
    compiles: true,
    // INCDIR is only for SQL includes, and is left to options; the include
    // directories go to the compiler, in COMPILEOPT.
    include_dirs: false,
    compileopt_include_dirs: true,
};

const PROGRAM_NAME: &str = "the program's name and library come from the target";

/// Parameters of the commands that compile a program from one source.
macro_rules! bound_reserved {
    ($($extra:expr),* $(,)?) => {
        &[
            ("PGM", PROGRAM_NAME),
            ("SRCSTMF", SOURCE),
            ("SRCFILE", STREAM_FILES),
            ("SRCMBR", STREAM_FILES),
            ("INCDIR", INCLUDE_DIRS),
            $($extra),*
        ]
    };
}

/// Why a parameter of a C or C++ module command can't be given to the
/// command that compiles a program: it doesn't have it. These are skipped in
/// the language's defaults, which apply to both.
const MODULE_ONLY: &str = "it is only on the command that compiles a module";

const fn bound_compiler(
    name: &'static str,
    reserved: &'static [(&'static str, &'static str)],
) -> Command {
    Command {
        name,
        reserved,
        compiles: true,
        include_dirs: true,
        compileopt_include_dirs: false,
    }
}

pub static CRTBNDRPG: Command = bound_compiler("CRTBNDRPG", bound_reserved!());
pub static CRTBNDCL: Command = bound_compiler("CRTBNDCL", bound_reserved!());
pub static CRTBNDCBL: Command = bound_compiler("CRTBNDCBL", bound_reserved!());
pub static CRTBNDC: Command = bound_compiler(
    "CRTBNDC",
    bound_reserved!(
        ("MODCRTOPT", MODULE_ONLY),
        ("PPGENOPT", MODULE_ONLY),
        ("PPSRCFILE", MODULE_ONLY),
        ("PPSRCMBR", MODULE_ONLY),
        ("PPSRCSTMF", MODULE_ONLY),
    ),
);
pub static CRTBNDCPP: Command = bound_compiler(
    "CRTBNDCPP",
    bound_reserved!(
        ("MODCRTOPT", MODULE_ONLY),
        ("PPGENOPT", MODULE_ONLY),
        ("PPSRCFILE", MODULE_ONLY),
        ("PPSRCMBR", MODULE_ONLY),
        ("PPSRCSTMF", MODULE_ONLY),
        ("TMPLREG", MODULE_ONLY),
        ("WEAKTMPL", MODULE_ONLY),
    ),
);

/// CRTSQLRPGI with OBJTYPE(*PGM). It is the same command as for modules, so
/// the `sqlrpgle` defaults apply to it as they are.
pub static CRTSQLRPGI_PROGRAM: Command = Command {
    name: "CRTSQLRPGI",
    reserved: &[
        ("OBJ", PROGRAM_NAME),
        ("OBJTYPE", "the object type comes from the target"),
        ("SRCSTMF", SOURCE),
        ("SRCFILE", STREAM_FILES),
        ("SRCMBR", STREAM_FILES),
    ],
    compiles: true,
    include_dirs: false,
    compileopt_include_dirs: true,
};

const MODULES: &str = "the modules come from the program's sources and `bind`";
const BINDING: &str = "the service programs to bind to are given with `bind`";

pub static CRTPGM: Command = Command {
    name: "CRTPGM",
    reserved: &[
        ("PGM", PROGRAM_NAME),
        ("MODULE", MODULES),
        ("BNDSRVPGM", BINDING),
        ("ENTMOD", "the entry module is given with `entry_module`"),
    ],
    compiles: false,
    include_dirs: false,
    compileopt_include_dirs: false,
};

const BINDER_SOURCE: &str = "binder source is given with `binder_source`, as an IFS stream file";

pub static CRTSRVPGM: Command = Command {
    name: "CRTSRVPGM",
    reserved: &[
        (
            "SRVPGM",
            "the service program's name and library come from the target",
        ),
        ("MODULE", MODULES),
        ("BNDSRVPGM", BINDING),
        ("SRCSTMF", BINDER_SOURCE),
        ("SRCFILE", BINDER_SOURCE),
        ("SRCMBR", BINDER_SOURCE),
        (
            "EXPORT",
            "exports come from `binder_source` if it is given (EXPORT(*SRCFILE)), and are \
             otherwise everything (EXPORT(*ALL))",
        ),
    ],
    compiles: false,
    include_dirs: false,
    compileopt_include_dirs: false,
};

const PROGRAMS: &str = "the programs a command names are given with `program`, \
     `validity_checker` and `prompt_override`";

/// Creates a command. Its events file gives its source, and errors in it.
pub static CRTCMD: Command = Command {
    name: "CRTCMD",
    reserved: &[
        ("CMD", "the command's name and library come from the target"),
        ("PGM", PROGRAMS),
        ("VLDCKR", PROGRAMS),
        ("PMTOVRPGM", PROGRAMS),
        ("SRCSTMF", SOURCE),
        ("SRCFILE", STREAM_FILES),
        ("SRCMBR", STREAM_FILES),
    ],
    compiles: true,
    include_dirs: false,
    compileopt_include_dirs: false,
};

/// Creates a display file. It can't read a stream file, so the build copies
/// the source to a member in QTEMP first, which it names with SRCFILE and
/// SRCMBR.
pub static CRTDSPF: Command = Command {
    name: "CRTDSPF",
    reserved: &[
        ("FILE", "the file's name and library come from the target"),
        ("SRCFILE", SOURCE),
        ("SRCMBR", SOURCE),
    ],
    compiles: true,
    include_dirs: false,
    compileopt_include_dirs: false,
};

/// A source language, which decides how a source is compiled into a module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Language {
    Rpgle,
    Sqlrpgle,
    Clle,
    C,
    Cpp,
    Cblle,
}

impl Language {
    pub const ALL: [Language; 6] = [
        Language::Rpgle,
        Language::Sqlrpgle,
        Language::Clle,
        Language::C,
        Language::Cpp,
        Language::Cblle,
    ];

    /// The language's name, which is also its source files' extension and
    /// the keyword argument giving options for it.
    pub const fn name(self) -> &'static str {
        match self {
            Language::Rpgle => "rpgle",
            Language::Sqlrpgle => "sqlrpgle",
            Language::Clle => "clle",
            Language::C => "c",
            Language::Cpp => "cpp",
            Language::Cblle => "cblle",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.name() == name)
    }

    /// The language of a source file, from its extension, ignoring case.
    pub fn from_path(path: &str) -> Option<Self> {
        let extension = Path::new(path).extension()?.to_str()?;
        Self::ALL
            .into_iter()
            .find(|l| l.name().eq_ignore_ascii_case(extension))
    }

    /// The command that compiles a source in the language into a program,
    /// on its own. It takes the module command's parameters, apart from a
    /// few of C's and C++'s, so the language's defaults apply to it too.
    pub fn bound_command(self) -> &'static Command {
        match self {
            Language::Rpgle => &CRTBNDRPG,
            Language::Sqlrpgle => &CRTSQLRPGI_PROGRAM,
            Language::Clle => &CRTBNDCL,
            Language::C => &CRTBNDC,
            Language::Cpp => &CRTBNDCPP,
            Language::Cblle => &CRTBNDCBL,
        }
    }

    /// The command that compiles the language into a module.
    pub fn command(self) -> &'static Command {
        match self {
            Language::Rpgle => &CRTRPGMOD,
            Language::Sqlrpgle => &CRTSQLRPGI,
            Language::Clle => &CRTCLMOD,
            Language::C => &CRTCMOD,
            Language::Cpp => &CRTCPPMOD,
            Language::Cblle => &CRTCBLMOD,
        }
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A type of object that lives in a library. Build files name it as CL
/// does without the `*`, as in `dtaara`: the `*` marks a special value,
/// which only appears in the parameters of commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectType {
    word: &'static str,
    /// As CL writes it, as in `*DTAARA`.
    cl: &'static str,
}

impl ObjectType {
    pub const MODULE: ObjectType = ObjectType::of("module", "*MODULE");
    pub const PROGRAM: ObjectType = ObjectType::of("pgm", "*PGM");
    pub const SERVICE_PROGRAM: ObjectType = ObjectType::of("srvpgm", "*SRVPGM");
    pub const COMMAND: ObjectType = ObjectType::of("cmd", "*CMD");
    pub const FILE: ObjectType = ObjectType::of("file", "*FILE");

    const fn of(word: &'static str, cl: &'static str) -> Self {
        Self { word, cl }
    }

    /// The type a build file names `word`.
    pub fn from_word(word: &str) -> Option<Self> {
        OBJECT_TYPES.iter().copied().find(|ty| ty.word == word)
    }

    /// The type CL names `cl`, as in `*DTAARA`, ignoring case.
    pub fn from_cl(cl: &str) -> Option<Self> {
        OBJECT_TYPES
            .iter()
            .copied()
            .find(|ty| ty.cl.eq_ignore_ascii_case(cl))
    }

    /// The type of an object whose IFS path ends in `extension`, as in
    /// `DTAARA` for `/QSYS.LIB/L.LIB/X.DTAARA`, ignoring case.
    pub fn from_extension(extension: &str) -> Option<Self> {
        OBJECT_TYPES
            .iter()
            .copied()
            .find(|ty| ty.extension().eq_ignore_ascii_case(extension))
    }

    /// The word build files name it with, as in `dtaara`.
    pub const fn word(self) -> &'static str {
        self.word
    }

    /// The type as CL writes it, as in `*DTAARA`.
    pub const fn as_cl(self) -> &'static str {
        self.cl
    }

    /// The extension of the object in IFS paths, as in `DTAARA`.
    pub fn extension(self) -> &'static str {
        &self.cl[1..]
    }
}

/// Displays the word, as in `dtaara`.
impl fmt::Display for ObjectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.word)
    }
}

/// The types of object a custom target can create: those that live in a
/// library other than QSYS, which leaves out libraries, user profiles and
/// configuration descriptions, as well as stream files, directories,
/// documents and folders. Each is named as CL names it, without the `*`
/// and in lowercase, as in `dtaara`.
static OBJECT_TYPES: &[ObjectType] = &[
    ObjectType::of("alrtbl", "*ALRTBL"),
    ObjectType::of("bnddir", "*BNDDIR"),
    ObjectType::of("chtfmt", "*CHTFMT"),
    ObjectType::of("cld", "*CLD"),
    ObjectType::of("cls", "*CLS"),
    ObjectType::COMMAND,
    ObjectType::of("crqd", "*CRQD"),
    ObjectType::of("csi", "*CSI"),
    ObjectType::of("cspmap", "*CSPMAP"),
    ObjectType::of("csptbl", "*CSPTBL"),
    ObjectType::of("dtaara", "*DTAARA"),
    ObjectType::of("dtadct", "*DTADCT"),
    ObjectType::of("dtaq", "*DTAQ"),
    ObjectType::of("edtd", "*EDTD"),
    ObjectType::of("fct", "*FCT"),
    ObjectType::FILE,
    ObjectType::of("fntrsc", "*FNTRSC"),
    ObjectType::of("fnttbl", "*FNTTBL"),
    ObjectType::of("formdf", "*FORMDF"),
    ObjectType::of("ftr", "*FTR"),
    ObjectType::of("gss", "*GSS"),
    ObjectType::of("igcdct", "*IGCDCT"),
    ObjectType::of("igcsrt", "*IGCSRT"),
    ObjectType::of("igctbl", "*IGCTBL"),
    ObjectType::of("imgclg", "*IMGCLG"),
    ObjectType::of("jobd", "*JOBD"),
    ObjectType::of("jobq", "*JOBQ"),
    ObjectType::of("jrn", "*JRN"),
    ObjectType::of("jrnrcv", "*JRNRCV"),
    ObjectType::of("locale", "*LOCALE"),
    ObjectType::of("meddfn", "*MEDDFN"),
    ObjectType::of("menu", "*MENU"),
    ObjectType::of("mgtcol", "*MGTCOL"),
    ObjectType::MODULE,
    ObjectType::of("msgf", "*MSGF"),
    ObjectType::of("msgq", "*MSGQ"),
    ObjectType::of("nodgrp", "*NODGRP"),
    ObjectType::of("nodl", "*NODL"),
    ObjectType::of("outq", "*OUTQ"),
    ObjectType::of("ovl", "*OVL"),
    ObjectType::of("pagdfn", "*PAGDFN"),
    ObjectType::of("pagseg", "*PAGSEG"),
    ObjectType::of("pdfmap", "*PDFMAP"),
    ObjectType::of("pdg", "*PDG"),
    ObjectType::PROGRAM,
    ObjectType::of("pnlgrp", "*PNLGRP"),
    ObjectType::of("prddfn", "*PRDDFN"),
    ObjectType::of("prdlod", "*PRDLOD"),
    ObjectType::of("psfcfg", "*PSFCFG"),
    ObjectType::of("qmform", "*QMFORM"),
    ObjectType::of("qmqry", "*QMQRY"),
    ObjectType::of("qrydfn", "*QRYDFN"),
    ObjectType::of("rct", "*RCT"),
    ObjectType::of("sbsd", "*SBSD"),
    ObjectType::of("schidx", "*SCHIDX"),
    ObjectType::of("spadct", "*SPADCT"),
    ObjectType::of("sqlpkg", "*SQLPKG"),
    ObjectType::of("sqludt", "*SQLUDT"),
    ObjectType::of("sqlxsr", "*SQLXSR"),
    ObjectType::SERVICE_PROGRAM,
    ObjectType::of("ssnd", "*SSND"),
    ObjectType::of("tbl", "*TBL"),
    ObjectType::of("usridx", "*USRIDX"),
    ObjectType::of("usrq", "*USRQ"),
    ObjectType::of("usrspc", "*USRSPC"),
    ObjectType::of("vldl", "*VLDL"),
    ObjectType::of("wscst", "*WSCST"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(s: &str) -> ClValue {
        ClValue::Raw(s.into())
    }

    #[test]
    fn raw_values() {
        for ok in ["*YES", "V7R4M0", "*LIBL/X", "A(B)", "'it''s'", "'(x'"] {
            assert_eq!(check_raw(ok), Ok(()), "{ok}");
        }
        assert!(check_raw("").is_err());
        assert!(check_raw("a b").unwrap_err().contains("whitespace"));
        assert!(check_raw("*YES)TEXT(x").unwrap_err().contains("`)`"));
        assert!(check_raw("(a").unwrap_err().contains("`(`"));
        assert!(check_raw("'abc").unwrap_err().contains("`'`"));
    }

    #[test]
    fn display() {
        assert_eq!(ClValue::Quoted("it's".into()).to_string(), "'it''s'");
        let list = ClValue::List(vec![
            raw("*SRCSTMT"),
            ClValue::List(vec![raw("A"), ClValue::Quoted("b c".into())]),
        ]);
        assert_eq!(list.to_string(), "*SRCSTMT (A 'b c')");
    }

    #[test]
    fn names() {
        assert_eq!(object_name("pw_srv").as_deref(), Ok("PW_SRV"));
        assert_eq!(object_name("$x#@1").as_deref(), Ok("$X#@1"));
        assert!(object_name("").is_err());
        assert!(object_name("1abc").is_err());
        assert!(object_name("a-b").is_err());
        assert!(object_name("élan").is_err());
        assert!(object_name("abcdefghijk").is_err());
        assert_eq!(param_name("dbgView").as_deref(), Ok("DBGVIEW"));
        assert!(param_name("dbg_view").is_err());
    }

    #[test]
    fn languages() {
        assert_eq!(Language::from_path("src/a.RPGLE"), Some(Language::Rpgle));
        assert_eq!(Language::from_path("a.sqlrpgle"), Some(Language::Sqlrpgle));
        assert_eq!(Language::from_path("a.txt"), None);
        assert_eq!(Language::from_path("rpgle"), None);
        assert_eq!(Language::from_name("cpp"), Some(Language::Cpp));
    }

    #[test]
    fn managed_parameters() {
        assert_eq!(CRTRPGMOD.reserved("MODULE"), Some(MODULE_NAME));
        assert_eq!(CRTRPGMOD.reserved("DBGVIEW"), None);
        let option = ClValue::List(vec![raw("*SRCSTMT"), raw("*noEventF")]);
        assert!(CRTRPGMOD.check("OPTION", &option).is_err());
        assert!(CRTRPGMOD.check("OPTION", &raw("*EVENTF")).is_ok());
        let incdir = ClValue::Quoted("TGTCCSID(1147) incdir('x')".into());
        assert!(CRTSQLRPGI.check("COMPILEOPT", &incdir).is_err());
        assert!(
            CRTSQLRPGI
                .check("COMPILEOPT", &raw("TGTCCSID(1147)"))
                .is_err()
        );
        assert!(CRTSQLRPGI.check("COMPILEOPT", &raw("*none")).is_ok());
        // CRTPGM's OPTION has no events file.
        assert!(CRTPGM.check("OPTION", &option).is_ok());
    }

    #[test]
    fn object_types() {
        for (i, ty) in OBJECT_TYPES.iter().enumerate() {
            let word = ty.word();
            assert_eq!(word, ty.as_cl()[1..].to_ascii_lowercase());
            assert!(
                ty.as_cl().starts_with('*')
                    && ty.as_cl()[1..]
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            );
            assert!(
                OBJECT_TYPES[..i]
                    .iter()
                    .all(|t| t.word != ty.word && t.cl != ty.cl),
                "{word}"
            );
        }
        assert!(OBJECT_TYPES.is_sorted_by_key(|ty| ty.word));
        assert_eq!(
            ObjectType::from_word("dtaara").map(ObjectType::as_cl),
            Some("*DTAARA")
        );
        assert_eq!(
            ObjectType::from_cl("*dtaara").map(ObjectType::word),
            Some("dtaara")
        );
        assert_eq!(ObjectType::from_extension("FILE"), Some(ObjectType::FILE));
        assert_eq!(ObjectType::from_word("*file"), None);
    }
}
