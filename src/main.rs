use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use object_builder::interpreter::option::{self, Options as BuildOptions};
use object_builder::lower::lower;
use object_builder::{
    Diagnostic, Interpreter, Source, Sources, formats, ninja, parse_file, signatures, stamp, step,
};

const USAGE: &str = concat!(
    "usage: ",
    env!("CARGO_BIN_NAME"),
    " [--dump-ast] [--dump-commands] [--options] [-o <build dir>]\n          [-D <name>=<value>]... [-U <name>]... <build file>\n       ",
    env!("CARGO_BIN_NAME"),
    " step ...\n       ",
    env!("CARGO_BIN_NAME"),
    " signatures ...\n       ",
    env!("CARGO_BIN_NAME"),
    " formats ..."
);

#[derive(Default)]
struct Options {
    dump_ast: bool,
    dump_commands: bool,
    /// Whether to list the build options.
    list_options: bool,
    /// Build options given with `-D`, in order.
    defines: Vec<(String, String)>,
    /// Build options given with `-U`, which go back to their defaults.
    undefines: Vec<String>,
    /// Where to write `build.ninja`.
    build_dir: Option<PathBuf>,
    build_file: Option<String>,
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("step") {
        args.next();
        return run_step(args);
    }
    if args.peek().map(String::as_str) == Some("signatures") {
        args.next();
        return run_stamp("signatures", signatures::USAGE, signatures::run, args);
    }
    if args.peek().map(String::as_str) == Some("formats") {
        args.next();
        return run_stamp("formats", formats::USAGE, formats::run, args);
    }

    let mut options = Options::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dump-ast" => options.dump_ast = true,
            "--dump-commands" => options.dump_commands = true,
            "--options" => options.list_options = true,
            "-D" | "-U" => match args.next() {
                Some(value) => {
                    if let Err(message) = options.add_option(&arg, value) {
                        return usage_error(&message);
                    }
                }
                None => return usage_error(&format!("`{arg}` needs a value")),
            },
            flag if flag.starts_with("-D") || flag.starts_with("-U") => {
                let (flag, value) = flag.split_at(2);
                if let Err(message) = options.add_option(flag, value.to_owned()) {
                    return usage_error(&message);
                }
            }
            "-o" => match args.next() {
                Some(dir) => options.build_dir = Some(dir.into()),
                None => return usage_error("`-o` needs a directory"),
            },
            flag if flag.starts_with('-') => {
                return usage_error(&format!("unknown option `{flag}`"));
            }
            _ if options.build_file.is_none() => options.build_file = Some(arg),
            _ => return usage_error(&format!("unexpected argument `{arg}`")),
        }
    }
    match build(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => ExitCode::FAILURE,
    }
}

impl Options {
    /// Adds `-D name=value` or `-U name`.
    fn add_option(&mut self, flag: &str, value: String) -> Result<(), String> {
        let check = |name: &str| {
            if option::is_valid_name(name) {
                Ok(())
            } else {
                Err(format!(
                    "`{flag} {value}`: `{name}` isn't a valid option name"
                ))
            }
        };
        if flag == "-U" {
            check(&value)?;
            self.undefines.push(value);
            return Ok(());
        }
        let Some((name, text)) = value.split_once('=') else {
            return Err(format!("`-D {value}`: expected `-D name=value`"));
        };
        check(name)?;
        if text.contains(['\n', '\r']) {
            return Err(format!(
                "`-D {name}=...`: a value can't contain a line break"
            ));
        }
        self.defines.push((name.to_owned(), text.to_owned()));
        Ok(())
    }
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("{message}\n{USAGE}");
    ExitCode::FAILURE
}

