//! One command on a person's own Mac: what may be asked for, the proof that they allowed it,
//! and the small program that runs it (shipyard-media/kip#226).
//!
//! planloopd's daemon never runs a command on the host. It asks the person and passes the
//! request to Kip for Mac in that person's own login ([`crate::macs`]). Kip for Mac starts
//! `planloopd run-on-this-mac` ([`run_from_stdin`]), which is this same binary as a separate,
//! short-lived process in that login, with no network of its own. It checks everything again,
//! because the daemon that sent the request may belong to someone else's login:
//!
//! 1. The command is for this Mac, hasn't expired and hasn't run before.
//! 2. The person allowed exactly this command, folder and Mac ([`allowed_by`]): on this Mac, on
//!    an iPhone this Mac was linked to, or through the agent of this same login. Or a standing
//!    answer of theirs covers it, and it's an ordinary command ([`standing`]).
//! 3. It isn't an administrator command ([`refusal`]).
//!
//! Then it runs `/bin/zsh -f -c <command>` with a clean environment and no terminal, under
//! macOS's sandbox with Kip's own files and local ports closed ([`seatbelt_profile`]). One that
//! ran on a standing answer, so nobody read it first, is held to more ([`Fence`]).
//!
//! ## Standing answers (shipyard-media/kip#238)
//!
//! There are two, and this Mac keeps both itself, beside its record of what ran, where a command
//! can't reach them:
//!
//! - **One chat.** The person chose Allow All in This Chat. It comes with the same proofs as an
//!   Allow does, over [`ChatOk`], so the daemon can't make one up, and one that was taken back
//!   stays taken back.
//! - **Ask only about risky ones**, a setting on this Mac ([`Asks`]).
//!
//! Which chat a command belongs to, and with the setting that a person asked at all, is the
//! daemon's word. What neither can do is pass a risky command: this program reads the command
//! itself ([`crate::mac_risk`]).

use std::io::{BufRead, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::mac_risk::{self, Verdict};
use planloop_contract::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The longest command a card shows. It is shown whole, so it has to stay readable.
pub const MAX_COMMAND: usize = 4000;
pub const MAX_FOLDER: usize = 1000;
/// How long a command may run.
pub const RUN_LIMIT: Duration = Duration::from_secs(5 * 60);
/// What is kept of the output: this much from its start and the rest from its end.
const KEEP_HEAD: usize = 12 * 1024;
const KEEP_TAIL: usize = 36 * 1024;
/// Between asking a command to end and ending it.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// Two Macs' clocks may differ by this much.
const CLOCK_SLACK: u64 = 60;

// ---------- what may be asked for ----------

/// A character that shows as nothing, or changes how what's around it is shown, so a card
/// could show one command while another one runs.
fn hides_something(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(c,
            '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}'
            | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}')
        // Spaces that look like an ordinary one, and aren't one to the shell.
        || (c.is_whitespace() && !matches!(c, ' ' | '\n' | '\t'))
}

/// Why a command can't be asked for, in words for the model. None when it can.
pub fn refusal(command: &str, folder: &str) -> Option<String> {
    if command.trim().is_empty() {
        return Some("the command is empty".into());
    }
    if command.len() > MAX_COMMAND {
        return Some(format!(
            "the command is longer than {MAX_COMMAND} bytes, which is more than a person can check on a card; do it in smaller steps"
        ));
    }
    if command.chars().any(hides_something) {
        return Some(
            "the command has a hidden or unusual character, so the card couldn't show exactly what would run; write it with plain characters"
                .into(),
        );
    }
    if folder.len() > MAX_FOLDER
        || folder
            .chars()
            .any(|c| hides_something(c) || c == '\n' || c == '\t')
        || !(folder == "~" || folder.starts_with("~/") || folder.starts_with('/'))
    {
        return Some(
            "the folder has to be a full path, or start with ~ for the home folder".into(),
        );
    }
    admin_words(command).map(|what| {
        format!(
            "{what} needs an administrator, and Kip doesn't run administrator commands on the Mac"
        )
    })
}

/// The part of a command that asks for administrator rights, if one is plain to see. macOS is
/// what really stops them ([`seatbelt_profile`], and there's no terminal to type a password
/// in); this says no before anyone is asked.
fn admin_words(command: &str) -> Option<&'static str> {
    // Quotes and backslashes don't change which program the shell starts.
    let plain: String = command
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect::<String>()
        .to_ascii_lowercase();
    if plain
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .contains("with administrator privileges")
    {
        return Some("\"with administrator privileges\"");
    }
    let name = |w: &str| w.rsplit('/').next().unwrap_or(w).to_string();
    let ends = |c: char| c.is_whitespace() || ";|&(){}<>`$=".contains(c);
    for word in plain.split(ends).filter(|w| !w.is_empty()) {
        match name(word).as_str() {
            "sudo" => return Some("sudo"),
            "doas" => return Some("doas"),
            "authopen" => return Some("authopen"),
            _ => {}
        }
    }
    // `su` is a word people also search for: only where a command starts.
    let starts = |c: char| ";|&(){}`\n".contains(c);
    for part in plain.split(starts) {
        let mut words = part.split_whitespace().skip_while(|w| {
            matches!(
                *w,
                "exec" | "command" | "nohup" | "time" | "env" | "then" | "do" | "else" | "!"
            )
        });
        if words.next().map(name).as_deref() == Some("su") {
            return Some("su");
        }
    }
    None
}

// ---------- the proof ----------

/// What the person allows: these exact words, in this folder, on this Mac, until then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowance {
    pub id: String,
    /// The Mac's own name for itself (`macs::Hello::runner`), not the name people see.
    pub mac: String,
    pub command: String,
    pub folder: String,
    /// Unix seconds.
    pub expires: u64,
}

impl Allowance {
    /// The bytes a proof is made over. Kip's Swift code builds the same ones
    /// (`CommandAsk.proofMessage`); [`tests::proof_message`] and its Swift twin share a case.
    pub fn message(&self) -> Vec<u8> {
        let mut m = format!(
            "kip-mac-command/1\n{}\n{}\n{}\n{}\n",
            self.id,
            self.mac,
            self.expires,
            self.folder.len()
        )
        .into_bytes();
        m.extend(self.folder.as_bytes());
        m.extend(format!("\n{}\n", self.command.len()).as_bytes());
        m.extend(self.command.as_bytes());
        m
    }

