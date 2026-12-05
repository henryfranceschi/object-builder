//! Lowering: turns the targets the build files define into a build graph
//! that backends can run without knowing the build language.
//!
//! This is where defaults are applied: every target gets a library, and its
//! options are the defaults for its command overridden parameter by
//! parameter by its own. The defaults of a build file included with `subdir`
//! override its includer's in the same way. Each target becomes one step,
//! which runs one complete CL command.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::cl::{self, ClValue, Command, Language, Options};
use crate::diagnostic::Diagnostic;
use crate::interpreter::target::{Definition, Target, TargetKind};
use crate::interpreter::{Build, ScopeId};
use crate::source::Span;

/// What a build creates, and how: steps in an order where each comes after
/// the steps it depends on.
#[derive(Debug)]
pub struct Graph {
    pub steps: Vec<Step>,
    /// The objects the steps use that the build doesn't create, in the order
    /// they were defined.
    pub externals: Vec<External>,
    /// A group for each directory included with `subdir`, in the order they
    /// were included.
    pub groups: Vec<Group>,
}

/// The steps for the targets defined in a directory's build file, and in
/// the build files it includes.
#[derive(Debug, PartialEq, Eq)]
pub struct Group {
    /// The directory, relative to the root build file's.
    pub dir: PathBuf,
    /// Indices into [`Graph::steps`], in order.
    pub steps: Vec<usize>,
}

/// An object a step uses that the build doesn't create.
#[derive(Debug)]
pub struct External {
    pub object: Object,
    /// Its first definition in a build file.
    pub span: Span,
}

/// What a step uses: the object of another step, or an external one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// An index into [`Graph::steps`].
    Step(usize),
    /// An index into [`Graph::externals`].
    External(usize),
}

impl Graph {
    /// The object `input` names.
    pub fn object(&self, input: Input) -> &Object {
        match input {
            Input::Step(i) => &self.steps[i].object,
            Input::External(i) => &self.externals[i].object,
        }
    }
}

/// Creating one object by running one CL command.
#[derive(Debug)]
pub struct Step {
    pub object: Object,
    pub command: Invocation,
    /// The source stream file the command reads, if any: the source a
    /// module is compiled from, or a service program's binder source.
    pub source: Option<PathBuf>,
    /// The member to copy `source` to before running the command, for a
    /// command that can't read stream files. It is in QTEMP, so the copy and
    /// the command must run in the same job.
    pub source_member: Option<Member>,
    /// The objects this one uses, in the order the command names them.
    pub inputs: Vec<Input>,
    /// Objects that must exist before this one is created, but whose
    /// changes don't affect it, such as the programs a command names.
    pub order_only: Vec<Input>,
    /// The member the compiler writes events to, if the command compiles:
    /// the build reads it for included files and diagnostics.
    pub events: Option<Member>,
    /// The target's definition in the build file.
    pub span: Span,
}

/// The type of an object the build creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectType {
    Module,
    Program,
    ServiceProgram,
    Command,
    File,
}

impl ObjectType {
    /// The object type, as in `*MODULE`.
    pub const fn as_str(self) -> &'static str {
        match self {
            ObjectType::Module => "*MODULE",
            ObjectType::Program => "*PGM",
            ObjectType::ServiceProgram => "*SRVPGM",
            ObjectType::Command => "*CMD",
            ObjectType::File => "*FILE",
        }
    }

    /// The extension of the object in IFS paths, as in `X.MODULE`.
    fn extension(self) -> &'static str {
        &self.as_str()[1..]
    }
}

impl From<TargetKind> for ObjectType {
    fn from(kind: TargetKind) -> Self {
        match kind {
            TargetKind::Module => ObjectType::Module,
            TargetKind::Program | TargetKind::BoundProgram => ObjectType::Program,
            TargetKind::ServiceProgram => ObjectType::ServiceProgram,
            TargetKind::Command => ObjectType::Command,
            TargetKind::DisplayFile => ObjectType::File,
        }
    }
}

/// An object in a library.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Object {
    pub lib: Rc<str>,
    pub name: Rc<str>,
    pub ty: ObjectType,
}

impl Object {
    /// The object's path in the IFS, e.g. `/QSYS.LIB/PWLIB.LIB/PW_SRV.MODULE`.
    pub fn path(&self) -> String {
        format!(
            "/QSYS.LIB/{}.LIB/{}.{}",
            self.lib,
            self.name,
            self.ty.extension()
        )
    }

    /// The qualified name, as CL takes it.
    fn qualified(&self) -> ClValue {
        ClValue::Raw(self.to_string().into())
    }

    /// The name qualified with `*LIBL`, to find the object through the
    /// library list when it is used rather than in its library.
    fn libl(&self) -> ClValue {
        ClValue::Raw(format!("*LIBL/{}", self.name).into())
    }
}

/// Displays the qualified name, e.g. `PWLIB/PW_SRV`.
impl fmt::Display for Object {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.lib, self.name)
    }
}

/// A member of a physical file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub lib: Rc<str>,
    pub file: &'static str,
    pub name: Rc<str>,
}

impl Member {
    /// The member's path in the IFS, e.g.
    /// `/QSYS.LIB/PWLIB.LIB/EVFEVENT.FILE/PW_SRV.MBR`.
    pub fn path(&self) -> String {
        format!(
            "/QSYS.LIB/{}.LIB/{}.FILE/{}.MBR",
            self.lib, self.file, self.name
        )
    }
}

