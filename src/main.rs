use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use object_builder::lower::lower;
use object_builder::{Diagnostic, Interpreter, Source, parse};

const USAGE: &str = concat!(
    "usage: ",
    env!("CARGO_BIN_NAME"),
    " [--dump-ast] [--dump-commands] <source>"
);

fn main() -> ExitCode {
    let mut dump_ast = false;
    let mut dump_commands = false;
    let mut path = None;
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--dump-ast" => dump_ast = true,
            "--dump-commands" => dump_commands = true,
            flag if flag.starts_with('-') => {
                eprintln!("unknown option `{flag}`\n{USAGE}");
                return ExitCode::FAILURE;
            }
            _ if path.is_none() => path = Some(arg),
            _ => {
                eprintln!("unexpected argument `{arg}`\n{USAGE}");
                return ExitCode::FAILURE;
            }
        }
    }

    let Some(path) = path else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };

    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            eprintln!("failed to read `{path}`: {err}");
            return ExitCode::FAILURE;
        }
    };
    let source = Source::new(path.clone(), text);
    let parsed = parse(source.text());

    if dump_ast {
        // Ignore write errors, e.g. a closed pipe from `--dump-ast file | head`.
        let _ = write!(io::stdout().lock(), "{}", parsed.ast.tree());
    }

    for diagnostic in &parsed.diagnostics {
        eprint!("{}", diagnostic.display(&source));
    }

    if !parsed.diagnostics.is_empty() {
        return ExitCode::FAILURE;
    }

    let mut interpreter = Interpreter::new(io::stdout().lock());
    if let Err(err) = interpreter.run(&parsed.ast) {
        eprint!("{}", Diagnostic::from(err).display(&source));
        return ExitCode::FAILURE;
    }

    // Sources are relative to the directory of the build file.
    let source_dir = match Path::new(&path).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let source_dir = match source_dir.canonicalize() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("failed to resolve `{}`: {err}", source_dir.display());
            return ExitCode::FAILURE;
        }
    };
    let graph = match lower(interpreter.build(), &source_dir) {
        Ok(graph) => graph,
        Err(diagnostics) => {
            for diagnostic in &diagnostics {
                eprint!("{}", diagnostic.display(&source));
            }
            return ExitCode::FAILURE;
        }
    };
    if dump_commands {
        let mut out = io::stdout().lock();
        for step in &graph.steps {
            let _ = writeln!(out, "{}", step.command);
        }
    }
    ExitCode::SUCCESS
}
