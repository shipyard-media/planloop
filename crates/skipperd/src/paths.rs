use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Layout under one root. From the contract page: `$SHIPYARD_HOME`, default `~/Shipyard`;
/// socket at `<root>/.run/skipper.sock`; traces at `sessions/<conv_id>/trace.jsonl`.
#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn resolve(shipyard_home: Option<OsString>, home: Option<OsString>) -> Self {
        let root = match shipyard_home.filter(|s| !s.is_empty()) {
            Some(r) => PathBuf::from(r),
            None => PathBuf::from(home.unwrap_or_else(|| "/".into())).join("Shipyard"),
        };
        Self { root }
    }
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn config(&self) -> PathBuf {
        self.root.join("config.yaml")
    }
    pub fn run_dir(&self) -> PathBuf {
        self.root.join(".run")
    }
    pub fn socket(&self) -> PathBuf {
        self.run_dir().join("skipper.sock")
    }
    pub fn pid_file(&self) -> PathBuf {
        self.run_dir().join("skipperd.pid")
    }
    pub fn plans(&self) -> PathBuf {
        self.root.join("plans")
    }
    pub fn sessions(&self) -> PathBuf {
        self.root.join("sessions")
    }
    pub fn conv_dir(&self, conv: &str) -> PathBuf {
        self.sessions().join(conv)
    }
    pub fn trace(&self, conv: &str) -> PathBuf {
        self.conv_dir(conv).join("trace.jsonl")
    }
    pub fn summary(&self, conv: &str) -> PathBuf {
        self.conv_dir(conv).join("summary.md")
    }
    pub fn index(&self) -> PathBuf {
        self.root.join("index.sqlite")
    }
    /// Root-relative path for a file under the root (as traces store it).
    pub fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_override() {
        let p = Paths::resolve(None, Some("/Users/me".into()));
        assert_eq!(p.socket(), PathBuf::from("/Users/me/Shipyard/.run/skipper.sock"));
        let p = Paths::resolve(Some("/tmp/sy".into()), Some("/Users/me".into()));
        assert_eq!(
            p.trace("conv_01JF8Q"),
            PathBuf::from("/tmp/sy/sessions/conv_01JF8Q/trace.jsonl")
        );
        assert_eq!(Paths::resolve(Some("".into()), Some("/h".into())).root, PathBuf::from("/h/Shipyard"));
    }
}
