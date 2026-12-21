//! OS-level read boundary for host `agy` chat turns.
//!
//! On agy 1.6.1 no `--settings` combination gives a default-deny `read_file` policy with
//! exceptions: `strict` denies every `read_file` in headless mode and ignores
//! `read_file(...)` allow rules, and under `proceed-in-sandbox` / `request-review` /
//! `always-proceed` a `read_file(*)` or ancestor-directory deny always wins over allow
//! rules (verified live). Chat turns therefore keep `proceed-in-sandbox` (so agy can read
//! its own bridged MCP schema files and the turn's staged attachments) and add an OS
//! sandbox that only exposes the files agy needs to run:
//!
//! - Linux: Landlock (ABI 1) applied to the unmodified `agy` process before `exec`.
//! - macOS: `/usr/bin/sandbox-exec` with a deny-default profile.
//!
//! If the OS sandbox is unavailable, the chat turn fails closed instead of running with
//! unrestricted host reads. Coding workflow stages are not sandboxed here.

use std::path::{Path, PathBuf};

/// Paths a sandboxed chat turn may read (and, for `read_write`, modify).
#[derive(Debug, Default, Clone)]
pub struct ChatFsPolicy {
    pub read_only: Vec<PathBuf>,
    pub read_write: Vec<PathBuf>,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
}

fn push_existing(list: &mut Vec<PathBuf>, p: impl Into<PathBuf>) {
    let p = p.into();
    if p.exists() && !list.contains(&p) {
        list.push(p);
    }
}

/// Build the chat-turn policy. `agy_bin` is the agy executable; `settings` is the per-turn
/// lockdown settings file; `extra_read` holds staged attachment dirs and the MCP bridge
/// binary; `extra_rw` holds the MCP bridge socket directory.
pub fn chat_policy(
    agy_bin: &Path,
    settings: &Path,
    extra_read: &[PathBuf],
    extra_rw: &[PathBuf],
) -> ChatFsPolicy {
    let mut ro = Vec::new();
    let mut rw = Vec::new();
    for p in [
        "/usr",
        "/bin",
        "/lib",
        "/lib64",
        "/sbin",
        "/System",
        "/Library",
        "/opt/homebrew",
        "/etc/ssl",
        "/etc/resolv.conf",
        "/etc/hosts",
        "/etc/nsswitch.conf",
        "/etc/ca-certificates",
        "/private/etc/ssl",
        "/private/etc/resolv.conf",
        "/private/etc/hosts",
        "/private/var/db",
        "/sys",
        "/proc",
        "/dev",
    ] {
        push_existing(&mut ro, p);
    }
    if let Some(home) = home_dir() {
        // macOS login keychain, needed by agy's own login flow.
        push_existing(&mut ro, home.join("Library/Keychains"));
        push_existing(&mut rw, home.join(".gemini"));
    }
    push_existing(&mut ro, agy_bin);
    if let Ok(canon) = std::fs::canonicalize(agy_bin) {
        push_existing(&mut ro, canon.clone());
        // Wrapper scripts (e.g. Homebrew cask wrappers) live next to their target.
        if let Some(parent) = canon.parent() {
            if parent.starts_with("/opt/homebrew/Caskroom") {
                push_existing(&mut ro, parent);
            }
        }
    }
    // Mocked agy executables in tests keep fixtures and logs beside the script: allow the
    // executable's own directory read-write unless that would expose HOME, bin dirs, or a root.
    if let Some(parent) = agy_bin.parent() {
        let home = home_dir();
        let broad = parent.parent().is_none()
            || ["/usr/bin", "/usr/local/bin", "/opt/homebrew/bin", "/bin"]
                .iter()
                .any(|b| parent == Path::new(b))
            || home.as_deref().is_some_and(|h| {
                parent == h
                    || parent == h.join(".local/bin")
                    || parent == h.join("bin")
                    || parent == h.join(".local")
            });
        if !broad {
            push_existing(&mut rw, parent);
        }
    }
    push_existing(&mut ro, settings);
    for p in extra_read {
        push_existing(&mut ro, p);
    }
    for p in extra_rw {
        push_existing(&mut rw, p);
    }
    push_existing(&mut rw, "/dev/null");
    ChatFsPolicy {
        read_only: ro,
        read_write: rw,
    }
}

#[cfg(target_os = "macos")]
pub fn sandbox_exec_available() -> bool {
    Path::new("/usr/bin/sandbox-exec").is_file()
}

