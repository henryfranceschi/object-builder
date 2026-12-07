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
use super::value::{Type, Value};
use crate::ast::Spanned;
use crate::cl::{self, ClValue, Command, Language, Options};
use crate::source::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetKind {
    Module,
    Program,
    ServiceProgram,
    BoundProgram,
    Command,
    DisplayFile,
    CustomTarget,
}

impl TargetKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            TargetKind::Module => "module",
            TargetKind::Program => "program",
            TargetKind::ServiceProgram => "service_program",
            TargetKind::BoundProgram => "bound_program",
            TargetKind::Command => "command",
            TargetKind::DisplayFile => "display_file",
            TargetKind::CustomTarget => "custom_target",
        }
    }

    /// The type of object targets of this kind create, as in `*PGM`, or
    /// `None` for custom targets, which give their own.
    pub const fn object_type(self) -> Option<&'static str> {
        Some(match self {
            TargetKind::Module => "*MODULE",
            TargetKind::Program | TargetKind::BoundProgram => "*PGM",
            TargetKind::ServiceProgram => "*SRVPGM",
            TargetKind::Command => "*CMD",
            TargetKind::DisplayFile => "*FILE",
            TargetKind::CustomTarget => return None,
        })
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
    Module(Module),
    Program(Program),
    ServiceProgram(Program),
    /// A program compiled from one source, with the language's command for
    /// programs.
    BoundProgram(Module),
    Command(CommandDef),
    DisplayFile(DisplayFile),
    CustomTarget(CustomTarget),
    /// An object of this kind that the build uses but doesn't create, such
    /// as a service program from another product. Only modules and service
    /// programs, which can be bound.
    External(TargetKind),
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
    /// The files the source uses, which compilers don't report, so the
    /// build compiles it after them and again when their record formats
    /// change.
    pub files: Vec<Rc<Target>>,
}

#[derive(Debug)]
pub struct Program {
    /// Module targets: those compiled from the sources, then those in `bind`,
    /// in the order given.
    pub modules: Vec<Rc<Target>>,
    /// Service program targets in `bind`, in the order given.
    pub service_programs: Vec<Rc<Target>>,
    /// The module whose program entry procedure starts the program, one of
    /// `modules`, or `None` for the first that has one. Always `None` for a
    /// service program.
    pub entry_module: Option<Rc<Target>>,
    /// Parameters for CRTPGM or CRTSRVPGM.
    pub options: Options,
    /// The path of the binder source stream file giving a service program's
    /// exports, as given. Always `None` for a program.
    pub binder_source: Option<Rc<str>>,
}

/// A command, created from command definition source by CRTCMD.
#[derive(Debug)]
pub struct CommandDef {
    /// The path of the source stream file, as given.
    pub source: Rc<str>,
    /// The program that runs the command.
    pub program: Rc<Target>,
    /// The program that checks the command's parameters before it runs.
    pub validity_checker: Option<Rc<Target>>,
    /// The program that fills in the prompt's initial values.
    pub prompt_override: Option<Rc<Target>>,
    /// Parameters for CRTCMD.
    pub options: Options,
}

/// A display file, created from DDS source by CRTDSPF.
#[derive(Debug)]
pub struct DisplayFile {
    /// The path of the source stream file, as given.
    pub source: Rc<str>,
    /// Parameters for CRTDSPF.
    pub options: Options,
}

/// Any CL command the build has no builtin for, such as RUNSQLSTM.
#[derive(Debug)]
pub struct CustomTarget {
    /// The command's name, uppercased.
    pub command: Rc<str>,
    /// Its parameters by name, uppercased, in order.
    pub params: Vec<(Rc<str>, Argument)>,
    /// The type of object the command creates, uppercased, as in `*FILE`,
    /// or `None` for an action, which creates none.
    pub creates: Option<Rc<str>>,
    /// Everything the command uses, in order, each once: targets and
    /// stream files, which are all the parameters can name.
    pub inputs: Vec<Argument>,
}

/// The value of a custom target's parameter, which may name what the
/// build makes or reads.
#[derive(Debug, Clone)]
pub enum Argument {
    /// A value written as given.
    Value(ClValue),
    /// An object the build creates or uses, written as its qualified name.
    /// Never an action: those create no object to name.
    Target(Rc<Target>),
    /// A stream file, written as its absolute path in apostrophes. The path
    /// is relative to the root build file's directory, or absolute.
    StreamFile(Rc<Path>),
    /// A non-empty list. Lists within lists are parenthesized.
    List(Vec<Argument>),
}

impl Argument {
    /// Whether both are the same target or stream file.
    fn same_input(&self, other: &Argument) -> bool {
        match (self, other) {
            (Argument::Target(a), Argument::Target(b)) => Rc::ptr_eq(a, b),
            (Argument::StreamFile(a), Argument::StreamFile(b)) => a == b,
            _ => false,
        }
    }
}

impl Target {
    /// The type of object the target creates, as in `*PGM`, or `None` for
    /// an action.
    pub fn object_type(&self) -> Option<&str> {
        match &self.definition {
            Definition::CustomTarget(custom) => custom.creates.as_deref(),
            _ => self.kind().object_type(),
        }
    }

    pub const fn kind(&self) -> TargetKind {
        match self.definition {
            Definition::Module(_) => TargetKind::Module,
            Definition::Program(_) => TargetKind::Program,
            Definition::ServiceProgram(_) => TargetKind::ServiceProgram,
            Definition::BoundProgram(_) => TargetKind::BoundProgram,
            Definition::Command(_) => TargetKind::Command,
            Definition::DisplayFile(_) => TargetKind::DisplayFile,
            Definition::CustomTarget(_) => TargetKind::CustomTarget,
            Definition::External(kind) => kind,
        }
    }

    /// Whether the build uses the object without creating it.
    pub const fn is_external(&self) -> bool {
        matches!(self.definition, Definition::External(_))
    }
}

/// Displays the kind and qualified name, e.g. `program PWLIB/PW_WRKCFG` or
/// `external service_program QSYS/QC2IO`.
impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_external() {
            f.write_str("external ")?;
        }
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
    /// Each target by what makes it distinct, to reject duplicates.
    defined: HashMap<TargetKey, Rc<Target>>,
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

