//! Paired devices for the network listener: one token per device.
//!
//! A device pairs by redeeming a one-time pairing code (`POST /v1/pair`), which the owner
//! makes on the socket, as an admin device, or with `planloopd --pair`. The code is in the
//! link or QR code the app shows, so neither ever carries a long-lived secret, and each device
//! can be removed on its own (`DELETE /v1/devices/{id}`) without re-pairing the others.
//!
//! `devices.json` (0600) next to the socket holds the devices and the open codes. Tokens and
//! codes are kept only as SHA-256 hashes. An admin device (the Mac app that runs planloopd)
//! may also list and remove devices and make pairing codes over the network; other devices
//! may not. The CLI and the daemon both edit the file, so it is read again whenever it
//! changes on disk and written atomically.
//!
//! Each device and each pairing code belongs to one person (`person`, see `people`): the Mac's
//! owner unless a code was made for someone else, so a family member's phone lands in her own
//! space. Files written before people existed read as the owner's.
//!
//! The older `remote-token` file, if present, is still accepted as one admin device, so a
//! device paired before this keeps working. Removing that device deletes the file.

use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::paths::Paths;

const FILE: &str = "devices.json";
/// The id the older shared token shows up as.
pub const LEGACY_ID: &str = "dev_legacy";
/// How long a pairing code stays good.
pub const CODE_SECS: u64 = 10 * 60;
const SECRET_BYTES: usize = 32;
const CODE_BYTES: usize = 16;
const NAME_MAX: usize = 64;
/// How often a device's last connection is written down.
const LAST_SEEN_EVERY_SECS: u64 = 5 * 60;

fn owner() -> String {
    crate::people::OWNER.to_string()
}

/// One paired device, as the API shows it (never its token).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub admin: bool,
    pub created: String,
    /// Whose space the device works in.
    #[serde(default = "owner")]
    pub person: String,
    /// When it last reached this Mac, to the nearest few minutes (kip#151).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    #[serde(skip_serializing)]
    #[serde(default)]
    token_sha256: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Code {
    code_sha256: String,
    /// Unix seconds.
    expires: u64,
    /// The person the device that redeems it will belong to.
    #[serde(default = "owner")]
    person: String,
    /// The device that redeems it is an admin device: Kip in the own Mac login of the person
    /// who set Kip up, when Kip runs in a Mac login of its own.
    #[serde(default)]
    admin: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Store {
    schema: u32,
    #[serde(default)]
    devices: Vec<StoredDevice>,
    #[serde(default)]
    codes: Vec<Code>,
}

/// `Device` with its token hash, as written to the file.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredDevice {
    id: String,
    name: String,
    #[serde(default)]
    admin: bool,
    created: String,
    #[serde(default = "owner")]
    person: String,
    token_sha256: String,
    /// When it last reached this Mac (kip#151).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_seen: Option<String>,
    /// Unix seconds of `last_seen`, so it's written at most every few minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_seen_secs: Option<u64>,
    /// An id the app made once for its own install. Pairing the same install again replaces
    /// its old entry instead of adding one (kip#151). Never shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    install: Option<String>,
}

impl From<&StoredDevice> for Device {
    fn from(d: &StoredDevice) -> Device {
        Device {
            id: d.id.clone(),
            name: d.name.clone(),
            admin: d.admin,
            created: d.created.clone(),
            person: d.person.clone(),
            last_seen: d.last_seen.clone(),
            token_sha256: d.token_sha256.clone(),
        }
    }
}

/// Who a request came from, once its token checked out.
#[derive(Clone, Debug, PartialEq)]
pub struct Caller {
    pub id: String,
    pub admin: bool,
    /// Whose space the request works in.
    pub person: String,
}

/// A new pairing code and when it stops working.
#[derive(Clone, Debug)]
pub struct PairingCode {
    pub code: String,
    /// Unix seconds.
    pub expires: u64,
}

/// A device just paired: its token is shown this once.
#[derive(Clone, Debug)]
pub struct NewDevice {
    pub device: Device,
    pub token: String,
}

/// The devices file and the older shared token, read again when either changes.
#[derive(Debug)]
pub struct Devices {
    path: PathBuf,
    legacy: PathBuf,
    lock: Mutex<Cache>,
}

#[derive(Debug, Default)]
struct Cache {
    stamp: Option<(SystemTime, u64)>,
    store: Store,
    legacy_stamp: Option<(SystemTime, u64)>,
    legacy: Option<String>,
}