#[cfg(target_os = "macos")]
fn sb_quote(p: &Path) -> String {
    p.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
fn sb_filter(p: &Path) -> String {
    let kind = if p.is_dir() { "subpath" } else { "literal" };
    let mut out = format!("({kind} \"{}\")", sb_quote(p));
    if let Ok(canon) = std::fs::canonicalize(p) {
        if canon != p {
            let kind = if canon.is_dir() { "subpath" } else { "literal" };
            out.push_str(&format!(" ({kind} \"{}\")", sb_quote(&canon)));
        }
    }
    out
}

/// macOS Seatbelt profile: deny by default, allow runtime needs, read-only access to
/// `policy.read_only`, read-write access to `policy.read_write`.
#[cfg(target_os = "macos")]
pub fn macos_profile(policy: &ChatFsPolicy) -> String {
    let ro: Vec<String> = policy.read_only.iter().map(|p| sb_filter(p)).collect();
    let rw: Vec<String> = policy.read_write.iter().map(|p| sb_filter(p)).collect();
    format!(
        "(version 1)\n\
         (deny default)\n\
         (allow process* signal)\n\
         (allow sysctl-read sysctl-write)\n\
         (allow mach-lookup)\n\
         (allow ipc-posix*)\n\
         (allow network*)\n\
         (allow network-bind (local ip))\n\
         (allow file-read-metadata)\n\
         (allow file-read* {})\n\
         (allow file-read* file-write* {})\n",
        ro.join(" "),
        rw.join(" ")
    )
}

#[cfg(target_os = "linux")]
mod landlock {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    const SYS_CREATE_RULESET: libc::c_long = 444;
    const SYS_ADD_RULE: libc::c_long = 445;
    const SYS_RESTRICT_SELF: libc::c_long = 446;
    const RULE_PATH_BENEATH: libc::c_int = 1;

    const EXECUTE: u64 = 1 << 0;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_FILE: u64 = 1 << 2;
    const READ_DIR: u64 = 1 << 3;
    const ABI1_ALL: u64 = (1 << 13) - 1;
    const READ_EXEC: u64 = EXECUTE | READ_FILE | READ_DIR;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    pub struct PreparedRule {
        fd: OwnedFd,
        access: u64,
    }

    fn cpath(p: &Path) -> Option<std::ffi::CString> {
        std::ffi::CString::new(p.as_os_str().as_bytes()).ok()
    }

    /// Open every policy path before spawning so the post-fork hook only issues syscalls.
    pub fn prepare(ro: &[PathBuf], rw: &[PathBuf]) -> std::io::Result<Vec<PreparedRule>> {
        let abi =
            unsafe { libc::syscall(SYS_CREATE_RULESET, std::ptr::null::<RulesetAttr>(), 0, 1) };
        if abi < 1 {
            return Err(std::io::Error::other(
                "Landlock is not supported by this kernel; refusing unsandboxed host agy chat turn",
            ));
        }
        let mut rules = Vec::new();
        let mut open = |p: &Path, write: bool| {
            let Some(c) = cpath(p) else { return };
            let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            if fd < 0 {
                return;
            }
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let is_dir = p.is_dir();
            let access = match (write, is_dir) {
                (true, true) => ABI1_ALL,
                (true, false) => READ_FILE | WRITE_FILE,
                (false, true) => READ_EXEC,
                (false, false) => READ_FILE | EXECUTE,
            };
            rules.push(PreparedRule { fd, access });
        };
        for p in ro {
            open(p, false);
        }
        for p in rw {
            open(p, true);
        }
        Ok(rules)
    }

    /// Apply the ruleset to the calling process (runs in the child before `exec`).
    pub fn apply(rules: &[PreparedRule]) -> std::io::Result<()> {
        let attr = RulesetAttr {
            handled_access_fs: ABI1_ALL,
        };
        let rs = unsafe {
            libc::syscall(
                SYS_CREATE_RULESET,
                &attr as *const RulesetAttr,
                std::mem::size_of::<RulesetAttr>(),
                0,
            )
        };
        if rs < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let rs = rs as libc::c_int;
        for r in rules {
            let pb = PathBeneathAttr {
                allowed_access: r.access,
                parent_fd: r.fd.as_raw_fd(),
            };
            let rc = unsafe {
                libc::syscall(
                    SYS_ADD_RULE,
                    rs,
                    RULE_PATH_BENEATH,
                    &pb as *const PathBeneathAttr,
                    0,
                )
            };
            if rc < 0 {
                let e = std::io::Error::last_os_error();
                unsafe { libc::close(rs) };
                return Err(e);
            }
        }
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } < 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(rs) };
            return Err(e);
        }
        let rc = unsafe { libc::syscall(SYS_RESTRICT_SELF, rs, 0) };
        unsafe { libc::close(rs) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub use landlock::{apply as landlock_apply, prepare as landlock_prepare};
