//! `ob step`: runs one step of a generated ninja build on the IBM i.
//!
//! ```text
//! ob step (--target <path> [--touch] | --output <object path>...) [--curlib <lib>]
//!         [--env <name>=<value>]... [--source <path> --source-member <member path>]
//!         [--events <member path> --depfile <path>] -- <CL command>
//! ```
//!
//! It makes `--curlib` the current library of its job, so the command finds
//! the objects it refers to without a library, and sets each `--env`
//! variable in it with ADDENVVAR, then runs the command in a job of its own,
//! which inherits that library list and those variables. For a compile, it then copies the events member to a stream
//! file next to the depfile and writes the depfile from it, naming
//! `--target` as what depends on the files the compile read.
//!
//! For a command the build doesn't know, a custom target's, each `--output`
//! is an object the command must create or change: if one is missing
//! afterwards, or older than the step, the step fails, as ninja would
//! otherwise run it again on every build.
//!
//! For a command that can't read stream files, `--source` is copied to
//! `--source-member`, a member of a source file in QTEMP, which is created.
//! QTEMP belongs to one job, so the command then runs in this process's job
//! rather than its own. Such commands don't run PASE programs, which is the
//! reason for a job of their own.
//!
//! Each step is a process, and so an IBM i job, which is slow to start; a
//! backend with persistent jobs is planned for that.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cl::ObjectType;
use crate::evfevent;

/// The arguments of `ob step`.
#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    /// What ninja builds: the object, or the stamp file of a command that
    /// creates nothing. `None` with `outputs`.
    pub target: Option<String>,
    /// Whether to write `target` once the command succeeds, for a command
    /// that creates nothing.
    pub touch: bool,
    /// The IFS paths of the objects the command must create or change.
    pub outputs: Vec<String>,
    pub curlib: Option<String>,
    /// Environment variables to set in the job, by name, in order.
    pub environment: Vec<(String, String)>,
    pub source_member: Option<SourceMember>,
    pub events: Option<Events>,
    pub command: String,
}

/// A source stream file to copy to a member in QTEMP for the command.
#[derive(Debug, PartialEq, Eq)]
pub struct SourceMember {
    pub source: PathBuf,
    /// The member's path, `/QSYS.LIB/QTEMP.LIB/<file>.FILE/<member>.MBR`.
    pub member: String,
}

/// Where a compile's events are, and the depfile to write from them.
#[derive(Debug, PartialEq, Eq)]
pub struct Events {
    pub member: String,
    pub depfile: PathBuf,
}

pub const USAGE: &str = "usage: ob step (--target <path> [--touch] | --output <object path>...) [--curlib <lib>] [--env <name>=<value>]... [--source <path> --source-member <member>] [--events <member> --depfile <path>] -- <CL command>";

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut args = args.into_iter();
        let (mut target, mut curlib, mut member, mut depfile, mut command) =
            (None, None, None, None, None);
        let (mut source, mut source_member) = (None, None);
        let mut touch = false;
        let mut outputs = Vec::new();
        let mut environment = Vec::new();
        while let Some(arg) = args.next() {
            let slot = match arg.as_str() {
                "--touch" => {
                    touch = true;
                    continue;
                }
                "--output" => {
                    let output = args.next().ok_or("`--output` needs a value")?;
                    if output_name(&output).is_none() {
                        return Err(format!("`{output}` is not the IFS path of an object"));
                    }
                    outputs.push(output);
                    continue;
                }
                "--env" => {
                    let variable = args.next().ok_or("`--env` needs a value")?;
                    match variable.split_once('=') {
                        Some((name, value)) if !name.is_empty() => {
                            environment.push((name.to_owned(), value.to_owned()));
                        }
                        _ => {
                            return Err(format!(
                                "`{variable}` is not an environment variable, as <name>=<value>"
                            ));
                        }
                    }
                    continue;
                }
                "--target" => &mut target,
                "--curlib" => &mut curlib,
                "--events" => &mut member,
                "--depfile" => &mut depfile,
                "--source" => &mut source,
                "--source-member" => &mut source_member,
                "--" => {
                    command = args.next();
                    if let Some(extra) = args.next() {
                        return Err(format!("unexpected argument `{extra}` after the command"));
                    }
                    break;
                }
                other => return Err(format!("unexpected argument `{other}`")),
            };
            *slot = Some(
                args.next()
                    .ok_or_else(|| format!("`{arg}` needs a value"))?,
            );
        }
        match (&target, outputs.is_empty()) {
            (None, true) => return Err("`--target` or `--output` is required".to_owned()),
            (Some(_), false) => {
                return Err("`--target` and `--output` don't go together".to_owned());
            }
            _ => {}
        }
        let command = command.ok_or("the CL command is required, after `--`")?;
        let events = match (member, depfile) {
            (Some(member), Some(depfile)) => Some(Events {
                member,
                depfile: depfile.into(),
            }),
            (None, None) => None,
            _ => return Err("`--events` and `--depfile` go together".to_owned()),
        };
        let source_member = match (source, source_member) {
            (Some(source), Some(member)) => {
                if qtemp_source_file(&member).is_none() {
                    return Err(format!(
                        "`{member}` is not the path of a member of a file in QTEMP"
                    ));
                }
                Some(SourceMember {
                    source: source.into(),
                    member,
                })
            }
            (None, None) => None,
            _ => return Err("`--source` and `--source-member` go together".to_owned()),
        };
        if touch && events.is_some() {
            return Err(
                "`--touch` is for commands that create nothing, which have no events".to_owned(),
            );
        }
        if target.is_none() && (touch || events.is_some()) {
            return Err("`--touch` and `--events` need `--target`".to_owned());
        }
        Ok(Self {
            target,
            touch,
            outputs,
            curlib,
            environment,
            source_member,
            events,
            command,
        })
    }
}