/// A CL command with all its parameters.
#[derive(Debug)]
pub struct Invocation {
    pub command: &'static Command,
    /// Parameters in the order they are written: the ones the build manages,
    /// then the options by name.
    pub params: Vec<(Rc<str>, ClValue)>,
}

/// Writes the command as CL, e.g. `CRTPGM PGM(PWLIB/MAIN) MODULE(PWLIB/MAIN)`.
impl fmt::Display for Invocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.command.name)?;
        for (param, value) in &self.params {
            write!(f, " {param}({value})")?;
        }
        Ok(())
    }
}

/// Lowers `build`, resolving relative paths against the directory of the
/// build file they were given in, which for the root build file is
/// `source_dir`.
///
/// Reports every problem found rather than stopping at the first.
pub fn lower(build: &Build, source_dir: &Path) -> Result<Graph, Vec<Diagnostic>> {
    let mut lowering = Lowering {
        build,
        source_dir,
        steps: Vec::new(),
        externals: Vec::new(),
        scopes: Vec::new(),
        indices: HashMap::new(),
        defined: HashMap::new(),
        errors: Vec::new(),
    };
    for target in build.targets() {
        lowering.target(target);
    }
    if !lowering.errors.is_empty() {
        return Err(lowering.errors);
    }

    let mut groups: Vec<Group> = build
        .scopes()
        .map(|(_, scope)| Group {
            dir: scope.dir.clone(),
            steps: Vec::new(),
        })
        .collect();
    for (index, &scope) in lowering.scopes.iter().enumerate() {
        for (id, _) in build.scope_chain(scope) {
            groups[id.index()].steps.push(index);
        }
    }
    // The root's group would be every step.
    groups.remove(ScopeId::ROOT.index());
    Ok(Graph {
        steps: lowering.steps,
        externals: lowering.externals,
        groups,
    })
}

struct Lowering<'a> {
    build: &'a Build,
    source_dir: &'a Path,
    steps: Vec<Step>,
    externals: Vec<External>,
    /// The scope of the target of each step.
    scopes: Vec<ScopeId>,
    /// The step or external object of each target lowered so far, by
    /// address.
    indices: HashMap<*const Target, Input>,
    /// The definition of each object, to reject duplicates that only show
    /// once the default library is applied.
    defined: HashMap<Object, Span>,
    errors: Vec<Diagnostic>,
}

