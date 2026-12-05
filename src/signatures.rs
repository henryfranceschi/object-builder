//! `ob signatures`: writes the stamp of a service program's signatures for
//! a generated ninja build, for the build's own service programs and
//! external ones alike.
//!
//! ```text
//! ob signatures --object <lib>/<name> --stamp <path>
//! ```
//!
//! The stamp lists the signatures, one per line in hexadecimal, current
//! first, so that the programs bound to the service program are bound again
//! only when its signatures change, not each time it does.

use crate::stamp::{self, Args};

pub const USAGE: &str = "usage: ob signatures --object <lib>/<name> --stamp <path>";

/// Reads the service program's signatures and updates the stamp.
pub fn run(args: &Args) -> Result<(), String> {
    let signatures = read(&args.object)?;
    stamp::update(&args.stamp, &contents(&signatures))
}

/// The contents of a stamp.
fn contents(signatures: &[String]) -> String {
    signatures.iter().map(|s| format!("{s}\n")).collect()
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

    #[test]
    fn one_per_line() {
        assert_eq!(contents(&["AB".into(), "CD".into()]), "AB\nCD\n");
    }
}