    pub fn proof(&self, key: &str) -> String {
        hmac_hex(key.as_bytes(), &self.message())
    }
}

/// How long Allow All in This Chat lasts at most.
pub const CHAT_OK_DAYS: u64 = 30;

/// Allow All in This Chat: ordinary commands of this chat may run on this Mac without a card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatOk {
    pub chat: String,
    pub mac: String,
    /// When it was given and when it ends, in Unix seconds.
    pub at: u64,
    pub until: u64,
}

impl ChatOk {
    pub fn new(chat: &str, mac: &str) -> ChatOk {
        let at = unix_now();
        ChatOk {
            chat: chat.into(),
            mac: mac.into(),
            at,
            until: at + CHAT_OK_DAYS * 24 * 3600,
        }
    }

    /// The bytes a proof is made over, the same in Kip's Swift code (`ChatOk.proofMessage`).
    pub fn message(&self) -> Vec<u8> {
        format!(
            "kip-mac-chat/1\n{}\n{}\n{}\n{}",
            self.mac, self.at, self.until, self.chat
        )
        .into_bytes()
    }

    pub fn proof(&self, key: &str) -> String {
        hmac_hex(key.as_bytes(), &self.message())
    }

    fn holds(&self, now: u64) -> bool {
        self.at <= now.saturating_add(CLOCK_SLACK)
            && self.until >= now
            && self.until.saturating_sub(self.at) <= CHAT_OK_DAYS * 24 * 3600
    }
}

/// A conversation's id: it names a file here.
pub fn valid_chat(chat: &str) -> bool {
    (6..=64).contains(&chat.len())
        && chat.starts_with("conv_")
        && chat
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// When a Mac asks (Settings › General › Commands on This Mac, Ask Before).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asks {
    #[default]
    Every,
    Risky,
}

/// The setting, as Kip for Mac wrote it. Anything else there asks about every command.
pub fn asks(dir: &Path) -> Asks {
    std::fs::read(dir.join("asks.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| serde_json::from_value(v["ask"].clone()).ok())
        .unwrap_or_default()
}

/// What this Mac keeps about one chat: that commands are allowed until then, or that this was
/// taken back, and when.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChatFile {
    #[serde(default)]
    mac: String,
    #[serde(default)]
    at: u64,
    #[serde(default)]
    until: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    off: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    by: String,
}

fn chat_file(dir: &Path, chat: &str) -> PathBuf {
    dir.join("chats").join(format!("{chat}.json"))
}

fn read_chat(dir: &Path, chat: &str) -> ChatFile {
    std::fs::read(chat_file(dir, chat))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// What Kip for Mac shows the agent of its own login, to say that it runs in that login.
pub fn login_proof(key: &str, mac: &str) -> String {
    hmac_hex(key.as_bytes(), format!("kip-mac-login/1\n{mac}").as_bytes())
}

/// HMAC-SHA256 (RFC 2104), in hex.
pub fn hmac_hex(key: &[u8], message: &[u8]) -> String {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |x: u8| block.map(|b| b ^ x);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    let outer = Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize();
    outer.iter().map(|b| format!("{b:02x}")).collect()
}

/// In time that depends only on the lengths.
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

pub fn valid_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The key only this Mac login can read: made by the owner's planloopd, 0600. With it that
/// planloopd vouches for an answer it got from one of the owner's paired devices, and nobody
/// else's login takes its word.
pub fn read_login_key(path: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
        return None;
    }
    let key = std::fs::read_to_string(path).ok()?.trim().to_string();
    valid_key(&key).then_some(key)
}

// ---------- running it ----------

/// A key an iPhone or iPad got from this Mac's screen, once.
#[derive(Debug, Clone, Deserialize)]
pub struct LinkedDevice {
    pub name: String,
    pub key: String,
}

/// What Kip for Mac passes on stdin, on one line.
#[derive(Debug, Clone, Deserialize)]
pub struct Order {
    /// What the agent asks to run now.
    pub ask: Allowance,
    /// This Mac's own name for itself.
    pub mac: String,
    /// The proofs that came with it.
    #[serde(default)]
    pub proofs: Proofs,
    /// What the person allowed on this Mac's screen for this id, as the card showed it.
    #[serde(default)]
    pub allowed_here: Option<Allowance>,
    #[serde(default)]
    pub linked: Vec<LinkedDevice>,
    /// Where this login's own agent keeps its key, if this login runs one.
    #[serde(default)]
    pub login_key: Option<PathBuf>,
    /// The record of what ran here.
    pub log: PathBuf,
    /// More folders to keep the command out of, and local ports.
    #[serde(default)]
    pub protect: Vec<PathBuf>,
    #[serde(default)]
    pub ports: Vec<u16>,
    /// The chat it's for, as the agent says.
    #[serde(default)]
    pub chat: Option<String>,
    /// Allow All in This Chat, when the person chose it, with proofs of its own.
    #[serde(default)]
    pub chat_ok: Option<ChatOk>,
    #[serde(default)]
    pub chat_proofs: Proofs,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Proofs {
    /// From the iPhone or iPad the person answered on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// From the agent, for the owner of its login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

/// Whose key made one of these proofs, or None.
fn proven(
    proofs: &Proofs,
    linked: &[LinkedDevice],
    login_key: Option<&str>,
    proof: impl Fn(&str) -> String,
) -> Option<String> {
    if let Some(given) = &proofs.device {
        for d in linked.iter().filter(|d| valid_key(&d.key)) {
            if same(given, &proof(&d.key)) {
                return Some(d.name.clone());
            }
        }
    }
    match (&proofs.agent, login_key) {
        (Some(given), Some(key)) if same(given, &proof(key)) => Some("a paired device".into()),
        _ => None,
    }
}

/// Who allowed exactly this, or None. `login_key` is this login's own agent's key.
pub fn allowed_by(order: &Order, login_key: Option<&str>) -> Option<String> {
    if order.allowed_here.as_ref() == Some(&order.ask) {
        return Some("this Mac".into());
    }
    proven(&order.proofs, &order.linked, login_key, |k| {
        order.ask.proof(k)
    })
}

/// Keeps Allow All in This Chat, when this order brings one that's proven and newer than the
/// last time the person took it back.
fn learn_chat_ok(order: &Order, login_key: Option<&str>, dir: &Path, now: u64) {
    let Some(ok) = order.chat_ok.as_ref() else {
        return;
    };
    let fits = ok.mac == order.mac
        && order.chat.as_deref() == Some(ok.chat.as_str())
        && valid_chat(&ok.chat)
        && ok.holds(now);
    if !fits {
        return;
    }
    let Some(by) = proven(&order.chat_proofs, &order.linked, login_key, |k| {
        ok.proof(k)
    }) else {
        return;
    };
    let kept = read_chat(dir, &ok.chat);
    if kept.off.is_some_and(|off| ok.at <= off) || ok.at <= kept.at {
        return;
    }
    let file = ChatFile {
        mac: ok.mac.clone(),
        at: ok.at,
        until: ok.until,
        off: None,
        by,
    };
    let path = chat_file(dir, &ok.chat);
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(bytes) = serde_json::to_vec(&file) {
        if let Err(e) = crate::util::atomic_write(&path, &bytes) {
            eprintln!("run-on-this-mac: {}: {e}", path.display());
        }
    }
}

/// The standing answer that covers this order, or None. Only for an ordinary command.
fn standing(order: &Order, dir: &Path, now: u64) -> Option<&'static str> {
    if let Some(chat) = order.chat.as_deref().filter(|c| valid_chat(c)) {
        let kept = read_chat(dir, chat);
        if kept.off.is_none() && kept.mac == order.mac && kept.at > 0 && kept.until >= now {
            return Some("this chat");
        }
    }
    (asks(dir) == Asks::Risky).then_some("your setting")
}

/// How a command was allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowed {
    pub by: String,
    /// It ran on a standing answer: the folders it may change, as [`mac_risk::judge`] found them.
    pub folders: Option<Vec<String>>,
}

/// Why a command doesn't run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum No {
    /// It isn't for this Mac, came too late, or can't be run at all.
    Refused(String),
    /// The person has to look at it first.
    Ask(String),
}