/// What makes a target distinct: the type of object it creates, or `None`
/// for an action, its name and library.
type TargetKey = (Option<Rc<str>>, Rc<str>, Option<Rc<str>>);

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
    /// An external object can be defined again, by each build file that uses
    /// it, which gives the first definition back. It can't also be a target
    /// the build creates.
    ///
    /// A target without a library can't be compared with one whose library
    /// is the default library, so lowering has to check those again.
    fn define(&mut self, target: Target) -> Result<Rc<Target>, RuntimeError> {
        let key = (
            target.object_type().map(Rc::from),
            target.name.clone(),
            target.lib.clone(),
        );
        if let Some(first) = self.defined.get(&key) {
            if first.is_external() && target.is_external() {
                return Ok(first.clone());
            }
            return Err(RuntimeError::DuplicateTarget {
                kind: target.kind(),
                name: key.1,
                lib: key.2,
                span: target.span,
                first: first.span,
            });
        }
        let target = Rc::new(target);
        self.defined.insert(key, target.clone());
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

/// The sources of a program: paths of source files, which may be grouped in
/// arrays.
pub const SOURCES: Schema = Schema::Union(&[STR, Schema::Array(&STR)]);

const LIBRARY: Field = Field::optional("library", STR);
const INCLUDE_DIRS: Field = Field::optional("include_dirs", Schema::Array(&STR));
/// Custom targets must also create a file, which [`files`] checks.
const FILES: Field = Field::optional(
    "files",
    Schema::Array(&Schema::Named(
        "display_file or custom_target",
        &Schema::Union(&[
            Schema::Target(TargetKind::DisplayFile),
            Schema::Target(TargetKind::CustomTarget),
        ]),
    )),
);
const BIND: Field = Field::optional(
    "bind",
    Schema::Array(&Schema::Union(&[
        Schema::Target(TargetKind::Module),
        Schema::Target(TargetKind::ServiceProgram),
    ])),
);

/// Options for each language, in the order of [`Language::ALL`].
const LANGUAGE_OPTIONS: [Field; 6] = [
    Field::optional("rpgle", OPTIONS),
    Field::optional("sqlrpgle", OPTIONS),
    Field::optional("clle", OPTIONS),
    Field::optional("c", OPTIONS),
    Field::optional("cpp", OPTIONS),
    Field::optional("cblle", OPTIONS),
];

pub const MODULE_KEYWORDS: &[Field] = &[
    LIBRARY,
    INCLUDE_DIRS,
    FILES,
    Field::optional("options", OPTIONS),
];

pub const BOUND_PROGRAM_KEYWORDS: &[Field] = MODULE_KEYWORDS;

pub const PROGRAM_KEYWORDS: &[Field] = &with_language_options::<6, 12>([
    LIBRARY,
    INCLUDE_DIRS,
    FILES,
    BIND,
    Field::optional("options", OPTIONS),
    Field::optional(
        "entry_module",
        Schema::Union(&[STR, Schema::Target(TargetKind::Module)]),
    ),
]);

pub const SERVICE_PROGRAM_KEYWORDS: &[Field] = &with_language_options::<6, 12>([
    LIBRARY,
    INCLUDE_DIRS,
    FILES,
    BIND,
    Field::optional("options", OPTIONS),
    Field::optional("binder_source", STR),
]);

/// The library is required, rather than taken from the defaults, as an
/// external object isn't in the build's library, and `*LIBL` would depend on
/// the library list of the job that binds.
pub const EXTERNAL_KEYWORDS: &[Field] = &[Field::required("library", STR)];

/// A program a command names: one the build creates, either way.
const PROGRAM: Schema = Schema::Union(&[
    Schema::Target(TargetKind::Program),
    Schema::Target(TargetKind::BoundProgram),
]);

pub const COMMAND_KEYWORDS: &[Field] = &[
    LIBRARY,
    Field::required("program", PROGRAM),
    Field::optional("validity_checker", PROGRAM),
    Field::optional("prompt_override", PROGRAM),
    Field::optional("options", OPTIONS),
];

pub const DISPLAY_FILE_KEYWORDS: &[Field] = &[LIBRARY, Field::optional("options", OPTIONS)];

const ARGUMENT_SCALAR: Schema = Schema::Union(&[
    STR,
    NUM,
    QUOTED,
    Schema::Type(Type::Target),
    Schema::Type(Type::StreamFile),
]);
const ARGUMENT_ELEMENT: Schema = Schema::Named(
    "list element",
    &Schema::Union(&[ARGUMENT_SCALAR, Schema::Array(&ARGUMENT_SCALAR)]),
);

/// The parameters of a custom target's command: like [`OPTIONS`], but
/// values may also be targets and stream files.
pub const PARAMETERS: Schema = Schema::Map(&Schema::Named(
    "parameter value",
    &Schema::Union(&[ARGUMENT_SCALAR, Schema::Array(&ARGUMENT_ELEMENT)]),
));

pub const CUSTOM_TARGET_KEYWORDS: &[Field] = &[
    LIBRARY,
    Field::optional("parameters", PARAMETERS),
    Field::optional("creates", STR),
    Field::optional(
        "inputs",
        Schema::Array(&Schema::Union(&[
            Schema::Type(Type::Target),
            Schema::Type(Type::StreamFile),
        ])),
    ),
];

pub const DEFAULTS_KEYWORDS: &[Field] = &with_language_options::<6, 12>([
    LIBRARY,
    INCLUDE_DIRS,
    Field::optional("program", OPTIONS),
    Field::optional("service_program", OPTIONS),
    Field::optional("command", OPTIONS),
    Field::optional("display_file", OPTIONS),
]);

/// `fields` followed by [`LANGUAGE_OPTIONS`]. `M` must be `N` plus the number
/// of languages, which is checked at compile time.
const fn with_language_options<const N: usize, const M: usize>(fields: [Field; N]) -> [Field; M] {
    assert!(M == N + LANGUAGE_OPTIONS.len());
    let mut all = [LIBRARY; M];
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

/// `module(name, source, library =, include_dirs =, files =, options =)`: a module compiled
/// from a source file, in the language its extension names.
///
/// `files` lists the files the source uses, such as display files. The
/// compiler doesn't report them, so they must be given for the module to be
/// compiled after them, and again when their record formats change.
pub fn define_module(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_compiled(ctx, args, TargetKind::Module)
}

/// `bound_program(name, source, library =, include_dirs =, options =)`: a
/// program compiled from one source file in a single step, with CRTBNDRPG,
/// CRTSQLRPGI OBJTYPE(*PGM), CRTBNDCL and so on, rather than bound from
/// modules by CRTPGM.
///
/// Prefer `program`, even for one source: it can bind service programs and
/// set any ILE activation group with its options. This is for what CRTPGM
/// can't do, mainly a program created with DFTACTGRP(*YES), which runs in
/// the default activation group.
///
/// Unlike CRTPGM, these commands take the source's control options into
/// account, such as RPG's DFTACTGRP, ACTGRP and BNDDIR. They can't bind
/// service programs directly, only through binding directories, so there is
/// no `bind`.
///
/// `options` are for that command. The defaults for the source's language
/// apply, as these commands take the parameters of the module commands,
/// except for a few of C's and C++'s, which are left out. The `program`
/// defaults don't, as they are for CRTPGM.
pub fn define_bound_program(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_compiled(ctx, args, TargetKind::BoundProgram)
}

/// Defines a module or a bound program: an object compiled from one source.
fn define_compiled(
    ctx: &mut Context<'_>,
    args: Args,
    kind: TargetKind,
) -> Result<Value, RuntimeError> {
    let name = object_name(&args.positional[0])?;
    let lib = library(&args)?;
    let source = &args.positional[1];
    let path = string(&source.node);
    let language = language(path, source.span)?;
    let command = match kind {
        TargetKind::Module => language.command(),
        _ => language.bound_command(),
    };
    let options = keyword_options(&args, "options", command)?;
    let module = Module {
        source: path.clone(),
        language,
        options,
        include_dirs: include_dirs(&args)?,
        files: files(&args)?,
    };
    let definition = match kind {
        TargetKind::Module => Definition::Module(module),
        _ => Definition::BoundProgram(module),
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

/// `program(name, sources..., library =, include_dirs =, files =, bind =, options =, rpgle =, ...)`:
/// a program bound from the modules compiled from its sources and the modules
/// and service programs in `bind`.
///
/// Each source becomes a module named after the file, in the program's
/// library, with the program's include directories and files, and its
/// options for the source's language. Modules in `bind` are bound by copy after those, and
/// service programs by reference.
///
/// The order given is kept, as the binder depends on it: the entry procedure
/// comes from the first module that has one (`ENTMOD(*FIRST)`), and imports
/// are resolved in the order of the modules, then the service programs.
///
/// `entry_module` picks the module whose entry procedure starts the program
/// instead: one of the sources, by its path as given, or a module in `bind`.
pub fn define_program(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_bound(ctx, args, TargetKind::Program)
}

/// `service_program(name, sources..., library =, include_dirs =, files =, bind =, binder_source =, options =, rpgle =, ...)`:
/// a service program, with sources and binding as for `program`.
///
/// `binder_source` is the path of a binder source stream file listing the
/// exports; without it, everything is exported.
pub fn define_service_program(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_bound(ctx, args, TargetKind::ServiceProgram)
}

fn define_bound(
    ctx: &mut Context<'_>,
    args: Args,
    kind: TargetKind,
) -> Result<Value, RuntimeError> {
    let name = object_name(&args.positional[0])?;
    let lib = library(&args)?;
    let command = match kind {
        TargetKind::Program => &cl::CRTPGM,
        _ => &cl::CRTSRVPGM,
    };
    let options = keyword_options(&args, "options", command)?;
    let include_dirs = include_dirs(&args)?;
    let files = files(&args)?;
    let language_options = Language::ALL
        .into_iter()
        .map(|l| Ok((l, keyword_options(&args, l.name(), l.command())?)))
        .collect::<Result<BTreeMap<_, _>, RuntimeError>>()?;

    let sources = args.positional[1..].iter().flat_map(|arg| match &arg.node {
        Value::Array(items) => items.iter().map(|item| (item, arg.span)).collect(),
        value => vec![(value, arg.span)],
    });
    let mut modules: Vec<Rc<Target>> = Vec::new();
    // The path each source was given as, by its module's position.
    let mut paths = Vec::new();
    for (source, span) in sources {
        let path = string(source);
        paths.push(path);
        let language = language(path, span)?;
        let module = Module {
            source: path.clone(),
            language,
            options: language_options[&language].clone(),
            include_dirs: include_dirs.clone(),
            files: files.clone(),
        };
        modules.push(ctx.build.define(Target {
            name: module_name(path, span)?,
            lib: lib.clone(),
            definition: Definition::Module(module),
            scope: ctx.scope,
            span,
        })?);
    }
    let mut service_programs = Vec::new();
    if let Some(bind) = args.keyword("bind") {
        bound(bind, &mut modules, &mut service_programs)?;
    }
    if modules.is_empty() {
        return Err(invalid(
            args.span,
            format!("`{kind}` needs at least one source or module to bind"),
        ));
    }

    let entry_module = args
        .keyword("entry_module")
        .map(|arg| entry_module(arg, &paths, &modules))
        .transpose()?;
    let binder_source = args.keyword("binder_source").map(path).transpose()?;
    let program = Program {
        modules,
        service_programs,
        entry_module,
        options,
        binder_source,
    };
    let definition = match kind {
        TargetKind::Program => Definition::Program(program),
        _ => Definition::ServiceProgram(program),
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

/// `external_module(name, library =)`: a module the build doesn't create, to
/// bind by copy with `bind`. Programs bound to it are bound again when it
/// changes.
pub fn define_external_module(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_external(ctx, args, TargetKind::Module)
}

/// `external_service_program(name, library =)`: a service program the build
/// doesn't create, such as one from another product, to bind by reference
/// with `bind`.
///
/// The build checks its signatures when it changes, and binds the programs
/// bound to it again only if they changed: a program records the signature
/// it was bound with, and can't be activated once the service program no
/// longer has it.
pub fn define_external_service_program(
    ctx: &mut Context<'_>,
    args: Args,
) -> Result<Value, RuntimeError> {
    define_external(ctx, args, TargetKind::ServiceProgram)
}

fn define_external(
    ctx: &mut Context<'_>,
    args: Args,
    kind: TargetKind,
) -> Result<Value, RuntimeError> {
    let target = ctx.build.define(Target {
        name: object_name(&args.positional[0])?,
        lib: library(&args)?,
        definition: Definition::External(kind),
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `command(name, source, program =, validity_checker =, prompt_override =, library =, options =)`:
/// a command created from a command definition source file by CRTCMD.
///
/// `program` runs the command, `validity_checker` checks its parameters
/// first, and `prompt_override` fills in the prompt. They must be programs
/// the build creates, and are built before the command. The command names
/// them without a library (`*LIBL`), so they are found through the library
/// list of the job that runs it, which lets the objects move to another
/// library; for the same reason, the command isn't created again when they
/// change.
pub fn define_command(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let name = object_name(&args.positional[0])?;
    let lib = library(&args)?;
    let source = path(&args.positional[1])?;
    let program = |keyword| {
        args.keyword(keyword).map(|arg| match &arg.node {
            Value::Target(target) => target.clone(),
            other => unreachable!("the signature allows only programs, found {}", other.ty()),
        })
    };
    let command = CommandDef {
        source,
        program: program("program").expect("the signature requires `program`"),
        validity_checker: program("validity_checker"),
        prompt_override: program("prompt_override"),
        options: keyword_options(&args, "options", &cl::CRTCMD)?,
    };
    let target = ctx.build.define(Target {
        name,
        lib,
        definition: Definition::Command(command),
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `display_file(name, source, library =, options =)`: a display file
/// created from a DDS source file by CRTDSPF.
///
/// Modules and programs that use it name it in `files`. They are compiled
/// again only when its record formats change, as that is what a program
/// checks when it opens the file (`LVLCHK(*YES)`): changing a constant or a
/// field's position on the screen doesn't need it.
///
/// CRTDSPF can't read a stream file, so the build copies the source to a
/// member in QTEMP first. References to fields of other files (`REF`,
/// `REFFLD`) are resolved through the library list, and changes to those
/// files don't create the display file again.
pub fn define_display_file(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let target = ctx.build.define(Target {
        name: object_name(&args.positional[0])?,
        lib: library(&args)?,
        definition: Definition::DisplayFile(DisplayFile {
            source: path(&args.positional[1])?,
            options: keyword_options(&args, "options", &cl::CRTDSPF)?,
        }),
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `custom_target(name, command, inputs =, parameters =, library =, creates =)`:
/// runs any CL command, for what the build has no builtin for, such as SQL
/// scripts with RUNSQLSTM.
///
/// `inputs` lists everything the command uses: targets, and stream files
/// made with `stream_file(path)`. The command runs again when they change;
/// as for compiles, a file counts as changed when its record formats do,
/// and a service program when its signatures do.
///
/// `parameters` are written like `options`, except that they can name the
/// inputs: a target is written as its qualified name, and a stream file as
/// its absolute path. Naming anything not in `inputs` is an error, so that
/// what the target depends on is always visible in one place.
///
/// With `creates`, the command creates the object `name` of that type, in
/// `library`, which other targets can use; it should create it again
/// without failing when it runs again. Without it, the target is an action,
/// which creates nothing and runs whenever what it uses changes.
///
/// The command runs with the target's library as the current library,
/// where most commands put what they create when it isn't qualified.
pub fn define_custom_target(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let name = object_name(&args.positional[0])?;
    let lib = library(&args)?;
    let command_arg = &args.positional[1];
    let command = cl::object_name(string(&command_arg.node)).map_err(|why| {
        invalid(
            command_arg.span,
            format!(
                "`{}` is not a valid command name: {why}",
                string(&command_arg.node)
            ),
        )
    })?;

    let creates = args
        .keyword("creates")
        .map(|arg| {
            let ty = string(&arg.node).to_ascii_uppercase();
            let valid = ty.strip_prefix('*').is_some_and(|rest| {
                (1..=9).contains(&rest.len())
                    && rest.starts_with(|c: char| c.is_ascii_uppercase())
                    && rest.chars().all(|c| c.is_ascii_alphanumeric())
            });
            if valid {
                Ok(Rc::from(ty))
            } else {
                Err(invalid(
                    arg.span,
                    format!(
                        "`{}` is not an object type: it should look like `*FILE`",
                        string(&arg.node)
                    ),
                ))
            }
        })
        .transpose()?;

    // Everything the command uses is listed here, so the call shows what
    // the target depends on; parameters can only name what is.
    let mut inputs: Vec<Argument> = Vec::new();
    if let Some(arg) = args.keyword("inputs") {
        let Value::Array(items) = &arg.node else {
            unreachable!(
                "the signature should guarantee an array, found {}",
                arg.node.ty()
            );
        };
        for item in items.iter() {
            let input = match item {
                Value::Target(target) => Argument::Target(target.clone()),
                Value::StreamFile(path) => Argument::StreamFile(path.clone()),
                other => unreachable!("the signature allows no {} inputs", other.ty()),
            };
            if inputs.iter().any(|i| i.same_input(&input)) {
                return Err(invalid(
                    arg.span,
                    format!("{} is given more than once", item.repr()),
                ));
            }
            inputs.push(input);
        }
    }

    let mut params: Vec<(Rc<str>, Argument)> = Vec::new();
    if let Some(arg) = args.keyword("parameters") {
        let Value::Dict(entries) = &arg.node else {
            unreachable!(
                "the signature should guarantee a dict, found {}",
                arg.node.ty()
            );
        };
        let invalid = |message| invalid(arg.span, message);
        for (key, value) in entries.iter() {
            let param = cl::param_name(key)
                .map_err(|why| invalid(format!("`{key}` is not a CL parameter name: {why}")))?;
            let value = argument(value, &inputs)
                .map_err(|why| invalid(format!("invalid value for `{param}`: {why}")))?;
            if params.iter().any(|(p, _)| *p == param) {
                return Err(invalid(format!(
                    "`{param}` is given more than once (parameter names ignore case)"
                )));
            }
            params.push((param, value));
        }
    }

    let target = ctx.build.define(Target {
        name,
        lib,
        definition: Definition::CustomTarget(CustomTarget {
            command,
            params,
            creates,
            inputs,
        }),
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `stream_file(path)`: a stream file, for a custom target's parameters or
/// inputs, with `path` resolved against the directory of the build file
/// that calls it, wherever the value is used.
pub fn stream_file(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let given = path(&args.positional[0])?;
    // Without `.` components, so the same file is always written the same
    // way; `..` is kept, as for sources.
    let path: PathBuf = ctx
        .build
        .scope(ctx.scope)
        .dir
        .join(&*given)
        .components()
        .filter(|c| *c != std::path::Component::CurDir)
        .collect();
    Ok(Value::StreamFile(Rc::from(path.as_path())))
}

/// `defaults(library =, include_dirs =, program =, service_program =, command =, display_file =, rpgle =, ...)`: sets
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
/// There is no default for `bind`: binding to a module or service program
/// makes a dependency, which should be visible where the target is defined.
///
/// Each default can only be set once in a file, so that where the call is
/// doesn't matter.
pub fn defaults(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let defaults = &mut ctx.build.scopes[ctx.scope.0].defaults;
    for (keyword, value) in &args.keywords {
        let first = match keyword.name.as_str() {
            "library" => match &defaults.lib {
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
                    "program" => &cl::CRTPGM,
                    "service_program" => &cl::CRTSRVPGM,
                    "command" => &cl::CRTCMD,
                    "display_file" => &cl::CRTDSPF,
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

fn library(args: &Args) -> Result<Option<Rc<str>>, RuntimeError> {
    args.keyword("library").map(object_name).transpose()
}

/// The targets given with `files`, each once.
fn files(args: &Args) -> Result<Vec<Rc<Target>>, RuntimeError> {
    let Some(arg) = args.keyword("files") else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = &arg.node else {
        unreachable!(
            "the signature should guarantee an array, found {}",
            arg.node.ty()
        );
    };
    let mut files: Vec<Rc<Target>> = Vec::new();
    for item in items.iter() {
        let Value::Target(file) = item else {
            unreachable!("the signature allows only targets, found {}", item.ty());
        };
        if file.object_type() != Some("*FILE") {
            return Err(invalid(
                arg.span,
                format!("{file} doesn't create a file: give it `creates = \"*FILE\"`"),
            ));
        }
        if files.iter().any(|f| Rc::ptr_eq(f, file)) {
            return Err(invalid(arg.span, format!("{file} is given more than once")));
        }
        files.push(file.clone());
    }
    Ok(files)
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

/// Adds the targets in `bind` to `modules` or `service_programs`, by kind,
/// rejecting any given twice.
fn bound(
    bind: &Spanned<Value>,
    modules: &mut Vec<Rc<Target>>,
    service_programs: &mut Vec<Rc<Target>>,
) -> Result<(), RuntimeError> {
    let Value::Array(items) = &bind.node else {
        unreachable!(
            "the signature should guarantee an array, found {}",
            bind.node.ty()
        );
    };
    for item in items.iter() {
        let Value::Target(target) = item else {
            unreachable!("the signature allows only targets, found {}", item.ty());
        };
        let targets = match target.kind() {
            TargetKind::Module => &mut *modules,
            _ => &mut *service_programs,
        };
        if targets.iter().any(|t| Rc::ptr_eq(t, target)) {
            return Err(invalid(
                bind.span,
                format!("{target} is bound more than once"),
            ));
        }
        targets.push(target.clone());
    }
    Ok(())
}

/// The module `entry_module` names: the one compiled from a source, given as
/// one of `paths` (see [`same_path`]), or a module target, which must be one
/// of `modules`.
fn entry_module(
    arg: &Spanned<Value>,
    paths: &[&Rc<str>],
    modules: &[Rc<Target>],
) -> Result<Rc<Target>, RuntimeError> {
    match &arg.node {
        Value::Str(path) => match paths.iter().position(|p| same_path(p, path)) {
            Some(i) => Ok(modules[i].clone()),
            None => Err(invalid(
                arg.span,
                format!("`{path}` is not one of the program's sources"),
            )),
        },
        Value::Target(module) if modules.iter().any(|m| Rc::ptr_eq(m, module)) => {
            Ok(module.clone())
        }
        Value::Target(module) => Err(invalid(
            arg.span,
            format!("{module} is not bound to the program: add it to `bind`"),
        )),
        other => unreachable!(
            "the signature allows a string or module target, found {}",
            other.ty()
        ),
    }
}

/// Whether two paths given in the same build file name the same file, the
/// way lowering resolves them: `.` components are ignored, and `..` is kept,
/// since removing it could change which directory a symbolic link leads to.
fn same_path(a: &str, b: &str) -> bool {
    let components = |path| {
        Path::new(path)
            .components()
            .filter(|c| *c != std::path::Component::CurDir)
    };
    components(a).eq(components(b))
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
                 object name because {why}; define the module with `module` to name it"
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

/// A custom target's parameter value. The targets and stream files it
/// names must be among `inputs`.
fn argument(value: &Value, inputs: &[Argument]) -> Result<Argument, String> {
    let argument = match value {
        Value::Target(target) => Argument::Target(target.clone()),
        Value::StreamFile(path) => Argument::StreamFile(path.clone()),
        Value::Array(items) if items.is_empty() => return Err("a list can't be empty".to_owned()),
        Value::Array(items) => {
            return items
                .iter()
                .map(|item| argument(item, inputs))
                .collect::<Result<_, _>>()
                .map(Argument::List);
        }
        other => return cl_value(other).map(Argument::Value),
    };
    if !inputs.iter().any(|input| input.same_input(&argument)) {
        return Err(format!(
            "{} isn't in `inputs`: list everything the command uses there",
            value.repr()
        ));
    }
    if let Value::Target(target) = value
        && target.object_type().is_none()
    {
        return Err(format!(
            "{target} is an action, which creates no object to name"
        ));
    }
    Ok(argument)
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
            Definition::Module(module) => module,
            _ => panic!("{target} is not a module"),
        }
    }

    fn program(target: &Target) -> &Program {
        match &target.definition {
            Definition::Program(program) | Definition::ServiceProgram(program) => program,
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
            r#"m = module("pw_srv", "src/pw_srv.RPGLE", library = "pwlib",
                       options = {"dbgview": "*source", "text": quoted("it's"),
                                  "option": ["*srcstmt", "*nodebugio"], "fixnbr": 1.5});
               println(m, m.type_name());"#,
        );
        let [target] = build.targets() else { panic!() };
        assert_eq!(target.to_string(), "module PWLIB/PW_SRV");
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
        assert_eq!(
            run(r#"println(module("a", "a.c"));"#).unwrap().1,
            "<module A>\n"
        );
    }

    #[test]
    fn program_sources() {
        let build = build(
            r#"shared = module("shared", "shared.clle");
               program("main", "main.rpgle", ["util.sqlrpgle"], bind = [shared], library = "pwlib",
                   options = {"actgrp": "*caller"},
                   rpgle = {"dbgview": "*source"},
                   sqlrpgle = {"commit": "*none"});"#,
        );
        let names: Vec<_> = build.targets().iter().map(ToString::to_string).collect();
        assert_eq!(
            names,
            [
                "module SHARED",
                "module PWLIB/MAIN",
                "module PWLIB/UTIL",
                "program PWLIB/MAIN"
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
    fn bind_sorts_targets_by_kind() {
        let build = build(
            r#"a = module("a", "a.rpgle");
               s = service_program("s", "s.rpgle");
               b = module("b", "b.rpgle");
               program("p", bind = [a, s, b]);"#,
        );
        let program = program(build.targets().last().unwrap());
        let names = |targets: &[Rc<Target>]| -> Vec<String> {
            targets.iter().map(|t| t.name.to_string()).collect()
        };
        assert_eq!(names(&program.modules), ["A", "B"]);
        assert_eq!(names(&program.service_programs), ["S"]);
    }

    #[test]
    fn defaults_are_kept_separately() {
        let build = build(
            r#"program("main", "main.rpgle");
               defaults(library = "pwlib", rpgle = {"tgtrls": "V7R4M0"}, program = {"actgrp": "*new"});"#,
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
            error(r#"module("a", "a.txt");"#),
            "can't tell the language of `a.txt` from its extension, which should be one of \
             .rpgle, .sqlrpgle, .clle, .c, .cpp, .cblle"
        );
        assert_eq!(
            error(r#"module("toolongname", "a.rpgle");"#),
            "`toolongname` is not a valid object name: it is longer than 10 characters"
        );
        assert_eq!(
            error(r#"program("p", "src/my-prog.rpgle");"#),
            "`src/my-prog.rpgle` would compile to a module named `my-prog`, which is not a valid \
             object name because it may only contain letters, digits, `$`, `#`, `@` and `_`; \
             define the module with `module` to name it"
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle"); module("A", "b.rpgle");"#),
            "module `A` is already defined"
        );
        // The same source given to two programs makes two modules of one name.
        assert_eq!(
            error(r#"program("p1", "a.rpgle"); program("p2", "a.rpgle");"#),
            "module `A` is already defined"
        );
        assert_eq!(
            error(r#"m = module("a", "a.rpgle"); program("p", "p.rpgle", bind = [m, m]);"#),
            "module A is bound more than once"
        );
        assert_eq!(
            error(r#"program("p", []);"#),
            "`program` needs at least one source or module to bind"
        );
        assert_eq!(
            error(
                r#"s = service_program("s", "s.rpgle"); program("p", "p.rpgle", bind = [s, s]);"#
            ),
            "service_program S is bound more than once"
        );
        assert_eq!(
            error(r#"program("p", module("m", "m.rpgle"));"#),
            "`program` expects `sources[0]` to be string or array of string, found module target"
        );
        assert_eq!(
            error(r#"s = service_program("s", "s.rpgle"); defaults(bind = [s]);"#),
            "`defaults` has no keyword argument `bind`"
        );
        assert_eq!(
            error(r#"program("p", "a/../b.rpgle", entry_module = "b.rpgle");"#),
            "`b.rpgle` is not one of the program's sources"
        );
        assert_eq!(
            error(r#"m = module("m", "m.rpgle"); program("p", "a.rpgle", entry_module = m);"#),
            "module M is not bound to the program: add it to `bind`"
        );
        assert_eq!(
            error(r#"service_program("s", "s.rpgle", entry_module = "s.rpgle");"#),
            "`service_program` has no keyword argument `entry_module`"
        );
        assert_eq!(
            error(r#"defaults(program = {"entmod": "*first"});"#),
            "the CRTPGM parameter `ENTMOD` can't be set in options: \
             the entry module is given with `entry_module`"
        );
        assert_eq!(
            error(r#"bound_program("c", "c.c", options = {"ppgenopt": "*none"});"#),
            "the CRTBNDC parameter `PPGENOPT` can't be set in options: \
             it is only on the command that compiles a module"
        );
        assert_eq!(
            error(r#"bound_program("r", "r.rpgle", options = {"pgm": "x"});"#),
            "the CRTBNDRPG parameter `PGM` can't be set in options: \
             the program's name and library come from the target"
        );
        assert_eq!(
            error(r#"program("p", "a.rpgle"); bound_program("p", "b.rpgle");"#),
            "bound_program `P` is already defined"
        );
        assert_eq!(
            error(r#"b = bound_program("b", "b.rpgle"); program("p", "p.rpgle", bind = [b]);"#),
            "`program` expects `bind[0]` to be module target or service_program target, \
             found bound_program target"
        );
        assert_eq!(
            error(r#"program("p", 1);"#),
            "`program` expects `sources[0]` to be string or array of string, found number"
        );
        assert_eq!(
            error(r#"program("p", "a.rpgle", rpgle = {"module": "x"});"#),
            "the CRTRPGMOD parameter `MODULE` can't be set in options: \
             the module's name and library come from the target"
        );
        assert_eq!(
            error(r#"service_program("s", "a.rpgle", options = {"BndSrvPgm": "x"});"#),
            "the CRTSRVPGM parameter `BNDSRVPGM` can't be set in options: \
             the service programs to bind to are given with `bind`"
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"option": ["*srcstmt", "*noeventf"]});"#),
            "invalid value for `OPTION`: *NOEVENTF is not allowed, because the build reads the \
             *EVENTF output to find included files"
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"text": "my module"});"#),
            r#"invalid value for `TEXT`: "my module" contains whitespace; use quoted(...) for text, or an array for a list"#
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"dbgview": "*all) TEXT(x"});"#),
            r#"invalid value for `DBGVIEW`: "*all) TEXT(x" contains whitespace; use quoted(...) for text, or an array for a list"#
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"dbgview": "*all)TEXT(x"});"#),
            r#"invalid value for `DBGVIEW`: "*all)TEXT(x" has an unmatched `)`"#
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"option": []});"#),
            "invalid value for `OPTION`: a list can't be empty"
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"tgtrls": "x", "TGTRLS": "y"});"#),
            "`TGTRLS` is given more than once (parameter names ignore case)"
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"dbg_view": "x"});"#),
            "`dbg_view` is not a CL parameter name: it may only contain letters and digits"
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"text": true});"#),
            r#"`module` expects `options["text"]` to be option value, found bool"#
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"option": [[[1]]]});"#),
            r#"`module` expects `options["option"][0][0]` to be string or number or quoted, found array"#
        );
        assert_eq!(
            error(r#"defaults(library = "a"); defaults(rpgle = {}, library = "b");"#),
            "the default `library` is already set"
        );
        assert_eq!(
            error(r#"module("a", "a.rpgle", options = {"incdir": [quoted("inc")]});"#),
            "the CRTRPGMOD parameter `INCDIR` can't be set in options: include directories are \
             given with `include_dirs`, so the build can resolve them against the build file's \
             directory"
        );
        assert_eq!(
            error(r#"program("p", "p.rpgle", binder_source = "p.bnd");"#),
            "`program` has no keyword argument `binder_source`"
        );
        assert_eq!(
            error(r#"service_program("s", "s.rpgle", binder_source = "");"#),
            "a path can't be empty"
        );
        assert_eq!(
            error(r#"service_program("s", "s.rpgle", options = {"export": "*all"});"#),
            "the CRTSRVPGM parameter `EXPORT` can't be set in options: exports come from \
             `binder_source` if it is given (EXPORT(*SRCFILE)), and are otherwise everything \
             (EXPORT(*ALL))"
        );
        assert_eq!(
            error(r#"defaults(service_program = {"srcstmf": quoted("x.bnd")});"#),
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
        let src = r#"module("a", "a.rpgle"); module("a", "a.rpgle");"#;
        let parsed = parse(src);
        let mut out = Vec::new();
        let err = Interpreter::new(&mut out).run(&parsed.ast).unwrap_err();
        let diagnostic = crate::Diagnostic::from(err);
        assert_eq!(
            diagnostic.labels[0].span,
            Span::new(Default::default(), 0, 22)
        );
    }

    #[test]
    fn language_keywords_match_languages() {
        for (field, language) in LANGUAGE_OPTIONS.iter().zip(Language::ALL) {
            assert_eq!(field.name, language.name());
        }
        assert_eq!(PROGRAM_KEYWORDS.last(), LANGUAGE_OPTIONS.last());
        assert_eq!(SERVICE_PROGRAM_KEYWORDS.last(), LANGUAGE_OPTIONS.last());
        assert_eq!(DEFAULTS_KEYWORDS.last(), LANGUAGE_OPTIONS.last());
    }

    #[test]
    fn external_objects() {
        let (build, out) = run(r#"m = external_module("util", library = "vendor");
               s = external_service_program("qc2io", library = "qsys");
               program("p", "p.rpgle", bind = [s, m], entry_module = m);
               println(m, s);"#)
        .unwrap();
        assert_eq!(
            out,
            "<external module VENDOR/UTIL> <external service_program QSYS/QC2IO>\n"
        );
        let program = program(build.targets().last().unwrap());
        assert!(program.modules[1].is_external());
        assert_eq!(program.modules[1].kind(), TargetKind::Module);
        assert!(program.service_programs[0].is_external());
    }

    /// Each build file that uses an external object can define it; they all
    /// get the same one, so binding it twice is still caught.
    #[test]
    fn external_objects_can_be_defined_again() {
        let (_, out) = run(r#"a = external_service_program("s", library = "l");
               b = external_service_program("S", library = "L");
               println(a == b);"#)
        .unwrap();
        assert_eq!(out, "true\n");
        assert_eq!(
            error(
                r#"a = external_service_program("s", library = "l");
                   b = external_service_program("s", library = "l");
                   program("p", "p.rpgle", bind = [a, b]);"#
            ),
            "external service_program L/S is bound more than once"
        );
    }

    #[test]
    fn external_objects_are_not_targets() {
        assert_eq!(
            error(
                r#"service_program("s", "s.rpgle", library = "l");
                   external_service_program("s", library = "l");"#
            ),
            "service_program `L/S` is already defined"
        );
        assert_eq!(
            error(
                r#"external_module("m", library = "l");
                   module("m", "m.rpgle", library = "l");"#
            ),
            "module `L/M` is already defined"
        );
        // Different types of object can share a name.
        build(
            r#"external_module("x", library = "l");
               external_service_program("x", library = "l");"#,
        );
    }

    #[test]
    fn external_objects_need_a_library() {
        assert_eq!(
            error(r#"external_service_program("s");"#),
            "`external_service_program` requires the keyword argument `library`"
        );
        assert!(
            error(r#"external_module("m", library = "*libl");"#)
                .starts_with("`*libl` is not a valid object name")
        );
    }

    #[test]
    fn external_objects_are_checked_by_kind() {
        assert_eq!(
            error(
                r#"s = external_service_program("s", library = "l");
                   program("p", "p.rpgle", entry_module = s);"#
            ),
            "`program` expects `entry_module` to be module target, found external \
             service_program"
        );
    }

    #[test]
    fn command_target() {
        let (build, out) = run(r#"p = program("p", "p.rpgle");
               v = bound_program("v", "v.clle");
               c = command("c", "src/c.cmd", program = p, validity_checker = v,
                   options = {"allow": ["*batch", "*interact"]});
               println(c);"#)
        .unwrap();
        assert_eq!(out, "<command C>\n");
        let Definition::Command(command) = &build.targets().last().unwrap().definition else {
            panic!("not a command");
        };
        assert_eq!(&*command.source, "src/c.cmd");
        assert_eq!(command.program.to_string(), "program P");
        assert_eq!(
            command.validity_checker.as_ref().map(ToString::to_string),
            Some("bound_program V".to_owned())
        );
        assert!(command.prompt_override.is_none());
        assert_eq!(params(&command.options), ["ALLOW(*batch *interact)"]);
        // A command can share a program's name, as it's another object type.
        self::build(r#"p = program("x", "x.rpgle"); command("x", "x.cmd", program = p);"#);
    }

    #[test]
    fn command_errors() {
        assert_eq!(
            error(r#"command("c", "c.cmd");"#),
            "`command` requires the keyword argument `program`"
        );
        assert_eq!(
            error(r#"m = module("m", "m.rpgle"); command("c", "c.cmd", program = m);"#),
            "`command` expects `program` to be program target or bound_program target, \
             found module target"
        );
        assert_eq!(
            error(r#"p = program("p", "p.rpgle"); command("c", "", program = p);"#),
            "a path can't be empty"
        );
        assert_eq!(
            error(
                r#"p = program("p", "p.rpgle");
                   command("c", "c.cmd", program = p, options = {"pgm": "*rexx"});"#
            ),
            "the CRTCMD parameter `PGM` can't be set in options: the programs a command names \
             are given with `program`, `validity_checker` and `prompt_override`"
        );
        assert_eq!(
            error(r#"defaults(command = {"srcfile": "qcmdsrc"});"#),
            "the CRTCMD parameter `SRCFILE` can't be set in options: \
             sources must be IFS stream files, given as the target's source"
        );
        assert_eq!(
            error(
                r#"p = program("p", "p.rpgle");
                   command("c", "c.cmd", program = p); command("C", "d.cmd", program = p);"#
            ),
            "command `C` is already defined"
        );
    }

    #[test]
    fn display_file_target() {
        let build = build(
            r#"d = display_file("screen", "src/screen.dspf", options = {"rstdsp": "*yes"});
               m = module("m", "m.rpgle", files = [d]);
               program("p", "p.rpgle", "q.clle", files = [d]);
               bound_program("b", "b.rpgle", files = [d]);"#,
        );
        let [file, m, p, q, _, b] = build.targets() else {
            panic!("{:?}", build.targets())
        };
        assert_eq!(file.to_string(), "display_file SCREEN");
        let Definition::DisplayFile(definition) = &file.definition else {
            panic!("not a display file");
        };
        assert_eq!(&*definition.source, "src/screen.dspf");
        assert_eq!(params(&definition.options), ["RSTDSP(*yes)"]);
        // Implicit modules get the program's files.
        for target in [m, p, q] {
            assert!(Rc::ptr_eq(&module(target).files[0], file), "{target}");
        }
        let Definition::BoundProgram(b) = &b.definition else {
            panic!("not a bound program");
        };
        assert!(Rc::ptr_eq(&b.files[0], file));
    }

    #[test]
    fn display_file_errors() {
        assert_eq!(
            error(r#"display_file("d", "d.dspf", options = {"srcmbr": "d"});"#),
            "the CRTDSPF parameter `SRCMBR` can't be set in options: the source comes from the target"
        );
        assert_eq!(
            error(r#"defaults(display_file = {"file": "x"});"#),
            "the CRTDSPF parameter `FILE` can't be set in options: \
             the file's name and library come from the target"
        );
        assert_eq!(
            error(r#"d = display_file("d", "d.dspf"); module("m", "m.rpgle", files = [d, d]);"#),
            "display_file D is given more than once"
        );
        assert_eq!(
            error(r#"m = module("m", "m.rpgle"); module("n", "n.rpgle", files = [m]);"#),
            "`module` expects `files[0]` to be display_file or custom_target, found module target"
        );
        assert_eq!(
            error(r#"display_file("d", "d.dspf", files = []);"#),
            "`display_file` has no keyword argument `files`"
        );
        assert_eq!(
            error(r#"d = display_file("d", "d.dspf"); defaults(files = [d]);"#),
            "`defaults` has no keyword argument `files`"
        );
    }

    #[test]
    fn custom_target_errors() {
        assert_eq!(
            error(r#"custom_target("t", "run sql");"#),
            "`run sql` is not a valid command name: it may only contain letters, digits, `$`, `#`, `@` and `_`"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", creates = "file");"#),
            "`file` is not an object type: it should look like `*FILE`"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", parameters = {"a": 1, "A": 2});"#),
            "`A` is given more than once (parameter names ignore case)"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", parameters = {"text": "two words"});"#),
            "invalid value for `TEXT`: \"two words\" contains whitespace; use quoted(...) for text, \
             or an array for a list"
        );
        assert_eq!(
            error(
                r#"a = custom_target("a", "x");
                   custom_target("t", "x", inputs = [a], parameters = {"obj": a});"#
            ),
            "invalid value for `OBJ`: custom_target A is an action, which creates no object to name"
        );
        assert_eq!(
            error(
                r#"m = module("m", "m.rpgle", library = "l");
                   custom_target("t", "x", parameters = {"obj": [m]});"#
            ),
            "invalid value for `OBJ`: <module L/M> isn't in `inputs`: list everything the \
             command uses there"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", parameters = {"f": stream_file("a.sql")});"#),
            "invalid value for `F`: stream_file(\"a.sql\") isn't in `inputs`: list everything \
             the command uses there"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", inputs = [stream_file("a"), stream_file("./a")]);"#),
            "stream_file(\"a\") is given more than once"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", parameters = {"obj": [[]]});"#),
            "invalid value for `OBJ`: a list can't be empty"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", parameters = {"obj": {}});"#),
            "`custom_target` expects `parameters[\"obj\"]` to be parameter value, found dict"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", inputs = ["a.sql"]);"#),
            "`custom_target` expects `inputs[0]` to be target or stream_file, found string"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", creates = "*dtaara"); module("m", "m.rpgle", files = [t]);"#
            ),
            "custom_target T doesn't create a file: give it `creates = \"*FILE\"`"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", creates = "*file"); display_file("t", "t.dspf");"#),
            "display_file `T` is already defined"
        );
        assert_eq!(error(r#"stream_file("");"#), "a path can't be empty");
    }
}
