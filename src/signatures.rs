//! `ob signatures`: writes the stamp of a service program's signatures for
//! a generated ninja build, for the build's own service programs and
//! external ones alike.
//!
//! ```text
//! ob signatures --object <lib>/<name> --stamp <path>
//! ```
//!
//! The stamp lists the signatures, one per line in hexadecimal, current
//! first. It is rewritten only when they differ from what it holds, so that
//! ninja, with `restat`, binds the programs bound to the service program
//! again only when its signatures changed, not each time it does.

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

/// The arguments of `ob signatures`.
#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    /// The qualified name, `LIB/NAME`.
    pub object: String,
    pub stamp: PathBuf,
}

pub const USAGE: &str = "usage: ob signatures --object <lib>/<name> --stamp <path>";

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut args = args.into_iter();
        let (mut object, mut stamp) = (None, None);
        while let Some(arg) = args.next() {
            let slot = match arg.as_str() {
                "--object" => &mut object,
                "--stamp" => &mut stamp,
                other => return Err(format!("unexpected argument `{other}`")),
            };
            *slot = Some(
                args.next()
                    .ok_or_else(|| format!("`{arg}` needs a value"))?,
            );
        }
        Ok(Self {
            object: object.ok_or("`--object` is required")?,
            stamp: stamp.ok_or("`--stamp` is required")?.into(),
        })
    }
}

/// Reads the service program's signatures and updates the stamp.
pub fn run(args: &Args) -> Result<(), String> {
    let signatures = read(&args.object)?;
    update(args, &stamp(&signatures))
}

/// The contents of a stamp.
fn stamp(signatures: &[String]) -> String {
    signatures.iter().map(|s| format!("{s}\n")).collect()
}

/// Writes `contents` to the stamp, unless it already holds them.
fn update(args: &Args, contents: &str) -> Result<(), String> {
    let path = &args.stamp;
    match fs::read_to_string(path) {
        Ok(current) if current == contents => return Ok(()),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(format!("can't read `{}`: {err}", path.display())),
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|err| format!("can't create `{}`: {err}", dir.display()))?;
    }
    fs::write(path, contents).map_err(|err| format!("can't write `{}`: {err}", path.display()))
}

/// The signatures of the service program `object`, in hexadecimal.
#[cfg(target_os = "aix")]
fn read(object: &str) -> Result<Vec<String>, String> {
    let name: ibmi::QualifiedName = object
        .parse()
        .map_err(|err| format!("`{object}` is not a qualified name: {err}"))?;
    let signatures = ibmi::srvpgm::signatures(&name)
        .map_err(|err| format!("can't read the signatures of `{object}`: {err}"))?;
    Ok(signatures.iter().map(ToString::to_string).collect())
}

#[cfg(not(target_os = "aix"))]
fn read(object: &str) -> Result<Vec<String>, String> {
    Err(format!(
        "can't read the signatures of `{object}`: service programs can only be read on IBM i"
    ))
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
            parse(&["--object", "L/S", "--stamp", "stamps/L/S.SRVPGM.sig"]),
            Ok(Args {
                object: "L/S".into(),
                stamp: "stamps/L/S.SRVPGM.sig".into(),
            })
        );
        assert!(parse(&["--object", "L/S"]).is_err());
        assert!(parse(&["--stamp"]).is_err());
        assert!(parse(&["--object", "L/S", "--stamp", "x", "y"]).is_err());
    }

    /// The stamp is written only when its contents change, so that its
    /// modification time tells ninja whether the signatures did.
    #[test]
    fn updates_only_on_change() {
        let dir = std::env::temp_dir().join(format!("ob-signatures-{}", std::process::id()));
        let args = Args {
            object: "L/S".into(),
            stamp: dir.join("stamps/L/S.SRVPGM.sig"),
        };
        let first = stamp(&["AB".into(), "CD".into()]);
        update(&args, &first).unwrap();
        assert_eq!(fs::read_to_string(&args.stamp).unwrap(), "AB\nCD\n");

        let modified = || fs::metadata(&args.stamp).unwrap().modified().unwrap();
        let before = modified();
        std::thread::sleep(std::time::Duration::from_millis(20));
        update(&args, &first).unwrap();
        assert_eq!(modified(), before);

        update(&args, &stamp(&["EF".into()])).unwrap();
        assert_eq!(fs::read_to_string(&args.stamp).unwrap(), "EF\n");
        fs::remove_dir_all(&dir).unwrap();
    }
}
