//! Lowering: turns the targets the build files define into a build graph
//! that backends can run without knowing the build language.
//!
//! This is where defaults are applied: every target gets a library, and its
//! options are the defaults for its command overridden parameter by
//! parameter by its own. The defaults of a build file included with `subdir`
//! override its includer's in the same way. Each target becomes one step,
//! which runs one complete CL command.

pub use crate::cl::ObjectType;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::cl::{self, ClValue, Command, Language, Options};
use crate::diagnostic::Diagnostic;
use crate::interpreter::target::{Argument, Custom, Definition, ObjectRef, Target, TargetKind};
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

/// What a step uses: the objects of another step, one of them, or an
/// external object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// Every object of a step, or an action: an index into
    /// [`Graph::steps`].
    Step(usize),
    /// One of the objects of a step: indices into [`Graph::steps`] and the
    /// step's objects.
    Object(usize, usize),
    /// An index into [`Graph::externals`].
    External(usize),
}

/// Running one CL command, which creates objects or, for an action, none.
#[derive(Debug)]
pub struct Step {
    /// The target's name, which for a builtin is its object's.
    pub name: Rc<str>,
    /// The target's library, the current library while the command runs.
    pub lib: Rc<str>,
    pub output: Output,
    pub command: Invocation,
    /// The source stream file the command reads, if any: the source a
    /// module is compiled from, or a service program's binder source.
    pub source: Option<PathBuf>,
    /// The member to copy `source` to before running the command, for a
    /// command that can't read stream files. It is in QTEMP, so the copy and
    /// the command must run in the same job.
    pub source_member: Option<Member>,
    /// Other stream files the command reads, such as those a custom
    /// target's parameters name.
    pub stream_files: Vec<PathBuf>,
    /// The objects this one uses, in the order the command names them.
    pub inputs: Vec<Input>,
    /// What must exist or have run before this, but whose changes don't
    /// affect it, such as the programs a command names, or actions in
    /// `after`.
    pub order_only: Vec<Input>,
    /// The member the compiler writes events to, if the command compiles:
    /// the build reads it for included files and diagnostics.
    pub events: Option<Member>,
    /// Whether the build checks that the command created or changed each of
    /// its objects, for a command it doesn't know: a custom target's.
    pub check_outputs: bool,
    /// Whether the command runs in a new job, as one that starts a PASE
    /// program must: a C++ compile, whose front end runs in PASE, or a
    /// custom target given `new_job = true`.
    pub new_job: bool,
    /// Environment variables to set in the command's job, by name: the
    /// defaults of each build file from the root inwards, then the
    /// target's own, each overriding the ones before.
    pub environment: Vec<(Rc<str>, Rc<str>)>,
    /// The target's definition in the build file.
    pub span: Span,
}

impl Step {
    /// The objects the step creates: one for a builtin, those a custom
    /// target lists, and none for an action.
    pub fn objects(&self) -> &[Object] {
        match &self.output {
            Output::Objects(objects) => objects,
            Output::Action => &[],
        }
    }

    /// The paths ninja knows the outputs by: the objects' IFS paths, or the
    /// action's stamp file, relative to the build directory.
    pub fn paths(&self) -> Vec<String> {
        match &self.output {
            Output::Objects(objects) => objects.iter().map(Object::path).collect(),
            Output::Action => vec![format!("actions/{}/{}", self.lib, self.name)],
        }
    }
}

/// Displays the target's qualified name, e.g. `PWLIB/PW_SRV`.
impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.lib, self.name)
    }
}

/// What a step makes: objects, or for an action that creates none, a stamp
/// file that `ob step` writes when the command succeeds, so ninja can tell
/// when it last ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// At least one.
    Objects(Vec<Object>),
    Action,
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
    pub fn qualified(&self) -> ClValue {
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
    /// The command's name, uppercased.
    pub name: Rc<str>,
    /// Parameters in the order they are written: the ones the build manages,
    /// then the options by name.
    pub params: Vec<(Rc<str>, ClValue)>,
}

/// Writes the command as CL, e.g. `CRTPGM PGM(PWLIB/MAIN) MODULE(PWLIB/MAIN)`.
impl fmt::Display for Invocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)?;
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
    errors: Vec<Diagnostic>,
}

