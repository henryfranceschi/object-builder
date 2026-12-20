//! Build targets, the objects a build file defines, and the builtins that
//! define them.
//!
//! Targets are checked when they are defined, so lowering can rely on their
//! names and options being valid. Defaults are not applied here: each build
//! file's are kept in its [`Scope`] and merged in by lowering. `defaults` can't
//! be called once a target it affects is defined, so a target's defaults are
//! settled from the start.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::builtins::{Args, Context};
use super::error::RuntimeError;
use super::schema::{BOOL, Field, NUM, QUOTED, STR, Schema};
use super::value::{Type, Value};
use crate::ast::{Ident, Spanned};
use crate::cl::{self, ClValue, Command, Language, ObjectType, Options};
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
    CustomAction,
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
            TargetKind::CustomAction => "custom_action",
        }
    }

    /// The type of the one object targets of this kind create, or `None`
    /// for custom targets, which list theirs, and actions, which create
    /// none.
    pub const fn object_type(self) -> Option<ObjectType> {
        Some(match self {
            TargetKind::Module => ObjectType::MODULE,
            TargetKind::Program | TargetKind::BoundProgram => ObjectType::PROGRAM,
            TargetKind::ServiceProgram => ObjectType::SERVICE_PROGRAM,
            TargetKind::Command => ObjectType::COMMAND,
            TargetKind::DisplayFile => ObjectType::FILE,
            TargetKind::CustomTarget | TargetKind::CustomAction => return None,
        })
    }
}

impl fmt::Display for TargetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the build creates: an object, or for a custom target the objects it
/// lists, or for an action nothing.
#[derive(Debug)]
pub struct Target {
    /// The object name, uppercased. A custom target's or action's name only
    /// identifies it.
    pub name: Rc<str>,
    /// The library, uppercased, or `None` for the build's default library.
    /// A custom target's objects are in it unless they give their own, and
    /// a custom target or action runs with it as the current library.
    pub lib: Option<Rc<str>>,
    pub definition: Definition,
    /// Environment variables for the commands that create it, without the
    /// defaults, which lowering merges in. Always empty for an external
    /// object.
    pub environment: Environment,
    /// The scope of the build file that defined it, whose directory its
    /// paths are relative to and whose defaults apply to it.
    pub scope: ScopeId,
    /// The call that defined the target or, for a module made from a source
    /// given to a program, that source.
    pub span: Span,
}

/// Environment variables by name, which is case-sensitive.
pub type Environment = BTreeMap<Rc<str>, Rc<str>>;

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
    CustomTarget(Custom),
    /// A command that creates nothing the build tracks.
    CustomAction(Custom),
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
    pub files: Vec<ObjectRef>,
    /// Actions to run before compiling, such as SQL scripts creating the
    /// tables the source uses. Running them again doesn't compile again.
    pub after: Vec<Rc<Target>>,
}

#[derive(Debug)]
pub struct Program {
    /// Modules: those compiled from the sources, then those in `bind`, in
    /// the order given, each a module target or a custom target's module.
    pub modules: Vec<ObjectRef>,
    /// Service programs in `bind`, in the order given, each a service
    /// program target or a custom target's service program.
    pub service_programs: Vec<ObjectRef>,
    /// The module whose program entry procedure starts the program, one of
    /// `modules`, or `None` for the first that has one. Always `None` for a
    /// service program.
    pub entry_module: Option<ObjectRef>,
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
    /// The files its fields refer to (`REF`, `REFFLD`), so the build
    /// creates it after them and again when their record formats change.
    pub files: Vec<ObjectRef>,
    /// Actions to run before creating it, such as SQL scripts creating the
    /// files it refers to. Running them again doesn't create it again.
    pub after: Vec<Rc<Target>>,
}

/// Any CL command the build has no builtin for, such as RUNSQLSTM: a custom
/// target, which creates the objects it lists, or an action, which lists
/// none.
#[derive(Debug)]
pub struct Custom {
    /// The command's name, uppercased.
    pub command: Rc<str>,
    /// Its parameters by name, uppercased, in order.
    pub params: Vec<(Rc<str>, Argument)>,
    /// Everything the command uses, in order, each once: objects and stream
    /// files, which are all the parameters can name. Never an action.
    pub inputs: Vec<Argument>,
    /// The objects a custom target creates, at least one, each once. None
    /// for an action.
    pub outputs: Vec<ObjectDecl>,
    /// Actions to run first, which don't make the command run again.
    pub after: Vec<Rc<Target>>,
    /// Whether the command runs in a new job, as one that starts a PASE
    /// program must.
    pub new_job: bool,
}

/// An object a custom target creates, made by `object(name, type)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectDecl {
    /// Uppercased.
    pub name: Rc<str>,
    pub ty: ObjectType,
    /// Uppercased, or `None` for the custom target's library.
    pub lib: Option<Rc<str>>,
}

/// Displays it as written, e.g. `object("CATEGORY", "file")`.
impl fmt::Display for ObjectDecl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "object({:?}, {:?}", &*self.name, self.ty.word())?;
        if let Some(lib) = &self.lib {
            write!(f, ", library = {:?}", &**lib)?;
        }
        f.write_str(")")
    }
}

/// Something that names objects the build creates or uses: a target, for
/// all of its objects, or one object of a custom target, by its position in
/// `outputs`.
#[derive(Debug, Clone)]
pub enum ObjectRef {
    Target(Rc<Target>),
    Output(Rc<Target>, usize),
}

impl ObjectRef {
    pub fn target(&self) -> &Rc<Target> {
        match self {
            ObjectRef::Target(target) | ObjectRef::Output(target, _) => target,
        }
    }

    fn same(&self, other: &ObjectRef) -> bool {
        match (self, other) {
            (ObjectRef::Target(a), ObjectRef::Target(b)) => Rc::ptr_eq(a, b),
            (ObjectRef::Output(a, i), ObjectRef::Output(b, j)) => Rc::ptr_eq(a, b) && i == j,
            _ => false,
        }
    }

    /// Whether this names all of `other`'s objects, and more.
    fn covers(&self, other: &ObjectRef) -> bool {
        matches!((self, other), (ObjectRef::Target(a), ObjectRef::Output(b, _)) if Rc::ptr_eq(a, b))
    }
}

/// Displays it as a value, e.g. `<display_file L/D>` or
/// `<custom_target L/T>[0]`.
impl fmt::Display for ObjectRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ObjectRef::Target(target) => write!(f, "<{target}>"),
            ObjectRef::Output(target, index) => write!(f, "<{target}>[{index}]"),
        }
    }
}

/// The value of a custom target's parameter, which may name what the
/// build makes or reads.
#[derive(Debug, Clone)]
pub enum Argument {
    /// A value written as given.
    Value(ClValue),
    /// One object the build creates or uses, written as its qualified name:
    /// a target that creates one, or one of a custom target's.
    Object(ObjectRef),
    /// A stream file, written as its absolute path in apostrophes. The path
    /// is relative to the root build file's directory, or absolute.
    StreamFile(Rc<Path>),
    /// A non-empty list. Lists within lists are parenthesized.
    List(Vec<Argument>),
}

impl Argument {
    /// Whether both are the same object or stream file.
    fn same_input(&self, other: &Argument) -> bool {
        match (self, other) {
            (Argument::Object(a), Argument::Object(b)) => a.same(b),
            (Argument::StreamFile(a), Argument::StreamFile(b)) => a == b,
            _ => false,
        }
    }
}