/// Runs the step, returning whether its command succeeded. An error is a
/// failure of the step itself, such as an unreadable events file.
pub fn run(args: &Args) -> Result<bool, String> {
    if let Some(lib) = &args.curlib
        && !cl(&format!("CHGCURLIB CURLIB({lib})"), Job::This)?
    {
        return Err(format!("couldn't make `{lib}` the current library"));
    }
    for (name, value) in &args.environment {
        let command = format!(
            "ADDENVVAR ENVVAR({}) VALUE({}) LEVEL(*JOB) REPLACE(*YES)",
            cl_string(name),
            cl_string(value)
        );
        if !cl(&command, Job::This)? {
            return Err(format!("couldn't set the environment variable `{name}`"));
        }
    }
    let job = match &args.source_member {
        Some(source_member) => {
            copy_source(source_member)?;
            Job::This
        }
        None => Job::Spawned,
    };
    let start = SystemTime::now();
    if !cl(&args.command, job)? {
        return Ok(false);
    }
    check_outputs(Path::new("/"), &args.outputs, start)?;
    if let Some(events) = &args.events {
        let target = args.target.as_deref().expect("checked when parsed");
        write_depfile(target, events)?;
    }
    if args.touch {
        let target = Path::new(args.target.as_deref().expect("checked when parsed"));
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)
                .map_err(|err| format!("failed to create `{}`: {err}", dir.display()))?;
        }
        fs::write(target, "")
            .map_err(|err| format!("failed to write `{}`: {err}", target.display()))?;
    }
    Ok(true)
}

/// Checks that each of `outputs` exists under `root` and was changed since
/// `start`, when the command began, to the second, the most some file
/// systems keep.
fn check_outputs(root: &Path, outputs: &[String], start: SystemTime) -> Result<(), String> {
    let seconds = |time: SystemTime| {
        time.duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    };
    let (mut missing, mut unchanged) = (Vec::new(), Vec::new());
    for output in outputs {
        let name = output_name(output).expect("checked when parsed");
        let path = root.join(output.trim_start_matches('/'));
        match fs::metadata(path).and_then(|metadata| metadata.modified()) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => missing.push(name),
            Err(err) => return Err(format!("can't read when {name} changed: {err}")),
            Ok(modified) if seconds(modified) < seconds(start) => unchanged.push(name),
            Ok(_) => {}
        }
    }
    let mut problems = Vec::new();
    if !missing.is_empty() {
        problems.push(format!(
            "the command succeeded but didn't create {}",
            missing.join(", ")
        ));
    }
    if !unchanged.is_empty() {
        problems.push(format!(
            "the command succeeded but didn't change {}, so ninja would run it again on every \
             build: it must create or change each object in `outputs`",
            unchanged.join(", ")
        ));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

/// How messages name the object at `path`, `/QSYS.LIB/<lib>.LIB/<name>.<ext>`,
/// e.g. `L/CATEGORY (file)`, or `None` if it is not such a path.
fn output_name(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/QSYS.LIB/")?;
    let (lib, object) = rest.split_once('/')?;
    let lib = lib.strip_suffix(".LIB")?;
    let (name, extension) = object.rsplit_once('.')?;
    let ty = ObjectType::from_extension(extension)?;
    (!lib.is_empty() && !name.is_empty()).then(|| format!("{lib}/{name} ({ty})"))
}

/// Creates the source file in QTEMP and copies the source to its member.
fn copy_source(source_member: &SourceMember) -> Result<(), String> {
    let file = qtemp_source_file(&source_member.member).expect("checked when parsed");
    // A record holds 80 characters of source, the most DDS reads.
    if !cl(
        &format!("CRTSRCPF FILE(QTEMP/{file}) RCDLEN(92)"),
        Job::This,
    )? {
        return Err(format!("couldn't create the source file QTEMP/{file}"));
    }
    let source = absolute(&source_member.source)?;
    let copied = cl(
        &format!(
            "CPYFRMSTMF FROMSTMF({}) TOMBR({}) MBROPT(*REPLACE)",
            cl_string(&source.to_string_lossy()),
            cl_string(&source_member.member),
        ),
        Job::This,
    )?;
    if !copied {
        return Err(format!(
            "couldn't copy `{}` to `{}`",
            source.display(),
            source_member.member
        ));
    }
    Ok(())
}

/// The name of the file in QTEMP that `member` is a member of, given its
/// path, `/QSYS.LIB/QTEMP.LIB/<file>.FILE/<member>.MBR`.
fn qtemp_source_file(member: &str) -> Option<&str> {
    let rest = member.strip_prefix("/QSYS.LIB/QTEMP.LIB/")?;
    let (file, member) = rest.split_once('/')?;
    let file = file.strip_suffix(".FILE")?;
    let member = member.strip_suffix(".MBR")?;
    let is_name = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "$#@_".contains(c))
    };
    (is_name(file) && is_name(member)).then_some(file)
}