impl<'a> Lowering<'a> {
    fn target(&mut self, target: &Rc<Target>) {
        let Some(object) = self.object(target) else {
            return;
        };
        if let Some(&first) = self.defined.get(&object) {
            self.errors.push(
                Diagnostic::error(
                    target.span,
                    format!(
                        "{} `{object}` is already defined (with the default library)",
                        target.kind()
                    ),
                )
                .with_label(first, "first defined here"),
            );
            return;
        }
        self.defined.insert(object.clone(), target.span);

        let step = match &target.definition {
            Definition::External(_) => {
                let input = Input::External(self.externals.len());
                self.indices.insert(Rc::as_ptr(target), input);
                self.externals.push(External {
                    object,
                    span: target.span,
                });
                return;
            }
            Definition::Module(module) | Definition::BoundProgram(module) => {
                // A bound program takes the defaults for its language's
                // modules, as its command takes the same parameters.
                let defaults = module.language.command();
                let (command, name_param, objtype) = match target.kind() {
                    TargetKind::Module => (defaults, "MODULE", "*MODULE"),
                    _ => (module.language.bound_command(), "PGM", "*PGM"),
                };
                let Some(inputs) = self.inputs(&module.files) else {
                    return;
                };
                let source = self.resolve(target.scope, &module.source);
                let mut params = match module.language {
                    Language::Sqlrpgle => vec![
                        param("OBJ", object.qualified()),
                        param("OBJTYPE", raw(objtype)),
                    ],
                    _ => vec![param(name_param, object.qualified())],
                };
                params.push(param("SRCSTMF", self.path(&source)));
                let dirs = if command.include_dirs || command.compileopt_include_dirs {
                    self.include_dirs(target.scope, &module.include_dirs)
                } else {
                    Vec::new()
                };
                if command.include_dirs && !dirs.is_empty() {
                    params.push(param("INCDIR", ClValue::List(dirs.clone())));
                }
                let mut options = self.options(target.scope, defaults, command, &module.options);
                if command.compileopt_include_dirs && !dirs.is_empty() {
                    add_compileopt_incdir(&mut options, &dirs);
                }
                params.append(&mut options);
                Step {
                    events: Some(Member {
                        lib: object.lib.clone(),
                        file: "EVFEVENT",
                        name: object.name.clone(),
                    }),
                    object,
                    command: Invocation { command, params },
                    source: Some(source),
                    source_member: None,
                    inputs,
                    order_only: Vec::new(),
                    span: target.span,
                }
            }
            Definition::Program(program) | Definition::ServiceProgram(program) => {
                let (command, name_param) = match target.kind() {
                    TargetKind::Program => (&cl::CRTPGM, "PGM"),
                    _ => (&cl::CRTSRVPGM, "SRVPGM"),
                };
                // A target can only use targets defined before it, which have
                // been lowered already, unless they failed and were reported.
                let mut inputs = Vec::new();
                let mut objects = |targets: &[Rc<Target>]| {
                    let mut objects = Vec::new();
                    for target in targets {
                        let &input = self.indices.get(&Rc::as_ptr(target))?;
                        inputs.push(input);
                        objects.push(self.object_of(input).qualified());
                    }
                    Some(objects)
                };
                let Some(modules) = objects(&program.modules) else {
                    return;
                };
                let Some(srvpgms) = objects(&program.service_programs) else {
                    return;
                };
                let entry_module = program.entry_module.as_ref().map(|entry| {
                    let i = program.modules.iter().position(|m| Rc::ptr_eq(m, entry));
                    modules[i.expect("the entry module is one of the program's")].clone()
                });
                let mut params = vec![
                    param(name_param, object.qualified()),
                    param("MODULE", ClValue::List(modules)),
                ];
                if !srvpgms.is_empty() {
                    // Each service program is an element of its own, which
                    // could also give its activation.
                    let srvpgms = srvpgms.into_iter().map(|s| ClValue::List(vec![s]));
                    params.push(param("BNDSRVPGM", ClValue::List(srvpgms.collect())));
                }
                if let Some(entry_module) = entry_module {
                    params.push(param("ENTMOD", entry_module));
                }
                let source = program
                    .binder_source
                    .as_ref()
                    .map(|path| self.resolve(target.scope, path));
                if target.kind() == TargetKind::ServiceProgram {
                    match &source {
                        Some(source) => {
                            params.push(param("EXPORT", raw("*SRCFILE")));
                            params.push(param("SRCSTMF", self.path(source)));
                        }
                        None => params.push(param("EXPORT", raw("*ALL"))),
                    }
                }
                params.extend(self.options(target.scope, command, command, &program.options));
                Step {
                    object,
                    command: Invocation { command, params },
                    source,
                    source_member: None,
                    inputs,
                    order_only: Vec::new(),
                    events: None,
                    span: target.span,
                }
            }
            Definition::Command(command) => {
                let programs = [
                    ("PGM", Some(&command.program)),
                    ("VLDCKR", command.validity_checker.as_ref()),
                    ("PMTOVRPGM", command.prompt_override.as_ref()),
                ];
                let source = self.resolve(target.scope, &command.source);
                let mut params = vec![
                    param("CMD", object.qualified()),
                    param("SRCSTMF", self.path(&source)),
                ];
                // The programs are named through the library list, so only
                // their existence matters, not their changes.
                let mut order_only = Vec::new();
                for (name, program) in programs {
                    let Some(program) = program else { continue };
                    let Some(&input) = self.indices.get(&Rc::as_ptr(program)) else {
                        return;
                    };
                    params.push(param(name, self.object_of(input).libl()));
                    if !order_only.contains(&input) {
                        order_only.push(input);
                    }
                }
                params.extend(self.options(
                    target.scope,
                    &cl::CRTCMD,
                    &cl::CRTCMD,
                    &command.options,
                ));
                Step {
                    events: Some(Member {
                        lib: object.lib.clone(),
                        file: "EVFEVENT",
                        name: object.name.clone(),
                    }),
                    object,
                    command: Invocation {
                        command: &cl::CRTCMD,
                        params,
                    },
                    source: Some(source),
                    source_member: None,
                    inputs: Vec::new(),
                    order_only,
                    span: target.span,
                }
            }
            Definition::DisplayFile(file) => {
                let source = self.resolve(target.scope, &file.source);
                // Each step runs in a job of its own, so the member's name
                // only has to be unique in the job.
                let member = Member {
                    lib: "QTEMP".into(),
                    file: "QDDSSRC",
                    name: object.name.clone(),
                };
                let mut params = vec![
                    param("FILE", object.qualified()),
                    param("SRCFILE", raw(&format!("{}/{}", member.lib, member.file))),
                    param("SRCMBR", raw(&member.name)),
                ];
                params.extend(self.options(
                    target.scope,
                    &cl::CRTDSPF,
                    &cl::CRTDSPF,
                    &file.options,
                ));
                Step {
                    events: Some(Member {
                        lib: object.lib.clone(),
                        file: "EVFEVENT",
                        name: object.name.clone(),
                    }),
                    object,
                    command: Invocation {
                        command: &cl::CRTDSPF,
                        params,
                    },
                    source: Some(source),
                    source_member: Some(member),
                    inputs: Vec::new(),
                    order_only: Vec::new(),
                    span: target.span,
                }
            }
        };
        self.indices
            .insert(Rc::as_ptr(target), Input::Step(self.steps.len()));
        self.steps.push(step);
        self.scopes.push(target.scope);
    }

    /// The steps or external objects of `targets`, or `None` if one of them
    /// failed to lower, which has been reported.
    fn inputs(&self, targets: &[Rc<Target>]) -> Option<Vec<Input>> {
        targets
            .iter()
            .map(|target| self.indices.get(&Rc::as_ptr(target)).copied())
            .collect()
    }

    /// The object of a step or external object lowered so far.
    fn object_of(&self, input: Input) -> &Object {
        match input {
            Input::Step(i) => &self.steps[i].object,
            Input::External(i) => &self.externals[i].object,
        }
    }

