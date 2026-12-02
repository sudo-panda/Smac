// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The data folder of Smac, which holds the user data: the config and the
//! input profiles. It is the folder of the environment variable
//! SMAC_DATA_DIR, or ~/Library/Application Support/Smac, the folder for the
//! data of applications on macOS.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

/// The data folder.
pub fn data_dir() -> Result<PathBuf, String> {
    resolve(env::var_os("SMAC_DATA_DIR"), env::var_os("HOME"))
}

/// The data folder for the values `smac_data_dir` of SMAC_DATA_DIR and
/// `home` of HOME. An empty value is no value.
fn resolve(smac_data_dir: Option<OsString>, home: Option<OsString>) -> Result<PathBuf, String> {
    let set = |value: Option<OsString>| value.filter(|value| !value.is_empty());
    if let Some(folder) = set(smac_data_dir) {
        return Ok(PathBuf::from(folder));
    }
    let home = set(home).ok_or("neither SMAC_DATA_DIR nor HOME is set")?;
    Ok(PathBuf::from(home).join("Library/Application Support/Smac"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smac_data_dir_comes_before_the_default() {
        let os = |text: &str| Some(OsString::from(text));
        assert_eq!(
            resolve(os("../private/data"), os("/Users/a")),
            Ok(PathBuf::from("../private/data"))
        );
        assert_eq!(
            resolve(None, os("/Users/a")),
            Ok(PathBuf::from("/Users/a/Library/Application Support/Smac"))
        );
        assert_eq!(
            resolve(os(""), os("/Users/a")),
            Ok(PathBuf::from("/Users/a/Library/Application Support/Smac"))
        );
        assert!(resolve(None, None).is_err());
    }
}
