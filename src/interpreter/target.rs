//! Build targets, the objects a build file defines, and the builtins that
//! define them.
//!
//! Targets are checked when they are defined, so lowering can rely on their
//! names and options being valid. Defaults are not applied here: each build
//! file's are kept in its [`Scope`] and merged in by lowering, so it doesn't
//! matter whether `defaults` is called before or after the targets it
//! affects.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::builtins::{Args, Context};
use super::error::RuntimeError;
use super::schema::{Field, NUM, QUOTED, STR, Schema};
use super::value::Value;
use crate::ast::Spanned;
use crate::cl::{self, ClValue, Command, Language, Options};
use crate::source::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetKind {
    Mod,
    Pgm,
    Srvpgm,
}

impl TargetKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            TargetKind::Mod => "mod",
            TargetKind::Pgm => "pgm",
            TargetKind::Srvpgm => "srvpgm",
        }
    }
}

impl fmt::Display for TargetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An object the build creates.
#[derive(Debug)]
pub struct Target {
    /// The object name, uppercased.
    pub name: Rc<str>,
    /// The library, uppercased, or `None` for the build's default library.
    pub lib: Option<Rc<str>>,
    pub definition: Definition,
    /// The scope of the build file that defined it, whose directory its
    /// paths are relative to and whose defaults apply to it.
    pub scope: ScopeId,
    /// The call that defined the target or, for a module made from a source
    /// given to a program, that source.
    pub span: Span,
}

#[derive(Debug)]
pub enum Definition {
    Mod(Module),
    Pgm(Program),
    Srvpgm(Program),
}

#[derive(Debug)]
pub struct Module {
    /// The path of the source stream file, as given.
    pub source: Rc<str>,
    pub language: Language,
    /// Parameters for the language's compile command.
    pub options: Options,
    /// Directories to search for included files, as given, before the
    /// build-wide ones.
    pub include_dirs: Vec<Rc<str>>,
}

#[derive(Debug)]
pub struct Program {
    /// Mod targets, in the order given.
    pub modules: Vec<Rc<Target>>,
    /// Srvpgm targets the program binds to, in the order given.
    pub bind: Vec<Rc<Target>>,
    /// Parameters for CRTPGM or CRTSRVPGM.
    pub options: Options,
    /// The path of the binder source stream file giving a service program's
    /// exports, as given. Always `None` for a pgm.
    pub binder_source: Option<Rc<str>>,
}

impl Target {
    pub const fn kind(&self) -> TargetKind {
        match self.definition {
            Definition::Mod(_) => TargetKind::Mod,
            Definition::Pgm(_) => TargetKind::Pgm,
            Definition::Srvpgm(_) => TargetKind::Srvpgm,
        }
    }
}

/// Displays the kind and qualified name, e.g. `pgm PWLIB/PW_WRKCFG`.
impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.lib {
            Some(lib) => write!(f, "{} {lib}/{}", self.kind(), self.name),
            None => write!(f, "{} {}", self.kind(), self.name),
        }
    }
}

/// Everything the build files define.
#[derive(Debug)]
pub struct Build {
    targets: Vec<Rc<Target>>,
    /// Where each target was defined, to reject duplicates.
    defined: HashMap<TargetKey, Span>,
    /// The root build file's scope, then one for each `subdir`, in the order
    /// they were included.
    scopes: Vec<Scope>,
}

impl Default for Build {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            defined: HashMap::new(),
            scopes: vec![Scope {
                dir: PathBuf::new(),
                parent: None,
                defaults: Defaults::default(),
            }],
        }
    }
}

/// Identifies a [`Scope`] of a [`Build`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ScopeId(usize);

impl ScopeId {
    /// The root build file's scope.
    pub const ROOT: ScopeId = ScopeId(0);

    /// The position of the scope in [`Build::scopes`].
    pub const fn index(self) -> usize {
        self.0
    }
}

/// What a build file sets for the targets it defines.
#[derive(Debug)]
pub struct Scope {
    /// The build file's directory, relative to the root build file's
    /// directory, which is the empty path.
    pub dir: PathBuf,
    /// The scope of the build file that included this one with `subdir`,
    /// whose defaults this one's override.
    pub parent: Option<ScopeId>,
    pub defaults: Defaults,
}