impl<'a> Lowering<'a> {
    fn target(&mut self, target: &Rc<Target>) {
        let Some(lib) = self.library(target) else {
            return;
        };
        let objects: Vec<Object> = match target.object_type() {
            Some(ty) => vec![Object {
                lib: lib.clone(),
                name: target.name.clone(),
                ty,
            }],
            None => target
                .outputs()
                .iter()
                .map(|output| Object {
                    lib: output.lib.clone().unwrap_or_else(|| lib.clone()),
                    name: output.name.clone(),
                    ty: output.ty,
                })
                .collect(),
        };
        let step = match &target.definition {
            Definition::CustomTarget(custom) | Definition::CustomAction(custom) => {
                let output = match target.kind() {
                    TargetKind::CustomTarget => Output::Objects(objects),
                    _ => Output::Action,
                };
                self.custom(target, lib, custom, output)
            }
            _ => {
                let [object] =
                    <[Object; 1]>::try_from(objects).expect("builtins create one object");
                self.builtin(target, object)
            }
        };
        if let Some(mut step) = step {
            step.environment = self.environment(target);
            self.push(target, step);
        }
    }

    /// The step of a target the build has a builtin for, or `None` for an
    /// external object, or if a target it uses failed to lower, which has
    /// been reported.
    fn builtin(&mut self, target: &Rc<Target>, object: Object) -> Option<Step> {
        let lib = object.lib.clone();
        let name = object.name.clone();
        Some(match &target.definition {
            Definition::External(_) => {
                let input = Input::External(self.externals.len());
                self.indices.insert(Rc::as_ptr(target), input);
                self.externals.push(External {
                    object,
                    span: target.span,
                });
                return None;
            }
            Definition::Module(module) | Definition::BoundProgram(module) => {
                // A bound program takes the defaults for its language's
                // modules, as its command takes the same parameters.
                let defaults = module.language.command();
                let (command, name_param, objtype) = match target.kind() {
                    TargetKind::Module => (defaults, "MODULE", "*MODULE"),
                    _ => (module.language.bound_command(), "PGM", "*PGM"),
                };
                let inputs = self.objects(&module.files)?;
                let order_only = self.targets(&module.after)?;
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
                    name,
                    lib,
                    output: Output::Objects(vec![object]),
                    check_outputs: false,
                    // The C++ compiler's front end runs in PASE.
                    new_job: module.language == Language::Cpp,
                    environment: Vec::new(),
                    command: Invocation {
                        name: command.name.into(),
                        params,
                    },
                    source: Some(source),
                    source_member: None,
                    stream_files: Vec::new(),
                    inputs,
                    order_only,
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
                let module_inputs = self.objects(&program.modules)?;
                let srvpgm_inputs = self.objects(&program.service_programs)?;
                let qualified = |inputs: &[Input]| -> Vec<ClValue> {
                    inputs
                        .iter()
                        .map(|&i| self.object_of(i).qualified())
                        .collect()
                };
                let modules = qualified(&module_inputs);
                let srvpgms = qualified(&srvpgm_inputs);
                let entry_module = program.entry_module.as_ref().map(|entry| {
                    let entry = self
                        .input(entry)
                        .expect("its target lowered, as the program's");
                    let i = module_inputs.iter().position(|&m| m == entry);
                    modules[i.expect("the entry module is one of the program's")].clone()
                });
                let inputs: Vec<Input> = module_inputs.into_iter().chain(srvpgm_inputs).collect();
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
                    name,
                    lib,
                    output: Output::Objects(vec![object]),
                    check_outputs: false,
                    new_job: false,
                    environment: Vec::new(),
                    command: Invocation {
                        name: command.name.into(),
                        params,
                    },
                    source,
                    source_member: None,
                    stream_files: Vec::new(),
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
                    let &input = self.indices.get(&Rc::as_ptr(program))?;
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
                    name,
                    lib,
                    output: Output::Objects(vec![object]),
                    check_outputs: false,
                    new_job: false,
                    environment: Vec::new(),
                    command: Invocation {
                        name: cl::CRTCMD.name.into(),
                        params,
                    },
                    source: Some(source),
                    source_member: None,
                    stream_files: Vec::new(),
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
                let inputs = self.objects(&file.files)?;
                let order_only = self.targets(&file.after)?;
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
                    name,
                    lib,
                    output: Output::Objects(vec![object]),
                    check_outputs: false,
                    new_job: false,
                    environment: Vec::new(),
                    command: Invocation {
                        name: cl::CRTDSPF.name.into(),
                        params,
                    },
                    source: Some(source),
                    source_member: Some(member),
                    stream_files: Vec::new(),
                    inputs,
                    order_only,
                    span: target.span,
                }
            }
            Definition::CustomTarget(_) | Definition::CustomAction(_) => {
                unreachable!("custom targets aren't builtins")
            }
        })
    }

    fn push(&mut self, target: &Rc<Target>, step: Step) {
        self.indices
            .insert(Rc::as_ptr(target), Input::Step(self.steps.len()));
        self.steps.push(step);
        self.scopes.push(target.scope);
    }

    /// The step of a custom target or action, or `None` if a target it uses
    /// failed to lower, which has been reported.
    fn custom(
        &self,
        target: &Target,
        lib: Rc<str>,
        custom: &Custom,
        output: Output,
    ) -> Option<Step> {
        // The definition checked that each is given once.
        let mut inputs = Vec::new();
        let mut stream_files = Vec::new();
        for input in &custom.inputs {
            match input {
                Argument::Object(object) => inputs.push(self.input(object)?),
                Argument::StreamFile(path) => stream_files.push(self.source_dir.join(path)),
                Argument::Value(_) | Argument::List(_) => {
                    unreachable!("inputs are objects and stream files")
                }
            }
        }
        let params = custom
            .params
            .iter()
            .map(|(param, value)| (param.clone(), self.argument(value)))
            .collect();
        Some(Step {
            name: target.name.clone(),
            lib,
            output,
            command: Invocation {
                name: custom.command.clone(),
                params,
            },
            source: None,
            source_member: None,
            stream_files,
            inputs,
            order_only: self.targets(&custom.after)?,
            events: None,
            check_outputs: target.kind() == TargetKind::CustomTarget,
            new_job: custom.new_job,
            environment: Vec::new(),
            span: target.span,
        })
    }

    /// A custom target's parameter value as CL. Its objects have been
    /// lowered, as they are inputs.
    fn argument(&self, argument: &Argument) -> ClValue {
        match argument {
            Argument::Value(value) => value.clone(),
            Argument::Object(object) => {
                let input = self.input(object).expect("parameters name inputs");
                self.object_of(input).qualified()
            }
            Argument::StreamFile(path) => self.path(&self.source_dir.join(path)),
            Argument::List(items) => {
                ClValue::List(items.iter().map(|item| self.argument(item)).collect())
            }
        }
    }

    /// What `object` names in the graph, or `None` if its target failed to
    /// lower, which has been reported.
    fn input(&self, object: &ObjectRef) -> Option<Input> {
        let &input = self.indices.get(&Rc::as_ptr(object.target()))?;
        Some(match (object, input) {
            (ObjectRef::Output(_, index), Input::Step(step)) => Input::Object(step, *index),
            _ => input,
        })
    }

    /// What `objects` name, or `None` if one of their targets failed to
    /// lower, which has been reported.
    fn objects(&self, objects: &[ObjectRef]) -> Option<Vec<Input>> {
        objects.iter().map(|object| self.input(object)).collect()
    }

    /// The steps or external objects of `targets`, or `None` if one of them
    /// failed to lower, which has been reported.
    fn targets(&self, targets: &[Rc<Target>]) -> Option<Vec<Input>> {
        targets
            .iter()
            .map(|target| self.indices.get(&Rc::as_ptr(target)).copied())
            .collect()
    }

    /// The one object an input names: one of a step's, the object of a step
    /// that creates one, or an external object.
    fn object_of(&self, input: Input) -> &Object {
        match input {
            Input::Step(i) => match self.steps[i].objects() {
                [object] => object,
                objects => unreachable!("{} objects aren't one", objects.len()),
            },
            Input::Object(i, j) => &self.steps[i].objects()[j],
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

    /// The library of `target`: its own or the default one, or `None` if it
    /// has neither, which is reported.
    fn library(&mut self, target: &Target) -> Option<Rc<str>> {
        let lib = self.build.library(target);
        if lib.is_none() {
            self.errors
                .push(Diagnostic::error(target.span, target.no_library()));
        }
        lib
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

    /// The environment variables of `target`'s commands: the defaults of
    /// each build file from the root inwards, then its own, each overriding
    /// the ones before.
    fn environment(&self, target: &Target) -> Vec<(Rc<str>, Rc<str>)> {
        let chain: Vec<_> = self.build.scope_chain(target.scope).collect();
        let mut merged = BTreeMap::new();
        for (_, scope) in chain.iter().rev() {
            if let Some(defaults) = &scope.defaults.environment {
                merged.extend(defaults.node.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        }
        merged.extend(
            target
                .environment
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        merged.into_iter().collect()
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
        assert_eq!(srv.paths()[0], "/QSYS.LIB/PWLIB.LIB/SRV.SRVPGM");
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

    /// A custom target's modules and service programs are bound like the
    /// build's own: all of them, in the order of its outputs, when it is
    /// given itself, and its module can be the entry module.
    #[test]
    fn binding_custom_targets() {
        let commands = commands(
            r#"defaults(library = "l");
               t = custom_target("t", "x", outputs = [object("s1", "srvpgm"),
                   object("m1", "module"), object("d", "dtaara"), object("m2", "module")]);
               u = custom_target("u", "x", outputs = [object("s2", "srvpgm", library = "v"),
                   object("m3", "module")]);
               program("p", "a.rpgle", bind = [u[1], t, u[0]], entry_module = t[3]);
               program("q", "b.rpgle", bind = [u], entry_module = u);"#,
        );
        let programs: Vec<_> = commands
            .iter()
            .filter(|c| c.starts_with("CRTPGM"))
            .collect();
        assert_eq!(
            programs,
            [
                "CRTPGM PGM(L/P) MODULE(L/A L/M3 L/M1 L/M2) BNDSRVPGM((L/S1) (V/S2)) ENTMOD(L/M2)",
                "CRTPGM PGM(L/Q) MODULE(L/B L/M3) BNDSRVPGM((V/S2)) ENTMOD(L/M3)",
            ]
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
        assert_eq!(r.paths()[0], "/QSYS.LIB/L.LIB/R.PGM");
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
    fn new_job() {
        let graph = lower_src(
            r#"defaults(library = "l");
               module("m", "m.cpp");
               bound_program("b", "b.cpp");
               program("p", "p.c", "q.cpp");
               custom_action("pase", "call", new_job = true);
               custom_action("ile", "dspjob", new_job = false);
               custom_target("t", "crtdtaara", outputs = [object("t", "dtaara")]);"#,
        )
        .unwrap();
        let new_jobs: Vec<_> = graph
            .steps
            .iter()
            .map(|step| (step.name.to_string(), step.new_job))
            .collect();
        let expected = [
            ("M", true),
            ("B", true),
            ("P", false),
            ("Q", true),
            ("P", false),
            ("PASE", true),
            ("ILE", false),
            ("T", false),
        ];
        assert_eq!(
            new_jobs,
            expected.map(|(name, new_job)| (name.to_owned(), new_job))
        );
    }

    #[test]
    fn environment() {
        let files: HashMap<&str, &str> = HashMap::from([(
            "/home/me/proj/pw/ob.build",
            r#"defaults(environment = {"B": "pw", "C": "pw"});
               program("p", "p.rpgle", environment = {"C": "own", "D": "own"});"#,
        )]);
        let parsed = parse(
            r#"defaults(library = "l", environment = {"A": "root", "B": "root"});
               m = module("m", "m.rpgle");
               subdir("pw");
               external_module("x", library = "v");
               custom_target("t", "crtdtaara", outputs = [object("t", "dtaara")],
                   environment = {"A": ""});"#,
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
        let environments: Vec<(String, Vec<String>)> = graph
            .steps
            .iter()
            .map(|step| {
                let variables = step.environment.iter().map(|(k, v)| format!("{k}={v}"));
                (step.to_string(), variables.collect())
            })
            .collect();
        let all = |vars: &[&str]| vars.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            environments,
            [
                ("L/M".to_owned(), all(&["A=root", "B=root"])),
                // A program's module gets the program's variables too.
                ("L/P".to_owned(), all(&["A=root", "B=pw", "C=own", "D=own"])),
                ("L/P".to_owned(), all(&["A=root", "B=pw", "C=own", "D=own"])),
                ("L/T".to_owned(), all(&["A=", "B=root"])),
            ]
        );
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
            r#"defaults(library = "root", include_dirs = ["inc"],
                        rpgle = {"tgtrls": "V7R4M0", "dbgview": "*source"});
               subdir("pw");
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
        assert_eq!(command.paths()[0], "/QSYS.LIB/L.LIB/CMD.CMD");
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
        assert_eq!(file.paths()[0], "/QSYS.LIB/FILES.LIB/SCREEN.FILE");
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

    #[test]
    fn custom_target() {
        let graph = lower_src(
            r#"defaults(library = "l");
               srv = external_service_program("util", library = "vendor");
               sql = stream_file("sql/./customers.sql");
               tables = custom_target("customers", "runsqlstm",
                   inputs = [sql],
                   parameters = {"srcstmf": sql, "commit": "*none", "dftrdbcol": "l"},
                   outputs = [object("customers", "file"), object("orders", "file", library = "o")]);
               counter = custom_target("counter", "CRTDTAARA",
                   parameters = {"dtaara": "counter", "type": "*dec", "len": [15, 0]},
                   outputs = [object("counter", "dtaara")], library = "data");
               grant = custom_action("grant", "grtobjaut",
                   inputs = [srv, stream_file("grants.txt"), tables[1], counter],
                   parameters = {"obj": [srv, tables[1], counter], "objtype": "*srvpgm",
                                 "user": "rsmusers", "aut": "*use"});
               custom_action("after", "dspobjd", inputs = [tables], after = [grant]);
               module("m", "m.sqlrpgle", files = [tables]);"#,
        )
        .unwrap();
        let commands: Vec<_> = graph.steps.iter().map(|s| s.command.to_string()).collect();
        assert_eq!(
            commands,
            [
                "RUNSQLSTM COMMIT(*none) DFTRDBCOL(l) SRCSTMF('/home/me/proj/sql/customers.sql')",
                "CRTDTAARA DTAARA(counter) LEN(15 0) TYPE(*dec)",
                "GRTOBJAUT AUT(*use) OBJ(VENDOR/UTIL O/ORDERS DATA/COUNTER) OBJTYPE(*srvpgm) \
                 USER(rsmusers)",
                "DSPOBJD",
                "CRTSQLRPGI OBJ(L/M) OBJTYPE(*MODULE) SRCSTMF('/home/me/proj/m.sqlrpgle') \
                 OPTION(*EVENTF)",
            ]
        );
        let paths: Vec<_> = graph.steps.iter().map(Step::paths).collect();
        assert_eq!(
            paths,
            [
                vec![
                    "/QSYS.LIB/L.LIB/CUSTOMERS.FILE",
                    "/QSYS.LIB/O.LIB/ORDERS.FILE"
                ],
                vec!["/QSYS.LIB/DATA.LIB/COUNTER.DTAARA"],
                vec!["actions/L/GRANT"],
                vec!["actions/L/AFTER"],
                vec!["/QSYS.LIB/L.LIB/M.MODULE"],
            ]
        );
        let [tables, counter, grant, after, module] = &graph.steps[..] else {
            panic!();
        };
        assert_eq!(
            tables.stream_files,
            [Path::new("/home/me/proj/sql/customers.sql")]
        );
        assert!(tables.inputs.is_empty());
        // Only custom targets' objects are checked.
        assert!(tables.check_outputs && counter.check_outputs);
        assert!(!grant.check_outputs && !module.check_outputs);
        assert_eq!(counter.to_string(), "DATA/COUNTER");
        // In the order given.
        assert_eq!(
            grant.inputs,
            [Input::External(0), Input::Object(0, 1), Input::Step(1)]
        );
        assert_eq!(grant.stream_files, [Path::new("/home/me/proj/grants.txt")]);
        assert_eq!(after.inputs, [Input::Step(0)]);
        assert_eq!(after.order_only, [Input::Step(2)]);
        assert_eq!(module.inputs, [Input::Object(0, 0), Input::Object(0, 1)]);
    }

    #[test]
    fn compiles_after_actions() {
        let graph = lower_src(
            r#"defaults(library = "l");
               schema = custom_action("schema", "runsqlstm",
                   inputs = [stream_file("up.sql")],
                   parameters = {"srcstmf": stream_file("up.sql")});
               d = display_file("d", "d.dspf");
               module("m", "m.rpgle", files = [d], after = [schema]);
               program("p", "p.rpgle", after = [schema]);"#,
        )
        .unwrap();
        let [_, _, m, p, pgm] = &graph.steps[..] else {
            panic!("{:?}", graph.steps);
        };
        // Order-only: running the action again doesn't compile again.
        assert_eq!(m.inputs, [Input::Step(1)]);
        assert_eq!(m.order_only, [Input::Step(0)]);
        assert_eq!(p.order_only, [Input::Step(0)]);
        assert!(pgm.order_only.is_empty());
    }

    #[test]
    fn custom_target_names() {
        // A custom target's or action's name only identifies it, so it can be
        // an object's.
        assert!(
            lower_src(
                r#"defaults(library = "l");
                   display_file("f", "f.dspf");
                   custom_action("f", "dspobjd");
                   custom_target("d", "runsqlstm", outputs = [object("x", "file")]);
                   display_file("d", "d.dspf");"#
            )
            .is_ok()
        );
    }
}
