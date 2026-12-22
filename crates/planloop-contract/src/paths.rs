//! Where Planloop keeps things. Every location is resolved here and nowhere else.
//!
//! | What | Default on macOS | Elsewhere (Linux, CI) | Override |
//! |---|---|---|---|
//! | Home: `config.yaml`, `plans/`, `sessions/`, `workspaces/` | `~/Planloop` | `~/Planloop` | `PLANLOOP_HOME` |
//! | Socket (0600, parent dir 0700) | `~/Library/Application Support/Planloop/planloop.sock` | `$XDG_RUNTIME_DIR/planloop/planloop.sock`, else `$PLANLOOP_HOME/.run/planloop.sock` | `PLANLOOP_SOCKET` |
//! | Derived index | `~/Library/Caches/Planloop/index.sqlite` | `$XDG_CACHE_HOME/planloop/index.sqlite`, else `~/.cache/planloop/index.sqlite` | `PLANLOOP_CACHE` (a directory) |

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// `PLANLOOP_HOME`: the files a person reads and edits.
    pub home: PathBuf,
    /// The daemon's Unix socket.
    pub socket: PathBuf,
    /// Directory for derived, deletable data (the index).
    pub cache_dir: PathBuf,
}

/// The environment variables that matter, so resolution can be tested without touching
/// the process environment.
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub home: Option<OsString>,
    pub planloop_home: Option<OsString>,
    pub planloop_socket: Option<OsString>,
    pub planloop_cache: Option<OsString>,
    pub xdg_runtime_dir: Option<OsString>,
    pub xdg_cache_home: Option<OsString>,
}

impl Env {
    pub fn from_process() -> Self {
        let get = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        Self {
            home: get("HOME"),
            planloop_home: get("PLANLOOP_HOME"),
            planloop_socket: get("PLANLOOP_SOCKET"),
            planloop_cache: get("PLANLOOP_CACHE"),
            xdg_runtime_dir: get("XDG_RUNTIME_DIR"),
            xdg_cache_home: get("XDG_CACHE_HOME"),
        }
    }
}

impl Paths {
    /// Resolve from the process environment for this OS.
    pub fn from_env() -> Self {
        Self::resolve(&Env::from_process(), cfg!(target_os = "macos"))
    }