/// What makes a target distinct: its kind, name and library.
type TargetKey = (TargetKind, Rc<str>, Option<Rc<str>>);

/// The defaults one build file sets, each with the span of the keyword that
/// set it.
#[derive(Debug, Default)]
pub struct Defaults {
    pub lib: Option<Spanned<Rc<str>>>,
    /// Directories to search for included files after a module's own.
    pub include_dirs: Option<Spanned<Vec<Rc<str>>>>,
    /// Options for each command, keyed by the command's name.
    pub options: BTreeMap<&'static str, Spanned<Options>>,
}

impl Build {
    /// The targets, in the order they were defined. A program's modules come
    /// before it.
    pub fn targets(&self) -> &[Rc<Target>] {
        &self.targets
    }

    pub fn scope(&self, id: ScopeId) -> &Scope {
        &self.scopes[id.0]
    }

    /// `id` and the scopes it is nested in, innermost first.
    pub fn scope_chain(&self, id: ScopeId) -> impl Iterator<Item = (ScopeId, &Scope)> {
        std::iter::successors(Some(id), |&id| self.scope(id).parent).map(|id| (id, self.scope(id)))
    }

    /// The scopes, in the order they were added, with the root first.
    pub fn scopes(&self) -> impl Iterator<Item = (ScopeId, &Scope)> {
        self.scopes.iter().enumerate().map(|(i, s)| (ScopeId(i), s))
    }

    /// Adds the scope of a build file in `dir`, included from `parent`.
    pub(crate) fn add_scope(&mut self, dir: PathBuf, parent: ScopeId) -> ScopeId {
        self.scopes.push(Scope {
            dir,
            parent: Some(parent),
            defaults: Defaults::default(),
        });
        ScopeId(self.scopes.len() - 1)
    }

    /// Adds a target, rejecting it if one of the same kind, name and library
    /// has already been defined.
    ///
    /// A target without a library can't be compared with one whose library
    /// is the default library, so lowering has to check those again.
    fn define(&mut self, target: Target) -> Result<Rc<Target>, RuntimeError> {
        let key = (target.kind(), target.name.clone(), target.lib.clone());
        if let Some(&first) = self.defined.get(&key) {
            return Err(RuntimeError::DuplicateTarget {
                kind: key.0,
                name: key.1,
                lib: key.2,
                span: target.span,
                first,
            });
        }
        self.defined.insert(key, target.span);
        let target = Rc::new(target);
        self.targets.push(target.clone());
        Ok(target)
    }
}

const SCALAR: Schema = Schema::Union(&[STR, NUM, QUOTED]);
const LIST_ELEMENT: Schema = Schema::Named(
    "list element",
    &Schema::Union(&[STR, NUM, QUOTED, Schema::Array(&SCALAR)]),
);
const OPTION_VALUE: Schema = Schema::Named(
    "option value",
    &Schema::Union(&[STR, NUM, QUOTED, Schema::Array(&LIST_ELEMENT)]),
);

/// CL parameters by name. A string is written as is, `quoted(s)` as a
/// character string, a number in decimal and an array as a list.
pub const OPTIONS: Schema = Schema::Map(&OPTION_VALUE);

/// The sources of a program: paths of source files and mod targets, which
/// may be grouped in arrays.
pub const SOURCES: Schema = Schema::Union(&[
    STR,
    Schema::Target(TargetKind::Mod),
    Schema::Array(&Schema::Union(&[STR, Schema::Target(TargetKind::Mod)])),
]);

const LIB: Field = Field::optional("lib", STR);
const INCLUDE_DIRS: Field = Field::optional("include_dirs", Schema::Array(&STR));
const BIND: Field = Field::optional("bind", Schema::Array(&Schema::Target(TargetKind::Srvpgm)));