    /// The directory of the build file of `scope`.
    fn dir(&self, scope: ScopeId) -> PathBuf {
        self.source_dir.join(&self.build.scope(scope).dir)
    }

    /// `path`, as given in the build file of `scope`, resolved against that
    /// file's directory, without `.` components so the same directory is
    /// always written the same way. `..` is kept, since removing it could
    /// change which directory a symbolic link leads to.
    fn resolve(&self, scope: ScopeId, path: &str) -> PathBuf {
        self.dir(scope).join(path).components().collect()
    }

    /// The object `target` creates, in its own library or the default one.
    fn object(&mut self, target: &Target) -> Option<Object> {
        let lib = target.lib.clone().or_else(|| {
            self.build
                .scope_chain(target.scope)
                .find_map(|(_, scope)| scope.defaults.lib.as_ref())
                .map(|lib| lib.node.clone())
        });
        let Some(lib) = lib else {
            self.errors.push(Diagnostic::error(
                target.span,
                format!(
                    "{} `{}` has no library: give it one with `library = ...`, or set a \
                     default with `defaults(library = ...)`",
                    target.kind(),
                    target.name
                ),
            ));
            return None;
        };
        Some(Object {
            lib,
            name: target.name.clone(),
            ty: target.kind().into(),
        })
    }

    /// A path as a CL string.
    fn path(&self, path: &Path) -> ClValue {
        ClValue::Quoted(path.to_string_lossy().into())
    }

