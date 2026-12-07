//! `ob step`: runs one step of a generated ninja build on the IBM i.
//!
//! ```text
//! ob step --target <object path> [--curlib <lib>] [--source <path> --source-member <member path>]
//!         [--events <member path> --depfile <path>] -- <CL command>
//! ```
//!
//! It makes `--curlib` the current library of its job, so the command finds
//! the objects it refers to without a library, then runs the command in a
//! job of its own, which inherits that library list. For a compile, it then copies the events member to a stream
//! file next to the depfile and writes the depfile from it, naming
//! `--target` as what depends on the files the compile read.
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

use crate::evfevent;

/// The arguments of `ob step`.
#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub target: String,
    /// Whether to write `target` once the command succeeds, for a command
    /// that creates nothing.
    pub touch: bool,
    pub curlib: Option<String>,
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

pub const USAGE: &str = "usage: ob step --target <object> [--touch] [--curlib <lib>] [--source <path> --source-member <member>] [--events <member> --depfile <path>] -- <CL command>";

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut args = args.into_iter();
        let (mut target, mut curlib, mut member, mut depfile, mut command) =
            (None, None, None, None, None);
        let (mut source, mut source_member) = (None, None);
        let mut touch = false;
        while let Some(arg) = args.next() {
            let slot = match arg.as_str() {
                "--touch" => {
                    touch = true;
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
        let target = target.ok_or("`--target` is required")?;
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
        Ok(Self {
            target,
            touch,
            curlib,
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
    let job = match &args.source_member {
        Some(source_member) => {
            copy_source(source_member)?;
            Job::This
        }
        None => Job::Spawned,
    };
    if !cl(&args.command, job)? {
        return Ok(false);
    }
    if let Some(events) = &args.events {
        write_depfile(&args.target, events)?;
    }
    if args.touch {
        let target = Path::new(&args.target);
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)
                .map_err(|err| format!("failed to create `{}`: {err}", dir.display()))?;
        }
        fs::write(target, "")
            .map_err(|err| format!("failed to write `{}`: {err}", target.display()))?;
    }
    Ok(true)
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
                target: "/t".into(),
                touch: false,
                curlib: None,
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
