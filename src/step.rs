//! `ob step`: runs one step of a generated ninja build on the IBM i.
//!
//! ```text
//! ob step --target <object path> [--events <member path> --depfile <path>] -- <CL command>
//! ```
//!
//! It runs the CL command with PASE's `system` utility. For a compile, it
//! then copies the events member to a stream file next to the depfile and
//! writes the depfile from it, naming `--target` as what depends on the
//! files the compile read.
//!
//! Each `system` call starts an IBM i job, which is slow; a backend with
//! persistent jobs is planned for that.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::evfevent;

/// The arguments of `ob step`.
#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub target: String,
    pub events: Option<Events>,
    pub command: String,
}

/// Where a compile's events are, and the depfile to write from them.
#[derive(Debug, PartialEq, Eq)]
pub struct Events {
    pub member: String,
    pub depfile: PathBuf,
}

pub const USAGE: &str =
    "usage: ob step --target <object> [--events <member> --depfile <path>] -- <CL command>";

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut args = args.into_iter();
        let (mut target, mut member, mut depfile, mut command) = (None, None, None, None);
        while let Some(arg) = args.next() {
            let slot = match arg.as_str() {
                "--target" => &mut target,
                "--events" => &mut member,
                "--depfile" => &mut depfile,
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
        Ok(Self {
            target,
            events,
            command,
        })
    }
}

/// Runs the step, returning whether its command succeeded. An error is a
/// failure of the step itself, such as an unreadable events file.
pub fn run(args: &Args) -> Result<bool, String> {
    if !system(&args.command)? {
        return Ok(false);
    }
    if let Some(events) = &args.events {
        write_depfile(&args.target, events)?;
    }
    Ok(true)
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
    let copied = system(&format!(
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
    let files = evfevent::files(&String::from_utf8_lossy(&bytes))
        .map_err(|err| format!("`{}`: {err}", copy.display()))?;
    fs::write(&events.depfile, evfevent::depfile(target, &files))
        .map_err(|err| format!("can't write `{}`: {err}", events.depfile.display()))
}

/// Runs a CL command with `system`, returning whether it succeeded.
fn system(command: &str) -> Result<bool, String> {
    Command::new("system")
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
        assert!(parse(&["--target", "/t", "--events", "/e", "--", "X"]).is_err());
        assert!(parse(&["--target", "/t"]).is_err());
        assert!(parse(&["--target"]).is_err());
        assert!(parse(&["--target", "/t", "--", "a", "b"]).is_err());
    }
}