/// Everything checked before a command starts. The words go back to the agent.
pub fn check(order: &Order, login_key: Option<&str>, home: &Path, now: u64) -> Result<Allowed, No> {
    let no = |why: &str| No::Refused(why.to_string());
    let ask = &order.ask;
    if ask.mac != order.mac {
        return Err(no("it was allowed for another Mac"));
    }
    if ask.expires.saturating_add(CLOCK_SLACK) < now {
        return Err(no("the time to allow it had run out"));
    }
    if let Some(why) = refusal(&ask.command, &ask.folder) {
        return Err(No::Refused(why));
    }
    let dir = order.log.parent().unwrap_or(Path::new("/"));
    learn_chat_ok(order, login_key, dir, now);
    let allowed = match allowed_by(order, login_key) {
        Some(by) => Allowed { by, folders: None },
        None => {
            let by = standing(order, dir, now).ok_or(No::Ask(
                "this Mac couldn't confirm that the person allowed exactly this command".into(),
            ))?;
            match mac_risk::judge(&ask.command, &ask.folder, home.to_str()) {
                Verdict::Ordinary(folders) => Allowed {
                    by: by.into(),
                    folders: Some(folders),
                },
                Verdict::Risky(why) => return Err(No::Ask(why.plain().into())),
            }
        }
    };
    if ran_before(&order.log, &ask.id).map_err(No::Refused)? {
        return Err(no("it ran once already, and each OK is for one run"));
    }
    Ok(allowed)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Whether the record has this id. A record that's there and can't be read stops the command:
/// otherwise an OK could be used twice.
fn ran_before(log: &Path, id: &str) -> Result<bool, String> {
    let f = match std::fs::File::open(log) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("the record of what ran on this Mac couldn't be read".into()),
    };
    for line in std::io::BufReader::new(f).lines() {
        let line = line.map_err(|_| "the record of what ran on this Mac couldn't be read")?;
        if serde_json::from_str::<Value>(&line).is_ok_and(|v| v["id"] == id) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn record(log: &Path, line: &Value) -> Result<(), String> {
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log)
        .map_err(|e| e.to_string())?;
    f.write_all(format!("{line}\n").as_bytes())
        .map_err(|e| e.to_string())
}

/// Kip's own places in a home folder: keys, sign-ins, settings, chats, memory.
fn kips_folders(home: &Path) -> Vec<PathBuf> {
    [
        ".exeat",
        "Planloop",
        "Musterbook",
        "Library/Application Support/Planloop",
        "Library/Application Support/Kip",
        "Library/Application Support/PrivateNetwork",
        "Library/Caches/Planloop",
        "Library/Preferences/com.toddw.Kip.plist",
    ]
    .iter()
    .map(|p| home.join(p))
    .collect()
}

fn quoted(p: &Path) -> Option<String> {
    let s = p.to_str()?;
    (p.is_absolute() && !s.chars().any(char::is_control))
        .then(|| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
}

fn as_written(all: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut paths: Vec<String> = Vec::new();
    for p in all {
        for p in [Some(p.clone()), p.canonicalize().ok()]
            .into_iter()
            .flatten()
        {
            let q = quoted(&p).ok_or("one of the folders has a name this Mac can't protect")?;
            if !paths.contains(&q) {
                paths.push(q);
            }
        }
    }
    Ok(paths)
}

/// What a command that ran on a standing answer is held to. Whatever a project's own build or
/// script does once it runs, it changes nothing of the person's but the folders it works in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fence {
    /// Can't be changed: the home folder and other disks.
    pub closed: Vec<PathBuf>,
    /// Can, inside those: the folders it works in, and what build tools keep for themselves.
    pub open: Vec<PathBuf>,
    /// Can't be read either: keys, sign-ins, mail, texts, browsers.
    pub hidden: Vec<PathBuf>,
}

impl Fence {
    pub fn new(home: &Path, folders: &[String]) -> Fence {
        let full = |f: &String| match f.strip_prefix('~') {
            Some(rest) => home.join(rest.trim_start_matches('/')),
            None => PathBuf::from(f),
        };
        // A folder that is really a link to somewhere else opens only if that place is one to
        // work in too.
        let fine = |p: &PathBuf| {
            p.canonicalize().map_or(true, |real| {
                real.to_str().is_some_and(|r| {
                    matches!(mac_risk::judge("true", r, home.to_str()), Verdict::Ordinary(f) if !f.is_empty())
                })
            })
        };
        let mut open: Vec<PathBuf> = folders.iter().map(full).filter(fine).collect();
        open.extend(
            mac_risk::LIBRARY_FOR_BUILDS
                .iter()
                .map(|n| home.join("Library").join(n)),
        );
        // Not the folders on PATH, where a program would stand in for another one later.
        open.extend(
            [
                ".cargo/registry",
                ".cargo/git",
                ".cargo/.package-cache",
                ".cargo/.package-cache-mutate",
                ".cargo/.global-cache",
                ".swiftpm",
                ".npm",
                ".cache",
                ".gradle/caches",
                "go/pkg",
            ]
            .iter()
            .map(|n| home.join(n)),
        );
        let hidden = [
            ".ssh",
            ".gnupg",
            ".aws",
            ".azure",
            ".kube",
            ".docker",
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
            ".config/gh",
            ".config/gcloud",
            ".config/op",
            ".cargo/credentials.toml",
            ".zsh_history",
            ".bash_history",
            ".zsh_sessions",
            "Library/Messages",
            "Library/Mail",
            "Library/Safari",
            "Library/Cookies",
            "Library/Containers/com.apple.Safari",
            "Library/Application Support/Google/Chrome",
            "Library/Application Support/Firefox",
            "Library/Application Support/Arc",
            "Library/Application Support/BraveSoftware",
            "Library/Application Support/Microsoft Edge",
            "Library/Application Support/AddressBook",
            "Library/Group Containers/group.com.apple.notes",
        ]
        .iter()
        .map(|n| home.join(n))
        .collect();
        Fence {
            closed: vec![
                home.to_path_buf(),
                "/Volumes".into(),
                "/Users/Shared".into(),
            ],
            open,
            hidden,
        }
    }
}

/// The confinement a command runs in: everything the person may do, but for Kip's own files
/// and local ports. macOS also refuses to start a program that switches to another user, such
/// as sudo, from inside one. `ps` and `top` are such programs and only look, so they may.
///
/// Every path is given as written and as it really is, because the sandbox matches the latter.
/// One that can't be written down safely is an error: leaving it out would leave it open.
pub fn seatbelt_profile(
    protect: &[PathBuf],
    ports: &[u16],
    fence: Option<&Fence>,
) -> Result<String, String> {
    let paths = as_written(protect)?;
    let mut out = String::from("(version 1)\n(allow default)\n");
    // The last rule that fits wins, so what opens a folder comes after what closes the home
    // folder, and what protects Kip's own and the person's keys comes last of all.
    if let Some(f) = fence {
        for p in as_written(&f.closed)? {
            out.push_str(&format!("(deny file-write* (subpath {p}))\n"));
        }
        for p in as_written(&f.open)? {
            out.push_str(&format!("(allow file-write* (subpath {p}))\n"));
        }
        for p in as_written(&f.hidden)? {
            out.push_str(&format!("(deny file-read* file-write* (subpath {p}))\n"));
        }
    }
    for p in &paths {
        out.push_str(&format!(
            "(deny file-read* file-write* (subpath {p}))\n(deny network-outbound (subpath {p}))\n"
        ));
    }
    for port in ports {
        out.push_str(&format!(
            "(deny network-outbound (remote ip \"localhost:{port}\"))\n"
        ));
    }
    out.push_str("(deny process-exec (literal \"/usr/bin/sudo\") (literal \"/usr/bin/su\") (literal \"/usr/libexec/authopen\"))\n");
    out.push_str(
        "(allow process-exec (with no-sandbox) (literal \"/bin/ps\") (literal \"/usr/bin/top\"))\n",
    );
    Ok(out)
}

/// The first and last of what a command printed.
#[derive(Default)]
struct Kept {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    dropped: u64,
}

impl Kept {
    fn push(&mut self, bytes: &[u8]) {
        let room = KEEP_HEAD.saturating_sub(self.head.len()).min(bytes.len());
        self.head.extend(&bytes[..room]);
        self.tail.extend(&bytes[room..]);
        while self.tail.len() > KEEP_TAIL {
            self.tail.pop_front();
            self.dropped += 1;
        }
    }

    /// Plain text, with secrets, colors and control characters taken out.
    fn text(self) -> (String, bool) {
        let cut = self.dropped > 0;
        let tail: Vec<u8> = self.tail.into();
        let text = if cut {
            format!(
                "{}\n[… part of the output left out …]\n{}",
                String::from_utf8_lossy(&self.head),
                String::from_utf8_lossy(&tail)
            )
        } else {
            let mut all = self.head;
            all.extend(tail);
            String::from_utf8_lossy(&all).into_owned()
        };
        (redact_secrets(&plain_text(&text)), cut)
    }
}

fn plain_text(s: &str) -> String {
    static ANSI: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let ansi = ANSI.get_or_init(|| {
        regex::Regex::new("\u{1b}(\\[[0-?]*[ -/]*[@-~]|\\][^\u{7}\u{1b}]*(\u{7}|\u{1b}\\\\)|[@-_])")
            .expect("valid pattern")
    });
    ansi.replace_all(s, "")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// Checks the order and runs it. `stop` hears once when the person pressed Stop, or when Kip
/// is gone. What comes back is what the agent gets.
pub fn carry_out(order: &Order, home: &Path, stop: &mpsc::Receiver<()>, limit: Duration) -> Value {
    let key = order.login_key.as_deref().and_then(read_login_key);
    let refused = |why: String| json!({"state": "refused", "why": why});
    let allowed = match check(order, key.as_deref(), home, unix_now()) {
        Ok(a) => a,
        Err(No::Refused(why)) => return refused(why),
        Err(No::Ask(why)) => return json!({"state": "ask", "why": why}),
    };
    let ask = &order.ask;
    let folder = match ask.folder.strip_prefix('~') {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(&ask.folder),
    };
    if !folder.is_dir() {
        return refused(format!("there is no folder {} on this Mac", ask.folder));
    }
    let mut protect = kips_folders(home);
    protect.extend(order.protect.iter().cloned());
    if let Some(dir) = order.log.parent() {
        protect.push(dir.to_path_buf());
    }
    let fence = allowed.folders.as_deref().map(|f| Fence::new(home, f));
    let mut cmd = match shell(&ask.command, &protect, &order.ports, fence.as_ref()) {
        Ok(c) => c,
        Err(why) => return refused(why),
    };
    // The record first: a command that can't be recorded doesn't run.
    let mut started = json!({"id": ask.id, "at": crate::util::now_ts(), "state": "started",
        "command": redact_secrets(&ask.command), "folder": ask.folder, "allowed_on": allowed.by});
    if fence.is_some() {
        started["standing"] = json!(true);
    }
    if record(&order.log, &started).is_err() {
        return refused("this Mac couldn't write down that it runs, so it didn't".into());
    }
    let mut result = run(&mut cmd, home, &folder, stop, limit);
    if fence.is_some() {
        result["standing"] = json!(true);
    }
    let mut done = json!({"id": ask.id, "at": crate::util::now_ts()});
    for k in ["state", "exit", "ms", "why"] {
        if let Some(v) = result.get(k) {
            done[k] = v.clone();
        }
    }
    let _ = record(&order.log, &done);
    result
}

#[cfg(target_os = "macos")]
fn shell(
    command: &str,
    protect: &[PathBuf],
    ports: &[u16],
    fence: Option<&Fence>,
) -> Result<std::process::Command, String> {
    let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
    c.arg("-p")
        .arg(seatbelt_profile(protect, ports, fence)?)
        .args(["/bin/zsh", "-f", "-c", command]);
    Ok(c)
}

/// Only Kip for Mac uses this; elsewhere (tests on Linux) there is no such sandbox.
#[cfg(not(target_os = "macos"))]
fn shell(
    command: &str,
    protect: &[PathBuf],
    ports: &[u16],
    fence: Option<&Fence>,
) -> Result<std::process::Command, String> {
    seatbelt_profile(protect, ports, fence)?;
    let mut c = std::process::Command::new("/bin/sh");
    c.args(["-c", command]);
    Ok(c)
}

/// Nothing of Kip's own environment. PATH has the usual places for a person's own tools.
fn environment(home: &Path) -> Vec<(&'static str, String)> {
    let user = std::env::var("USER")
        .ok()
        .or_else(|| home.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let mut env = vec![
        ("HOME", home.to_string_lossy().into_owned()),
        ("USER", user.clone()),
        ("LOGNAME", user),
        ("SHELL", "/bin/zsh".into()),
        (
            "PATH",
            "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
                .into(),
        ),
        ("LANG", "en_US.UTF-8".into()),
        ("TERM", "dumb".into()),
        ("NO_COLOR", "1".into()),
        ("PAGER", "cat".into()),
        ("GIT_TERMINAL_PROMPT", "0".into()),
    ];
    if let Ok(tmp) = std::env::var("TMPDIR") {
        env.push(("TMPDIR", tmp));
    }
    env
}

fn run(
    cmd: &mut std::process::Command,
    home: &Path,
    folder: &Path,
    stop: &mpsc::Receiver<()>,
    limit: Duration,
) -> Value {
    let failed =
        |e: std::io::Error| json!({"state": "refused", "why": format!("it couldn't start: {e}")});
    let (mut out, writer) = match std::io::pipe() {
        Ok(p) => p,
        Err(e) => return failed(e),
    };
    let writer2 = match writer.try_clone() {
        Ok(w) => w,
        Err(e) => return failed(e),
    };
    cmd.env_clear()
        .envs(environment(home))
        .current_dir(folder)
        .stdin(std::process::Stdio::null())
        .stdout(writer)
        .stderr(writer2);
    // A session of its own: no terminal to ask for a password on, and one group to stop.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let t0 = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return failed(e),
    };
    // The parent's ends of the pipe live in `cmd`; without this the reader never sees the end.
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 16 * 1024];
        while let Ok(n) = out.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let group = child.id() as i32;
    let signal = |s: i32| unsafe {
        libc::kill(-group, s);
    };
    let mut kept = Kept::default();
    let mut state = "done";
    let mut asked_to_end: Option<Instant> = None;
    let status = loop {
        while let Ok(bytes) = rx.try_recv() {
            kept.push(&bytes);
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        match asked_to_end {
            None => {
                // Stop, or nobody left to press it.
                if !matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    state = "stopped";
                } else if t0.elapsed() >= limit {
                    state = "timed_out";
                }
                if state != "done" {
                    signal(libc::SIGTERM);
                    asked_to_end = Some(Instant::now());
                }
            }
            Some(at) if at.elapsed() >= STOP_GRACE => signal(libc::SIGKILL),
            Some(_) => {}
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Whatever it left running in its group ends with it: nothing Kip started stays unseen.
    signal(libc::SIGTERM);
    let until = Instant::now() + Duration::from_millis(500);
    loop {
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(bytes) => kept.push(&bytes),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                signal(libc::SIGKILL);
                break;
            }
        }
    }
    let (output, cut) = kept.text();
    let exit = status.map(|s| s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)));
    json!({"state": state, "exit": exit, "output": output, "cut": cut,
           "ms": t0.elapsed().as_millis() as u64})
}