impl Target {
    /// The type of the one object the target creates, or `None` for a
    /// custom target, which lists its own, or an action.
    pub fn object_type(&self) -> Option<ObjectType> {
        self.kind().object_type()
    }

    /// The objects a custom target creates; empty for other targets.
    pub fn outputs(&self) -> &[ObjectDecl] {
        match &self.definition {
            Definition::CustomTarget(custom) => &custom.outputs,
            _ => &[],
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
            Definition::CustomAction(_) => TargetKind::CustomAction,
            Definition::External(kind) => kind,
        }
    }

    /// The message for a target with neither a library nor a default one.
    pub fn no_library(&self) -> String {
        format!(
            "{} `{}` has no library: give it one with `library = ...`, or set a default with \
             `defaults(library = ...)`",
            self.kind(),
            self.name
        )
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

/// What can only be defined once: an object, by its type, name and library,
/// or a custom target or action, by its name and library. The library is
/// `None` if there is no default one either.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TargetKey {
    Object(ObjectType, Rc<str>, Option<Rc<str>>),
    Custom(Rc<str>, Option<Rc<str>>),
}

/// The defaults one build file sets, each with the span of the keyword that
/// set it.
#[derive(Debug, Default)]
pub struct Defaults {
    pub lib: Option<Spanned<Rc<str>>>,
    /// Directories to search for included files after a module's own.
    pub include_dirs: Option<Spanned<Vec<Rc<str>>>>,
    /// Options for each command, keyed by the command's name.
    pub options: BTreeMap<&'static str, Spanned<Options>>,
    /// Environment variables for every target's commands, which a target's
    /// own override variable by variable.
    pub environment: Option<Spanned<Environment>>,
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

    /// The library of `target`: its own or the default one, or `None` if it
    /// has neither. It can't change once the target is defined, as `defaults`
    /// can't be called after that.
    pub fn library(&self, target: &Target) -> Option<Rc<str>> {
        target
            .lib
            .clone()
            .or_else(|| self.default_library(target.scope))
    }