fn write_depfile(target: &str, events: &Events) -> Result<(), String> {
    let copy = events.depfile.with_extension("evfevent");
    if let Some(dir) = copy.parent() {
        fs::create_dir_all(dir)
            .map_err(|err| format!("can't create `{}`: {err}", dir.display()))?;
    }
    // CPYTOSTMF wants an absolute path, as the job's current directory may
    // not be ours.
    let copy = absolute(&copy)?;
    let copied = cl(
        &format!(
            "CPYTOSTMF FROMMBR({}) TOSTMF({}) STMFOPT(*REPLACE) STMFCCSID(1208)",
            cl_string(&events.member),
            cl_string(&copy.to_string_lossy()),
        ),
        Job::This,
    )?;
    if !copied {
        return Err(format!(
            "couldn't copy the events member `{}`",
            events.member
        ));
    }
    let bytes = fs::read(&copy).map_err(|err| format!("can't read `{}`: {err}", copy.display()))?;
    let files = evfevent::files(&String::from_utf8_lossy(&bytes))
        .map_err(|err| format!("`{}`: {err}", copy.display()))?;
    fs::write(&events.depfile, evfevent::depfile(target, &files))
        .map_err(|err| format!("can't write `{}`: {err}", events.depfile.display()))
}

/// Where a CL command runs.
#[derive(Clone, Copy)]
enum Job {
    /// This process's job, so its changes, such as to the library list,
    /// last for the commands after it.
    This,
    /// A new job, which starts with this one's library list. Needed for
    /// commands that run PASE programs, such as the C++ compiler, because a
    /// job can only run one PASE program, and this one is.
    Spawned,
}

/// Runs a CL command, returning whether it succeeded. Its messages go to
/// stdout, and errors to stderr.
#[cfg(target_os = "aix")]
fn cl(command: &str, job: Job) -> Result<bool, String> {
    use std::ffi::{CString, c_char, c_int};

    unsafe extern "C" {
        /// PASE's libc (as400_protos.h): runs a CL command, returning 0 on
        /// success and -1 if it fails.
        fn systemCL(cmd: *const c_char, flags: c_int) -> c_int;
    }
    const SYSTEMCL_MSG_STDOUT: c_int = 0x1;
    const SYSTEMCL_MSG_STDERR: c_int = 0x2;
    const SYSTEMCL_SPAWN: c_int = 0x100;

    let command =
        CString::new(command).map_err(|_| format!("`{command}` contains a NUL character"))?;
    let mut flags = SYSTEMCL_MSG_STDOUT | SYSTEMCL_MSG_STDERR;
    if let Job::Spawned = job {
        flags |= SYSTEMCL_SPAWN;
    }
    // SAFETY: `command` is a valid NUL-terminated string.
    let status = unsafe { systemCL(command.as_ptr(), flags) };
    Ok(status == 0)
}

/// Off IBM i, runs the command with a `system` utility, for testing.
#[cfg(not(target_os = "aix"))]
fn cl(command: &str, _job: Job) -> Result<bool, String> {
    std::process::Command::new("system")
        .arg(command)
        .status()
        .map(|status| status.success())
        .map_err(|err| format!("can't run `system`: {err}"))
}

fn absolute(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path).map_err(|err| format!("can't resolve `{}`: {err}", path.display()))
}

