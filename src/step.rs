//! `ob step`: runs one step of a generated ninja build on the IBM i.
//!
//! ```text
//! ob step (--target <path> [--touch] | --output <object path>...) [--curlib <lib>]
//!         [--env <name>=<value>]... [--new-job]
//!         [--source <path> --source-member <member path>]
//!         [--events <member path> --events-copy <path> --depfile <path>]
//!         -- <CL command>
//! ```
//!
//! It makes `--curlib` the current library of its job, so the command finds
//! the objects it refers to without a library, and sets each `--env`
//! variable in it with ADDENVVAR, then runs the command in the same job.
//! The messages of each command are written out, diagnostics and escape
//! messages to stderr.
//!
//! For a compile, it then copies the events member to `--events-copy`, a
//! stream file, whether the compile succeeded or not, as the events hold
//! its diagnostics, for tools that read them. A compile that failed before
//! writing events leaves none, so a copy from an earlier compile is
//! removed. If `--source` was copied to a member, the events name
//! `--source` instead. Once the compile succeeds, the depfile is written
//! from the events, naming `--target` as what depends on the files the
//! compile read.
//!
//! With `--new-job`, the command runs in a new job instead, which starts
//! with this one's library list and environment variables. A job can only
//! run one PASE program at a time, and this one is, so that is for commands
//! that start one, such as CRTCPPMOD, whose front end runs in PASE: in this
//! job, they fail with CPFB9C7.
//!
//! For a command the build doesn't know, a custom target's, each `--output`
//! is an object the command must create or change: if one is missing
//! afterwards, or older than the step, the step fails, as ninja would
//! otherwise run it again on every build.
//!
//! For a command that can't read stream files, `--source` is copied to
//! `--source-member`, a member of a source file in QTEMP, which is created.
//! QTEMP belongs to one job, so this can't go with `--new-job`.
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
    /// Whether to run the command in a new job, for one that starts a PASE
    /// program.
    pub new_job: bool,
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

/// Where a compile's events are, where to copy them, and the depfile to
/// write from them.
#[derive(Debug, PartialEq, Eq)]
pub struct Events {
    pub member: String,
    pub copy: PathBuf,
    pub depfile: PathBuf,
}