    /// The library of targets in `scope` that don't give one, or `None` if
    /// no default is set.
    fn default_library(&self, scope: ScopeId) -> Option<Rc<str>> {
        self.scope_chain(scope)
            .find_map(|(_, scope)| scope.defaults.lib.as_ref())
            .map(|lib| lib.node.clone())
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

    /// Adds a target, rejecting it if an object it creates has already been
    /// defined, or for a custom target or action, one of the same name and
    /// library.
    ///
    /// An external object can be defined again, by each build file that uses
    /// it, which gives the first definition back. It can't also be a target
    /// the build creates.
    ///
    /// Default libraries are applied first. A target with neither a library
    /// nor a default one is only compared with others like it, as lowering
    /// rejects it anyway.
    fn define(&mut self, target: Target) -> Result<Rc<Target>, RuntimeError> {
        let target_lib = self.library(&target);
        // Each key, with what it is in messages.
        let keys: Vec<(TargetKey, &str)> = match target.object_type() {
            Some(ty) => vec![(
                TargetKey::Object(ty, target.name.clone(), target_lib.clone()),
                target.kind().as_str(),
            )],
            None => std::iter::once((
                TargetKey::Custom(target.name.clone(), target_lib.clone()),
                target.kind().as_str(),
            ))
            .chain(target.outputs().iter().map(|output| {
                let lib = output.lib.clone().or_else(|| target_lib.clone());
                (
                    TargetKey::Object(output.ty, output.name.clone(), lib),
                    output.ty.word(),
                )
            }))
            .collect(),
        };
        for (key, what) in &keys {
            let Some(first) = self.defined.get(key) else {
                continue;
            };
            if first.is_external() && target.is_external() {
                return Ok(first.clone());
            }
            let (TargetKey::Object(_, name, lib) | TargetKey::Custom(name, lib)) = key;
            return Err(RuntimeError::DuplicateTarget {
                what: (*what).into(),
                name: name.clone(),
                lib: lib.clone(),
                span: target.span,
                first: first.span,
            });
        }
        let target = Rc::new(target);
        for (key, _) in keys {
            self.defined.insert(key, target.clone());
        }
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
/// Environment variables by name, each a string written as is.
const ENVIRONMENT: Field = Field::optional("environment", Schema::Map(&STR));
const NEW_JOB: Field = Field::optional("new_job", BOOL);
/// Custom targets and their objects must be files, which [`files`] checks.
const FILES: Field = Field::optional(
    "files",
    Schema::Array(&Schema::Named(
        "display_file, custom_target or output",
        &Schema::Union(&[
            Schema::Target(TargetKind::DisplayFile),
            Schema::Target(TargetKind::CustomTarget),
            Schema::Type(Type::Output),
        ]),
    )),
);
/// Custom targets are accepted only to say why they can't be, in [`after`].
const AFTER: Field = Field::optional(
    "after",
    Schema::Array(&Schema::Named(
        "custom_action",
        &Schema::Union(&[
            Schema::Target(TargetKind::CustomAction),
            Schema::Target(TargetKind::CustomTarget),
        ]),
    )),
);
/// Custom targets and their objects must be modules or service programs,
/// which [`bound`] checks.
const BIND: Field = Field::optional(
    "bind",
    Schema::Array(&Schema::Named(
        "module, service_program, custom_target or output",
        &Schema::Union(&[
            Schema::Target(TargetKind::Module),
            Schema::Target(TargetKind::ServiceProgram),
            Schema::Target(TargetKind::CustomTarget),
            Schema::Type(Type::Output),
        ]),
    )),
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
    AFTER,
    ENVIRONMENT,
    Field::optional("options", OPTIONS),
];

pub const BOUND_PROGRAM_KEYWORDS: &[Field] = MODULE_KEYWORDS;

pub const PROGRAM_KEYWORDS: &[Field] = &with_language_options::<8, 14>([
    LIBRARY,
    INCLUDE_DIRS,
    FILES,
    AFTER,
    ENVIRONMENT,
    BIND,
    Field::optional("options", OPTIONS),
    Field::optional(
        "entry_module",
        Schema::Named(
            "string, module, custom_target or output",
            &Schema::Union(&[
                STR,
                Schema::Target(TargetKind::Module),
                Schema::Target(TargetKind::CustomTarget),
                Schema::Type(Type::Output),
            ]),
        ),
    ),
]);

pub const SERVICE_PROGRAM_KEYWORDS: &[Field] = &with_language_options::<8, 14>([
    LIBRARY,
    INCLUDE_DIRS,
    FILES,
    AFTER,
    ENVIRONMENT,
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
    ENVIRONMENT,
    Field::optional("options", OPTIONS),
];

pub const DISPLAY_FILE_KEYWORDS: &[Field] = &[
    LIBRARY,
    FILES,
    AFTER,
    ENVIRONMENT,
    Field::optional("options", OPTIONS),
];

const ARGUMENT_SCALAR: Schema = Schema::Union(&[
    STR,
    NUM,
    QUOTED,
    Schema::Type(Type::Target),
    Schema::Type(Type::Output),
    Schema::Type(Type::StreamFile),
]);
const ARGUMENT_ELEMENT: Schema = Schema::Named(
    "list element",
    &Schema::Union(&[ARGUMENT_SCALAR, Schema::Array(&ARGUMENT_SCALAR)]),
);

/// The parameters of a custom target's command: like [`OPTIONS`], but
/// values may also be targets, outputs and stream files.
pub const PARAMETERS: Schema = Schema::Map(&Schema::Named(
    "parameter value",
    &Schema::Union(&[ARGUMENT_SCALAR, Schema::Array(&ARGUMENT_ELEMENT)]),
));

const CUSTOM_INPUTS: Field = Field::optional(
    "inputs",
    Schema::Array(&Schema::Union(&[
        Schema::Type(Type::Target),
        Schema::Type(Type::Output),
        Schema::Type(Type::StreamFile),
    ])),
);

pub const CUSTOM_TARGET_KEYWORDS: &[Field] = &[
    LIBRARY,
    CUSTOM_INPUTS,
    Field::optional("parameters", PARAMETERS),
    Field::required("outputs", Schema::Array(&Schema::Type(Type::Object))),
    AFTER,
    ENVIRONMENT,
    NEW_JOB,
];

pub const CUSTOM_ACTION_KEYWORDS: &[Field] = &[
    LIBRARY,
    CUSTOM_INPUTS,
    Field::optional("parameters", PARAMETERS),
    AFTER,
    ENVIRONMENT,
    NEW_JOB,
];

pub const OBJECT_KEYWORDS: &[Field] = &[LIBRARY];

pub const DEFAULTS_KEYWORDS: &[Field] = &with_language_options::<7, 13>([
    LIBRARY,
    INCLUDE_DIRS,
    ENVIRONMENT,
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

/// `module(name, source, library =, include_dirs =, files =, after =, environment =, options =)`: a module
/// compiled from a source file, in the language its extension names.
///
/// `files` lists the files the source uses, such as display files. The
/// compiler doesn't report them, so they must be given for the module to be
/// compiled after them, and again when their record formats change.
///
/// `after` lists actions (`custom_action`) to run first, such as a script
/// that sets up what the source uses. Running them again doesn't compile
/// again: for a file the source uses, create it with a custom target and
/// name it in `files`.
///
/// `environment` sets environment variables for the compile, by name, such
/// as `{"QIBM_RPG_PPSRCFILE_LENGTH": "240"}`, with those set by `defaults`.
/// Every target that runs a command takes it, and it works the same way for
/// each: the target's commands run with the variables set in their job,
/// and changing one runs them again.
pub fn define_module(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_compiled(ctx, args, TargetKind::Module)
}

/// `bound_program(name, source, library =, include_dirs =, files =, after =, environment =, options =)`: a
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
        after: after(&args, COMPILE_AFTER_HINT)?,
    };
    let definition = match kind {
        TargetKind::Module => Definition::Module(module),
        _ => Definition::BoundProgram(module),
    };
    let target = ctx.build.define(Target {
        name,
        lib,
        definition,
        environment: environment(&args)?,
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `program(name, sources..., library =, include_dirs =, files =, after =, environment =, bind =, options =, rpgle =, ...)`:
/// a program bound from the modules compiled from its sources and the modules
/// and service programs in `bind`.
///
/// Each source becomes a module named after the file, in the program's
/// library, with the program's include directories, files, `after` and
/// `environment`, and its options for the source's language. Modules in `bind` are bound by copy after those, and
/// service programs by reference. `bind` can also name a custom target's
/// modules and service programs, or the custom target itself for all of them,
/// in the order of its outputs.
///
/// The order given is kept, as the binder depends on it: the entry procedure
/// comes from the first module that has one (`ENTMOD(*FIRST)`), and imports
/// are resolved in the order of the modules, then the service programs.
///
/// `entry_module` picks the module whose entry procedure starts the program
/// instead: one of the sources, by its path as given, or a module in `bind`,
/// which may be a custom target's, or the custom target if it creates only one.
pub fn define_program(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_bound(ctx, args, TargetKind::Program)
}

/// `service_program(name, sources..., library =, include_dirs =, files =, after =, environment =, bind =, binder_source =, options =, rpgle =, ...)`:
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
    let after = after(&args, COMPILE_AFTER_HINT)?;
    let environment = environment(&args)?;
    let language_options = Language::ALL
        .into_iter()
        .map(|l| Ok((l, keyword_options(&args, l.name(), l.command())?)))
        .collect::<Result<BTreeMap<_, _>, RuntimeError>>()?;

    let sources = args.positional[1..].iter().flat_map(|arg| match &arg.node {
        Value::Array(items) => items.iter().map(|item| (item, arg.span)).collect(),
        value => vec![(value, arg.span)],
    });
    let mut modules: Vec<ObjectRef> = Vec::new();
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
            after: after.clone(),
        };
        modules.push(ObjectRef::Target(ctx.build.define(Target {
            name: module_name(path, span)?,
            lib: lib.clone(),
            definition: Definition::Module(module),
            environment: environment.clone(),
            scope: ctx.scope,
            span,
        })?));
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
        environment,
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
        environment: Environment::new(),
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `command(name, source, program =, validity_checker =, prompt_override =, library =, environment =, options =)`:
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
        environment: environment(&args)?,
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `display_file(name, source, library =, files =, after =, environment =, options =)`: a
/// display file created from a DDS source file by CRTDSPF.
///
/// Modules and programs that use it name it in `files`. They are compiled
/// again only when its record formats change, as that is what a program
/// checks when it opens the file (`LVLCHK(*YES)`): changing a constant or a
/// field's position on the screen doesn't need it.
///
/// CRTDSPF can't read a stream file, so the build copies the source to a
/// member in QTEMP first. References to fields of other files (`REF`,
/// `REFFLD`) are resolved through the library list. `files` and `after` work
/// as for `module`: the files referred to are listed in `files`, so that it
/// is created after them and again when their record formats change.
pub fn define_display_file(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let target = ctx.build.define(Target {
        name: object_name(&args.positional[0])?,
        lib: library(&args)?,
        definition: Definition::DisplayFile(DisplayFile {
            source: path(&args.positional[1])?,
            options: keyword_options(&args, "options", &cl::CRTDSPF)?,
            files: files(&args)?,
            after: after(&args, COMPILE_AFTER_HINT)?,
        }),
        environment: environment(&args)?,
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `custom_target(name, command, inputs =, parameters =, outputs =, library =, after =, environment =, new_job =)`:
/// runs any CL command that creates objects, for what the build has no
/// builtin for, such as SQL scripts with RUNSQLSTM.
///
/// `outputs` lists the objects the command creates, made with
/// `object(name, type)`, at least one. They are in `library` unless they
/// give their own. The command must create or change each of them every
/// time it runs, or the build fails. Others name one of them by its position,
/// as in `t[0]`, or all of them with the target itself: in `files`, the
/// target means every file it creates.
///
/// `inputs` lists everything the command uses: targets, outputs of custom
/// targets, and stream files made with `stream_file(path)`. The command runs
/// again when they change; as for compiles, a file counts as changed when
/// its record formats do, and a service program when its signatures do.
/// Actions can't be inputs, as running one never runs anything else again:
/// name them in `after`, to run them first.
///
/// `parameters` are written like `options`, except that they can name the
/// inputs: an object as its qualified name, and a stream file as its
/// absolute path. Naming anything not in `inputs` is an error, so that what
/// the target depends on is always visible in one place. A custom target
/// with several objects can only be named by one of its outputs.
///
/// The name only identifies the target. The command runs with `library` as
/// the current library, where most commands put what they create when it
/// isn't qualified, and with the variables in `environment` set, as for
/// `module`.
///
/// `new_job = true` runs the command in a job of its own, which it needs if
/// it starts a PASE program, such as one called through QP2SHELL: each
/// command otherwise runs in the job of the build's own PASE program, and a
/// job can only run one. C++ compiles always run in a new job, for that
/// reason.
pub fn define_custom_target(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_custom(ctx, args, TargetKind::CustomTarget)
}

/// `custom_action(name, command, inputs =, parameters =, library =, after =, environment =, new_job =)`:
/// runs any CL command that creates nothing the build tracks, such as one
/// granting authorities.
///
/// It runs when what it uses changes, with `inputs`, `parameters`, `after`,
/// `environment` and `new_job` as for `custom_target`. Other targets can only name it in their
/// `after`, to run it first: running it again doesn't run them again.
pub fn define_custom_action(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    define_custom(ctx, args, TargetKind::CustomAction)
}

fn define_custom(
    ctx: &mut Context<'_>,
    args: Args,
    kind: TargetKind,
) -> Result<Value, RuntimeError> {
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

    // Everything the command uses is listed here, so the call shows what
    // the target depends on; parameters can only name what is.
    let mut inputs: Vec<Argument> = Vec::new();
    if let Some(arg) = args.keyword("inputs") {
        let invalid = |message| invalid(arg.span, message);
        for item in array(&arg.node) {
            let input = match item {
                Value::Target(target) if target.kind() == TargetKind::CustomAction => {
                    return Err(invalid(format!(
                        "{target} can't be an input, as running an action never runs anything \
                         else again: name it in `after` to run it first"
                    )));
                }
                Value::Target(target) => Argument::Object(ObjectRef::Target(target.clone())),
                Value::Output(target, index) => {
                    Argument::Object(ObjectRef::Output(target.clone(), *index))
                }
                Value::StreamFile(path) => Argument::StreamFile(path.clone()),
                other => unreachable!("the signature allows no {} inputs", other.ty()),
            };
            if inputs.iter().any(|i| i.same_input(&input)) {
                return Err(invalid(format!("{} is given more than once", item.repr())));
            }
            if let Argument::Object(object) = &input
                && let Some(Argument::Object(other)) = inputs.iter().find(|i| match i {
                    Argument::Object(other) => object.covers(other) || other.covers(object),
                    _ => false,
                })
            {
                let (part, whole) = if object.covers(other) {
                    (other, object)
                } else {
                    (object, other)
                };
                return Err(invalid(format!(
                    "{part} is given along with {whole}, which includes it"
                )));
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

    let mut outputs: Vec<ObjectDecl> = Vec::new();
    if let Some(arg) = args.keyword("outputs") {
        let default = lib.clone().or_else(|| ctx.build.default_library(ctx.scope));
        let output_lib = |object: &ObjectDecl| object.lib.clone().or_else(|| default.clone());
        for item in array(&arg.node) {
            let Value::Object(object) = item else {
                unreachable!("the signature allows only objects, found {}", item.ty());
            };
            if outputs.iter().any(|o| {
                o.name == object.name && o.ty == object.ty && output_lib(o) == output_lib(object)
            }) {
                return Err(invalid(
                    arg.span,
                    format!("{object} is given more than once"),
                ));
            }
            outputs.push((**object).clone());
        }
        if outputs.is_empty() {
            return Err(invalid(
                arg.span,
                "a custom target must create at least one object: for a command that creates \
                 none, use `custom_action`"
                    .to_owned(),
            ));
        }
    }

    let custom = Custom {
        command,
        params,
        inputs,
        outputs,
        after: after(&args, CUSTOM_AFTER_HINT)?,
        new_job: matches!(args.keyword("new_job"), Some(arg) if arg.node == Value::Bool(true)),
    };
    let definition = match kind {
        TargetKind::CustomTarget => Definition::CustomTarget(custom),
        _ => Definition::CustomAction(custom),
    };
    let target = ctx.build.define(Target {
        name,
        lib,
        definition,
        environment: environment(&args)?,
        scope: ctx.scope,
        span: args.span,
    })?;
    Ok(Value::Target(target))
}

/// `object(name, type, library =)`: an object a custom target creates, for
/// its `outputs`. `type` is named as CL does without the `*`, as in
/// `file`, `dtaara` or `msgf`.
pub fn object(_: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let name = object_name(&args.positional[0])?;
    let type_arg = &args.positional[1];
    let word = string(&type_arg.node);
    let ty = ObjectType::from_word(word).ok_or_else(|| {
        let hint = if let Some(ty) = ObjectType::from_cl(word) {
            format!("write the type as {:?}, not {word:?}", ty.word())
        } else if word.eq_ignore_ascii_case("table") {
            "an SQL table is a \"file\", and *TBL a \"tbl\"".to_owned()
        } else {
            "types are written as CL names them without the `*`, such as \"file\", \"dtaara\" \
             or \"msgf\""
                .to_owned()
        };
        invalid(
            type_arg.span,
            format!("{word:?} is not an object type: {hint}"),
        )
    })?;
    Ok(Value::Object(Rc::new(ObjectDecl {
        name,
        ty,
        lib: library(&args)?,
    })))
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

/// `defaults(library =, include_dirs =, environment =, program =, service_program =, command =, display_file =, rpgle =, ...)`: sets
/// defaults for the targets of this build file and the ones it includes: the
/// library of targets that don't give one, include directories searched
/// after a module's own, environment variables, which a target's own
/// `environment` overrides variable by variable, and options for each
/// command, which a target's own options override parameter by parameter.
///
/// An included build file's defaults are combined with its includer's the
/// same way: its library replaces the includer's, its include directories
/// are searched first, and its environment variables and options override
/// the includer's one by one.
///
/// There is no default for `bind`: binding to a module or service program
/// makes a dependency, which should be visible where the target is defined.
///
/// Each default can only be set once in a file, and only before the targets
/// it applies to, those of included build files too. External objects don't
/// count, as no default applies to them.
pub fn defaults(ctx: &mut Context<'_>, args: Args) -> Result<Value, RuntimeError> {
    let affected = ctx.build.targets().iter().find(|target| {
        !target.is_external()
            && ctx
                .build
                .scope_chain(target.scope)
                .any(|(id, _)| id == ctx.scope)
    });
    if let Some(target) = affected {
        return Err(RuntimeError::LateDefaults {
            span: args.span,
            target: target.span,
        });
    }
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
            "environment" => match &defaults.environment {
                Some(first) => Some(first.span),
                None => {
                    let variables = variables(value)?;
                    defaults.environment = Some(Spanned::new(variables, keyword.span));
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

/// The field of `value` called `field`, or `None` if it has none: `name` and
/// `library` of a target or of one of a custom target's objects, as the
/// build uses them, so uppercased and with the default library applied.
pub fn field(build: &Build, value: &Value, field: &Ident) -> Result<Option<Value>, RuntimeError> {
    let (target, output) = match value {
        Value::Target(target) => (target, None),
        Value::Output(target, index) => (target, Some(&target.outputs()[*index])),
        _ => return Ok(None),
    };
    let found = match field.name.as_str() {
        "name" => output.map_or(&target.name, |output| &output.name).clone(),
        "library" => output
            .and_then(|output| output.lib.clone())
            .or_else(|| build.library(target))
            .ok_or_else(|| invalid(field.span, target.no_library()))?,
        _ => return Ok(None),
    };
    Ok(Some(Value::Str(found)))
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

/// The elements of an array the signature guarantees.
fn array(value: &Value) -> &[Value] {
    match value {
        Value::Array(items) => items,
        other => unreachable!(
            "the signature should guarantee an array, found {}",
            other.ty()
        ),
    }
}

/// The files given with `files`, each once: display files, and the files of
/// custom targets, all of a target's when it is given itself.
fn files(args: &Args) -> Result<Vec<ObjectRef>, RuntimeError> {
    let Some(arg) = args.keyword("files") else {
        return Ok(Vec::new());
    };
    let invalid = |message| invalid(arg.span, message);
    let mut files: Vec<ObjectRef> = Vec::new();
    let mut add = |file: ObjectRef| {
        if files.iter().any(|f| f.same(&file)) {
            return Err(invalid(format!("{file} is given more than once")));
        }
        files.push(file);
        Ok(())
    };
    for item in array(&arg.node) {
        match item {
            Value::Target(target) if target.kind() == TargetKind::CustomTarget => {
                let mut any = false;
                for (index, output) in target.outputs().iter().enumerate() {
                    if output.ty == ObjectType::FILE {
                        add(ObjectRef::Output(target.clone(), index))?;
                        any = true;
                    }
                }
                if !any {
                    return Err(invalid(format!(
                        "{target} creates no file: its outputs need one, such as \
                         object({:?}, \"file\")",
                        target.name.to_ascii_lowercase()
                    )));
                }
            }
            Value::Target(target) => add(ObjectRef::Target(target.clone()))?,
            Value::Output(target, index) => {
                let output = ObjectRef::Output(target.clone(), *index);
                let ty = target.outputs()[*index].ty;
                if ty != ObjectType::FILE {
                    return Err(invalid(format!("{output} is a {ty}, not a file")));
                }
                add(output)?;
            }
            other => unreachable!("the signature allows no {} files", other.ty()),
        }
    }
    Ok(files)
}

/// Why a custom target can't be in a compile's `after`.
const COMPILE_AFTER_HINT: &str = "name the files it creates in `files`";
/// Why a custom target can't be in a custom target's or action's `after`.
const CUSTOM_AFTER_HINT: &str = "name it, or the objects it creates, in `inputs`";

/// The actions given with `after`, each once. A custom target isn't one,
/// and `hint` says what to do instead.
fn after(args: &Args, hint: &str) -> Result<Vec<Rc<Target>>, RuntimeError> {
    let Some(arg) = args.keyword("after") else {
        return Ok(Vec::new());
    };
    let mut actions: Vec<Rc<Target>> = Vec::new();
    for item in array(&arg.node) {
        let Value::Target(action) = item else {
            unreachable!("the signature allows only targets, found {}", item.ty());
        };
        if action.kind() != TargetKind::CustomAction {
            return Err(invalid(
                arg.span,
                format!(
                    "{action} creates objects, so it can't be in `after`, which is for \
                     actions: {hint}"
                ),
            ));
        }
        if actions.iter().any(|a| Rc::ptr_eq(a, action)) {
            return Err(invalid(
                arg.span,
                format!("{action} is given more than once"),
            ));
        }
        actions.push(action.clone());
    }
    Ok(actions)
}

/// The environment variables given with `environment`, if any.
fn environment(args: &Args) -> Result<Environment, RuntimeError> {
    args.keyword("environment")
        .map_or(Ok(Environment::new()), variables)
}

/// Checks a dict of environment variables. A name can't be empty or hold
/// `=`, which ends it, and neither a name nor a value can hold a control
/// character, such as a line break, which a ninja file can't hold.
fn variables(arg: &Spanned<Value>) -> Result<Environment, RuntimeError> {
    let Value::Dict(entries) = &arg.node else {
        unreachable!(
            "the signature should guarantee a dict, found {}",
            arg.node.ty()
        );
    };
    let invalid = |message| invalid(arg.span, message);
    let mut variables = Environment::new();
    for (name, value) in entries.iter() {
        if name.is_empty() {
            return Err(invalid(
                "an environment variable's name can't be empty".to_owned(),
            ));
        }
        if name.contains('=') {
            return Err(invalid(format!(
                "{name:?} is not an environment variable's name, as it contains `=`"
            )));
        }
        if name.chars().any(char::is_control) {
            return Err(invalid(format!(
                "{name:?} is not an environment variable's name, as it contains a control \
                 character"
            )));
        }
        let value = string(value);
        if value.chars().any(char::is_control) {
            return Err(invalid(format!(
                "the value of `{name}` can't contain a control character, such as a line break"
            )));
        }
        variables.insert(name.clone(), value.clone());
    }
    Ok(variables)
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

/// Adds what `bind` names to `modules` or `service_programs`, by type, each
/// once: module and service program targets, and the modules and service
/// programs of custom targets, all of a target's, in the order of its
/// outputs, when it is given itself.
fn bound(
    bind: &Spanned<Value>,
    modules: &mut Vec<ObjectRef>,
    service_programs: &mut Vec<ObjectRef>,
) -> Result<(), RuntimeError> {
    let invalid = |message| invalid(bind.span, message);
    let mut add = |object: ObjectRef, ty: ObjectType| {
        let objects = if ty == ObjectType::MODULE {
            &mut *modules
        } else {
            &mut *service_programs
        };
        if objects.iter().any(|o| o.same(&object)) {
            return Err(invalid(format!(
                "{} is bound more than once",
                described(&object)
            )));
        }
        objects.push(object);
        Ok(())
    };
    let bindable = |ty| ty == ObjectType::MODULE || ty == ObjectType::SERVICE_PROGRAM;
    for item in array(&bind.node) {
        match item {
            Value::Target(target) if target.kind() == TargetKind::CustomTarget => {
                let mut any = false;
                for (index, output) in target.outputs().iter().enumerate() {
                    if bindable(output.ty) {
                        add(ObjectRef::Output(target.clone(), index), output.ty)?;
                        any = true;
                    }
                }
                if !any {
                    return Err(invalid(format!(
                        "{target} creates no module or service program: its outputs need \
                         one, such as object({:?}, \"module\")",
                        target.name.to_ascii_lowercase()
                    )));
                }
            }
            Value::Target(target) => {
                let ty = target
                    .object_type()
                    .expect("the signature allows only objects");
                add(ObjectRef::Target(target.clone()), ty)?;
            }
            Value::Output(target, index) => {
                let output = ObjectRef::Output(target.clone(), *index);
                let ty = target.outputs()[*index].ty;
                if !bindable(ty) {
                    return Err(invalid(format!(
                        "{output} is a {ty}, not a module or service program"
                    )));
                }
                add(output, ty)?;
            }
            other => unreachable!("the signature allows nothing to bind of {}", other.ty()),
        }
    }
    Ok(())
}

/// `object` as messages name it: a target by its kind and name, as in
/// `service_program L/S`, and one of a custom target's objects as a value,
/// as in `<custom_target L/T>[0]`.
fn described(object: &ObjectRef) -> String {
    match object {
        ObjectRef::Target(target) => target.to_string(),
        ObjectRef::Output(..) => object.to_string(),
    }
}

/// The module `entry_module` names: the one compiled from a source, given as
/// one of `paths` (see [`same_path`]), by its position in `modules`, or a
/// module target or custom target's module, which must be one of `modules`.
/// A custom target given itself names its one module.
fn entry_module(
    arg: &Spanned<Value>,
    paths: &[&Rc<str>],
    modules: &[ObjectRef],
) -> Result<ObjectRef, RuntimeError> {
    let invalid = |message| invalid(arg.span, message);
    let module = match &arg.node {
        Value::Str(path) => {
            return match paths.iter().position(|p| same_path(p, path)) {
                Some(i) => Ok(modules[i].clone()),
                None => Err(invalid(format!(
                    "`{path}` is not one of the program's sources"
                ))),
            };
        }
        Value::Target(target) if target.kind() == TargetKind::CustomTarget => {
            let mut found = target
                .outputs()
                .iter()
                .enumerate()
                .filter(|(_, output)| output.ty == ObjectType::MODULE);
            match (found.next(), found.next()) {
                (Some((index, _)), None) => ObjectRef::Output(target.clone(), index),
                (None, _) => {
                    return Err(invalid(format!("{target} creates no module")));
                }
                (Some(_), Some(_)) => {
                    return Err(invalid(format!(
                        "{target} creates more than one module: name one, as in `[{}]`",
                        target
                            .outputs()
                            .iter()
                            .position(|o| o.ty == ObjectType::MODULE)
                            .expect("it creates a module")
                    )));
                }
            }
        }
        Value::Target(target) => ObjectRef::Target(target.clone()),
        Value::Output(target, index) => {
            let output = ObjectRef::Output(target.clone(), *index);
            let ty = target.outputs()[*index].ty;
            if ty != ObjectType::MODULE {
                return Err(invalid(format!("{output} is a {ty}, not a module")));
            }
            output
        }
        other => unreachable!(
            "the signature allows a string, module or output, found {}",
            other.ty()
        ),
    };
    if !modules.iter().any(|m| m.same(&module)) {
        return Err(invalid(format!(
            "{} is not bound to the program: add it to `bind`",
            described(&module)
        )));
    }
    Ok(module)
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

/// A custom target's parameter value. The objects and stream files it
/// names must be among `inputs`.
fn argument(value: &Value, inputs: &[Argument]) -> Result<Argument, String> {
    let argument = match value {
        Value::Target(target) if target.kind() == TargetKind::CustomAction => {
            return Err(format!(
                "{target} is an action, which creates no object to name"
            ));
        }
        Value::Target(target) if target.outputs().len() > 1 => {
            return Err(format!(
                "{target} creates {} objects: name one, as in `[0]` for {}",
                target.outputs().len(),
                target.outputs()[0]
            ));
        }
        Value::Target(target) => Argument::Object(ObjectRef::Target(target.clone())),
        Value::Output(target, index) => Argument::Object(ObjectRef::Output(target.clone(), *index)),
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
    let listed = inputs.iter().any(|input| {
        input.same_input(&argument)
            || match (input, &argument) {
                (Argument::Object(input), Argument::Object(object)) => {
                    // A custom target with one object, and that object.
                    input.covers(object) || object.covers(input)
                }
                _ => false,
            }
    });
    if !listed {
        return Err(format!(
            "{} isn't in `inputs`: list everything the command uses there",
            value.repr()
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
        let modules: Vec<_> = program
            .modules
            .iter()
            .map(|m| m.target().name.to_string())
            .collect();
        assert_eq!(modules, ["MAIN", "UTIL", "SHARED"]);
        // Implicit modules get the program's options for their language;
        // explicit ones keep their own.
        assert_eq!(
            params(&module(program.modules[0].target()).options),
            ["DBGVIEW(*source)"]
        );
        assert_eq!(
            params(&module(program.modules[1].target()).options),
            ["COMMIT(*none)"]
        );
        assert!(module(program.modules[2].target()).options.is_empty());
        assert!(Rc::ptr_eq(program.modules[2].target(), &build.targets()[0]));
    }

    #[test]
    fn environment_errors() {
        assert_eq!(
            error(r#"module("m", "m.rpgle", environment = {"": "x"});"#),
            "an environment variable's name can't be empty"
        );
        assert_eq!(
            error(r#"module("m", "m.rpgle", environment = {"A=B": "x"});"#),
            "\"A=B\" is not an environment variable's name, as it contains `=`"
        );
        assert_eq!(
            error(r#"defaults(environment = {"A": "x\ny"});"#),
            "the value of `A` can't contain a control character, such as a line break"
        );
        assert!(
            error(r#"custom_action("a", "x", environment = {"A": 1});"#).contains("environment")
        );
        assert_eq!(
            error(r#"defaults(environment = {}); defaults(environment = {});"#),
            error(r#"defaults(rpgle = {}); defaults(rpgle = {});"#).replace("rpgle", "environment")
        );
        assert!(
            error(r#"external_module("x", library = "l", environment = {});"#)
                .contains("no keyword argument `environment`")
        );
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
        let names = |objects: &[ObjectRef]| -> Vec<String> {
            objects
                .iter()
                .map(|o| o.target().name.to_string())
                .collect()
        };
        assert_eq!(names(&program.modules), ["A", "B"]);
        assert_eq!(names(&program.service_programs), ["S"]);
    }

    #[test]
    fn defaults_come_before_targets() {
        let late = "`defaults` must be called before the targets it applies to";
        assert_eq!(
            error(r#"module("a", "a.rpgle"); defaults(library = "l");"#),
            late
        );
        // Whichever default it is, and whether or not the target uses it.
        assert_eq!(
            error(r#"module("a", "a.rpgle", library = "x"); defaults(program = {});"#),
            late
        );
        assert_eq!(
            error(r#"custom_action("a", "dltsplf"); defaults(library = "l");"#),
            late
        );
        // No default applies to an external object, and defaults can be set
        // by several calls.
        build(
            r#"external_service_program("s", library = "x");
               defaults(library = "l");
               defaults(rpgle = {});
               module("a", "a.rpgle");"#,
        );
    }

    #[test]
    fn defaults_are_kept_separately() {
        let build = build(
            r#"defaults(library = "pwlib", rpgle = {"tgtrls": "V7R4M0"}, program = {"actgrp": "*new"});
               program("main", "main.rpgle");"#,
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
            "`program` expects `bind[0]` to be module, service_program, custom_target or output, \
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
    fn bind_errors_for_custom_targets() {
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("t", "dtaara")]);
                   program("p", "p.rpgle", bind = [t]);"#
            ),
            "custom_target T creates no module or service program: its outputs need one, \
             such as object(\"t\", \"module\")"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("t", "pgm")]);
                   program("p", "p.rpgle", bind = [t[0]]);"#
            ),
            "<custom_target T>[0] is a pgm, not a module or service program"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("m", "module")]);
                   program("p", "p.rpgle", bind = [t, t[0]]);"#
            ),
            "<custom_target T>[0] is bound more than once"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("m", "module")]);
                   program("p", "p.rpgle", entry_module = t[0]);"#
            ),
            "<custom_target T>[0] is not bound to the program: add it to `bind`"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("s", "srvpgm"), object("m", "module")]);
                   program("p", "p.rpgle", bind = [t], entry_module = t[0]);"#
            ),
            "<custom_target T>[0] is a srvpgm, not a module"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("s", "srvpgm")]);
                   program("p", "p.rpgle", bind = [t], entry_module = t);"#
            ),
            "custom_target T creates no module"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("s", "srvpgm"),
                       object("a", "module"), object("b", "module")]);
                   program("p", "p.rpgle", bind = [t], entry_module = t);"#
            ),
            "custom_target T creates more than one module: name one, as in `[1]`"
        );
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
        assert!(program.modules[1].target().is_external());
        assert_eq!(program.modules[1].target().kind(), TargetKind::Module);
        assert!(program.service_programs[0].target().is_external());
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
    fn duplicates_with_default_library() {
        assert_eq!(
            error(
                r#"defaults(library = "x"); module("a", "a.rpgle");
                   module("a", "a.c", library = "X");"#
            ),
            "module `X/A` is already defined"
        );
        assert_eq!(
            error(
                r#"defaults(library = "l"); service_program("s", "s.rpgle");
                   external_service_program("s", library = "l");"#
            ),
            "service_program `L/S` is already defined"
        );
        assert_eq!(
            error(
                r#"defaults(library = "l"); display_file("f", "f.dspf");
                   custom_target("t", "x", outputs = [object("f", "file", library = "l")]);"#
            ),
            "file `L/F` is already defined"
        );
        assert_eq!(
            error(
                r#"defaults(library = "l");
                   custom_target("t", "x", outputs = [object("f", "file")]);
                   custom_action("t", "x", library = "l");"#
            ),
            "custom_action `L/T` is already defined"
        );
        // Within one custom target, with the default library or its own.
        for (defaults, own) in [
            (r#"defaults(library = "l");"#, ""),
            ("", r#"library = "l","#),
        ] {
            assert_eq!(
                error(&format!(
                    r#"{defaults} custom_target("t", "x", {own}
                        outputs = [object("f", "file"), object("f", "file", library = "l")]);"#
                )),
                r#"object("F", "file", library = "L") is given more than once"#
            );
        }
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
            "`program` expects `entry_module` to be string, module, custom_target or output, \
             found external service_program"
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
            assert!(
                Rc::ptr_eq(module(target).files[0].target(), file),
                "{target}"
            );
        }
        let Definition::BoundProgram(b) = &b.definition else {
            panic!("not a bound program");
        };
        assert!(Rc::ptr_eq(b.files[0].target(), file));
    }

    #[test]
    fn after_actions() {
        let build = build(
            r#"a = custom_action("schema", "runsqlstm");
               b = custom_action("views", "runsqlstm", after = [a]);
               module("m", "m.rpgle", after = [a]);
               program("p", "p.rpgle", "q.clle", after = [b, a]);
               bound_program("bp", "bp.rpgle", after = [a]);
               custom_target("t", "crtdtaara", outputs = [object("t", "dtaara")], after = [b]);"#,
        );
        let [a, b, m, p, q, _, bp, t] = build.targets() else {
            panic!("{:?}", build.targets())
        };
        assert!(Rc::ptr_eq(&module(m).after[0], a));
        // Implicit modules get the program's, in the order given.
        for target in [p, q] {
            let after = &module(target).after;
            assert!(
                Rc::ptr_eq(&after[0], b) && Rc::ptr_eq(&after[1], a),
                "{target}"
            );
        }
        let Definition::BoundProgram(bp) = &bp.definition else {
            panic!("not a bound program");
        };
        assert!(Rc::ptr_eq(&bp.after[0], a));
        let (Definition::CustomAction(b), Definition::CustomTarget(t)) =
            (&b.definition, &t.definition)
        else {
            panic!("not custom");
        };
        assert!(Rc::ptr_eq(&b.after[0], a));
        assert_eq!(t.after.len(), 1);
    }

    #[test]
    fn after_errors() {
        assert_eq!(
            error(
                r#"t = custom_target("t", "runsqlstm", outputs = [object("t", "file")]);
                   module("m", "m.rpgle", after = [t]);"#
            ),
            "custom_target T creates objects, so it can't be in `after`, which is for actions: \
             name the files it creates in `files`"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "crtdtaara", outputs = [object("t", "dtaara")]);
                   custom_action("a", "x", after = [t]);"#
            ),
            "custom_target T creates objects, so it can't be in `after`, which is for actions: \
             name it, or the objects it creates, in `inputs`"
        );
        assert_eq!(
            error(r#"a = custom_action("a", "x"); module("m", "m.rpgle", after = [a, a]);"#),
            "custom_action A is given more than once"
        );
        assert_eq!(
            error(r#"d = display_file("d", "d.dspf"); module("m", "m.rpgle", after = [d]);"#),
            "`module` expects `after[0]` to be custom_action, found display_file target"
        );
        assert_eq!(
            error(
                r#"a = custom_action("a", "x"); p = program("p", "p.rpgle");
                   command("c", "c.cmd", program = p, after = [a]);"#
            ),
            "`command` has no keyword argument `after`"
        );
    }

    #[test]
    fn custom_target_outputs() {
        let (build, out) = run(
            r#"t = custom_target("schema", "runsqlstm", library = "data",
                   outputs = [object("category", "file"), object("counter", "dtaara"),
                              object("Item", "file", library = "other")]);
               println(t, t[0], t[2].type_name(), t[1] == t[1], t[1] == t[0]);
               println(object("x", "msgf", library = "l"));
               module("m", "m.rpgle", files = [t]);
               module("n", "n.rpgle", files = [t[2]]);"#,
        )
        .unwrap();
        assert_eq!(
            out,
            "<custom_target DATA/SCHEMA> <custom_target DATA/SCHEMA>[0] output true false\n\
             object(\"X\", \"msgf\", library = \"L\")\n"
        );
        let [t, m, n] = build.targets() else {
            panic!("{:?}", build.targets())
        };
        assert_eq!(
            t.outputs()[2],
            ObjectDecl {
                name: "ITEM".into(),
                ty: ObjectType::FILE,
                lib: Some("OTHER".into())
            }
        );
        // The target itself means all of its files.
        let files: Vec<_> = module(m).files.iter().map(ToString::to_string).collect();
        assert_eq!(
            files,
            [
                "<custom_target DATA/SCHEMA>[0]",
                "<custom_target DATA/SCHEMA>[2]"
            ]
        );
        assert_eq!(
            module(n).files[0].to_string(),
            "<custom_target DATA/SCHEMA>[2]"
        );
    }

    #[test]
    fn custom_target_inputs() {
        let build = build(
            r#"t = custom_target("t", "runsqlstm",
                   outputs = [object("a", "file"), object("b", "file")]);
               one = custom_target("one", "crtdtaara", outputs = [object("one", "dtaara")]);
               sql = stream_file("g.sql");
               custom_action("g", "grtobjaut", inputs = [t[1], one, sql],
                   parameters = {"obj": [t[1], one], "f": sql});
               custom_action("h", "x", inputs = [t, one[0]], parameters = {"a": t[0], "b": one});"#,
        );
        let Definition::CustomAction(g) = &build.targets()[2].definition else {
            panic!("not an action");
        };
        let inputs: Vec<_> = g
            .inputs
            .iter()
            .map(|input| match input {
                Argument::Object(object) => object.to_string(),
                Argument::StreamFile(path) => path.display().to_string(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            inputs,
            ["<custom_target T>[1]", "<custom_target ONE>", "g.sql"]
        );
    }

    #[test]
    fn object_errors() {
        assert_eq!(
            error(r#"object("x", "*file");"#),
            r#""*file" is not an object type: write the type as "file", not "*file""#
        );
        assert_eq!(
            error(r#"object("x", "table");"#),
            r#""table" is not an object type: an SQL table is a "file", and *TBL a "tbl""#
        );
        assert_eq!(
            error(r#"object("x", "data_area");"#),
            r#""data_area" is not an object type: types are written as CL names them without the `*`, such as "file", "dtaara" or "msgf""#
        );
        assert_eq!(
            error(r#"object("too_long_name", "file");"#),
            "`too_long_name` is not a valid object name: it is longer than 10 characters"
        );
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
            "<display_file D> is given more than once"
        );
        assert_eq!(
            error(r#"m = module("m", "m.rpgle"); module("n", "n.rpgle", files = [m]);"#),
            "`module` expects `files[0]` to be display_file, custom_target or output, found module target"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "crtdtaara", outputs = [object("t", "dtaara")]);
                   display_file("d", "d.dspf", files = [t]);"#
            ),
            "custom_target T creates no file: its outputs need one, such as object(\"t\", \"file\")"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "runsqlstm", outputs = [object("t", "file")]);
                   display_file("d", "d.dspf", after = [t]);"#
            ),
            "custom_target T creates objects, so it can't be in `after`, which is for actions: \
             name the files it creates in `files`"
        );
        assert_eq!(
            error(r#"external_module("m", library = "l", files = []);"#),
            "`external_module` has no keyword argument `files`"
        );
        assert_eq!(
            error(r#"d = display_file("d", "d.dspf"); defaults(files = [d]);"#),
            "`defaults` has no keyword argument `files`"
        );
    }

    #[test]
    fn custom_target_errors() {
        assert_eq!(
            error(r#"custom_target("t", "run sql", outputs = [object("t", "file")]);"#),
            "`run sql` is not a valid command name: it may only contain letters, digits, `$`, `#`, `@` and `_`"
        );
        assert_eq!(
            error(r#"custom_target("t", "x");"#),
            "`custom_target` requires the keyword argument `outputs`"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", outputs = []);"#),
            "a custom target must create at least one object: for a command that creates none, \
             use `custom_action`"
        );
        assert_eq!(
            error(r#"custom_target("t", "x", outputs = ["t"]);"#),
            "`custom_target` expects `outputs[0]` to be object, found string"
        );
        assert_eq!(
            error(r#"custom_action("t", "x", outputs = [object("t", "file")]);"#),
            "`custom_action` has no keyword argument `outputs`"
        );
        assert_eq!(
            error(
                r#"custom_target("t", "x", outputs = [object("t", "file"), object("T", "file")]);"#
            ),
            "object(\"T\", \"file\") is given more than once"
        );
        assert_eq!(
            error(r#"custom_action("t", "x", parameters = {"a": 1, "A": 2});"#),
            "`A` is given more than once (parameter names ignore case)"
        );
        assert_eq!(
            error(r#"custom_action("t", "x", parameters = {"text": "two words"});"#),
            "invalid value for `TEXT`: \"two words\" contains whitespace; use quoted(...) for text, \
             or an array for a list"
        );
        assert_eq!(
            error(
                r#"a = custom_action("a", "x"); custom_action("t", "x", parameters = {"obj": a});"#
            ),
            "invalid value for `OBJ`: custom_action A is an action, which creates no object to name"
        );
        assert_eq!(
            error(r#"a = custom_action("a", "x"); custom_action("t", "x", inputs = [a]);"#),
            "custom_action A can't be an input, as running an action never runs anything else \
             again: name it in `after` to run it first"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("a", "file"), object("b", "file")]);
                   custom_action("g", "x", inputs = [t], parameters = {"obj": t});"#
            ),
            "invalid value for `OBJ`: custom_target T creates 2 objects: name one, as in `[0]` \
             for object(\"A\", \"file\")"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("a", "file"), object("b", "file")]);
                   custom_action("g", "x", inputs = [t[0]], parameters = {"obj": t[1]});"#
            ),
            "invalid value for `OBJ`: <custom_target T>[1] isn't in `inputs`: list everything the \
             command uses there"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("a", "file")]);
                   custom_action("g", "x", inputs = [t[0], t]);"#
            ),
            "<custom_target T>[0] is given along with <custom_target T>, which includes it"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("a", "file")]);
                   custom_action("g", "x", inputs = [t[0], t[0]]);"#
            ),
            "<custom_target T>[0] is given more than once"
        );
        assert_eq!(
            error(
                r#"m = module("m", "m.rpgle", library = "l");
                   custom_action("t", "x", parameters = {"obj": [m]});"#
            ),
            "invalid value for `OBJ`: <module L/M> isn't in `inputs`: list everything the \
             command uses there"
        );
        assert_eq!(
            error(r#"custom_action("t", "x", parameters = {"f": stream_file("a.sql")});"#),
            "invalid value for `F`: stream_file(\"a.sql\") isn't in `inputs`: list everything \
             the command uses there"
        );
        assert_eq!(
            error(r#"custom_action("t", "x", inputs = [stream_file("a"), stream_file("./a")]);"#),
            "stream_file(\"a\") is given more than once"
        );
        assert_eq!(
            error(r#"custom_action("t", "x", parameters = {"obj": [[]]});"#),
            "invalid value for `OBJ`: a list can't be empty"
        );
        assert_eq!(
            error(r#"custom_action("t", "x", parameters = {"obj": {}});"#),
            "`custom_action` expects `parameters[\"obj\"]` to be parameter value, found dict"
        );
        assert_eq!(
            error(r#"custom_action("t", "x", inputs = ["a.sql"]);"#),
            "`custom_action` expects `inputs[0]` to be target or output or stream_file, found string"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("t", "dtaara")]);
                   module("m", "m.rpgle", files = [t]);"#
            ),
            "custom_target T creates no file: its outputs need one, such as object(\"t\", \"file\")"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("a", "file"), object("b", "dtaara")]);
                   module("m", "m.rpgle", files = [t[1]]);"#
            ),
            "<custom_target T>[1] is a dtaara, not a file"
        );
        assert_eq!(
            error(
                r#"t = custom_target("t", "x", outputs = [object("a", "file")]);
                   module("m", "m.rpgle", files = [t, t[0]]);"#
            ),
            "<custom_target T>[0] is given more than once"
        );
        assert_eq!(
            error(r#"t = custom_target("t", "x", outputs = [object("a", "file")]); t[1];"#),
            "index 1 is out of bounds for custom_target T, which creates 1 object"
        );
        assert_eq!(
            error(r#"t = custom_target("t", "x", outputs = [object("a", "file")]); t[0] = 1;"#),
            "expected array or dict, found target"
        );
        assert_eq!(
            error(r#"d = display_file("d", "d.dspf"); d[0];"#),
            "expected array, dict or custom_target, found target"
        );
        // Objects are checked against every target's.
        assert_eq!(
            error(
                r#"custom_target("t", "x", outputs = [object("t", "file")]);
                   display_file("t", "t.dspf");"#
            ),
            "display_file `T` is already defined"
        );
        assert_eq!(
            error(
                r#"display_file("d", "d.dspf");
                   custom_target("t", "x", outputs = [object("d", "file")]);"#
            ),
            "file `D` is already defined"
        );
        assert_eq!(
            error(
                r#"custom_target("t", "x", outputs = [object("a", "file")]);
                   custom_action("T", "x");"#
            ),
            "custom_action `T` is already defined"
        );
        // A custom target's name only identifies it.
        build(
            r#"display_file("t", "t.dspf");
               custom_target("t", "x", outputs = [object("a", "file")]);"#,
        );
        assert_eq!(error(r#"stream_file("");"#), "a path can't be empty");
    }
}