    /// A module's include directories followed by the default ones of each
    /// build file from its own outwards, each resolved against the directory
    /// of the build file that gave it, and each once, in search order.
    fn include_dirs(&self, scope: ScopeId, own: &[Rc<str>]) -> Vec<ClValue> {
        let defaults = self.build.scope_chain(scope).filter_map(|(id, scope)| {
            let dirs = scope.defaults.include_dirs.as_ref()?;
            Some((id, &dirs.node[..]))
        });
        let mut dirs: Vec<PathBuf> = Vec::new();
        for (id, given) in std::iter::once((scope, own)).chain(defaults) {
            for dir in given {
                let dir = self.resolve(id, dir);
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
        dirs.iter().map(|dir| self.path(dir)).collect()
    }

    /// The parameters for `command` from the defaults of each build file
    /// from the root inwards, then a target's `options`, each overriding the
    /// ones before, plus `*EVENTF` if the command compiles.
    ///
    /// The defaults are those set for `defaults_of`, which may be another
    /// command taking the same parameters, as a bound program takes its
    /// language's defaults for modules. Those `command` doesn't take are left
    /// out.
    fn options(
        &self,
        scope: ScopeId,
        defaults_of: &Command,
        command: &Command,
        options: &Options,
    ) -> Vec<(Rc<str>, ClValue)> {
        let chain: Vec<_> = self.build.scope_chain(scope).collect();
        let defaults = chain
            .iter()
            .rev()
            .filter_map(|(_, scope)| scope.defaults.options.get(defaults_of.name))
            .map(|defaults| &defaults.node);
        let mut merged = Options::new();
        for defaults in defaults {
            merged.extend(
                defaults
                    .iter()
                    .filter(|(param, _)| command.reserved(param).is_none())
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        }
        merged.extend(options.iter().map(|(k, v)| (k.clone(), v.clone())));
        if command.compiles {
            let option = merged.remove("OPTION");
            merged.insert("OPTION".into(), with_eventf(option));
        }
        merged.into_iter().collect()
    }
}

/// Adds `INCDIR(...)` to the COMPILEOPT of a precompiler, which it passes
/// on to the compiler. The precompiler's own INCDIR, for SQL includes, is
/// left to options. The options keep their order by name.
fn add_compileopt_incdir(options: &mut Vec<(Rc<str>, ClValue)>, dirs: &[ClValue]) {
    let incdir = format!("INCDIR({})", ClValue::List(dirs.to_vec()));
    let compileopt = match options.iter().position(|(p, _)| &**p == "COMPILEOPT") {
        Some(i) => &mut options[i].1,
        None => {
            let i = options.partition_point(|(p, _)| &**p < "COMPILEOPT");
            options.insert(i, param("COMPILEOPT", raw("*NONE")));
            &mut options[i].1
        }
    };
    *compileopt = match compileopt {
        ClValue::Quoted(given) => ClValue::Quoted(format!("{given} {incdir}").into()),
        // *NONE, as options only allow quoted strings otherwise.
        _ => ClValue::Quoted(incdir.into()),
    };
}

/// An OPTION value with `*EVENTF` added, unless it is already there.
fn with_eventf(option: Option<ClValue>) -> ClValue {
    let eventf = raw("*EVENTF");
    match option {
        None => eventf,
        Some(value) if value.contains_raw("*EVENTF") => value,
        Some(ClValue::List(mut items)) => {
            items.push(eventf);
            ClValue::List(items)
        }
        Some(value) => ClValue::List(vec![value, eventf]),
    }
}

fn param(name: &str, value: ClValue) -> (Rc<str>, ClValue) {
    (name.into(), value)
}

fn raw(value: &str) -> ClValue {
    ClValue::Raw(value.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Interpreter, parse};

    fn lower_src(src: &str) -> Result<Graph, Vec<String>> {
        let parsed = parse(src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let mut interpreter = Interpreter::new(std::io::sink());
        interpreter.run(&parsed.ast).unwrap();
        lower(interpreter.build(), Path::new("/home/me/proj"))
            .map_err(|errors| errors.into_iter().map(|d| d.message).collect())
    }

    fn commands(src: &str) -> Vec<String> {
        let graph = lower_src(src).unwrap();
        graph.steps.iter().map(|s| s.command.to_string()).collect()
    }

    #[test]
    fn program_with_defaults() {
        let graph = lower_src(
            r#"defaults(library = "pwlib", rpgle = {"dbgview": "*source", "tgtrls": "V7R4M0"},
                        service_program = {"actgrp": "*caller"});
               shared = module("shared", "src/shared.sqlrpgle", library = "other");
               service_program("srv", "main.rpgle", bind = [shared], rpgle = {"dbgview": "*all", "option": "*srcstmt"},
                      options = {"text": quoted("a service program")});"#,
        )
        .unwrap();
        let commands: Vec<_> = graph.steps.iter().map(|s| s.command.to_string()).collect();
        assert_eq!(
            commands,
            [
                "CRTSQLRPGI OBJ(OTHER/SHARED) OBJTYPE(*MODULE) \
                 SRCSTMF('/home/me/proj/src/shared.sqlrpgle') OPTION(*EVENTF)",
                "CRTRPGMOD MODULE(PWLIB/MAIN) SRCSTMF('/home/me/proj/main.rpgle') \
                 DBGVIEW(*all) OPTION(*srcstmt *EVENTF) TGTRLS(V7R4M0)",
                "CRTSRVPGM SRVPGM(PWLIB/SRV) MODULE(PWLIB/MAIN OTHER/SHARED) EXPORT(*ALL) \
                 ACTGRP(*caller) TEXT('a service program')",
            ]
        );
        let srv = &graph.steps[2];
        assert_eq!(srv.inputs, [Input::Step(1), Input::Step(0)]);
        assert_eq!(srv.object.path(), "/QSYS.LIB/PWLIB.LIB/SRV.SRVPGM");
        assert_eq!(srv.events, None);
        let main = &graph.steps[1];
        assert_eq!(
            main.events.as_ref().map(Member::path).as_deref(),
            Some("/QSYS.LIB/PWLIB.LIB/EVFEVENT.FILE/MAIN.MBR")
        );
        assert_eq!(
            main.source.as_deref(),
            Some(Path::new("/home/me/proj/main.rpgle"))
        );
    }

    #[test]
    fn eventf_is_added_once() {
        assert_eq!(
            commands(
                r#"module("a", "/abs/a.c", library = "l", options = {"option": ["*show", "*eventf"]});
                   program("p", "p.clle", library = "l", options = {"option": "*dupproc"});
                   service_program("s", "s.rpgle", library = "l", options = {"option": "*dupproc"});"#
            ),
            [
                "CRTCMOD MODULE(L/A) SRCSTMF('/abs/a.c') OPTION(*show *eventf)",
                "CRTCLMOD MODULE(L/P) SRCSTMF('/home/me/proj/p.clle') OPTION(*EVENTF)",
                "CRTPGM PGM(L/P) MODULE(L/P) OPTION(*dupproc)",
                "CRTRPGMOD MODULE(L/S) SRCSTMF('/home/me/proj/s.rpgle') OPTION(*EVENTF)",
                "CRTSRVPGM SRVPGM(L/S) MODULE(L/S) EXPORT(*ALL) OPTION(*dupproc)",
            ]
        );
    }

    #[test]
    fn compileopt_include_dirs() {
        assert_eq!(
            commands(
                r#"defaults(library = "l", sqlrpgle = {"compileopt": quoted("TGTCCSID(1147)")});
                   module("a", "a.sqlrpgle", include_dirs = ["inc"]);
                   module("b", "b.sqlrpgle", include_dirs = ["inc"], options = {"compileopt": "*none", "incdir": quoted("/sql/inc")});
                   module("c", "c.sqlrpgle");"#
            ),
            [
                "CRTSQLRPGI OBJ(L/A) OBJTYPE(*MODULE) SRCSTMF('/home/me/proj/a.sqlrpgle') \
                 COMPILEOPT('TGTCCSID(1147) INCDIR(''/home/me/proj/inc'')') OPTION(*EVENTF)",
                "CRTSQLRPGI OBJ(L/B) OBJTYPE(*MODULE) SRCSTMF('/home/me/proj/b.sqlrpgle') \
                 COMPILEOPT('INCDIR(''/home/me/proj/inc'')') INCDIR('/sql/inc') OPTION(*EVENTF)",
                "CRTSQLRPGI OBJ(L/C) OBJTYPE(*MODULE) SRCSTMF('/home/me/proj/c.sqlrpgle') \
                 COMPILEOPT('TGTCCSID(1147)') OPTION(*EVENTF)",
            ]
        );
    }

    #[test]
    fn include_dirs() {
        assert_eq!(
            commands(
                r#"defaults(library = "l", include_dirs = ["inc", "/shared/inc"]);
                   module("a", "./a.rpgle", include_dirs = ["/shared/inc", "a/inc", "./inc/."]);
                   program("p", "p.sqlrpgle", "q.cblle", include_dirs = ["p/inc"]);
                   module("c", "c.c");"#
            ),
            [
                "CRTRPGMOD MODULE(L/A) SRCSTMF('/home/me/proj/a.rpgle') \
                 INCDIR('/shared/inc' '/home/me/proj/a/inc' '/home/me/proj/inc') OPTION(*EVENTF)",
                "CRTSQLRPGI OBJ(L/P) OBJTYPE(*MODULE) SRCSTMF('/home/me/proj/p.sqlrpgle') \
                 COMPILEOPT('INCDIR(''/home/me/proj/p/inc'' ''/home/me/proj/inc'' ''/shared/inc'')') \
                 OPTION(*EVENTF)",
                "CRTCBLMOD MODULE(L/Q) SRCSTMF('/home/me/proj/q.cblle') \
                 INCDIR('/home/me/proj/p/inc' '/home/me/proj/inc' '/shared/inc') OPTION(*EVENTF)",
                "CRTPGM PGM(L/P) MODULE(L/P L/Q)",
                "CRTCMOD MODULE(L/C) SRCSTMF('/home/me/proj/c.c') \
                 INCDIR('/home/me/proj/inc' '/shared/inc') OPTION(*EVENTF)",
            ]
        );
    }

    #[test]
    fn binding() {
        let graph = lower_src(
            r#"core = service_program("core", "core.rpgle", library = "corelib");
               util = service_program("util", "util.rpgle", bind = [core], library = "l");
               program("p", "p.rpgle", bind = [util, core], library = "l");"#,
        )
        .unwrap();
        let commands: Vec<_> = graph.steps.iter().map(|s| s.command.to_string()).collect();
        assert_eq!(
            commands,
            [
                "CRTRPGMOD MODULE(CORELIB/CORE) SRCSTMF('/home/me/proj/core.rpgle') OPTION(*EVENTF)",
                "CRTSRVPGM SRVPGM(CORELIB/CORE) MODULE(CORELIB/CORE) EXPORT(*ALL)",
                "CRTRPGMOD MODULE(L/UTIL) SRCSTMF('/home/me/proj/util.rpgle') OPTION(*EVENTF)",
                "CRTSRVPGM SRVPGM(L/UTIL) MODULE(L/UTIL) BNDSRVPGM((CORELIB/CORE)) EXPORT(*ALL)",
                "CRTRPGMOD MODULE(L/P) SRCSTMF('/home/me/proj/p.rpgle') OPTION(*EVENTF)",
                "CRTPGM PGM(L/P) MODULE(L/P) BNDSRVPGM((L/UTIL) (CORELIB/CORE))",
            ]
        );
        assert_eq!(graph.steps[3].inputs, [Input::Step(2), Input::Step(1)]);
        assert_eq!(
            graph.steps[5].inputs,
            [Input::Step(4), Input::Step(3), Input::Step(1)]
        );
    }

    /// The binder takes the entry procedure from the first module that has
    /// one and resolves imports in the order of MODULE then BNDSRVPGM, so the
    /// order given must be kept: sources, then the modules in `bind`, with
    /// service programs in the order they're given among them.
    #[test]
    fn binding_keeps_the_order_given() {
        let commands = commands(
            r#"defaults(library = "l");
               y = module("y", "y.rpgle");
               a = module("a", "a.rpgle");
               s2 = service_program("s2", "s2.rpgle");
               s1 = service_program("s1", "s1.rpgle");
               program("p", "z.rpgle", ["m.rpgle", "b.rpgle"], bind = [y, s2, a, s1]);"#,
        );
        assert_eq!(
            commands.last().unwrap(),
            "CRTPGM PGM(L/P) MODULE(L/Z L/M L/B L/Y L/A) BNDSRVPGM((L/S2) (L/S1))"
        );
    }

    #[test]
    fn entry_module() {
        let commands = commands(
            r#"defaults(library = "l");
               m = module("m", "m.rpgle");
               program("p1", "a.rpgle", "./src/b.rpgle", bind = [m], entry_module = "src//b.rpgle");
               program("p2", "c.rpgle", bind = [m], entry_module = m);
               program("p3", "d.rpgle");"#,
        );
        let programs: Vec<_> = commands
            .iter()
            .filter(|c| c.starts_with("CRTPGM"))
            .collect();
        assert_eq!(
            programs,
            [
                "CRTPGM PGM(L/P1) MODULE(L/A L/B L/M) ENTMOD(L/B)",
                "CRTPGM PGM(L/P2) MODULE(L/C L/M) ENTMOD(L/M)",
                "CRTPGM PGM(L/P3) MODULE(L/D)",
            ]
        );
    }

    #[test]
    fn bound_program() {
        let graph = lower_src(
            r#"defaults(library = "l", include_dirs = ["inc"],
                        rpgle = {"dbgview": "*source", "tgtrls": "V7R4M0"},
                        c = {"ppgenopt": "*none", "dbgview": "*all"},
                        sqlrpgle = {"cvtccsid": "*job"},
                        program = {"actgrp": "*new"});
               bound_program("r", "r.rpgle", options = {"dftactgrp": "*no", "tgtrls": "*current"});
               bound_program("s", "s.pgm.sqlrpgle");
               bound_program("c", "c.c");"#,
        )
        .unwrap();
        let commands: Vec<_> = graph.steps.iter().map(|s| s.command.to_string()).collect();
        // The language's defaults apply, except those the command doesn't
        // take (PPGENOPT); the program defaults don't.
        assert_eq!(
            commands,
            [
                "CRTBNDRPG PGM(L/R) SRCSTMF('/home/me/proj/r.rpgle') INCDIR('/home/me/proj/inc') \
                 DBGVIEW(*source) DFTACTGRP(*no) OPTION(*EVENTF) TGTRLS(*current)",
                "CRTSQLRPGI OBJ(L/S) OBJTYPE(*PGM) SRCSTMF('/home/me/proj/s.pgm.sqlrpgle') \
                 COMPILEOPT('INCDIR(''/home/me/proj/inc'')') CVTCCSID(*job) OPTION(*EVENTF)",
                "CRTBNDC PGM(L/C) SRCSTMF('/home/me/proj/c.c') INCDIR('/home/me/proj/inc') \
                 DBGVIEW(*all) OPTION(*EVENTF)",
            ]
        );
        let r = &graph.steps[0];
        assert_eq!(r.object.path(), "/QSYS.LIB/L.LIB/R.PGM");
        assert_eq!(
            r.events.as_ref().map(Member::path).as_deref(),
            Some("/QSYS.LIB/L.LIB/EVFEVENT.FILE/R.MBR")
        );
    }

    #[test]
    fn binder_source() {
        let files: HashMap<&str, &str> = HashMap::from([(
            "/home/me/proj/pw/ob.build",
            r#"service_program("s", "s.rpgle", library = "l", binder_source = "src/s.bnd");"#,
        )]);
        let parsed = parse(r#"subdir("pw");"#);
        let mut interpreter = Interpreter::new(std::io::sink())
            .root("/home/me/proj")
            .read_with(move |path| {
                let text = files
                    .get(path.to_str().unwrap())
                    .ok_or(std::io::ErrorKind::NotFound);
                Ok(text?.to_string())
            });
        interpreter.run(&parsed.ast).unwrap();
        let graph = lower(interpreter.build(), Path::new("/home/me/proj")).unwrap();
        let srvpgm = &graph.steps[1];
        // Resolved against the directory of the build file that gave it.
        assert_eq!(
            srvpgm.command.to_string(),
            "CRTSRVPGM SRVPGM(L/S) MODULE(L/S) EXPORT(*SRCFILE) \
             SRCSTMF('/home/me/proj/pw/src/s.bnd')"
        );
        assert_eq!(
            srvpgm.source.as_deref(),
            Some(Path::new("/home/me/proj/pw/src/s.bnd"))
        );
        assert_eq!(srvpgm.events, None);
    }

    #[test]
    fn subdir_defaults() {
        let files: HashMap<&str, &str> = HashMap::from([
            (
                "/home/me/proj/pw/ob.build",
                r#"defaults(library = "pwlib", include_dirs = ["inc"], rpgle = {"dbgview": "*all"});
                   module("a", "src/a.rpgle");
                   module("b", "b.rpgle", library = "x", include_dirs = ["own"],
                       options = {"tgtrls": "V7R5M0"});
                   subdir("sub");"#,
            ),
            (
                "/home/me/proj/pw/sub/ob.build",
                r#"module("c", "c.rpgle");"#,
            ),
        ]);
        let parsed = parse(
            r#"subdir("pw");
               # Set after the subdir call, which doesn't matter.
               defaults(library = "root", include_dirs = ["inc"],
                        rpgle = {"tgtrls": "V7R4M0", "dbgview": "*source"});
               module("r", "r.rpgle");"#,
        );
        let mut interpreter = Interpreter::new(std::io::sink())
            .root("/home/me/proj")
            .read_with(move |path| {
                let text = files
                    .get(path.to_str().unwrap())
                    .ok_or(std::io::ErrorKind::NotFound);
                Ok(text?.to_string())
            });
        interpreter.run(&parsed.ast).unwrap();
        let graph = lower(interpreter.build(), Path::new("/home/me/proj")).unwrap();
        let commands: Vec<_> = graph.steps.iter().map(|s| s.command.to_string()).collect();
        assert_eq!(
            commands,
            [
                "CRTRPGMOD MODULE(PWLIB/A) SRCSTMF('/home/me/proj/pw/src/a.rpgle') \
                 INCDIR('/home/me/proj/pw/inc' '/home/me/proj/inc') \
                 DBGVIEW(*all) OPTION(*EVENTF) TGTRLS(V7R4M0)",
                "CRTRPGMOD MODULE(X/B) SRCSTMF('/home/me/proj/pw/b.rpgle') \
                 INCDIR('/home/me/proj/pw/own' '/home/me/proj/pw/inc' '/home/me/proj/inc') \
                 DBGVIEW(*all) OPTION(*EVENTF) TGTRLS(V7R5M0)",
                "CRTRPGMOD MODULE(PWLIB/C) SRCSTMF('/home/me/proj/pw/sub/c.rpgle') \
                 INCDIR('/home/me/proj/pw/inc' '/home/me/proj/inc') \
                 DBGVIEW(*all) OPTION(*EVENTF) TGTRLS(V7R4M0)",
                "CRTRPGMOD MODULE(ROOT/R) SRCSTMF('/home/me/proj/r.rpgle') \
                 INCDIR('/home/me/proj/inc') DBGVIEW(*source) OPTION(*EVENTF) TGTRLS(V7R4M0)",
            ]
        );
        assert_eq!(
            graph.groups,
            [
                Group {
                    dir: "pw".into(),
                    steps: vec![0, 1, 2]
                },
                Group {
                    dir: "pw/sub".into(),
                    steps: vec![2]
                },
            ]
        );
    }

    #[test]
    fn errors() {
        assert_eq!(
            lower_src(r#"module("a", "a.rpgle"); program("p", "p.rpgle");"#).unwrap_err(),
            [
                "module `A` has no library: give it one with `library = ...`, or set a default \
                 with `defaults(library = ...)`",
                "module `P` has no library: give it one with `library = ...`, or set a default \
                 with `defaults(library = ...)`",
                "program `P` has no library: give it one with `library = ...`, or set a default \
                 with `defaults(library = ...)`",
            ]
        );
        assert_eq!(
            lower_src(r#"defaults(library = "x"); module("a", "a.rpgle"); module("a", "a.c", library = "X");"#)
                .unwrap_err(),
            ["module `X/A` is already defined (with the default library)"]
        );
    }

    #[test]
    fn external_objects() {
        let graph = lower_src(
            r#"defaults(library = "l");
               m = external_module("util", library = "vendor");
               s = external_service_program("qc2io", library = "qsys");
               own = service_program("own", "own.rpgle");
               program("p", "p.rpgle", bind = [s, m, own]);"#,
        )
        .unwrap();
        let commands: Vec<_> = graph.steps.iter().map(|s| s.command.to_string()).collect();
        assert_eq!(
            commands[3],
            "CRTPGM PGM(L/P) MODULE(L/P VENDOR/UTIL) BNDSRVPGM((QSYS/QC2IO) (L/OWN))"
        );
        let externals: Vec<_> = graph
            .externals
            .iter()
            .map(|e| e.object.to_string())
            .collect();
        assert_eq!(externals, ["VENDOR/UTIL", "QSYS/QC2IO"]);
        assert_eq!(
            graph.steps[3].inputs,
            [
                Input::Step(2),
                Input::External(0),
                Input::External(1),
                Input::Step(1)
            ]
        );
    }

    #[test]
    fn external_object_in_default_library() {
        assert_eq!(
            lower_src(
                r#"defaults(library = "l");
                   service_program("s", "s.rpgle");
                   external_service_program("s", library = "l");"#
            )
            .unwrap_err(),
            ["service_program `L/S` is already defined (with the default library)"]
        );
    }

    /// A command names its programs through the library list, and only
    /// needs them to exist.
    #[test]
    fn command() {
        let graph = lower_src(
            r#"defaults(library = "l", command = {"allow": "*all", "text": quoted("default")});
               p = program("run", "run.clle", library = "pgms");
               v = bound_program("chk", "chk.rpgle");
               command("cmd", "src/cmd.cmd", program = p, validity_checker = v, prompt_override = v,
                   options = {"text": quoted("my command"), "option": "*eventf"});"#,
        )
        .unwrap();
        let command = graph.steps.last().unwrap();
        assert_eq!(
            command.command.to_string(),
            "CRTCMD CMD(L/CMD) SRCSTMF('/home/me/proj/src/cmd.cmd') PGM(*LIBL/RUN) \
             VLDCKR(*LIBL/CHK) PMTOVRPGM(*LIBL/CHK) ALLOW(*all) OPTION(*eventf) \
             TEXT('my command')"
        );
        assert_eq!(command.object.path(), "/QSYS.LIB/L.LIB/CMD.CMD");
        assert_eq!(command.inputs, []);
        assert_eq!(command.order_only, [Input::Step(1), Input::Step(2)]);
        assert_eq!(
            command.events.as_ref().map(Member::path).as_deref(),
            Some("/QSYS.LIB/L.LIB/EVFEVENT.FILE/CMD.MBR")
        );
        assert_eq!(
            command.source.as_deref(),
            Some(Path::new("/home/me/proj/src/cmd.cmd"))
        );
    }

    #[test]
    fn display_file() {
        let graph = lower_src(
            r#"defaults(library = "l", display_file = {"rstdsp": "*yes", "option": "*src"});
               d = display_file("screen", "src/screen.dspf", library = "files");
               module("m", "m.rpgle", files = [d]);"#,
        )
        .unwrap();
        let file = &graph.steps[0];
        assert_eq!(
            file.command.to_string(),
            "CRTDSPF FILE(FILES/SCREEN) SRCFILE(QTEMP/QDDSSRC) SRCMBR(SCREEN) \
             OPTION(*src *EVENTF) RSTDSP(*yes)"
        );
        assert_eq!(file.object.path(), "/QSYS.LIB/FILES.LIB/SCREEN.FILE");
        assert_eq!(
            file.source.as_deref(),
            Some(Path::new("/home/me/proj/src/screen.dspf"))
        );
        assert_eq!(
            file.source_member.as_ref().map(Member::path).as_deref(),
            Some("/QSYS.LIB/QTEMP.LIB/QDDSSRC.FILE/SCREEN.MBR")
        );
        assert_eq!(
            file.events.as_ref().map(Member::path).as_deref(),
            Some("/QSYS.LIB/FILES.LIB/EVFEVENT.FILE/SCREEN.MBR")
        );
        assert_eq!(graph.steps[1].inputs, [Input::Step(0)]);
        assert_eq!(graph.steps[1].source_member, None);
    }
}