impl Devices {
    pub fn new(paths: &Paths) -> Devices {
        let dir = paths.socket_dir();
        Devices {
            path: dir.join(FILE),
            legacy: crate::remote::token_path(paths),
            lock: Mutex::new(Cache::default()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The device whose token this is, if any.
    pub fn check(&self, token: &str) -> Option<Caller> {
        let mut c = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.refresh(&mut c).ok()?;
        let hash = sha256_hex(token.as_bytes());
        // Look at every device, so the time taken doesn't say which one matched.
        let mut found = None;
        let mut matched = None;
        for (i, d) in c.store.devices.iter().enumerate() {
            if same(hash.as_bytes(), d.token_sha256.as_bytes()) {
                found = Some(Caller {
                    id: d.id.clone(),
                    admin: d.admin,
                    person: d.person.clone(),
                });
                matched = Some(i);
            }
        }
        // When it last connected, written at most every few minutes (kip#151).
        if let Some(i) = matched {
            let now = unix_now();
            let d = &mut c.store.devices[i];
            if d.last_seen_secs
                .is_none_or(|t| now.saturating_sub(t) >= LAST_SEEN_EVERY_SECS)
            {
                d.last_seen_secs = Some(now);
                d.last_seen = Some(crate::util::now_ts());
                let _ = self.save(&mut c);
            }
        }
        if let Some(legacy) = &c.legacy {
            if same(token.as_bytes(), legacy.as_bytes()) {
                found = Some(Caller {
                    id: LEGACY_ID.into(),
                    admin: true,
                    person: owner(),
                });
            }
        }
        found
    }

    /// Whether a device is still paired. A read error counts as yes, so a passing problem
    /// with the file doesn't cut anyone off.
    pub fn contains(&self, id: &str) -> bool {
        self.list()
            .map(|l| l.iter().any(|d| d.id == id))
            .unwrap_or(true)
    }

    /// Removes every device of `person` and the codes made for them; how many devices went.
    pub fn remove_person(&self, person: &str) -> Result<usize, String> {
        let mut c = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.refresh(&mut c)?;
        let before = c.store.devices.len();
        c.store.devices.retain(|d| d.person != person);
        c.store.codes.retain(|k| k.person != person);
        let gone = before - c.store.devices.len();
        self.save(&mut c)?;
        Ok(gone)
    }

    /// Every paired device, oldest first, the older shared token first of all.
    pub fn list(&self) -> Result<Vec<Device>, String> {
        let mut c = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.refresh(&mut c)?;
        let mut out = Vec::new();
        if c.legacy.is_some() {
            out.push(Device {
                id: LEGACY_ID.into(),
                name: "Paired earlier".into(),
                admin: true,
                created: String::new(),
                person: owner(),
                last_seen: None,
                token_sha256: String::new(),
            });
        }
        out.extend(c.store.devices.iter().map(Device::from));
        Ok(out)
    }

    /// Adds a device directly (the CLI does this for the Mac app itself).
    pub fn add(&self, name: &str, admin: bool) -> Result<NewDevice, String> {
        self.add_for(name, admin, crate::people::OWNER)
    }

    /// [`Devices::add`] for someone's own space.
    pub fn add_for(&self, name: &str, admin: bool, person: &str) -> Result<NewDevice, String> {
        let mut c = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.refresh(&mut c)?;
        let new = new_device(name, admin, person)?;
        c.store.devices.push(new.1);
        self.save(&mut c)?;
        Ok(new.0)
    }

    /// Removes a device. `false` when there was none with that id.
    pub fn remove(&self, id: &str) -> Result<bool, String> {
        let mut c = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.refresh(&mut c)?;
        if id == LEGACY_ID {
            if c.legacy.is_none() {
                return Ok(false);
            }
            match std::fs::remove_file(&self.legacy) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", self.legacy.display())),
            }
            c.legacy = None;
            c.legacy_stamp = None;
            return Ok(true);
        }
        let before = c.store.devices.len();
        c.store.devices.retain(|d| d.id != id);
        if c.store.devices.len() == before {
            return Ok(false);
        }
        self.save(&mut c)?;
        Ok(true)
    }

    /// Makes a one-time pairing code, good for `CODE_SECS`.
    pub fn new_code(&self) -> Result<PairingCode, String> {
        self.new_code_for(crate::people::OWNER)
    }

    /// A pairing code whose device lands in `person`'s space.
    pub fn new_code_for(&self, person: &str) -> Result<PairingCode, String> {
        self.make_code(person, false)
    }

    /// A pairing code for an admin device in the owner's space: Kip in the own Mac login of
    /// the person who set Kip up, when Kip runs in a Mac login of its own.
    pub fn new_admin_code(&self) -> Result<PairingCode, String> {
        self.make_code(crate::people::OWNER, true)
    }

    fn make_code(&self, person: &str, admin: bool) -> Result<PairingCode, String> {
        let mut c = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.refresh(&mut c)?;
        let now = unix_now();
        c.store.codes.retain(|k| k.expires > now);
        let code = random_hex(CODE_BYTES)?;
        let expires = now + CODE_SECS;
        c.store.codes.push(Code {
            code_sha256: sha256_hex(code.as_bytes()),
            expires,
            person: person.to_string(),
            admin,
        });
        self.save(&mut c)?;
        Ok(PairingCode { code, expires })
    }

    /// Trades a pairing code for a new device and its token. The code works once.
    /// `None` when the code is wrong, used or out of date.
    pub fn redeem(&self, code: &str, name: &str) -> Result<Option<NewDevice>, String> {
        self.redeem_for(code, name, None)
    }

    /// [redeem] for an app that names its install (`install`, an id it made once): the same
    /// install pairing again replaces its old entry, so the list doesn't fill with copies
    /// (kip#151). Never by name: two people can both have an "iPhone".
    pub fn redeem_for(
        &self,
        code: &str,
        name: &str,
        install: Option<&str>,
    ) -> Result<Option<NewDevice>, String> {
        let mut c = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.refresh(&mut c)?;
        let now = unix_now();
        let hash = sha256_hex(code.trim().as_bytes());
        let mut hit = None;
        for (i, k) in c.store.codes.iter().enumerate() {
            if same(hash.as_bytes(), k.code_sha256.as_bytes()) && k.expires > now {
                hit = Some(i);
            }
        }
        let Some(i) = hit else {
            return Ok(None);
        };
        let code = c.store.codes.remove(i);
        c.store.codes.retain(|k| k.expires > now);
        let mut new = new_device(name, code.admin, &code.person)?;
        let install = install.filter(|id| is_install_id(id));
        if let Some(id) = install {
            c.store
                .devices
                .retain(|d| d.admin || d.install.as_deref() != Some(id));
            new.1.install = Some(id.to_string());
        }
        c.store.devices.push(new.1);
        self.save(&mut c)?;
        Ok(Some(new.0))
    }

    fn refresh(&self, c: &mut Cache) -> Result<(), String> {
        let stamp = stamp(&self.path);
        if stamp != c.stamp {
            c.store = match std::fs::read_to_string(&self.path) {
                Ok(text) => {
                    check_private(&self.path)?;
                    serde_json::from_str(&text)
                        .map_err(|e| format!("{}: {e}", self.path.display()))?
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Store::default(),
                Err(e) => return Err(format!("{}: {e}", self.path.display())),
            };
            c.stamp = stamp;
        }
        let lstamp = stamp_of(&self.legacy);
        if lstamp != c.legacy_stamp {
            c.legacy = match std::fs::read_to_string(&self.legacy) {
                Ok(text) if check_private(&self.legacy).is_ok() => {
                    let t = text.trim().to_string();
                    (t.len() == SECRET_BYTES * 2 && t.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then_some(t)
                }
                _ => None,
            };
            c.legacy_stamp = lstamp;
        }
        Ok(())
    }

    fn save(&self, c: &mut Cache) -> Result<(), String> {
        c.store.schema = 1;
        let dir = self
            .path
            .parent()
            .ok_or_else(|| format!("{} has no folder", self.path.display()))?;
        if !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let bytes = serde_json::to_vec_pretty(&c.store).map_err(|e| e.to_string())?;
        // Written 0600 from the start, then renamed into place.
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
        c.stamp = stamp(&self.path);
        Ok(())
    }
}

/// The JSON a device sees for itself or in the list.
pub fn device_json(d: &Device) -> Value {
    let mut v = json!({"id": d.id, "name": d.name, "admin": d.admin, "created": d.created, "person": d.person});
    if let Some(seen) = &d.last_seen {
        v["last_seen"] = json!(seen);
    }
    v
}

/// An app's install id: 8 to 64 letters, digits and dashes (a UUID, say).
fn is_install_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn new_device(name: &str, admin: bool, person: &str) -> Result<(NewDevice, StoredDevice), String> {
    let token = random_hex(SECRET_BYTES)?;
    let stored = StoredDevice {
        id: crate::util::new_id("dev_"),
        name: clean_name(name),
        admin,
        created: crate::util::now_ts(),
        person: person.to_string(),
        token_sha256: sha256_hex(token.as_bytes()),
        last_seen: None,
        last_seen_secs: None,
        install: None,
    };
    let device = Device::from(&stored);
    Ok((NewDevice { device, token }, stored))
}

/// One line, no control characters, at most `NAME_MAX` characters; "Device" when empty.
pub fn clean_name(name: &str) -> String {
    let one: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let squeezed = one.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = squeezed.chars().take(NAME_MAX).collect();
    if cut.is_empty() {
        "Device".into()
    } else {
        cut
    }
}

fn check_private(path: &Path) -> Result<(), String> {
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "{} is readable by other users; chmod 600 it",
            path.display()
        ));
    }
    Ok(())
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    stamp_of(path)
}

fn stamp_of(path: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_hex(n: usize) -> Result<String, String> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Compares in time that depends only on the lengths.
fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> (tempfile::TempDir, Devices) {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let devices = Devices::new(&paths);
        (d, devices)
    }

    #[test]
    fn a_code_pairs_one_device_once() {
        let (_d, dev) = devices();
        let code = dev.new_code().unwrap();
        assert_eq!(code.code.len(), CODE_BYTES * 2);
        let new = dev.redeem(&code.code, "Todd's iPhone").unwrap().unwrap();
        assert_eq!(new.device.name, "Todd's iPhone");
        assert!(!new.device.admin, "a paired phone is not an admin");
        assert!(new.device.id.starts_with("dev_"));
        assert_eq!(
            dev.check(&new.token),
            Some(Caller {
                id: new.device.id.clone(),
                admin: false,
                person: crate::people::OWNER.into(),
            })
        );
        assert!(
            dev.redeem(&code.code, "again").unwrap().is_none(),
            "a code works once"
        );
        assert!(dev.redeem(&"0".repeat(32), "x").unwrap().is_none());
        assert!(dev.check(&"0".repeat(64)).is_none());
    }

    /// kip#151: the same install pairing again replaces its entry; the same name doesn't.
    #[test]
    fn pairing_the_same_install_again_replaces_its_entry() {
        let (_d, dev) = devices();
        let install = "6F0D2C1A-3B4E-4F5A-9C8D-1E2F3A4B5C6D";
        let first = dev
            .redeem_for(&dev.new_code().unwrap().code, "iPhone", Some(install))
            .unwrap()
            .unwrap();
        let other = dev
            .redeem_for(
                &dev.new_code().unwrap().code,
                "iPhone",
                Some("another-install-1"),
            )
            .unwrap()
            .unwrap();
        let again = dev
            .redeem_for(&dev.new_code().unwrap().code, "iPhone", Some(install))
            .unwrap()
            .unwrap();
        let ids: Vec<String> = dev.list().unwrap().into_iter().map(|d| d.id).collect();
        assert!(!ids.contains(&first.device.id), "the old entry went");
        assert!(ids.contains(&other.device.id), "another iPhone stays");
        assert!(ids.contains(&again.device.id));
        assert!(dev.check(&first.token).is_none());
        // A bad install id is ignored, never matched.
        let odd = dev
            .redeem_for(&dev.new_code().unwrap().code, "iPhone", Some("x"))
            .unwrap()
            .unwrap();
        assert!(dev.list().unwrap().iter().any(|d| d.id == odd.device.id));
        let text = std::fs::read_to_string(&dev.path).unwrap();
        assert!(!device_json(&again.device).to_string().contains(install));
        assert!(text.contains(install), "kept in the file, never shown");
    }

    #[test]
    fn a_device_says_when_it_last_connected() {
        let (_d, dev) = devices();
        let new = dev
            .redeem(&dev.new_code().unwrap().code, "iPad")
            .unwrap()
            .unwrap();
        assert!(dev.list().unwrap()[0].last_seen.is_none());
        dev.check(&new.token).unwrap();
        let seen = dev.list().unwrap()[0].last_seen.clone();
        assert!(seen.is_some());
        assert_eq!(
            device_json(&dev.list().unwrap()[0])["last_seen"],
            json!(seen)
        );
    }

    #[test]
    fn the_file_is_0600_and_holds_no_token_or_code() {
        let (_d, dev) = devices();
        let code = dev.new_code().unwrap();
        let new = dev.redeem(&code.code, "iPad").unwrap().unwrap();
        let admin = dev.add("This Mac", true).unwrap();
        let text = std::fs::read_to_string(dev.path()).unwrap();
        assert!(!text.contains(&new.token));
        assert!(!text.contains(&admin.token));
        assert!(!text.contains(&code.code));
        assert_eq!(
            std::fs::metadata(dev.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!format!("{:?}", new.device).contains(&new.token));
    }

    #[test]
    fn a_code_made_for_someone_pairs_into_their_space() {
        let (_d, devices) = devices();
        let code = devices.new_code_for("p_sam1").unwrap();
        let new = devices.redeem(&code.code, "Sam's iPhone").unwrap().unwrap();
        assert_eq!(new.device.person, "p_sam1");
        assert_eq!(devices.check(&new.token).unwrap().person, "p_sam1");
        let mine = devices
            .redeem(&devices.new_code().unwrap().code, "iPad")
            .unwrap()
            .unwrap();
        assert_eq!(mine.device.person, crate::people::OWNER);
        assert_eq!(devices.remove_person("p_sam1").unwrap(), 1);
        assert!(devices.check(&new.token).is_none());
        assert!(devices.check(&mine.token).is_some());
    }

    #[test]
    fn an_admin_code_pairs_an_admin_device_in_the_owners_space() {
        let (_d, devices) = devices();
        let code = devices.new_admin_code().unwrap();
        let new = devices
            .redeem(&code.code, "Todd's Mac login")
            .unwrap()
            .unwrap();
        assert!(new.device.admin);
        assert_eq!(new.device.person, crate::people::OWNER);
        let phone = devices
            .redeem(&devices.new_code().unwrap().code, "iPhone")
            .unwrap()
            .unwrap();
        assert!(!phone.device.admin, "an ordinary code never makes an admin");
    }

    #[test]
    fn an_expired_code_is_refused() {
        let (_d, dev) = devices();
        let code = dev.new_code().unwrap();
        // Age the code on disk, as another process (or time) would.
        let mut store: Value =
            serde_json::from_str(&std::fs::read_to_string(dev.path()).unwrap()).unwrap();
        store["codes"][0]["expires"] = json!(1);
        std::fs::write(dev.path(), serde_json::to_vec(&store).unwrap()).unwrap();
        // A same-size rewrite within the same mtime tick could look unchanged; force a reread.
        dev.lock.lock().unwrap().stamp = None;
        assert!(dev.redeem(&code.code, "late").unwrap().is_none());
    }

    #[test]
    fn removing_a_device_revokes_only_it() {
        let (_d, dev) = devices();
        let a = dev.add("iPhone", false).unwrap();
        let b = dev.add("iPad", false).unwrap();
        assert!(dev.remove(&a.device.id).unwrap());
        assert!(!dev.remove(&a.device.id).unwrap());
        assert!(dev.check(&a.token).is_none());
        assert!(dev.check(&b.token).is_some());
        let ids: Vec<_> = dev.list().unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, vec![b.device.id]);
    }

    #[test]
    fn another_process_adding_a_device_is_seen() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let daemon = Devices::new(&paths);
        assert!(daemon.list().unwrap().is_empty());
        let cli = Devices::new(&paths);
        let mac = cli.add("This Mac", true).unwrap();
        assert_eq!(
            daemon.check(&mac.token),
            Some(Caller {
                id: mac.device.id,
                admin: true,
                person: crate::people::OWNER.into(),
            })
        );
    }

    #[test]
    fn the_older_shared_token_is_an_admin_device_until_removed() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        let token = crate::remote::create_legacy_token(&paths).unwrap();
        let dev = Devices::new(&paths);
        assert_eq!(
            dev.check(&token),
            Some(Caller {
                id: LEGACY_ID.into(),
                admin: true,
                person: crate::people::OWNER.into(),
            })
        );
        assert_eq!(dev.list().unwrap()[0].id, LEGACY_ID);
        assert!(dev.remove(LEGACY_ID).unwrap());
        assert!(dev.check(&token).is_none());
        assert!(!crate::remote::token_path(&paths).exists());
    }

    #[test]
    fn names_are_one_short_line() {
        assert_eq!(clean_name("  Todd's\niPhone\t "), "Todd's iPhone");
        assert_eq!(clean_name(""), "Device");
        assert_eq!(clean_name(&"x".repeat(200)).chars().count(), NAME_MAX);
    }
}
