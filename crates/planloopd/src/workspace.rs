//! Where a conversation's files live (#104).
//!
//! Every conversation used to share one host folder (`exeat.tools.project`, else the first of
//! `exeat.projects`), mounted as `/work` for the agent's tools, the subscription CLIs, the
//! coding workflow and attachment copies. A new conversation then saw (and talked about, and
//! showed preview cards for) whatever an earlier one left there. Now each conversation has a
//! workspace of its own:
//!
//! - **Isolated** (the default for new conversations): `PLANLOOP_HOME/workspaces/<conv>/`. It
//!   sits beside `sessions/`, never inside it, so a conversation's trace and meta are never in
//!   its files. It is made empty (0700) when the conversation is made, and becomes a git
//!   repository only when the coding workflow first runs there ([`ensure_git_repo`]).
//! - **Project**: a folder the person attached on purpose. It must still be one of the
//!   configured folders (`exeat.tools.project` or `exeat.projects`) every time it is used;
//!   when it is not, the conversation is refused rather than silently moved elsewhere.
//! - **Legacy**: conversations made before this existed (no `workspace` in `meta.json`), and
//!   new ones under `conversations.workspace: shared`, keep using the shared folder as before.
//!
//! Deleting a conversation removes its isolated folder only, never a project or the shared
//! folder.

use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::conversations::{self, WorkspaceMeta};
use crate::paths::Paths;

/// A conversation's workspace: the host folder its tools, CLIs and previews work in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workspace {
    /// `PLANLOOP_HOME/workspaces/<conv>`, the conversation's own.
    Isolated(PathBuf),
    /// A configured project folder the person attached to this conversation (canonical).
    Project(PathBuf),
    /// The shared project folder, for conversations without a workspace of their own.
    Legacy(PathBuf),
}

impl Workspace {
    pub fn root(&self) -> &Path {
        match self {
            Self::Isolated(p) | Self::Project(p) | Self::Legacy(p) => p,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Isolated(_) => "isolated",
            Self::Project(_) => "project",
            Self::Legacy(_) => "legacy",
        }
    }

    pub fn is_isolated(&self) -> bool {
        matches!(self, Self::Isolated(_))
    }

    /// Whether the coding workflow may run here. An isolated folder may whenever the exeat
    /// tools are configured (the workflow reads and writes git through them): it becomes a git
    /// repository right before the workflow first runs in it. A project or the shared folder
    /// only when it already is one, as before.
    pub fn coding_capable(&self, cfg: &Config) -> bool {
        match self {
            Self::Isolated(_) => cfg.exeat.tools.is_some(),
            Self::Project(p) | Self::Legacy(p) => p.join(".git").exists(),
        }
    }

    /// What the API reports: `{"kind": "isolated"|"project"|"legacy", "path"?}`. The path of
    /// an isolated folder is planloopd's own business and isn't shown.
    pub fn view(&self) -> serde_json::Value {
        match self {
            Self::Isolated(_) => serde_json::json!({"kind": "isolated"}),
            Self::Project(p) | Self::Legacy(p) => {
                serde_json::json!({"kind": self.kind(), "path": p.display().to_string()})
            }
        }
    }
}

/// A well-formed conversation id (`conv_` and 4 to 32 letters or digits), so a workspace path
/// can never leave `workspaces/`.
pub fn valid_conv(conv: &str) -> bool {
    conv.strip_prefix("conv_").is_some_and(|b| {
        (4..=32).contains(&b.len()) && b.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

fn canonical_dir(p: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(p).ok()?;
    real.is_dir().then_some(real)
}

/// The folders a conversation may be attached to: `exeat.tools.project`, then each of
/// `exeat.projects`, canonical, without repeats. Folders that don't exist are left out.
pub fn configured_projects(cfg: &Config) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let tools = cfg.exeat.tools.as_ref().map(|t| t.project.clone());
    for p in tools.iter().chain(cfg.exeat.projects.iter()) {
        if let Some(real) = canonical_dir(Path::new(p)) {
            if !out.contains(&real) {
                out.push(real);
            }
        }
    }
    out
}

/// `path`, canonical, when it is one of the configured project folders; else why not.
pub fn allowed_project(cfg: &Config, path: &str) -> Result<PathBuf, String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(format!("project {path} must be an absolute path"));
    }
    let real = canonical_dir(p).ok_or_else(|| format!("project {path} is not a folder"))?;
    if configured_projects(cfg).contains(&real) {
        Ok(real)
    } else {
        Err(format!(
            "project {path} is not a configured project folder (exeat.tools.project or exeat.projects in config.yaml)"
        ))
    }
}