fn run_step(args: impl Iterator<Item = String>) -> ExitCode {
    let args = match step::Args::parse(args) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("ob step: {message}\n{}", step::USAGE);
            return ExitCode::FAILURE;
        }
    };
    match step::run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("ob step: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Runs `ob <name>`, a command that writes a stamp.
fn run_stamp(
    name: &str,
    usage: &str,
    run: fn(&stamp::Args) -> Result<(), String>,
    args: impl Iterator<Item = String>,
) -> ExitCode {
    let result = stamp::Args::parse(args)
        .map_err(|message| format!("{message}\n{usage}"))
        .and_then(|args| run(&args));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("ob {name}: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Reads, runs and lowers the build file, then writes what was asked for.
/// Errors have been reported when it returns `Err`.
fn build(options: &Options) -> Result<(), ()> {
    let Some(path) = &options.build_file else {
        eprintln!("{USAGE}");
        return Err(());
    };
    let fail = |message: String| eprintln!("{message}");

    let text =
        fs::read_to_string(path).map_err(|err| fail(format!("failed to read `{path}`: {err}")))?;
    // Directories included with `subdir` are relative to the build file's.
    let root = Path::new(path).parent().unwrap_or(Path::new(""));
    // The values kept in the build directory, updated by this command line.
    let stored_file = options
        .build_dir
        .as_ref()
        .map(|dir| dir.join(option::STORED_FILE));
    let mut given = match &stored_file {
        Some(file) if file.exists() => {
            let text = fs::read_to_string(file)
                .map_err(|err| fail(format!("failed to read `{}`: {err}", file.display())))?;
            option::parse_stored(&text)
                .map_err(|err| fail(format!("`{}`: {err}", file.display())))?
        }
        _ => Default::default(),
    };
    for name in &options.undefines {
        given.remove(name);
    }
    for (name, value) in &options.defines {
        given.insert(name.clone(), value.clone());
    }

    let mut interpreter = Interpreter::new(io::stdout().lock())
        .root(root)
        .with_options(BuildOptions::new(given.clone()));
    let file = interpreter
        .sources_mut()
        .add(Source::new(path.clone(), text));
    let parsed = parse_file(interpreter.sources().get(file).text(), file);

    if options.dump_ast {
        // Ignore write errors, e.g. a closed pipe from `--dump-ast file | head`.
        let _ = write!(io::stdout().lock(), "{}", parsed.ast.tree());
    }

    let report = |diagnostics: &[Diagnostic], sources: &Sources| {
        for diagnostic in diagnostics {
            eprint!("{}", diagnostic.display(sources));
        }
    };
    if !parsed.diagnostics.is_empty() {
        report(&parsed.diagnostics, interpreter.sources());
        return Err(());
    }

    if let Err(err) = interpreter.run(&parsed.ast) {
        report(&err.into_diagnostics(), interpreter.sources());
        return Err(());
    }

    // Every option given must be declared, so a misspelled name fails. One
    // kept from an earlier run that the build files no longer declare is
    // dropped instead, or removing an option would break the build.
    let build_options = interpreter.options();
    let on_command_line = options.defines.iter().map(|(name, _)| name);
    if let Some(name) = on_command_line
        .chain(&options.undefines)
        .find(|name| !build_options.is_declared(name))
    {
        let declared: Vec<&str> = build_options
            .declared()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        let hint = if declared.is_empty() {
            "the build files declare no options".to_owned()
        } else {
            format!("the build files declare {}", declared.join(", "))
        };
        fail(format!("unknown option `{name}`: {hint}"));
        return Err(());
    }
    given.retain(|name, _| {
        let keep = build_options.is_declared(name);
        if !keep {
            eprintln!("warning: dropping option `{name}`, which the build files no longer declare");
        }
        keep
    });

    if options.list_options {
        let mut out = io::stdout().lock();
        for declared in interpreter.options().declared() {
            let mut line = format!("{} = {}", declared.name, declared.value.repr());
            if let Some(default) = declared.default.as_ref().filter(|_| declared.is_given()) {
                line.push_str(&format!(" (default {})", default.repr()));
            }
            if !declared.choices.is_empty() {
                let choices: Vec<String> = declared
                    .choices
                    .iter()
                    .map(|c| c.repr().to_string())
                    .collect();
                line.push_str(&format!(" [{}]", choices.join(", ")));
            }
            if let Some(description) = &declared.description {
                line.push_str(&format!("\n    {description}"));
            }
            let _ = writeln!(out, "{line}");
        }
    }

    // Paths are resolved against the directory of the build file they are
    // given in, and ninja needs them absolute.
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|err| fail(format!("failed to resolve `{}`: {err}", path.display())))
    };
    let build_file = canonical(Path::new(path))?;
    let source_dir = build_file.parent().expect("a file has a parent directory");
    let graph = lower(interpreter.build(), source_dir)
        .map_err(|diagnostics| report(&diagnostics, interpreter.sources()))?;

    if options.dump_commands {
        let mut out = io::stdout().lock();
        for step in &graph.steps {
            let _ = writeln!(out, "{}", step.command);
        }
    }

    if let Some(dir) = &options.build_dir {
        let ob = env::current_exe()
            .map_err(|err| fail(format!("can't find the path of this executable: {err}")))?;
        let included = interpreter
            .sources()
            .iter()
            .skip(1)
            .map(|source| canonical(Path::new(source.name())))
            .collect::<Result<Vec<_>, _>>()?;
        let setup = ninja::Setup {
            ob: &ob,
            build_file: &build_file,
            included: &included,
        };
        let contents = ninja::generate(&graph, setup).map_err(|err| fail(err.to_string()))?;
        let file = dir.join("build.ninja");
        fs::create_dir_all(dir)
            .and_then(|()| fs::write(&file, contents))
            .map_err(|err| fail(format!("failed to write `{}`: {err}", file.display())))?;
        // Kept only once the build files have accepted them.
        let stored_file = stored_file.expect("there is a build directory");
        fs::write(&stored_file, option::format_stored(&given)).map_err(|err| {
            fail(format!(
                "failed to write `{}`: {err}",
                stored_file.display()
            ))
        })?;
    }
    Ok(())
}