pub const USAGE: &str = "usage: ob step (--target <path> [--touch] | --output <object path>...) [--curlib <lib>] [--env <name>=<value>]... [--new-job] [--source <path> --source-member <member>] [--events <member> --events-copy <path> --depfile <path>] -- <CL command>";

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut args = args.into_iter();
        let (mut target, mut curlib, mut command) = (None, None, None);
        let (mut member, mut copy, mut depfile) = (None, None, None);
        let (mut source, mut source_member) = (None, None);
        let (mut touch, mut new_job) = (false, false);
        let mut outputs = Vec::new();
        let mut environment = Vec::new();
        while let Some(arg) = args.next() {
            let slot = match arg.as_str() {
                "--touch" => {
                    touch = true;
                    continue;
                }
                "--new-job" => {
                    new_job = true;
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
                "--events-copy" => &mut copy,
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
        let events = match (member, copy, depfile) {
            (Some(member), Some(copy), Some(depfile)) => Some(Events {
                member,
                copy: copy.into(),
                depfile: depfile.into(),
            }),
            (None, None, None) => None,
            _ => {
                return Err("`--events`, `--events-copy` and `--depfile` go together".to_owned());
            }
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
        if new_job && source_member.is_some() {
            return Err(
                "`--new-job` and `--source-member` don't go together, as the member is in this \
                 job's QTEMP"
                    .to_owned(),
            );
        }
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
            new_job,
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
        && !cl(&format!("CHGCURLIB CURLIB({lib})"))?
    {
        return Err(format!("couldn't make `{lib}` the current library"));
    }
    for (name, value) in &args.environment {
        let command = format!(
            "ADDENVVAR ENVVAR({}) VALUE({}) LEVEL(*JOB) REPLACE(*YES)",
            cl_string(name),
            cl_string(value)
        );
        if !cl(&command)? {
            return Err(format!("couldn't set the environment variable `{name}`"));
        }
    }
    if let Some(source_member) = &args.source_member {
        copy_source(source_member)?;
    }
    let start = SystemTime::now();
    let succeeded = if args.new_job {
        cl_in_new_job(&args.command)?
    } else {
        cl(&args.command)?
    };
    let copied = match &args.events {
        Some(events) => copy_events(events, args.source_member.as_ref(), start)?,
        None => None,
    };
    if !succeeded {
        return Ok(false);
    }
    check_outputs(Path::new("/"), &args.outputs, start)?;
    if let Some(events) = &args.events {
        let target = args.target.as_deref().expect("checked when parsed");
        let copied = copied.ok_or_else(|| {
            format!(
                "the compile succeeded but wrote no events to `{}`",
                events.member
            )
        })?;
        write_depfile(target, events, &copied)?;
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
/// `start`, when the command began.
fn check_outputs(root: &Path, outputs: &[String], start: SystemTime) -> Result<(), String> {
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
    if !cl(&format!("CRTSRCPF FILE(QTEMP/{file}) RCDLEN(92)"))? {
        return Err(format!("couldn't create the source file QTEMP/{file}"));
    }
    let source = absolute(&source_member.source)?;
    let copied = cl(&format!(
        "CPYFRMSTMF FROMSTMF({}) TOMBR({}) MBROPT(*REPLACE)",
        cl_string(&source.to_string_lossy()),
        cl_string(&source_member.member),
    ))?;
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

/// The seconds since the epoch at `time`: times are compared to the
/// second, the most some file systems keep.
fn seconds(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Copies the events the compile wrote to `events.copy`, naming the source
/// stream file where they name the member it was copied to, and returns
/// them. If the member wasn't changed since `start`, the compile wrote no
/// events, and an earlier copy is removed instead.
fn copy_events(
    events: &Events,
    source_member: Option<&SourceMember>,
    start: SystemTime,
) -> Result<Option<String>, String> {
    let written = match fs::metadata(&events.member).and_then(|metadata| metadata.modified()) {
        Ok(modified) => seconds(modified) >= seconds(start),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(format!(
                "can't read when `{}` changed: {err}",
                events.member
            ));
        }
    };
    if !written {
        return match fs::remove_file(&events.copy) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("can't remove `{}`: {err}", events.copy.display()))
            }
            _ => Ok(None),
        };
    }
    if let Some(dir) = events.copy.parent() {
        fs::create_dir_all(dir)
            .map_err(|err| format!("can't create `{}`: {err}", dir.display()))?;
    }
    // CPYTOSTMF wants an absolute path, as the job's current directory may
    // not be ours.
    let copy = absolute(&events.copy)?;
    let copied = cl(&format!(
        "CPYTOSTMF FROMMBR({}) TOSTMF({}) STMFOPT(*REPLACE) STMFCCSID(1208)",
        cl_string(&events.member),
        cl_string(&copy.to_string_lossy()),
    ))?;
    if !copied {
        return Err(format!(
            "couldn't copy the events member `{}`",
            events.member
        ));
    }
    let bytes = fs::read(&copy).map_err(|err| format!("can't read `{}`: {err}", copy.display()))?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(source_member) = source_member {
        let source = absolute(&source_member.source)?;
        text = evfevent::rename_file(&text, &source_member.member, &source.to_string_lossy())
            .map_err(|err| format!("`{}`: {err}", copy.display()))?;
        fs::write(&copy, &text)
            .map_err(|err| format!("can't write `{}`: {err}", copy.display()))?;
    }
    Ok(Some(text))
}

/// Writes the depfile from the compile's events.
fn write_depfile(target: &str, events: &Events, copied: &str) -> Result<(), String> {
    let files =
        evfevent::files(copied).map_err(|err| format!("`{}`: {err}", events.copy.display()))?;
    if let Some(dir) = events.depfile.parent() {
        fs::create_dir_all(dir)
            .map_err(|err| format!("can't create `{}`: {err}", dir.display()))?;
    }
    fs::write(&events.depfile, evfevent::depfile(target, &files))
        .map_err(|err| format!("can't write `{}`: {err}", events.depfile.display()))
}

/// Runs a CL command in this job, returning whether it succeeded, and
/// writes out its messages.
#[cfg(target_os = "aix")]
fn cl(command: &str) -> Result<bool, String> {
    use ibmi::cl::{Command, Error};

    // The command is the build's, as the build file gave it, not data to
    // quote.
    let (succeeded, messages) = match Command::new(command).output() {
        Ok(output) => (true, output.messages),
        Err(Error::Failed { messages }) => (false, messages.into_vec()),
        Err(err) => return Err(format!("can't run `{command}`: {err}")),
    };
    for message in &messages {
        use ibmi::message::MessageType;
        match message.message_type {
            MessageType::Escape | MessageType::Diagnostic => eprintln!("{message}"),
            _ => println!("{message}"),
        }
    }
    let starts_pase = |m: &ibmi::message::ProgramMessage| {
        m.id.is_some_and(|id| id.to_string() == PASE_ALREADY_RUNNING)
    };
    if !succeeded && messages.iter().any(starts_pase) {
        eprintln!("{NEW_JOB_HINT}");
    }
    Ok(succeeded)
}

/// The message a command gets when it starts a PASE program in a job that
/// is already running one.
#[cfg(target_os = "aix")]
const PASE_ALREADY_RUNNING: &str = "CPFB9C7";

#[cfg(target_os = "aix")]
const NEW_JOB_HINT: &str = "ob: the command starts a PASE program, which can't run in the job of \
                            `ob step`, as it is one: for a custom target or action, give it \
                            `new_job = true`";

/// Runs a CL command in a new job, which starts with this one's library list
/// and environment variables, returning whether it succeeded. Its messages
/// go to stdout, and errors to stderr.
///
/// This uses PASE's systemCL, until the ibmi crate can run a command in a
/// new job.
#[cfg(target_os = "aix")]
fn cl_in_new_job(command: &str) -> Result<bool, String> {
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
    let flags = SYSTEMCL_MSG_STDOUT | SYSTEMCL_MSG_STDERR | SYSTEMCL_SPAWN;
    // SAFETY: `command` is a valid NUL-terminated string.
    let status = unsafe { systemCL(command.as_ptr(), flags) };
    Ok(status == 0)
}

/// Off IBM i, runs the command with a `system` utility, for testing.
#[cfg(not(target_os = "aix"))]
fn cl(command: &str) -> Result<bool, String> {
    std::process::Command::new("system")
        .arg(command)
        .status()
        .map(|status| status.success())
        .map_err(|err| format!("can't run `system`: {err}"))
}

#[cfg(not(target_os = "aix"))]
fn cl_in_new_job(command: &str) -> Result<bool, String> {
    cl(command)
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
                "--events-copy",
                ".evfevent/x",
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
                new_job: false,
                source_member: None,
                events: Some(Events {
                    member: "/e".into(),
                    copy: ".evfevent/x".into(),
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
        assert!(
            parse(&[
                "--target",
                "/t",
                "--events",
                "/e",
                "--depfile",
                "/d",
                "--",
                "X"
            ])
            .is_err()
        );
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
                "--events-copy",
                "/c",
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
    fn new_job() {
        assert!(
            parse(&["--target", "/t", "--new-job", "--", "X"])
                .unwrap()
                .new_job
        );
        assert!(!parse(&["--target", "/t", "--", "X"]).unwrap().new_job);
        assert!(
            parse(&[
                "--target",
                "/t",
                "--new-job",
                "--source",
                "s",
                "--source-member",
                "/QSYS.LIB/QTEMP.LIB/QDDSSRC.FILE/S.MBR",
                "--",
                "X"
            ])
            .unwrap_err()
            .contains("don't go together")
        );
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