/// Options for each language, in the order of [`Language::ALL`].
const LANGUAGE_OPTIONS: [Field; 6] = [
    Field::optional("rpgle", OPTIONS),
    Field::optional("sqlrpgle", OPTIONS),
    Field::optional("clle", OPTIONS),
    Field::optional("c", OPTIONS),
    Field::optional("cpp", OPTIONS),
    Field::optional("cblle", OPTIONS),
];

pub const MOD_KEYWORDS: &[Field] = &[LIB, INCLUDE_DIRS, Field::optional("options", OPTIONS)];

pub const PGM_KEYWORDS: &[Field] =
    &with_language_options::<4, 10>([LIB, INCLUDE_DIRS, BIND, Field::optional("options", OPTIONS)]);

pub const SRVPGM_KEYWORDS: &[Field] = &with_language_options::<5, 11>([
    LIB,
    INCLUDE_DIRS,
    BIND,
    Field::optional("options", OPTIONS),
    Field::optional("binder_source", STR),
]);

pub const DEFAULTS_KEYWORDS: &[Field] = &with_language_options::<4, 10>([
    LIB,
    INCLUDE_DIRS,
    Field::optional("pgm", OPTIONS),
    Field::optional("srvpgm", OPTIONS),
]);

/// `fields` followed by [`LANGUAGE_OPTIONS`]. `M` must be `N` plus the number
/// of languages, which is checked at compile time.
const fn with_language_options<const N: usize, const M: usize>(fields: [Field; N]) -> [Field; M] {
    assert!(M == N + LANGUAGE_OPTIONS.len());
    let mut all = [LIB; M];
    let mut i = 0;
    while i < M {
        all[i] = if i < N {
            fields[i]
        } else {
            LANGUAGE_OPTIONS[i - N]
        };
        i += 1;
    }
    all
}