    pub fn resolve(env: &Env, macos: bool) -> Self {
        let user_home = PathBuf::from(env.home.clone().unwrap_or_else(|| "/".into()));
        let home = env
            .planloop_home
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| user_home.join("Planloop"));
        let socket = if let Some(s) = &env.planloop_socket {
            PathBuf::from(s)
        } else if macos {
            user_home.join("Library/Application Support/Planloop/planloop.sock")
        } else if let Some(x) = &env.xdg_runtime_dir {
            PathBuf::from(x).join("planloop/planloop.sock")
        } else {
            home.join(".run/planloop.sock")
        };
        let cache_dir = if let Some(c) = &env.planloop_cache {
            PathBuf::from(c)
        } else if macos {
            user_home.join("Library/Caches/Planloop")
        } else if let Some(x) = &env.xdg_cache_home {
            PathBuf::from(x).join("planloop")
        } else {
            user_home.join(".cache/planloop")
        };
        Self {
            home,
            socket,
            cache_dir,
        }
    }

    /// Everything under one directory (tests and throwaway setups).
    pub fn under(dir: impl Into<PathBuf>) -> Self {
        let home: PathBuf = dir.into();
        Self {
            socket: home.join(".run/planloop.sock"),
            cache_dir: home.join(".cache"),
            home,
        }
    }

    pub fn config(&self) -> PathBuf {
        self.home.join("config.yaml")
    }
    pub fn plans(&self) -> PathBuf {
        self.home.join("plans")
    }
    pub fn sessions(&self) -> PathBuf {
        self.home.join("sessions")
    }
    pub fn conv_dir(&self, conv: &str) -> PathBuf {
        self.sessions().join(conv)
    }
    /// Where each conversation's own working folder lives: beside `sessions/`, never inside
    /// it, so a conversation's files never include its trace or meta.
    pub fn workspaces(&self) -> PathBuf {
        self.home.join("workspaces")
    }
    /// One conversation's isolated working folder (`workspaces/<conv>`).
    pub fn conv_workspace(&self, conv: &str) -> PathBuf {
        self.workspaces().join(conv)
    }
    pub fn trace(&self, conv: &str) -> PathBuf {
        self.conv_dir(conv).join("trace.jsonl")
    }
    pub fn compaction(&self, conv: &str) -> PathBuf {
        self.conv_dir(conv).join("compaction.json")
    }
    pub fn summary(&self, conv: &str) -> PathBuf {
        self.conv_dir(conv).join("summary.md")
    }
    pub fn socket_dir(&self) -> PathBuf {
        self.socket
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"))
    }
    pub fn pid_file(&self) -> PathBuf {
        self.socket_dir().join("planloopd.pid")
    }
    pub fn index(&self) -> PathBuf {
        self.cache_dir.join("index.sqlite")
    }
    /// Home-relative path, as traces and plans store it.
    pub fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.home)
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(home: &str) -> Env {
        Env {
            home: Some(home.into()),
            ..Default::default()
        }
    }

    #[test]
    fn macos_defaults() {
        let p = Paths::resolve(&env("/Users/me"), true);
        assert_eq!(p.home, PathBuf::from("/Users/me/Planloop"));
        assert_eq!(p.config(), PathBuf::from("/Users/me/Planloop/config.yaml"));
        assert_eq!(
            p.socket,
            PathBuf::from("/Users/me/Library/Application Support/Planloop/planloop.sock")
        );
        assert_eq!(
            p.index(),
            PathBuf::from("/Users/me/Library/Caches/Planloop/index.sqlite")
        );
        assert_eq!(
            p.trace("conv_01ABCD"),
            PathBuf::from("/Users/me/Planloop/sessions/conv_01ABCD/trace.jsonl")
        );
        assert_eq!(
            p.compaction("conv_01ABCD"),
            PathBuf::from("/Users/me/Planloop/sessions/conv_01ABCD/compaction.json")
        );
        assert_eq!(
            p.conv_workspace("conv_01ABCD"),
            PathBuf::from("/Users/me/Planloop/workspaces/conv_01ABCD")
        );
        assert_eq!(
            p.pid_file(),
            PathBuf::from("/Users/me/Library/Application Support/Planloop/planloopd.pid")
        );
        assert!(p.socket.as_os_str().len() < 104, "macOS sun_path limit");
    }

    #[test]
    fn linux_fallbacks_and_overrides() {
        let p = Paths::resolve(&env("/home/me"), false);
        assert_eq!(
            p.socket,
            PathBuf::from("/home/me/Planloop/.run/planloop.sock")
        );
        assert_eq!(
            p.index(),
            PathBuf::from("/home/me/.cache/planloop/index.sqlite")
        );
        let mut e = env("/home/me");
        e.xdg_runtime_dir = Some("/run/user/1000".into());
        e.xdg_cache_home = Some("/home/me/.xc".into());
        let p = Paths::resolve(&e, false);
        assert_eq!(
            p.socket,
            PathBuf::from("/run/user/1000/planloop/planloop.sock")
        );
        assert_eq!(
            p.index(),
            PathBuf::from("/home/me/.xc/planloop/index.sqlite")
        );
        e.planloop_home = Some("/data/sk".into());
        e.planloop_socket = Some("/tmp/s/sk.sock".into());
        e.planloop_cache = Some("/tmp/c".into());
        for macos in [true, false] {
            let p = Paths::resolve(&e, macos);
            assert_eq!(p.home, PathBuf::from("/data/sk"));
            assert_eq!(p.socket, PathBuf::from("/tmp/s/sk.sock"));
            assert_eq!(p.index(), PathBuf::from("/tmp/c/index.sqlite"));
        }
    }
}
