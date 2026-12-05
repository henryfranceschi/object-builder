//! Stamp files for a generated ninja build: what steps that use an object
//! depend on instead of the object itself, holding only what matters to
//! them, such as a service program's signatures. A stamp is rewritten only
//! when its contents change, so that ninja, with `restat`, runs those steps
//! again only then.
//!
//! ```text
//! ob signatures --object <lib>/<name> --stamp <path>
//! ob formats --object <lib>/<name> --stamp <path>
//! ```

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The arguments of the commands that write a stamp.
#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    /// The qualified name, `LIB/NAME`.
    pub object: String,
    pub stamp: PathBuf,
}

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

/// Writes `contents` to the stamp at `path`, unless it already holds them.
pub fn update(path: &Path, contents: &str) -> Result<(), String> {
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
    /// modification time tells ninja whether they did.
    #[test]
    fn updates_only_on_change() {
        let dir = std::env::temp_dir().join(format!("ob-stamp-{}", std::process::id()));
        let path = dir.join("stamps/L/S.SRVPGM.sig");
        update(&path, "AB\nCD\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "AB\nCD\n");

        let modified = || fs::metadata(&path).unwrap().modified().unwrap();
        let before = modified();
        std::thread::sleep(std::time::Duration::from_millis(20));
        update(&path, "AB\nCD\n").unwrap();
        assert_eq!(modified(), before);

        update(&path, "EF\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "EF\n");
        fs::remove_dir_all(&dir).unwrap();
    }
}
