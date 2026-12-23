//! The people who use this Mac's agent, each with a space of their own.
//!
//! The Mac's owner is always there, as `owner`, and keeps the agent's home as it was. Anyone
//! else (a family member) gets `people/<id>/` under it: their own conversations, plans,
//! settings, memory and workspace folder (`spaces`). A device belongs to one person
//! (`devices`), and the agent serves it only that person's space, so one person's devices
//! never see another's conversations, approvals or live events.
//!
//! `people.json` (0600) next to the socket holds everyone but the owner. Only the owner's
//! devices (the socket, or an admin device) add or remove people.

use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::paths::Paths;

/// The Mac's owner.
pub const OWNER: &str = "owner";
const FILE: &str = "people.json";
const NAME_MAX: usize = 40;
/// Enough for a household; a limit keeps a runaway client from filling the disk.
const MAX_PEOPLE: usize = 12;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub created: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    schema: u32,
    #[serde(default)]
    people: Vec<Person>,
}

#[derive(Debug)]
pub struct People {
    path: PathBuf,
    lock: Mutex<()>,
}

/// A person id: `p_` and 4 to 32 letters or digits. The owner's is [`OWNER`].
pub fn valid_id(id: &str) -> bool {
    id == OWNER
        || id.strip_prefix("p_").is_some_and(|b| {
            (4..=32).contains(&b.len()) && b.chars().all(|c| c.is_ascii_alphanumeric())
        })
}

/// One short line, or `None` when nothing is left.
pub fn clean_name(name: &str) -> Option<String> {
    let one: String = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(NAME_MAX)
        .collect();
    let one = one.trim().to_string();
    (!one.is_empty()).then_some(one)
}

impl People {
    pub fn new(paths: &Paths) -> People {
        People {
            path: paths.socket_dir().join(FILE),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<Store, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{}: {e}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }

    fn write(&self, store: &mut Store) -> Result<(), String> {
        store.schema = 1;
        let dir = self
            .path
            .parent()
            .ok_or_else(|| format!("{} has no folder", self.path.display()))?;
        if !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let bytes = serde_json::to_vec_pretty(store).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(".{FILE}.{}.tmp", ulid::Ulid::new()));
        let result = (|| {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(&bytes)?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("{}: {e}", self.path.display()));
        }
        Ok(())
    }

    /// Everyone but the owner, oldest first.
    pub fn list(&self) -> Result<Vec<Person>, String> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        Ok(self.read()?.people)
    }

    /// Whether `id` is the owner or someone added.
    pub fn exists(&self, id: &str) -> bool {
        id == OWNER || self.list().is_ok_and(|l| l.iter().any(|p| p.id == id))
    }

    pub fn get(&self, id: &str) -> Option<Person> {
        self.list().ok()?.into_iter().find(|p| p.id == id)
    }

    pub fn add(&self, name: &str) -> Result<Person, String> {
        let name = clean_name(name).ok_or_else(|| "give the person a name".to_string())?;
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut store = self.read()?;
        if store.people.len() >= MAX_PEOPLE {
            return Err(format!("this Mac already has {MAX_PEOPLE} people"));
        }
        if store
            .people
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(&name))
        {
            return Err(format!("{name} is already here"));
        }
        let person = Person {
            id: crate::util::new_id("p_"),
            name,
            created: crate::util::now_ts(),
        };
        store.people.push(person.clone());
        self.write(&mut store)?;
        Ok(person)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Option<Person>, String> {
        let name = clean_name(name).ok_or_else(|| "give the person a name".to_string())?;
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut store = self.read()?;
        let Some(p) = store.people.iter_mut().find(|p| p.id == id) else {
            return Ok(None);
        };
        p.name = name;
        let out = p.clone();
        self.write(&mut store)?;
        Ok(Some(out))
    }

    /// Takes someone off the list. Their space's files stay where they are.
    pub fn remove(&self, id: &str) -> Result<bool, String> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut store = self.read()?;
        let before = store.people.len();
        store.people.retain(|p| p.id != id);
        if store.people.len() == before {
            return Ok(false);
        }
        self.write(&mut store)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn people() -> (tempfile::TempDir, People) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        (dir, People::new(&paths))
    }

    #[test]
    fn people_are_added_renamed_and_removed_in_a_private_file() {
        let (_d, p) = people();
        assert!(p.list().unwrap().is_empty());
        let sam = p.add("  Sam\nRiley ").unwrap();
        assert_eq!(sam.name, "Sam Riley");
        assert!(valid_id(&sam.id));
        assert!(p.exists(&sam.id) && p.exists(OWNER));
        assert!(p.add("sam riley").is_err(), "two people can't share a name");
        assert!(p.add("   ").is_err());
        let mode = std::fs::metadata(p.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(p.rename(&sam.id, "Sam").unwrap().unwrap().name, "Sam");
        assert!(p.remove(&sam.id).unwrap());
        assert!(!p.remove(&sam.id).unwrap());
        assert!(!p.exists(&sam.id));
    }

    #[test]
    fn ids_are_checked() {
        assert!(valid_id(OWNER));
        assert!(valid_id("p_01ABCD"));
        assert!(!valid_id("p_../x"));
        assert!(!valid_id("p_"));
        assert!(!valid_id("someone"));
    }
}