/// A CL character string.
fn cl_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        Args::parse(args.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn arguments() {
        assert_eq!(
            parse(&[
                "--target",
                "/t",
                "--events",
                "/e",
                "--depfile",
                "d/x.d",
                "--",
                "CRT X"
            ]),
            Ok(Args {
                target: Some("/t".into()),
                touch: false,
                outputs: Vec::new(),
                curlib: None,
                environment: Vec::new(),
                source_member: None,
                events: Some(Events {
                    member: "/e".into(),
                    depfile: "d/x.d".into()
                }),
                command: "CRT X".into(),
            })
        );
        assert_eq!(
            parse(&["--target", "/t", "--", "CRTPGM"]).unwrap().events,
            None
        );
        assert_eq!(
            parse(&["--target", "/t", "--curlib", "L", "--", "CRTPGM"])
                .unwrap()
                .curlib
                .as_deref(),
            Some("L")
        );
        assert!(parse(&["--target", "/t", "--events", "/e", "--", "X"]).is_err());
        assert!(parse(&["--target", "/t"]).is_err());
        assert!(parse(&["--target"]).is_err());
        assert!(parse(&["--target", "/t", "--", "a", "b"]).is_err());
        assert!(
            parse(&["--target", "/t", "--touch", "--", "X"])
                .unwrap()
                .touch
        );
        assert!(
            parse(&[
                "--target",
                "/t",
                "--touch",
                "--events",
                "/e",
                "--depfile",
                "/d",
                "--",
                "X"
            ])
            .is_err()
        );
    }

    #[test]
    fn environment() {
        let args = parse(&[
            "--target", "/t", "--env", "A=1", "--env", "B=x=y", "--env", "C=", "--", "X",
        ])
        .unwrap();
        assert_eq!(
            args.environment,
            [
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "x=y".to_owned()),
                ("C".to_owned(), String::new()),
            ]
        );
        assert!(parse(&["--target", "/t", "--env", "A", "--", "X"]).is_err());
        assert!(parse(&["--target", "/t", "--env", "=1", "--", "X"]).is_err());
        assert!(parse(&["--target", "/t", "--env"]).is_err());
    }

    #[test]
    fn outputs() {
        let file = "/QSYS.LIB/L.LIB/CATEGORY.FILE";
        let area = "/QSYS.LIB/L.LIB/COUNTER.DTAARA";
        let args = parse(&[
            "--curlib", "L", "--output", file, "--output", area, "--", "X",
        ])
        .unwrap();
        assert_eq!(args.target, None);
        assert_eq!(args.outputs, [file, area]);
        assert_eq!(output_name(area).as_deref(), Some("L/COUNTER (dtaara)"));
        assert!(parse(&["--target", "/t", "--output", file, "--", "X"]).is_err());
        assert!(parse(&["--output", file, "--touch", "--", "X"]).is_err());
        assert!(parse(&["--output", "/QSYS.LIB/L.LIB/X.NOPE", "--", "X"]).is_err());
        assert!(parse(&["--", "X"]).is_err());
    }

    #[test]
    fn checking_outputs() {
        // Stand-ins for the objects, under a temporary directory.
        let root = std::env::temp_dir().join(format!("ob-step-test-{}", std::process::id()));
        fs::create_dir_all(root.join("QSYS.LIB/L.LIB")).unwrap();
        fs::write(root.join("QSYS.LIB/L.LIB/OLD.FILE"), "").unwrap();
        let outputs = [
            "/QSYS.LIB/L.LIB/OLD.FILE".to_owned(),
            "/QSYS.LIB/L.LIB/NEW.FILE".to_owned(),
        ];
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        assert_eq!(
            check_outputs(&root, &outputs[..1], SystemTime::UNIX_EPOCH),
            Ok(())
        );
        assert_eq!(
            check_outputs(&root, &outputs, later),
            Err(
                "the command succeeded but didn't create L/NEW (file); the command succeeded \
                 but didn't change L/OLD (file), so ninja would run it again on every build: it \
                 must create or change each object in `outputs`"
                    .to_owned()
            )
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn source_member() {
        let member = "/QSYS.LIB/QTEMP.LIB/QDDSSRC.FILE/SCREEN.MBR";
        assert_eq!(
            parse(&[
                "--target",
                "/t",
                "--source",
                "s.dspf",
                "--source-member",
                member,
                "--",
                "X"
            ])
            .unwrap()
            .source_member,
            Some(SourceMember {
                source: "s.dspf".into(),
                member: member.into(),
            })
        );
        assert_eq!(qtemp_source_file(member), Some("QDDSSRC"));
        assert!(parse(&["--target", "/t", "--source", "s.dspf", "--", "X"]).is_err());
        assert!(
            parse(&[
                "--target",
                "/t",
                "--source",
                "s",
                "--source-member",
                "/QSYS.LIB/L.LIB/QDDSSRC.FILE/S.MBR",
                "--",
                "X"
            ])
            .unwrap_err()
            .contains("not the path of a member of a file in QTEMP")
        );
    }
}
