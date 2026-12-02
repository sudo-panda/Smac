// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The config of Smac: `config.toml` in the data folder (smac::data_dir).
//! It has the games folder, whose programs are the game list:
//!
//! ```toml
//! games_folder = "/Users/me/Games/Switch"
//! ```

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::program::{self, Kind};

/// The config.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    /// The folder of the games, if the user chose one.
    pub games_folder: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    games_folder: Option<PathBuf>,
}

impl Config {
    fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("config.toml")
    }

    /// The config in the data folder `data_dir`, or the default config if
    /// it has none.
    pub fn load(data_dir: &Path) -> Result<Config, String> {
        let path = Config::path(data_dir);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Config::default()),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let file: ConfigFile =
            toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(Config {
            games_folder: file.games_folder,
        })
    }

    /// Saves the config in the data folder `data_dir`.
    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        let path = Config::path(data_dir);
        let file = ConfigFile {
            games_folder: self.games_folder.clone(),
        };
        let text = toml::to_string(&file).map_err(|error| error.to_string())?;
        fs::create_dir_all(data_dir)
            .and_then(|()| fs::write(&path, text))
            .map_err(|error| format!("{}: {error}", path.display()))
    }
}

/// A game of the games folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Game {
    /// The name of its file without the extension, or of its folder.
    pub name: String,
    pub path: PathBuf,
    pub kind: Kind,
}

/// The games in `folder`: the programs that Smac loads (program::kind),
/// directly in it, by name without regard to case. Hidden files and
/// folders are left out.
pub fn games(folder: &Path) -> Result<Vec<Game>, String> {
    let entries = fs::read_dir(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
    let mut games = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| format!("{}: {error}", folder.display()))?
            .path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let Some(kind) = program::kind(&path) else {
            continue;
        };
        let name = match kind {
            Kind::ExeFs => file_name,
            Kind::Nup | Kind::Nro => path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(file_name),
        };
        games.push(Game {
            name: name.to_string(),
            path: path.clone(),
            kind,
        });
    }
    games.sort_by_key(|game| (game.name.to_lowercase(), game.name.clone()));
    Ok(games)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new, empty folder for a test, in the folder for temporary files.
    fn folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("smac-config-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn the_config_has_the_games_folder() {
        let data = folder("config");
        assert_eq!(Config::load(&data).unwrap(), Config::default());
        let config = Config {
            games_folder: Some(PathBuf::from("/Volumes/Games/Switch")),
        };
        config.save(&data).unwrap();
        assert_eq!(Config::load(&data).unwrap(), config);
        let text = fs::read_to_string(data.join("config.toml")).unwrap();
        assert_eq!(text, "games_folder = \"/Volumes/Games/Switch\"\n");
        fs::write(data.join("config.toml"), "games = 1\n").unwrap();
        let error = Config::load(&data).unwrap_err();
        assert!(error.contains("config.toml"), "{error}");
    }

    /// The game list has the NRO files, NUP files and ExeFS folders of the
    /// folder, by name.
    #[test]
    fn the_game_list_has_the_programs_of_the_folder() {
        let games_folder = folder("games");
        let write = |name: &str, bytes: &[u8]| {
            let path = games_folder.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        };
        let mut nro = vec![0; 0x14];
        nro[0x10..0x14].copy_from_slice(b"NRO0");
        write("zebra.nro", &nro);
        // The magic value of a NUP (smac::nup).
        write("Apple.nup", b"NUP\x01");
        write("mango/exefs/main", b"module");
        write("kiwi/main", b"module");
        write("notes/readme.txt", b"not a program");
        write("program.nsp", &[0; 0x20]);
        write(".hidden.nro", &nro);
        let games = games(&games_folder).unwrap();
        let list: Vec<(&str, Kind)> = games
            .iter()
            .map(|game| (game.name.as_str(), game.kind))
            .collect();
        assert_eq!(
            list,
            [
                ("Apple", Kind::Nup),
                ("kiwi", Kind::ExeFs),
                ("mango", Kind::ExeFs),
                ("zebra", Kind::Nro),
            ]
        );
        assert_eq!(games[3].path, games_folder.join("zebra.nro"));
        assert!(super::games(&games_folder.join("missing")).is_err());
    }
}
