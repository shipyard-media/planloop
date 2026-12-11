use std::ffi::OsString;
use std::path::PathBuf;

/// Layout under one root. From the contract page: `$SHIPYARD_HOME`, default `~/Shipyard`;
/// socket at `<root>/.run/skipper.sock`; traces at `sessions/<conv_id>/trace.jsonl`.
pub struct Paths {
    pub root: PathBuf,
}

#[allow(dead_code)] // used from M2
impl Paths {
    pub fn resolve(shipyard_home: Option<OsString>, home: Option<OsString>) -> Self {
        let root = match shipyard_home.filter(|s| !s.is_empty()) {
            Some(r) => PathBuf::from(r),
            None => PathBuf::from(home.unwrap_or_else(|| "/".into())).join("Shipyard"),
        };
        Self { root }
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
    pub fn plans(&self) -> PathBuf {
        self.root.join("plans")
    }
    pub fn sessions(&self) -> PathBuf {
        self.root.join("sessions")
    }
    pub fn trace(&self, conv: &str) -> PathBuf {
        self.sessions().join(conv).join("trace.jsonl")
    }
    pub fn index(&self) -> PathBuf {
        self.root.join("index.sqlite")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_override() {
        let p = Paths::resolve(None, Some("/Users/me".into()));
        assert_eq!(
            p.socket(),
            PathBuf::from("/Users/me/Shipyard/.run/skipper.sock")
        );
        let p = Paths::resolve(Some("/tmp/sy".into()), Some("/Users/me".into()));
        assert_eq!(
            p.trace("conv_01JF8Q"),
            PathBuf::from("/tmp/sy/sessions/conv_01JF8Q/trace.jsonl")
        );
        assert_eq!(
            Paths::resolve(Some("".into()), Some("/h".into())).root,
            PathBuf::from("/h/Shipyard")
        );
    }
}
