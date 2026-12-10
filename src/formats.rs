//! `ob formats`: writes the stamp of a file's record format level
//! identifiers for a generated ninja build.
//!
//! ```text
//! ob formats --object <lib>/<name> --stamp <path>
//! ```
//!
//! The stamp lists each record format's name and level identifier, one per
//! line, in the file's order. A program records them when it is compiled,
//! and checks them when it opens the file (`LVLCHK(*YES)`), so the sources
//! that use the file are compiled again only when they change, not each
//! time the file is created.

use crate::stamp::{self, Args};

pub const USAGE: &str = "usage: ob formats --object <lib>/<name> --stamp <path>";

/// Reads the file's record formats and updates the stamp.
pub fn run(args: &Args) -> Result<(), String> {
    let formats = read(&args.object)?;
    stamp::update(&args.stamp, &contents(&formats))
}

/// The contents of a stamp, from each format's name and level identifier.
fn contents(formats: &[(String, String)]) -> String {
    formats
        .iter()
        .map(|(name, level_id)| format!("{name} {level_id}\n"))
        .collect()
}

/// The name and level identifier of each record format of the file
/// `object`.
#[cfg(target_os = "aix")]
fn read(object: &str) -> Result<Vec<(String, String)>, String> {
    let name: ibmi::QualifiedName = object
        .parse()
        .map_err(|err| format!("`{object}` is not a qualified name: {err}"))?;
    let error =
        |err: ibmi::api::Error| format!("can't read the record formats of `{object}`: {err}");
    // A display file's formats come from different APIs than a database
    // file's, such as an SQL table created by a custom target.
    let object = ibmi::object::describe(&name, ibmi::object::ObjectType::File).map_err(error)?;
    if object.attribute.as_deref() == Some("DSPF") {
        // `describe` lists the formats without their level identifiers,
        // which come with each format's fields.
        let file = ibmi::dspf::describe(&name).map_err(error)?;
        file.formats
            .iter()
            .map(|info| {
                let format = ibmi::dspf::record_format(&file.file, &info.name).map_err(error)?;
                Ok((format.name.to_string(), format.level_id))
            })
            .collect()
    } else {
        let file = ibmi::file::describe(&name).map_err(error)?;
        file.formats
            .iter()
            .map(|info| {
                let format =
                    ibmi::file::record_format(&file.file, Some(&info.name)).map_err(error)?;
                Ok((format.name.to_string(), format.level_id))
            })
            .collect()
    }
}

#[cfg(not(target_os = "aix"))]
fn read(object: &str) -> Result<Vec<(String, String)>, String> {
    Err(format!(
        "can't read the record formats of `{object}`: files can only be read on IBM i"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_per_line() {
        assert_eq!(
            contents(&[
                ("SCREEN".into(), "3A6F2C1B0D4E5".into()),
                ("SFL".into(), "4B7E1D2C3F6A0".into()),
            ]),
            "SCREEN 3A6F2C1B0D4E5\nSFL 4B7E1D2C3F6A0\n"
        );
    }
}