/// `planloopd run-on-this-mac`, started by Kip for Mac: one [`Order`] on the first line of
/// stdin, one result on stdout. More on stdin, or its end, stops the command.
pub fn run_from_stdin() -> i32 {
    let mut line = String::new();
    let mut stdin = std::io::BufReader::new(std::io::stdin());
    // A generous limit: a command, a folder, and a few keys.
    if (&mut stdin).take(256 * 1024).read_line(&mut line).is_err() {
        return 2;
    }
    let result = match (
        serde_json::from_str::<Order>(&line),
        std::env::var_os("HOME").map(PathBuf::from),
    ) {
        (Ok(order), Some(home)) if home.is_absolute() => {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut b = [0u8; 1];
                let _ = stdin.read(&mut b);
                let _ = tx.send(());
            });
            carry_out(&order, &home, &rx, RUN_LIMIT)
        }
        _ => json!({"state": "refused", "why": "Kip on this Mac couldn't read the request"}),
    };
    println!("{result}");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(command: &str) -> Allowance {
        Allowance {
            id: "tc_1".into(),
            mac: "mac-1".into(),
            command: command.into(),
            folder: "~".into(),
            expires: unix_now() + 600,
        }
    }

    fn order(dir: &Path, command: &str) -> Order {
        Order {
            ask: ask(command),
            mac: "mac-1".into(),
            proofs: Proofs::default(),
            allowed_here: Some(ask(command)),
            linked: vec![],
            login_key: None,
            log: dir.join("record/ran.jsonl"),
            protect: vec![],
            ports: vec![],
            chat: None,
            chat_ok: None,
            chat_proofs: Proofs::default(),
        }
    }

    fn go(o: &Order, home: &Path) -> Value {
        let (_tx, rx) = mpsc::channel();
        carry_out(o, home, &rx, Duration::from_secs(10))
    }

    #[test]
    fn hmac_matches_the_published_cases() {
        // RFC 4231, cases 2 and 6 (a key longer than a block).
        assert_eq!(
            hmac_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hmac_hex(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    /// The same case as `CommandAskTests.testProofMatchesTheMacs` in KipKit.
    #[test]
    fn proof_message() {
        let a = Allowance {
            id: "tc_01TEST".into(),
            mac: "MAC-1".into(),
            command: "echo \"héllo\"\nls".into(),
            folder: "~/Téléchargements".into(),
            expires: 1_800_000_000,
        };
        assert_eq!(
            String::from_utf8(a.message()).unwrap(),
            "kip-mac-command/1\ntc_01TEST\nMAC-1\n1800000000\n19\n~/Téléchargements\n16\necho \"héllo\"\nls"
        );
        let key = "ab".repeat(32);
        assert_eq!(
            a.proof(&key),
            "5c7e160a7af3dc5c1b2f0e7558ebac6e23ba454e93a963d9873aecd65b361dc4"
        );
        assert_eq!(
            login_proof(&key, "MAC-1"),
            "ea5ad01dfd2df1a2b7c00e46231c3f38ea4ee75c287b9d389e154d860d2f0b37"
        );
    }

    #[test]
    fn administrator_commands_and_hidden_characters_are_refused() {
        for bad in [
            "sudo ls",
            "ls; sudo rm x",
            "/usr/bin/sudo -n true",
            "s\\udo ls",
            "'su'do ls",
            "x=$(sudo whoami)",
            "echo hi | sudo tee /etc/hosts",
            "su root",
            "true && su - admin",
            "command su",
            "osascript -e 'do shell script \"x\" with administrator  privileges'",
            "doas ls",
            "",
            "  \n",
            "echo a\u{202e}b",
            "echo a\u{200b}b",
            "echo\u{00a0}a",
            "ls \u{1b}[2K",
            "ls\r",
        ] {
            assert!(refusal(bad, "~").is_some(), "{bad:?}");
        }
        assert!(refusal(&"a".repeat(MAX_COMMAND + 1), "~").is_some());
        for ok in [
            "df -h /",
            "grep su notes.txt",
            "brew upgrade --dry-run",
            "echo 'one'\necho two",
            "osascript -e 'tell application \"Music\" to pause'",
            "echo café 日本",
        ] {
            assert_eq!(refusal(ok, "~/Downloads"), None, "{ok:?}");
        }
        for folder in ["", "Downloads", "~other", "../x", "/a\nb", "/a\u{202e}b"] {
            assert!(refusal("ls", folder).is_some(), "{folder:?}");
        }
    }

    #[test]
    fn only_exactly_what_was_allowed_runs() {
        let d = tempfile::tempdir().unwrap();
        let key = "cd".repeat(32);
        let other = "ef".repeat(32);
        let base = order(d.path(), "echo hi");
        let now = unix_now();
        assert_eq!(check(&base, None, d.path(), now).unwrap().by, "this Mac");

        // Allowed here, but one letter, the folder, the Mac or the time differs.
        for change in [
            |a: &mut Allowance| a.command.push('i'),
            |a: &mut Allowance| a.folder = "/".into(),
            |a: &mut Allowance| a.expires += 1,
            |a: &mut Allowance| a.id = "tc_2".into(),
        ] {
            let mut o = base.clone();
            change(&mut o.ask);
            assert!(check(&o, None, d.path(), now).is_err());
        }
        let mut o = base.clone();
        o.ask.mac = "mac-2".into();
        o.allowed_here = Some(o.ask.clone());
        assert_eq!(
            check(&o, None, d.path(), now),
            Err(No::Refused("it was allowed for another Mac".into()))
        );

        // The agent's word alone is nothing, and neither is a proof with a key this Mac
        // doesn't have.
        let mut o = base.clone();
        o.allowed_here = None;
        assert!(check(&o, None, d.path(), now).is_err());
        o.proofs.agent = Some(o.ask.proof(&key));
        assert!(
            check(&o, None, d.path(), now).is_err(),
            "no key of this login"
        );
        assert!(check(&o, Some(&other), d.path(), now).is_err());
        assert!(check(&o, Some(&key), d.path(), now).is_ok());
        // The agent's proof can't stand in for a linked iPhone's, or the other way round.
        o.linked = vec![LinkedDevice {
            name: "Sam's iPhone".into(),
            key: other.clone(),
        }];
        assert!(check(&o, None, d.path(), now).is_err());
        o.proofs = Proofs {
            device: Some(o.ask.proof(&other)),
            agent: None,
        };
        assert_eq!(check(&o, None, d.path(), now).unwrap().by, "Sam's iPhone");
        o.ask.command.push(' ');
        assert!(check(&o, None, d.path(), now).is_err());

        // Too late.
        assert!(check(&base, None, d.path(), base.ask.expires + CLOCK_SLACK + 1).is_err());
    }

    #[test]
    fn it_runs_once_with_a_clean_environment_and_is_recorded() {
        let d = tempfile::tempdir().unwrap();
        std::env::set_var("KIP_TEST_LEAK", "leaked-value");
        let o = order(d.path(), "pwd; echo out; echo err >&2; env; exit 3");
        let r = go(&o, d.path());
        assert_eq!(r["state"], "done", "{r}");
        assert_eq!(r["exit"], 3);
        let out = r["output"].as_str().unwrap();
        assert!(out.contains("out\nerr\n"), "in the order printed: {out}");
        assert!(out.contains("GIT_TERMINAL_PROMPT=0"));
        assert!(!out.contains("leaked-value"), "{out}");
        assert!(out.starts_with(&*d.path().canonicalize().unwrap().to_string_lossy()));

        let again = go(&o, d.path());
        assert_eq!(again["state"], "refused");
        assert!(again["why"].as_str().unwrap().contains("once already"));

        let log = std::fs::read_to_string(&o.log).unwrap();
        let lines: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert_eq!(lines[0]["state"], "started");
        assert_eq!(lines[0]["allowed_on"], "this Mac");
        assert_eq!(lines[1]["exit"], 3);
        assert!(!log.contains("GIT_TERMINAL_PROMPT"), "no output is kept");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&o.log).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn stop_and_the_time_limit_end_it_and_what_it_started() {
        let d = tempfile::tempdir().unwrap();
        let mark = d.path().join("still-here");
        let script = format!(
            "(sleep 3; touch '{}') & echo going; sleep 30",
            mark.display()
        );
        let o = order(d.path(), &script);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(5));
        });
        let t = Instant::now();
        let r = carry_out(&o, d.path(), &rx, Duration::from_secs(20));
        assert_eq!(r["state"], "stopped", "{r}");
        assert_eq!(r["output"], "going\n");
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());

        let mut o = order(d.path(), "trap '' TERM; echo stubborn; sleep 30");
        o.ask.id = "tc_9".into();
        o.allowed_here = Some(o.ask.clone());
        let (_tx, rx) = mpsc::channel();
        let r = carry_out(&o, d.path(), &rx, Duration::from_millis(300));
        assert_eq!(r["state"], "timed_out", "{r}");
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!mark.exists(), "what it started ended too");
    }

    #[test]
    fn something_left_in_the_background_ends_with_the_command() {
        let d = tempfile::tempdir().unwrap();
        let t = Instant::now();
        let r = go(&order(d.path(), "sleep 20 & echo done"), d.path());
        assert_eq!(r["state"], "done");
        assert_eq!(r["output"], "done\n");
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn long_output_is_cut_and_secrets_and_colors_are_taken_out() {
        let mut k = Kept::default();
        k.push(b"START \x1b[31mred\x1b[0m\n");
        k.push(&vec![b'x'; 200 * 1024]);
        let secret = format!("sk-ant-api03-{}", "ABCDEFGHIJKLMNOPQRSTUVWX");
        k.push(format!("\nEND {secret}\n").as_bytes());
        let (text, cut) = k.text();
        assert!(cut);
        assert!(text.len() < KEEP_HEAD + KEEP_TAIL + 200);
        assert!(text.starts_with("START red\n"), "{}", &text[..40]);
        assert!(text.contains("left out") && text.contains("END "));
        assert!(!text.contains(&secret));
    }

    #[test]
    fn a_missing_folder_or_an_unwritable_record_stops_it() {
        let d = tempfile::tempdir().unwrap();
        let mut o = order(d.path(), "echo hi");
        o.ask.folder = "~/nope".into();
        o.allowed_here = Some(o.ask.clone());
        assert_eq!(go(&o, d.path())["state"], "refused");
        assert!(!o.log.exists());
        let mut o = order(d.path(), "touch ran");
        std::fs::write(d.path().join("file"), "").unwrap();
        o.log = d.path().join("file/ran.jsonl");
        assert_eq!(go(&o, d.path())["state"], "refused");
        assert!(!d.path().join("ran").exists());
    }

    #[test]
    fn the_confinement_names_kips_places_and_never_skips_one() {
        let home = Path::new("/Users/sam");
        let p = seatbelt_profile(&kips_folders(home), &[7878, 17331], None).unwrap();
        for part in [
            "(deny file-read* file-write* (subpath \"/Users/sam/.exeat\"))",
            "(deny network-outbound (subpath \"/Users/sam/Library/Application Support/Planloop\"))",
            "(remote ip \"localhost:7878\")",
            "/usr/bin/sudo",
        ] {
            assert!(p.contains(part), "{part} not in {p}");
        }
        assert!(p.starts_with("(version 1)\n(allow default)\n"));
        let odd = seatbelt_profile(&[PathBuf::from("/Users/a\"b\\c")], &[], None).unwrap();
        assert!(odd.contains(r#"(subpath "/Users/a\"b\\c")"#), "{odd}");
        assert!(seatbelt_profile(&[PathBuf::from("/a\nb")], &[], None).is_err());
        assert!(seatbelt_profile(&[PathBuf::from("relative")], &[], None).is_err());
    }

    #[test]
    fn the_login_key_has_to_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("k");
        assert_eq!(read_login_key(&p), None);
        std::fs::write(&p, "ab".repeat(32)).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_login_key(&p), None);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_login_key(&p), Some("ab".repeat(32)));
        std::fs::write(&p, "short").unwrap();
        assert_eq!(read_login_key(&p), None);
    }

    /// The same case as `CommandAskTests.testChatProofMatchesTheMacs` in KipKit.
    #[test]
    fn chat_proof_message() {
        let ok = ChatOk {
            chat: "conv_01TEST".into(),
            mac: "MAC-1".into(),
            at: 1_800_000_000,
            until: 1_802_592_000,
        };
        assert_eq!(
            String::from_utf8(ok.message()).unwrap(),
            "kip-mac-chat/1\nMAC-1\n1800000000\n1802592000\nconv_01TEST"
        );
        assert_eq!(
            ok.proof(&"ab".repeat(32)),
            "8e72b96560a97ec93350351d1cd58532c25301ffcb9d10d80975ae9f03382b6f"
        );
    }

    /// A command that comes with no answer of its own, for a chat.
    fn unasked(dir: &Path, id: &str, command: &str, folder: &str) -> Order {
        let mut o = order(dir, command);
        o.ask.id = id.into();
        o.ask.folder = folder.into();
        o.allowed_here = None;
        o.chat = Some("conv_01A".into());
        o
    }

    #[test]
    fn a_whole_chat_needs_a_proof_of_its_own_and_covers_only_ordinary_commands() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        std::fs::create_dir_all(home.join("Code/kip")).unwrap();
        let key = "cd".repeat(32);
        let now = unix_now();
        let run = |o: &Order| check(o, Some(&key), home, now);
        let asks = |o: &Order| matches!(run(o), Err(No::Ask(_)));
        let base = unasked(home, "tc_1", "git status", "~/Code/kip");
        assert!(asks(&base), "nobody allowed anything yet");

        // The daemon saying so isn't enough: no proof, one over something else, or a wrong key.
        let ok = ChatOk::new("conv_01A", "mac-1");
        let mut o = base.clone();
        o.chat_ok = Some(ok.clone());
        assert!(asks(&o));
        o.chat_proofs.agent = Some(o.ask.proof(&key));
        assert!(asks(&o));
        o.chat_proofs.agent = Some(ok.proof(&"ef".repeat(32)));
        assert!(asks(&o));
        // Another chat's, another Mac's, or one that never ends.
        for change in [
            |k: &mut ChatOk| k.chat = "conv_01B".into(),
            |k: &mut ChatOk| k.mac = "mac-2".into(),
            |k: &mut ChatOk| k.until += 1,
        ] {
            let mut other = ok.clone();
            change(&mut other);
            let mut o = base.clone();
            o.chat_proofs.agent = Some(other.proof(&key));
            o.chat_ok = Some(other);
            assert!(asks(&o));
        }

        // The person's. It is kept, so the next command needs nothing but the chat.
        o.chat_proofs.agent = Some(ok.proof(&key));
        let allowed = run(&o).unwrap();
        assert_eq!(allowed.by, "this chat");
        assert_eq!(allowed.folders, Some(vec!["~/Code/kip".to_string()]));
        assert!(run(&base).is_ok());
        let mut elsewhere = base.clone();
        elsewhere.chat = Some("conv_01B".into());
        assert!(asks(&elsewhere));
        elsewhere.chat = None;
        assert!(asks(&elsewhere));
        // Never a risky one, whatever the daemon thinks of it.
        let push = unasked(home, "tc_2", "git push", "~/Code/kip");
        assert_eq!(
            run(&push),
            Err(No::Ask("it publishes or sends something".into()))
        );

        // Taken back on this Mac: the old answer can't come again, a new one can.
        let dir = o.log.parent().unwrap();
        std::fs::write(chat_file(dir, "conv_01A"), format!("{{\"off\":{}}}", ok.at)).unwrap();
        assert!(asks(&base));
        assert!(asks(&o));
        let again = ChatOk {
            at: ok.at + 1,
            until: ok.until + 1,
            ..ok
        };
        o.chat_proofs.agent = Some(again.proof(&key));
        o.chat_ok = Some(again);
        assert!(run(&o).is_ok());
        // And it ends by itself.
        assert!(check(&base, None, home, base.ask.expires).is_ok());
        let mut later = base.clone();
        later.ask.expires = now + CHAT_OK_DAYS * 24 * 3600 + 100;
        assert!(check(&later, None, home, later.ask.expires).is_err());
    }

    #[test]
    fn the_setting_covers_ordinary_commands_and_a_look_covers_all() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        std::fs::create_dir_all(home.join("Code/kip")).unwrap();
        let o = unasked(home, "tc_1", "echo hi > a.txt; cat a.txt", "~/Code/kip");
        let dir = o.log.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(go(&o, home)["state"], "ask");
        assert!(!o.log.exists(), "nothing ran, so its id is still good");
        for odd in ["", "x", "{\"ask\":\"never\"}", "{\"ask\":\"every\"}"] {
            std::fs::write(dir.join("asks.json"), odd).unwrap();
            assert_eq!(go(&o, home)["state"], "ask", "{odd}");
        }
        std::fs::write(dir.join("asks.json"), "{\"ask\":\"risky\"}").unwrap();
        let v = go(&o, home);
        assert_eq!(v["output"], "hi\n", "{v}");
        assert_eq!(v["standing"], true);
        let log = std::fs::read_to_string(&o.log).unwrap();
        assert!(log.contains("\"allowed_on\":\"your setting\""), "{log}");
        assert_eq!(go(&o, home)["state"], "refused", "once each");
        let risky = unasked(home, "tc_2", "rm a.txt", "~/Code/kip");
        assert_eq!(go(&risky, home)["state"], "ask");
        // The person looked at that one and said yes.
        let mut seen = risky.clone();
        seen.allowed_here = Some(seen.ask.clone());
        let v = go(&seen, home);
        assert_eq!(v["state"], "done", "{v}");
        assert!(v.get("standing").is_none());
    }

    #[test]
    fn an_ordinary_command_can_change_only_its_own_folders() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        for p in ["Code/kip", "Documents/taxes"] {
            std::fs::create_dir_all(home.join(p)).unwrap();
        }
        std::os::unix::fs::symlink(home.join("Documents"), home.join("Code/trick")).unwrap();
        let f = Fence::new(
            &home,
            &["~/Code/kip".into(), "~/Code/trick".into(), "/tmp/x".into()],
        );
        assert_eq!(f.closed[0], home);
        assert!(f.open.contains(&home.join("Code/kip")));
        assert!(
            !f.open.contains(&home.join("Code/trick")),
            "a link to a whole folder of theirs"
        );
        assert!(!f.open.iter().any(|p| *p == home.join(".cargo/bin")));
        let p = seatbelt_profile(&kips_folders(&home), &[], Some(&f)).unwrap();
        let at = |s: &str| {
            p.find(&s.replace("HOME", home.to_str().unwrap()))
                .unwrap_or_else(|| panic!("{s} not in {p}"))
        };
        let closed = at("(deny file-write* (subpath \"HOME\"))");
        let open = at("(allow file-write* (subpath \"HOME/Code/kip\"))");
        let keys = at("(deny file-read* file-write* (subpath \"HOME/.ssh\"))");
        let kips = at("(deny file-read* file-write* (subpath \"HOME/.exeat\"))");
        assert!(closed < open && open < keys && keys < kips);
    }
}