/// `mod(name, source, lib =, include_dirs =, options =)`: a module compiled from a source
/// file, in the language its extension names.
pub fn define_mod(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let name = object_name(&args.positional[0])?;
    let lib = lib(&args)?;
    let source = &args.positional[1];
    let path = string(&source.node);
    let language = language(path, source.span)?;
    let options = keyword_options(&args, "options", language.command())?;
    let module = Module {
        source: path.clone(),
        language,
        options,
        include_dirs: include_dirs(&args)?,
    };
    let target = ctx.build.define(Target {
        name,
        lib,
        definition: Definition::Mod(module),
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `pgm(name, sources..., lib =, include_dirs =, bind =, options =, rpgle =, ...)`:
/// a program bound from modules, and to the service programs in `bind`.
///
/// A source path is shorthand for a module named after the file, in the
/// program's library, with the program's include directories and its options
/// for the source's language.
pub fn define_pgm(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_program(ctx, args, TargetKind::Pgm)
}

/// `srvpgm(name, sources..., lib =, include_dirs =, bind =, binder_source =, options =, rpgle =, ...)`:
/// a service program, with sources and binding as for `pgm`.
///
/// `binder_source` is the path of a binder source stream file listing the
/// exports; without it, everything is exported.
pub fn define_srvpgm(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_program(ctx, args, TargetKind::Srvpgm)
}

fn define_program(
    ctx: &mut Context<'_>,
    args: Args,
    kind: TargetKind,
) -> Result<Value, RuntimeError> {
    let name = object_name(&args.positional[0])?;
    let lib = lib(&args)?;
    let command = match kind {
        TargetKind::Pgm => &cl::CRTPGM,
        _ => &cl::CRTSRVPGM,
    };
    let options = keyword_options(&args, "options", command)?;
    let include_dirs = include_dirs(&args)?;
    let language_options = Language::ALL
        .into_iter()
        .map(|l| Ok((l, keyword_options(&args, l.name(), l.command())?)))
        .collect::<Result<BTreeMap<_, _>, RuntimeError>>()?;

    let sources = args.positional[1..].iter().flat_map(|arg| match &arg.node {
        Value::Array(items) => items.iter().map(|item| (item, arg.span)).collect(),
        value => vec![(value, arg.span)],
    });
    let mut modules: Vec<Rc<Target>> = Vec::new();
    for (source, span) in sources {
        let module = match source {
            Value::Target(module) => module.clone(),
            Value::Str(path) => {
                let language = language(path, span)?;
                let module = Module {
                    source: path.clone(),
                    language,
                    options: language_options[&language].clone(),
                    include_dirs: include_dirs.clone(),
                };
                ctx.build.define(Target {
                    name: module_name(path, span)?,
                    lib: lib.clone(),
                    definition: Definition::Mod(module),
                    scope: ctx.scope,
                    span,
                })?
            }
            other => unreachable!("the signature allows no {} sources", other.ty()),
        };
        if modules.iter().any(|m| Rc::ptr_eq(m, &module)) {
            return Err(invalid(span, format!("{module} is given more than once")));
        }
        modules.push(module);
    }
    if modules.is_empty() {
        return Err(invalid(
            args.span,
            format!("`{kind}` needs at least one source"),
        ));
    }

    let bind = args.keyword("bind").map_or(Ok(Vec::new()), srvpgms)?;
    let binder_source = args.keyword("binder_source").map(path).transpose()?;
    let program = Program {
        modules,
        bind,
        options,
        binder_source,
    };
    let definition = match kind {
        TargetKind::Pgm => Definition::Pgm(program),
        _ => Definition::Srvpgm(program),
    };
    let target = ctx.build.define(Target {
        name,
        lib,
        definition,
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `defaults(lib =, include_dirs =, pgm =, srvpgm =, rpgle =, ...)`: sets
/// defaults for the targets of this build file and the ones it includes: the
/// library of targets that don't give one, include directories searched
/// after a module's own, and options for each command, which a target's own
/// options override parameter by parameter.
///
/// An included build file's defaults are combined with its includer's the
/// same way: its library replaces the includer's, its include directories
/// are searched first, and its options override the includer's parameter by
/// parameter.
///
/// There is no default for `bind`: binding to a service program makes a
/// dependency, which should be visible where the target is defined.
///
/// Each default can only be set once in a file, so that where the call is
/// doesn't matter.
pub fn defaults(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let defaults = &mut ctx.build.scopes[ctx.scope.0].defaults;
    for (keyword, value) in &args.keywords {
        let first = match keyword.name.as_str() {
            "lib" => match &defaults.lib {
                Some(first) => Some(first.span),
                None => {
                    let lib = object_name(value)?;
                    defaults.lib = Some(Spanned::new(lib, keyword.span));
                    None
                }
            },
            "include_dirs" => match &defaults.include_dirs {
                Some(first) => Some(first.span),
                None => {
                    let dirs = paths(value)?;
                    defaults.include_dirs = Some(Spanned::new(dirs, keyword.span));
                    None
                }
            },
            name => {
                let command = match name {
                    "pgm" => &cl::CRTPGM,
                    "srvpgm" => &cl::CRTSRVPGM,
                    _ => Language::from_name(name)
                        .expect("the signature allows only language keywords")
                        .command(),
                };
                match defaults.options.get(command.name) {
                    Some(first) => Some(first.span),
                    None => {
                        let options = options(value, command)?;
                        defaults
                            .options
                            .insert(command.name, Spanned::new(options, keyword.span));
                        None
                    }
                }
            }
        };
        if let Some(first) = first {
            return Err(RuntimeError::DuplicateDefault {
                keyword: keyword.name.clone(),
                span: keyword.span,
                first,
            });
        }
    }
    Ok(Value::Nil)
}

fn invalid(span: Span, message: String) -> RuntimeError {
    RuntimeError::InvalidArgument { message, span }
}

fn string(value: &Value) -> &Rc<str> {
    match value {
        Value::Str(s) => s,
        other => unreachable!(
            "the signature should guarantee a string, found {}",
            other.ty()
        ),
    }
}

fn object_name(arg: &Spanned<Value>) -> Result<Rc<str>, RuntimeError> {
    let name = string(&arg.node);
    cl::object_name(name).map_err(|why| {
        invalid(
            arg.span,
            format!("`{name}` is not a valid object name: {why}"),
        )
    })
}

fn lib(args: &Args) -> Result<Option<Rc<str>>, RuntimeError> {
    args.keyword("lib").map(object_name).transpose()
}

fn include_dirs(args: &Args) -> Result<Vec<Rc<str>>, RuntimeError> {
    args.keyword("include_dirs").map_or(Ok(Vec::new()), paths)
}

/// An array of paths, which must not be empty.
fn paths(arg: &Spanned<Value>) -> Result<Vec<Rc<str>>, RuntimeError> {
    let Value::Array(items) = &arg.node else {
        unreachable!(
            "the signature should guarantee an array, found {}",
            arg.node.ty()
        );
    };
    items
        .iter()
        .map(|item| nonempty_path(item, arg.span))
        .collect()
}

/// A path, which must not be empty.
fn path(arg: &Spanned<Value>) -> Result<Rc<str>, RuntimeError> {
    nonempty_path(&arg.node, arg.span)
}

fn nonempty_path(value: &Value, span: Span) -> Result<Rc<str>, RuntimeError> {
    match string(value) {
        path if path.is_empty() => Err(invalid(span, "a path can't be empty".to_owned())),
        path => Ok(path.clone()),
    }
}

/// An array of srvpgm targets, none given twice.
fn srvpgms(arg: &Spanned<Value>) -> Result<Vec<Rc<Target>>, RuntimeError> {
    let Value::Array(items) = &arg.node else {
        unreachable!(
            "the signature should guarantee an array, found {}",
            arg.node.ty()
        );
    };
    let mut targets: Vec<Rc<Target>> = Vec::new();
    for item in items.iter() {
        let Value::Target(target) = item else {
            unreachable!(
                "the signature allows only srvpgm targets, found {}",
                item.ty()
            );
        };
        if targets.iter().any(|t| Rc::ptr_eq(t, target)) {
            return Err(invalid(
                arg.span,
                format!("{target} is bound more than once"),
            ));
        }
        targets.push(target.clone());
    }
    Ok(targets)
}

/// The name of the module made from a source given to a program: its file
/// name without the extension.
fn module_name(path: &str, span: Span) -> Result<Rc<str>, RuntimeError> {
    let stem = Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    cl::object_name(stem).map_err(|why| {
        invalid(
            span,
            format!(
                "`{path}` would compile to a module named `{stem}`, which is not a valid \
                 object name because {why}; define the module with `mod` to name it"
            ),
        )
    })
}

fn language(path: &str, span: Span) -> Result<Language, RuntimeError> {
    Language::from_path(path).ok_or_else(|| {
        let extensions: Vec<_> = Language::ALL.iter().map(|l| format!(".{l}")).collect();
        invalid(
            span,
            format!(
                "can't tell the language of `{path}` from its extension, which should be one of {}",
                extensions.join(", ")
            ),
        )
    })
}

/// The options given with the keyword `keyword`, if any, for `command`.
fn keyword_options(args: &Args, keyword: &str, command: &Command) -> Result<Options, RuntimeError> {
    match args.keyword(keyword) {
        Some(arg) => options(arg, command),
        None => Ok(Options::new()),
    }
}

/// Checks a dict of options for `command`.
fn options(arg: &Spanned<Value>, command: &Command) -> Result<Options, RuntimeError> {
    let Value::Dict(entries) = &arg.node else {
        unreachable!(
            "the signature should guarantee a dict, found {}",
            arg.node.ty()
        );
    };
    let invalid = |message| invalid(arg.span, message);
    let mut options = Options::new();
    for (key, value) in entries.iter() {
        let param = cl::param_name(key)
            .map_err(|why| invalid(format!("`{key}` is not a CL parameter name: {why}")))?;
        if let Some(reason) = command.reserved(&param) {
            return Err(invalid(format!(
                "the {} parameter `{param}` can't be set in options: {reason}",
                command.name
            )));
        }
        let value = cl_value(value)
            .and_then(|value| {
                command
                    .check(&param, &value)
                    .map(|()| value)
                    .map_err(Into::into)
            })
            .map_err(|why| invalid(format!("invalid value for `{param}`: {why}")))?;
        if options.insert(param.clone(), value).is_some() {
            return Err(invalid(format!(
                "`{param}` is given more than once (parameter names ignore case)"
            )));
        }
    }
    Ok(options)
}

fn cl_value(value: &Value) -> Result<ClValue, String> {
    match value {
        Value::Str(raw) => cl::check_raw(raw)
            .map(|()| ClValue::Raw(raw.clone()))
            .map_err(|why| format!("{raw:?} {why}")),
        Value::Num(n) if n.is_finite() => Ok(ClValue::Raw(n.to_string().into())),
        Value::Num(n) => Err(format!("{n} is not a finite number")),
        Value::Quoted(text) => Ok(ClValue::Quoted(text.clone())),
        Value::Array(items) if items.is_empty() => Err("a list can't be empty".to_owned()),
        Value::Array(items) => items
            .iter()
            .map(cl_value)
            .collect::<Result<_, _>>()
            .map(ClValue::List),
        other => unreachable!("the signature allows no {} option values", other.ty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Interpreter, parse};

    fn run(src: &str) -> Result<(Build, String), String> {
        let parsed = parse(src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let mut out = Vec::new();
        let mut interpreter = Interpreter::new(&mut out);
        interpreter
            .run(&parsed.ast)
            .map_err(|err| err.to_string())?;
        let build = std::mem::take(&mut interpreter.build);
        drop(interpreter);
        Ok((build, String::from_utf8(out).unwrap()))
    }

    fn build(src: &str) -> Build {
        run(src).unwrap().0
    }

    fn error(src: &str) -> String {
        run(src).unwrap_err()
    }

    fn module(target: &Target) -> &Module {
        match &target.definition {
            Definition::Mod(module) => module,
            _ => panic!("{target} is not a module"),
        }
    }

    fn program(target: &Target) -> &Program {
        match &target.definition {
            Definition::Pgm(program) | Definition::Srvpgm(program) => program,
            _ => panic!("{target} is not a program"),
        }
    }

    /// Options as `PARAM(value)` strings, as they will be written in commands.
    fn params(options: &Options) -> Vec<String> {
        options.iter().map(|(k, v)| format!("{k}({v})")).collect()
    }

    #[test]
    fn mod_target() {
        let build = build(
            r#"m = mod("pw_srv", "src/pw_srv.RPGLE", lib = "pwlib",
                       options = {"dbgview": "*source", "text": quoted("it's"),
                                  "option": ["*srcstmt", "*nodebugio"], "fixnbr": 1.5});
               println(m, m.type_name());"#,
        );
        let [target] = build.targets() else { panic!() };
        assert_eq!(target.to_string(), "mod PWLIB/PW_SRV");
        let module = module(target);
        assert_eq!(&*module.source, "src/pw_srv.RPGLE");
        assert_eq!(module.language, Language::Rpgle);
        assert_eq!(
            params(&module.options),
            [
                "DBGVIEW(*source)",
                "FIXNBR(1.5)",
                "OPTION(*srcstmt *nodebugio)",
                "TEXT('it''s')"
            ]
        );
        assert_eq!(run(r#"println(mod("a", "a.c"));"#).unwrap().1, "<mod A>\n");
    }

    #[test]
    fn program_sources() {
        let build = build(
            r#"shared = mod("shared", "shared.clle");
               pgm("main", "main.rpgle", ["util.sqlrpgle", shared], lib = "pwlib",
                   options = {"actgrp": "*caller"},
                   rpgle = {"dbgview": "*source"},
                   sqlrpgle = {"commit": "*none"});"#,
        );
        let names: Vec<_> = build.targets().iter().map(ToString::to_string).collect();
        assert_eq!(
            names,
            [
                "mod SHARED",
                "mod PWLIB/MAIN",
                "mod PWLIB/UTIL",
                "pgm PWLIB/MAIN"
            ]
        );
        let program = program(&build.targets()[3]);
        assert_eq!(params(&program.options), ["ACTGRP(*caller)"]);
        let modules: Vec<_> = program.modules.iter().map(|m| m.name.to_string()).collect();
        assert_eq!(modules, ["MAIN", "UTIL", "SHARED"]);
        // Implicit modules get the program's options for their language;
        // explicit ones keep their own.
        assert_eq!(
            params(&module(&program.modules[0]).options),
            ["DBGVIEW(*source)"]
        );
        assert_eq!(
            params(&module(&program.modules[1]).options),
            ["COMMIT(*none)"]
        );
        assert!(module(&program.modules[2]).options.is_empty());
        assert!(Rc::ptr_eq(&program.modules[2], &build.targets()[0]));
    }

    #[test]
    fn defaults_are_kept_separately() {
        let build = build(
            r#"pgm("main", "main.rpgle");
               defaults(lib = "pwlib", rpgle = {"tgtrls": "V7R4M0"}, pgm = {"actgrp": "*new"});"#,
        );
        let defaults = &build.scope(ScopeId::ROOT).defaults;
        assert_eq!(defaults.lib.as_ref().map(|l| &*l.node), Some("PWLIB"));
        let options: Vec<_> = defaults
            .options
            .iter()
            .map(|(c, o)| (*c, params(&o.node)))
            .collect();
        assert_eq!(
            options,
            [
                ("CRTPGM", vec!["ACTGRP(*new)".to_owned()]),
                ("CRTRPGMOD", vec!["TGTRLS(V7R4M0)".to_owned()])
            ]
        );
        assert!(module(&build.targets()[0]).options.is_empty());
        assert_eq!(build.targets()[0].lib, None);
    }

    #[test]
    fn errors() {
        assert_eq!(
            error(r#"mod("a", "a.txt");"#),
            "can't tell the language of `a.txt` from its extension, which should be one of \
             .rpgle, .sqlrpgle, .clle, .c, .cpp, .cblle"
        );
        assert_eq!(
            error(r#"mod("toolongname", "a.rpgle");"#),
            "`toolongname` is not a valid object name: it is longer than 10 characters"
        );
        assert_eq!(
            error(r#"pgm("p", "src/my-prog.rpgle");"#),
            "`src/my-prog.rpgle` would compile to a module named `my-prog`, which is not a valid \
             object name because it may only contain letters, digits, `$`, `#`, `@` and `_`; \
             define the module with `mod` to name it"
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle"); mod("A", "b.rpgle");"#),
            "mod `A` is already defined"
        );
        // The same source given to two programs makes two modules of one name.
        assert_eq!(
            error(r#"pgm("p1", "a.rpgle"); pgm("p2", "a.rpgle");"#),
            "mod `A` is already defined"
        );
        assert_eq!(
            error(r#"m = mod("a", "a.rpgle"); pgm("p", m, [m]);"#),
            "mod A is given more than once"
        );
        assert_eq!(error(r#"pgm("p", []);"#), "`pgm` needs at least one source");
        assert_eq!(
            error(r#"s = srvpgm("s", "s.rpgle"); pgm("p", "p.rpgle", bind = [s, s]);"#),
            "srvpgm S is bound more than once"
        );
        assert_eq!(
            error(r#"pgm("p", "p.rpgle", bind = [mod("m", "m.rpgle")]);"#),
            "`pgm` expects `bind[0]` to be srvpgm target, found mod target"
        );
        assert_eq!(
            error(r#"s = srvpgm("s", "s.rpgle"); defaults(bind = [s]);"#),
            "`defaults` has no keyword argument `bind`"
        );
        assert_eq!(
            error(r#"pgm("p", 1);"#),
            "`pgm` expects `sources[0]` to be string or mod target or array of \
             (string or mod target), found number"
        );
        assert_eq!(
            error(r#"pgm("p", "a.rpgle", rpgle = {"module": "x"});"#),
            "the CRTRPGMOD parameter `MODULE` can't be set in options: \
             the module's name and library come from the target"
        );
        assert_eq!(
            error(r#"srvpgm("s", "a.rpgle", options = {"BndSrvPgm": "x"});"#),
            "the CRTSRVPGM parameter `BNDSRVPGM` can't be set in options: \
             the service programs to bind to are given with `bind`"
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"option": ["*srcstmt", "*noeventf"]});"#),
            "invalid value for `OPTION`: *NOEVENTF is not allowed, because the build reads the \
             *EVENTF output to find included files"
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"text": "my module"});"#),
            r#"invalid value for `TEXT`: "my module" contains whitespace; use quoted(...) for text, or an array for a list"#
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"dbgview": "*all) TEXT(x"});"#),
            r#"invalid value for `DBGVIEW`: "*all) TEXT(x" contains whitespace; use quoted(...) for text, or an array for a list"#
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"dbgview": "*all)TEXT(x"});"#),
            r#"invalid value for `DBGVIEW`: "*all)TEXT(x" has an unmatched `)`"#
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"option": []});"#),
            "invalid value for `OPTION`: a list can't be empty"
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"tgtrls": "x", "TGTRLS": "y"});"#),
            "`TGTRLS` is given more than once (parameter names ignore case)"
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"dbg_view": "x"});"#),
            "`dbg_view` is not a CL parameter name: it may only contain letters and digits"
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"text": true});"#),
            r#"`mod` expects `options["text"]` to be option value, found bool"#
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"option": [[[1]]]});"#),
            r#"`mod` expects `options["option"][0][0]` to be string or number or quoted, found array"#
        );
        assert_eq!(
            error(r#"defaults(lib = "a"); defaults(rpgle = {}, lib = "b");"#),
            "the default `lib` is already set"
        );
        assert_eq!(
            error(r#"mod("a", "a.rpgle", options = {"incdir": [quoted("inc")]});"#),
            "the CRTRPGMOD parameter `INCDIR` can't be set in options: include directories are \
             given with `include_dirs`, so the build can resolve them against the build file's \
             directory"
        );
        assert_eq!(
            error(r#"pgm("p", "p.rpgle", binder_source = "p.bnd");"#),
            "`pgm` has no keyword argument `binder_source`"
        );
        assert_eq!(
            error(r#"srvpgm("s", "s.rpgle", binder_source = "");"#),
            "a path can't be empty"
        );
        assert_eq!(
            error(r#"srvpgm("s", "s.rpgle", options = {"export": "*all"});"#),
            "the CRTSRVPGM parameter `EXPORT` can't be set in options: exports come from \
             `binder_source` if it is given (EXPORT(*SRCFILE)), and are otherwise everything \
             (EXPORT(*ALL))"
        );
        assert_eq!(
            error(r#"defaults(srvpgm = {"srcstmf": quoted("x.bnd")});"#),
            "the CRTSRVPGM parameter `SRCSTMF` can't be set in options: binder source is \
             given with `binder_source`, as an IFS stream file"
        );
        assert_eq!(
            error(r#"defaults(include_dirs = [""]);"#),
            "a path can't be empty"
        );
        assert_eq!(
            error(r#"defaults(include_dirs = []); defaults(include_dirs = ["x"]);"#),
            "the default `include_dirs` is already set"
        );
        assert_eq!(
            error(r#"defaults(rpgle = {}); defaults(rpgle = {});"#),
            "the default `rpgle` is already set"
        );
    }

    #[test]
    fn duplicate_target_labels_first_definition() {
        let src = r#"mod("a", "a.rpgle"); mod("a", "a.rpgle");"#;
        let parsed = parse(src);
        let mut out = Vec::new();
        let err = Interpreter::new(&mut out).run(&parsed.ast).unwrap_err();
        let diagnostic = crate::Diagnostic::from(err);
        assert_eq!(
            diagnostic.labels[0].span,
            Span::new(Default::default(), 0, 19)
        );
    }

    #[test]
    fn language_keywords_match_languages() {
        for (field, language) in LANGUAGE_OPTIONS.iter().zip(Language::ALL) {
            assert_eq!(field.name, language.name());
        }
        assert_eq!(PGM_KEYWORDS.last(), LANGUAGE_OPTIONS.last());
        assert_eq!(SRVPGM_KEYWORDS.last(), LANGUAGE_OPTIONS.last());
        assert_eq!(DEFAULTS_KEYWORDS.last(), LANGUAGE_OPTIONS.last());
    }
}
