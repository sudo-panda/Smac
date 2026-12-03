// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The user of the console: `account.toml` in the data folder
//! (smac::data_dir), with the user ID (Uid, 16 bytes; Switchbrew
//! Account_services) and the nickname. The user ID is 32 hexadecimal
//! digits: the first u64 of the Uid (`uid[0]` of libnx AccountUid), then the
//! second, each as a number with its most significant digit first, as
//! Ryujinx writes user IDs (UserId.cs):
//!
//! ```toml
//! [user]
//! uid = "00000000000000010000000000000000"
//! nickname = "Smac"
//! ```
//!
//! Without the file, the user is the default user: the user ID of the
//! default user of Ryujinx (AccountManager.cs, DefaultUserId), with the
//! nickname "Smac". Smac writes no file for it.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Deserialize;

/// The size of the nickname in ProfileBase (Switchbrew Account_services).
const NICKNAME_SIZE: usize = 0x20;

/// The user ID of the default user: the first u64 is 1.
const DEFAULT_UID: [u8; 16] = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// A user: the user ID and the nickname, of at most 0x20 bytes of UTF-8.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub uid: [u8; 16],
    pub nickname: String,
}

impl Default for User {
    fn default() -> User {
        User {
            uid: DEFAULT_UID,
            nickname: "Smac".to_string(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountFile {
    user: UserFile,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserFile {
    uid: String,
    nickname: String,
}

impl User {
    /// The user of `account.toml` in the data folder `data_dir`, or the
    /// default user if it has no such file. A user ID that is not 32
    /// hexadecimal digits or is 0, and a nickname that is empty or longer
    /// than 0x20 bytes, give an error.
    pub fn load(data_dir: &Path) -> Result<User, String> {
        let path = data_dir.join("account.toml");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(User::default()),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let file: AccountFile =
            toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        User::new(&file.user.uid, file.user.nickname)
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    /// The user of the user ID `uid`, as 32 hexadecimal digits of its two
    /// u64, and `nickname`.
    fn new(uid: &str, nickname: String) -> Result<User, String> {
        let mut bytes = [0; 16];
        let digits = uid.len() == 32 && uid.bytes().all(|digit| digit.is_ascii_hexdigit());
        if digits {
            for (half, digits) in bytes
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip([&uid[..16], &uid[16..]])
            {
                let value = u64::from_str_radix(digits, 16).unwrap();
                half.copy_from_slice(&value.to_le_bytes());
            }
        }
        if !digits || bytes == [0; 16] {
            return Err(format!(
                "the user ID {uid:?} is not 32 hexadecimal digits that are not all 0"
            ));
        }
        if nickname.is_empty() || nickname.len() > NICKNAME_SIZE {
            return Err(format!(
                "the nickname {nickname:?} is not 1 to {NICKNAME_SIZE} bytes of UTF-8"
            ));
        }
        Ok(User {
            uid: bytes,
            nickname,
        })
    }
}

/// The user of the console, which the services share; the frontend sets it
/// from the data folder.
#[derive(Clone, Debug, Default)]
pub struct Account(Arc<Mutex<User>>);

impl Account {
    pub fn user(&self) -> User {
        self.lock().clone()
    }

    pub fn set_user(&self, user: User) {
        *self.lock() = user;
    }

    fn lock(&self) -> MutexGuard<'_, User> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new empty folder for a test.
    fn folder(name: &str) -> std::path::PathBuf {
        let folder =
            std::env::temp_dir().join(format!("smac-account-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn without_a_file_the_user_is_the_default_user() {
        let folder = folder("default");
        let user = User::load(&folder).unwrap();
        assert_eq!(user, User::default());
        assert_eq!(user.uid[0], 1);
        assert_eq!(
            User::new("00000000000000010000000000000000", "Smac".to_string()),
            Ok(user)
        );
        assert!(!folder.join("account.toml").exists());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_file_gives_the_user() {
        let folder = folder("file");
        fs::write(
            folder.join("account.toml"),
            "[user]\nuid = \"0123456789abcdef0011223344556677\"\nnickname = \"Player\"\n",
        )
        .unwrap();
        let user = User::load(&folder).unwrap();
        // Each u64 is little-endian in the Uid.
        assert_eq!(user.uid[..3], [0xef, 0xcd, 0xab]);
        assert_eq!(user.uid[7], 0x01);
        assert_eq!(user.uid[8], 0x77);
        assert_eq!(user.uid[15], 0x00);
        assert_eq!(user.nickname, "Player");
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn bad_user_ids_and_nicknames_give_errors() {
        assert!(User::new("0123", "a".to_string()).is_err());
        assert!(User::new(&"0".repeat(32), "a".to_string()).is_err());
        assert!(User::new(&"g".repeat(32), "a".to_string()).is_err());
        assert!(User::new(&"1".repeat(32), String::new()).is_err());
        assert!(User::new(&"1".repeat(32), "a".repeat(33)).is_err());
        assert!(User::new(&"1".repeat(32), "a".repeat(32)).is_ok());
    }

    #[test]
    fn the_account_is_shared() {
        let account = Account::default();
        let user = User::new(&"1".repeat(32), "Player".to_string()).unwrap();
        account.clone().set_user(user.clone());
        assert_eq!(account.user(), user);
    }
}