/// The conversation's workspace. `Ok(None)` when it has none: a conversation from before
/// workspaces, with no shared folder configured. An attached project that is no longer
/// configured is an error, never a silent move to another folder.
pub fn resolve(paths: &Paths, cfg: &Config, conv: &str) -> Result<Option<Workspace>, String> {
    if !valid_conv(conv) {
        return Err(format!("unknown conversation {conv}"));
    }
    match conversations::read_meta(paths, conv).workspace {
        Some(WorkspaceMeta::Isolated) => Ok(Some(Workspace::Isolated(paths.conv_workspace(conv)))),
        Some(WorkspaceMeta::Project { path }) => match allowed_project(cfg, &path) {
            Ok(real) => Ok(Some(Workspace::Project(real))),
            Err(_) => Err(format!(
                "the project folder {path} this conversation uses is no longer configured in config.yaml; attach another one or detach it"
            )),
        },
        None => Ok(cfg
            .exeat
            .project_folder()
            .map(|p| Workspace::Legacy(PathBuf::from(p)))),
    }
}

/// Makes a conversation's isolated folder, empty and private (0700), with no git repository
/// yet. Making it again is fine.
pub fn create_isolated(paths: &Paths, conv: &str) -> io::Result<PathBuf> {
    if !valid_conv(conv) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown conversation {conv}"),
        ));
    }
    let dir = paths.conv_workspace(conv);
    for d in [paths.workspaces(), dir.clone()] {
        if let Ok(m) = std::fs::symlink_metadata(&d) {
            if !m.file_type().is_dir() {
                return Err(io::Error::other(format!(
                    "{} is not a plain folder",
                    d.display()
                )));
            }
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&d)?;
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// Makes sure the workspace exists before a run uses it: an isolated folder that went missing
/// is made again (empty). Projects and the shared folder are never made.
pub fn ensure(paths: &Paths, conv: &str, ws: &Workspace) -> io::Result<()> {
    if ws.is_isolated() && !ws.root().is_dir() {
        create_isolated(paths, conv)?;
    }
    Ok(())
}

/// Makes `root` a git repository (branch `main`) unless it already is one. Only for isolated
/// folders: the coding workflow needs a repository, and a fresh conversation's folder starts
/// without one so a first chat turn sees nothing at all.
pub fn ensure_git_repo(root: &Path) -> Result<(), String> {
    if root.join(".git").exists() {
        return Ok(());
    }
    let run = |args: &[&str]| -> Result<(), String> {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .map_err(|e| format!("git: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    };
    // `-b` needs git 2.28; older ones get `main` set by hand.
    if run(&["init", "-q", "-b", "main"]).is_err() {
        run(&["init", "-q"])?;
        run(&["symbolic-ref", "HEAD", "refs/heads/main"])?;
    }
    Ok(())
}

/// Removes a deleted conversation's isolated folder. Only `workspaces/<conv>` is ever
/// removed: callers check the conversation's workspace was isolated, and a symlink in its
/// place is removed as a link, never followed.
pub fn remove_isolated(paths: &Paths, conv: &str) -> io::Result<()> {
    if !valid_conv(conv) {
        return Ok(());
    }
    let dir = paths.conv_workspace(conv);
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.file_type().is_dir() => std::fs::remove_dir_all(&dir),
        Ok(_) => std::fs::remove_file(&dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// `cfg` as one conversation's run sees it: the exeat tools (`exeat mcp --project`), the
/// folder `user.show`, `preview.check` and `user.send_file` work in, and the first folder
/// `exeat.run` may use all become the conversation's workspace. A legacy conversation sees
/// `cfg` as it is. With no exeat folder configured at all nothing is added, so a plain chat
/// stays a plain chat.
pub fn scoped_config(cfg: &Config, ws: Option<&Workspace>) -> Config {
    let mut c = cfg.clone();
    let Some(ws) = ws else {
        return c;
    };
    if matches!(ws, Workspace::Legacy(_)) {
        return c;
    }
    let root = ws.root().display().to_string();
    if let Some(t) = c.exeat.tools.as_mut() {
        t.project = root.clone();
    }
    if !c.exeat.projects.is_empty() {
        let real = canonical_dir(ws.root());
        c.exeat
            .projects
            .retain(|p| p != &root && (real.is_none() || canonical_dir(Path::new(p)) != real));
        c.exeat.projects.insert(0, root);
    }
    c
}

/// `cfg` with no exeat folder at all: for a run whose conversation's workspace can't be used
/// (an attached project that is no longer configured), so nothing reaches another folder.
pub fn without_folders(cfg: &Config) -> Config {
    let mut c = cfg.clone();
    c.exeat.tools = None;
    c.exeat.projects.clear();
    c
}

/// Whether the folder has anything in it besides hidden entries (`.git`, `.kip`, …).
pub fn has_files(root: &Path) -> bool {
    std::fs::read_dir(root).is_ok_and(|mut rd| {
        rd.any(|e| {
            e.ok()
                .is_some_and(|e| !e.file_name().to_string_lossy().starts_with('.'))
        })
    })
}

/// Whether a message names a file that is in the workspace ("change index.html", "the
/// `styles/site.css` colours"): a plain relative path, no `..`, no hidden parts, a regular file.
pub fn names_workspace_file(root: &Path, content: &str) -> bool {
    content
        .split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'))
        .map(|t| t.trim_end_matches(['.', ':', '!', '?']))
        .filter(|t| t.contains('.') && t.len() <= 200 && !t.starts_with('/'))
        .filter(|t| {
            t.split('/')
                .all(|part| !part.is_empty() && !part.starts_with('.'))
        })
        .any(|t| std::fs::symlink_metadata(root.join(t)).is_ok_and(|m| m.file_type().is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversations::{write_meta, Meta};

    fn cfg(yaml_exeat: &str) -> Config {
        serde_yaml_ng::from_str(&format!(
            "schema: 1\nmodels:\n  default: local/q\n  aliases:\n    local/q: {{ base_url: \"http://127.0.0.1:11434/v1\", model: q }}\n{yaml_exeat}"
        ))
        .unwrap()
    }

    fn conv_with(paths: &Paths, conv: &str, ws: Option<WorkspaceMeta>) {
        std::fs::create_dir_all(paths.conv_dir(conv)).unwrap();
        let meta = Meta {
            workspace: ws,
            ..Default::default()
        };
        if meta.is_empty() {
            return;
        }
        write_meta(paths, conv, &meta).unwrap();
    }

    #[test]
    fn resolve_covers_isolated_project_legacy_and_shared_none() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path());
        let shared = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let shared_s = shared.path().display().to_string();
        let other_s = other.path().display().to_string();
        let c = cfg(&format!(
            "exeat:\n  tools: {{ project: \"{shared_s}\" }}\n  projects: [\"{other_s}\"]\n"
        ));

        conv_with(&paths, "conv_ISO1", Some(WorkspaceMeta::Isolated));
        assert_eq!(
            resolve(&paths, &c, "conv_ISO1").unwrap(),
            Some(Workspace::Isolated(
                home.path().join("workspaces/conv_ISO1")
            ))
        );

        conv_with(
            &paths,
            "conv_PRJ1",
            Some(WorkspaceMeta::Project {
                path: other_s.clone(),
            }),
        );
        assert_eq!(
            resolve(&paths, &c, "conv_PRJ1").unwrap(),
            Some(Workspace::Project(other.path().canonicalize().unwrap()))
        );

        // From before workspaces: the shared folder, exactly as configured.
        conv_with(&paths, "conv_OLD1", None);
        assert_eq!(
            resolve(&paths, &c, "conv_OLD1").unwrap(),
            Some(Workspace::Legacy(PathBuf::from(&shared_s)))
        );
        // …and nothing at all when no folder is configured.
        assert_eq!(resolve(&paths, &cfg(""), "conv_OLD1").unwrap(), None);

        // A bad id never becomes a path.
        assert!(resolve(&paths, &c, "conv_../../x").is_err());
        assert!(resolve(&paths, &c, "nope").is_err());
    }

    #[test]
    fn an_attached_project_that_is_no_longer_configured_is_refused_not_moved() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path());
        let gone = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        conv_with(
            &paths,
            "conv_PRJ2",
            Some(WorkspaceMeta::Project {
                path: gone.path().display().to_string(),
            }),
        );
        let c = cfg(&format!(
            "exeat:\n  tools: {{ project: \"{}\" }}\n",
            shared.path().display()
        ));
        let err = resolve(&paths, &c, "conv_PRJ2").unwrap_err();
        assert!(err.contains("no longer configured"), "{err}");
    }

    #[test]
    fn only_configured_absolute_folders_may_be_attached() {
        let allowed = tempfile::tempdir().unwrap();
        let not_listed = tempfile::tempdir().unwrap();
        let c = cfg(&format!(
            "exeat:\n  projects: [\"{}\"]\n",
            allowed.path().display()
        ));
        assert_eq!(
            allowed_project(&c, &allowed.path().display().to_string()).unwrap(),
            allowed.path().canonicalize().unwrap()
        );
        // The same folder by another spelling is still that folder.
        let dotted = format!("{}/.", allowed.path().display());
        assert!(allowed_project(&c, &dotted).is_ok());
        assert!(allowed_project(&c, &not_listed.path().display().to_string()).is_err());
        assert!(allowed_project(&c, "relative/path").is_err());
        assert!(allowed_project(&c, "/definitely/not/here").is_err());
    }

    #[test]
    fn an_isolated_folder_starts_empty_private_and_without_git() {
        use std::os::unix::fs::MetadataExt;
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path());
        let dir = create_isolated(&paths, "conv_NEW1").unwrap();
        assert_eq!(dir, home.path().join("workspaces/conv_NEW1"));
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "empty: no .git"
        );
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        assert!(!dir.starts_with(paths.sessions()));
        assert!(
            create_isolated(&paths, "conv_NEW1").is_ok(),
            "again is fine"
        );
        assert!(create_isolated(&paths, "../escape").is_err());

        // Made lazily, right before the coding workflow needs it.
        ensure_git_repo(&dir).unwrap();
        assert!(dir.join(".git").is_dir());
        let head = std::fs::read_to_string(dir.join(".git/HEAD")).unwrap();
        assert_eq!(head.trim(), "ref: refs/heads/main");
        ensure_git_repo(&dir).unwrap();

        // A folder that went missing is made again for the next run.
        std::fs::remove_dir_all(&dir).unwrap();
        let ws = Workspace::Isolated(dir.clone());
        ensure(&paths, "conv_NEW1", &ws).unwrap();
        assert!(dir.is_dir());
        // …but never a project or the shared folder.
        let missing = home.path().join("not-made");
        ensure(&paths, "conv_NEW1", &Workspace::Legacy(missing.clone())).unwrap();
        assert!(!missing.exists());
    }

    #[test]
    fn removing_touches_only_the_isolated_folder() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path());
        let dir = create_isolated(&paths, "conv_DEL1").unwrap();
        std::fs::write(dir.join("index.html"), "x").unwrap();
        remove_isolated(&paths, "conv_DEL1").unwrap();
        assert!(!dir.exists());
        remove_isolated(&paths, "conv_DEL1").unwrap();

        // A symlink in its place goes as a link; what it points at stays.
        let precious = tempfile::tempdir().unwrap();
        std::fs::write(precious.path().join("keep.txt"), "x").unwrap();
        symlink(precious.path(), paths.conv_workspace("conv_DEL2")).unwrap();
        remove_isolated(&paths, "conv_DEL2").unwrap();
        assert!(precious.path().join("keep.txt").exists());

        remove_isolated(&paths, "../../etc").unwrap();
    }

    #[test]
    fn scoped_config_points_every_folder_at_the_workspace() {
        let shared = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let c = cfg(&format!(
            "exeat:\n  tools: {{ project: \"{}\" }}\n  projects: [\"{}\", \"{}\"]\n",
            shared.path().display(),
            shared.path().display(),
            other.path().display()
        ));
        let ws = Workspace::Isolated(ws_dir.path().to_path_buf());
        let s = scoped_config(&c, Some(&ws));
        let root = ws_dir.path().display().to_string();
        assert_eq!(s.exeat.project_folder(), Some(root.clone()));
        assert_eq!(s.exeat.tools.as_ref().unwrap().project, root);
        assert_eq!(s.exeat.projects[0], root);
        assert!(s
            .exeat
            .projects
            .contains(&other.path().display().to_string()));
        assert_eq!(
            s.exeat.tools.as_ref().unwrap().server().args[2],
            root,
            "exeat mcp --project is the workspace"
        );

        // An attached project moves to the front without repeating.
        let p = Workspace::Project(other.path().canonicalize().unwrap());
        let s = scoped_config(&c, Some(&p));
        assert_eq!(
            s.exeat.projects[0],
            other.path().canonicalize().unwrap().display().to_string()
        );
        assert_eq!(s.exeat.projects.len(), 2);

        // Legacy and nothing configured: unchanged.
        let legacy = Workspace::Legacy(shared.path().to_path_buf());
        assert_eq!(
            scoped_config(&c, Some(&legacy)).exeat.project_folder(),
            c.exeat.project_folder()
        );
        let bare = cfg("");
        assert_eq!(scoped_config(&bare, Some(&ws)).exeat.project_folder(), None);
        assert_eq!(without_folders(&c).exeat.project_folder(), None);
    }

    #[test]
    fn a_named_file_must_be_in_the_workspace() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("styles")).unwrap();
        std::fs::write(d.path().join("index.html"), "x").unwrap();
        std::fs::write(d.path().join("styles/site.css"), "x").unwrap();
        std::fs::write(d.path().join(".env"), "x").unwrap();
        assert!(names_workspace_file(d.path(), "tweak index.html please"));
        assert!(names_workspace_file(
            d.path(),
            "the `styles/site.css` colours."
        ));
        assert!(!names_workspace_file(d.path(), "hi, how's it?"));
        assert!(!names_workspace_file(d.path(), "look at other.html"));
        assert!(!names_workspace_file(d.path(), "read .env"));
        assert!(!names_workspace_file(d.path(), "../index.html"));
        assert!(has_files(d.path()));
        let empty = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(empty.path().join(".git")).unwrap();
        assert!(!has_files(empty.path()), "hidden entries don't count");
    }

    #[test]
    fn coding_capable_and_view() {
        let d = tempfile::tempdir().unwrap();
        let tools = cfg(&format!(
            "exeat:\n  tools: {{ project: \"{}\" }}\n",
            d.path().display()
        ));
        let bare = cfg("");
        // An isolated folder needs no .git yet, only the exeat tools the workflow works through.
        assert!(Workspace::Isolated(d.path().join("missing")).coding_capable(&tools));
        assert!(!Workspace::Isolated(d.path().join("missing")).coding_capable(&bare));
        assert!(!Workspace::Project(d.path().to_path_buf()).coding_capable(&tools));
        std::fs::create_dir_all(d.path().join(".git")).unwrap();
        assert!(Workspace::Legacy(d.path().to_path_buf()).coding_capable(&bare));
        assert_eq!(
            Workspace::Isolated(d.path().to_path_buf()).view(),
            serde_json::json!({"kind": "isolated"})
        );
        assert_eq!(
            Workspace::Project(d.path().into()).view()["kind"],
            "project"
        );
    }
}
