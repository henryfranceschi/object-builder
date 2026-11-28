use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use object_builder::lower::lower;
use object_builder::{Diagnostic, Interpreter, Source, ninja, parse, step};

const USAGE: &str = concat!(
    "usage: ",
    env!("CARGO_BIN_NAME"),
    " [--dump-ast] [--dump-commands] [-o <build dir>] <build file>\n       ",
    env!("CARGO_BIN_NAME"),
    " step ..."
);

#[derive(Default)]
struct Options {
    dump_ast: bool,
    dump_commands: bool,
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

    let mut options = Options::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dump-ast" => options.dump_ast = true,
            "--dump-commands" => options.dump_commands = true,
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
    let source = Source::new(path.clone(), text);
    let parsed = parse(source.text());

    if options.dump_ast {
        // Ignore write errors, e.g. a closed pipe from `--dump-ast file | head`.
        let _ = write!(io::stdout().lock(), "{}", parsed.ast.tree());
    }

    for diagnostic in &parsed.diagnostics {
        eprint!("{}", diagnostic.display(&source));
    }
    if !parsed.diagnostics.is_empty() {
        return Err(());
    }

    let mut interpreter = Interpreter::new(io::stdout().lock());
    interpreter
        .run(&parsed.ast)
        .map_err(|err| eprint!("{}", Diagnostic::from(err).display(&source)))?;

    // Sources are relative to the directory of the build file.
    let build_file = Path::new(path)
        .canonicalize()
        .map_err(|err| fail(format!("failed to resolve `{path}`: {err}")))?;
    let source_dir = build_file.parent().expect("a file has a parent directory");
    let graph = lower(interpreter.build(), source_dir).map_err(|diagnostics| {
        for diagnostic in &diagnostics {
            eprint!("{}", diagnostic.display(&source));
        }
    })?;

    if options.dump_commands {
        let mut out = io::stdout().lock();
        for step in &graph.steps {
            let _ = writeln!(out, "{}", step.command);
        }
    }

    if let Some(dir) = &options.build_dir {
        let ob = env::current_exe()
            .map_err(|err| fail(format!("can't find the path of this executable: {err}")))?;
        let setup = ninja::Setup {
            ob: &ob,
            build_file: &build_file,
        };
        let contents = ninja::generate(&graph, setup).map_err(|err| fail(err.to_string()))?;
        let file = dir.join("build.ninja");
        fs::create_dir_all(dir)
            .and_then(|()| fs::write(&file, contents))
            .map_err(|err| fail(format!("failed to write `{}`: {err}", file.display())))?;
    }
    Ok(())
}
