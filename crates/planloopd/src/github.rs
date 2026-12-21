//! The person's connected GitHub, offered to chat turns as read-only tools.
//!
//! The connection lives in exeat (`GET /v1/connections/github`): the signed-in account and the
//! repositories the GitHub App is installed on. Once per turn planloopd asks exeat whether
//! GitHub is connected; only then does the run get the `github.*` tools and a short note that
//! says so, so the model never has to ask for repository URLs or for a `gh` sign-in.
//!
//! planloopd never reads, stores or forwards a GitHub token. The account and repository list
//! come from exeat's status; repositories of an owner and GitHub Projects (the roadmap) are
//! read from GitHub's public REST API without credentials (`/orgs|users/{owner}/projectsV2…`).
//! A private project is refused by GitHub; the tools say it may be private and move on.
//! Project views are GraphQL-only on GitHub, which needs a token, so a project is described by
//! its fields and its items' field values (Status and the like) instead.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::config::{Config, Policy};
use crate::tools::{function_name, Toolbox};

pub const GITHUB_OVERVIEW: &str = "github.overview";
pub const GITHUB_LIST_REPOS: &str = "github.list_repos";
pub const GITHUB_LIST_PROJECTS: &str = "github.list_projects";
pub const GITHUB_READ_PROJECT: &str = "github.read_project";
/// Every `github.*` tool, in the order the note names them.
pub const GITHUB_TOOLS: &[&str] = &[
    GITHUB_OVERVIEW,
    GITHUB_LIST_REPOS,
    GITHUB_LIST_PROJECTS,
    GITHUB_READ_PROJECT,
];
/// The `instructions` key for the connected-GitHub note (shown as "GitHub" in a product voice).
pub const NOTE_KEY: &str = "github";
/// Overrides GitHub's API address (tests point it at a loopback mock).
pub const API_URL_ENV: &str = "PLANLOOP_GITHUB_API_URL";
pub const DEFAULT_API_URL: &str = "https://api.github.com";

/// How long a turn waits for exeat's connection status before going on without GitHub.
const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// Repositories kept from exeat's status.
const MAX_REPOS: usize = 500;
/// Pages read from one list endpoint, at most.
const MAX_PAGES: usize = 5;
/// Rows kept from a list of repositories or projects.
const MAX_ROWS: usize = 300;
const DEFAULT_ITEMS: usize = 100;
const MAX_ITEMS: usize = 300;
/// Field ids asked for on a project's items.
const MAX_FIELD_IDS: usize = 50;
/// The text a tool returns stays under the engine's tool-text cap (16 KiB).
const MAX_RESULT_BYTES: usize = 15 * 1024;
const MAX_TEXT: usize = 200;

/// A connected GitHub account, as exeat reports it. Never holds a token or a sign-in code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub account: String,
    pub account_name: Option<String>,
    /// `owner/repo`, as exeat lists them.
    pub repositories: Vec<String>,
}

impl Connection {
    /// The owners the person works in: the account first, then each other owner of a
    /// connected repository (usually an organization), most repositories first.
    pub fn owners(&self) -> Vec<(String, usize)> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for r in &self.repositories {
            if let Some((o, _)) = r.split_once('/') {
                *counts.entry(o.to_string()).or_default() += 1;
            }
        }
        let mine = counts.remove(&self.account).unwrap_or(0);
        let mut rest: Vec<(String, usize)> = counts.into_iter().collect();
        rest.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut out = vec![(self.account.clone(), mine)];
        out.extend(rest);
        out
    }

    /// The connected repositories of one owner (case-insensitive, as GitHub treats logins).
    pub fn repos_of(&self, owner: &str) -> Vec<String> {
        self.repositories
            .iter()
            .filter(|r| {
                r.split_once('/')
                    .is_some_and(|(o, _)| o.eq_ignore_ascii_case(owner))
            })
            .cloned()
            .collect()
    }
}

/// A connection from exeat's `GET /v1/connections/github` body, only when its state is
/// `connected` and the account is a valid login. Anything else (a sign-in code, other fields)
/// is ignored.
pub fn parse_status(v: &Value) -> Option<Connection> {
    if v["state"].as_str() != Some("connected") {
        return None;
    }
    let account = v["account"]
        .as_str()
        .map(str::trim)
        .filter(|a| valid_owner(a))?;
    let account_name = v["account_name"]
        .as_str()
        .map(|n| clip(n.trim(), 80))
        .filter(|n| !n.is_empty() && planloop_contract::find_secret(n).is_none());
    let mut repositories: Vec<String> = Vec::new();
    for r in v["repositories"].as_array().into_iter().flatten() {
        let full = r
            .as_str()
            .or_else(|| r["full_name"].as_str())
            .map(str::trim)
            .unwrap_or("");
        if valid_full_name(full) && !repositories.iter().any(|x| x == full) {
            repositories.push(full.to_string());
        }
        if repositories.len() >= MAX_REPOS {
            break;
        }
    }
    Some(Connection {
        account: account.to_string(),
        account_name,
        repositories,
    })
}

/// Asks exeat whether GitHub is connected. None when exeat is not running, does not answer in
/// time, or GitHub is not connected.
pub async fn connection() -> Option<Connection> {
    let client = crate::exeat::Client::from_env()?;
    let r = client
        .request_within("GET", "/v1/connections/github", None, STATUS_TIMEOUT)
        .await
        .ok()?;
    if !r.ok() {
        return None;
    }
    parse_status(&r.json())
}

/// A GitHub login: letters, digits, `-` and `_`, at most 39, not starting with `-`.
pub fn valid_owner(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 39
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A repository name: letters, digits, `-`, `_` and `.`, at most 100, never `.` or `..`.
pub fn valid_repo(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn valid_full_name(s: &str) -> bool {
    s.split_once('/')
        .is_some_and(|(o, r)| valid_owner(o) && valid_repo(r))
}

/// A project number from a tool argument (a number or a string of digits).
pub fn project_number(v: &Value) -> Option<u64> {
    let n = match v {
        Value::Number(n) => n.as_u64()?,
        Value::String(s) => {
            let s = s.trim().trim_start_matches('#');
            if s.is_empty() || s.len() > 9 || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse().ok()?
        }
        _ => return None,
    };
    (1..=999_999_999).contains(&n).then_some(n)
}

/// The owner a tool was given: a login, or an `https://github.com/<owner>/…` /
/// `orgs/<owner>/projects/…` address the person typed. Never a path for the request as is.
pub fn owner_arg(v: &Value) -> Result<String, String> {
    let raw = v.as_str().map(str::trim).unwrap_or("");
    if raw.is_empty() {
        return Err("Error: `owner` is required: an organization or user login, such as one of the owners in github__overview.".into());
    }
    let s = raw.trim_start_matches('@');
    let s = s
        .strip_prefix("https://github.com/")
        .or_else(|| s.strip_prefix("http://github.com/"))
        .or_else(|| s.strip_prefix("github.com/"))
        .unwrap_or(s);
    let s = s
        .strip_prefix("orgs/")
        .or_else(|| s.strip_prefix("users/"))
        .unwrap_or(s);
    let s = s.split('/').next().unwrap_or("");
    if valid_owner(s) {
        Ok(s.to_string())
    } else {
        Err(format!(
            "Error: `{}` is not a GitHub organization or user login.",
            clip(raw, 60)
        ))
    }
}

// ---------- the tools ----------

/// Offer the `github.*` tools (each unless the tool policy denies it). Call while GitHub is
/// connected, before the run's tool sets narrow the toolbox; [add_note] follows.
pub fn add_tools(tb: &mut Toolbox, cfg: &Config) {
    for (dotted, spec) in [
        (GITHUB_OVERVIEW, overview_spec()),
        (GITHUB_LIST_REPOS, list_repos_spec()),
        (GITHUB_LIST_PROJECTS, list_projects_spec()),
        (GITHUB_READ_PROJECT, read_project_spec()),
    ] {
        if cfg.tools.policy(dotted) != Policy::Deny {
            tb.add_builtin(dotted, spec, true);
        }
    }
}

/// Tell the model GitHub is connected, naming the `github.*` tools the run still has after its
/// tool sets. No tools, no note.
pub fn add_note(tb: &mut Toolbox, conn: &Connection) {
    let funcs: Vec<String> = GITHUB_TOOLS
        .iter()
        .filter_map(|d| tb.function_for(d))
        .collect();
    if funcs.is_empty() {
        tb.instructions.remove(NOTE_KEY);
        return;
    }
    tb.instructions.insert(NOTE_KEY.into(), note(conn, &funcs));
}

/// The connected-GitHub note: account, owners, a few repositories, and the rule to use the
/// tools instead of asking for URLs or a sign-in. Bounded; logins and names are validated.
pub fn note(conn: &Connection, funcs: &[String]) -> String {
    let owners = conn.owners();
    let mut owner_list: Vec<String> = owners
        .iter()
        .take(8)
        .map(|(o, n)| {
            if *n > 0 {
                format!("{o} ({n})")
            } else {
                o.clone()
            }
        })
        .collect();
    if owners.len() > 8 {
        owner_list.push(format!("and {} more", owners.len() - 8));
    }
    let who = match &conn.account_name {
        Some(n) if n != &conn.account => format!("{} ({n})", conn.account),
        _ => conn.account.clone(),
    };
    let mut p = format!(
        "GitHub is connected as {who}. Owners: {}. {} connected repositories",
        owner_list.join(", "),
        conn.repositories.len()
    );
    if !conn.repositories.is_empty() {
        let sample: Vec<&str> = conn
            .repositories
            .iter()
            .take(6)
            .map(String::as_str)
            .collect();
        let more = if conn.repositories.len() > 6 {
            ", …"
        } else {
            ""
        };
        p.push_str(&format!(" ({}{more})", sample.join(", ")));
    }
    p.push_str(&format!(
        ". When the user asks about their GitHub organizations, repositories, projects or roadmap, call {} right away; GitHub Projects are usually the roadmap. Never ask them to paste repository or project links, or to sign in to gh: GitHub is already connected.",
        funcs.join(", ")
    ));
    clip(&p, 900)
}

fn overview_spec() -> Value {
    json!({"type": "function", "function": {
        "name": function_name(GITHUB_OVERVIEW),
        "description": "The user's connected GitHub: their account, the organizations and owners they work in, and their connected repositories. Start here when they mention their GitHub, orgs, repos, projects or roadmap.",
        "parameters": {"type": "object", "properties": {}}
    }})
}

fn list_repos_spec() -> Value {
    json!({"type": "function", "function": {
        "name": function_name(GITHUB_LIST_REPOS),
        "description": "List the user's connected GitHub repositories, optionally for one owner (organization or user). With an owner it also lists that owner's public repositories, with descriptions, languages and when they last changed.",
        "parameters": {"type": "object", "properties": {
            "owner": {"type": "string", "description": "An organization or user login, such as one of the owners from github__overview. Leave it out for every connected repository."}
        }}
    }})
}

fn list_projects_spec() -> Value {
    json!({"type": "function", "function": {
        "name": function_name(GITHUB_LIST_PROJECTS),
        "description": "List the GitHub Projects (the boards and roadmaps of GitHub Projects) of an organization or user: number, title, description, whether it is closed, and its link.",
        "parameters": {"type": "object", "properties": {
            "owner": {"type": "string", "description": "An organization or user login, such as one of the owners from github__overview."},
            "include_closed": {"type": "boolean", "description": "Also list closed projects. Default false."}
        }, "required": ["owner"]}
    }})
}

fn read_project_spec() -> Value {
    json!({"type": "function", "function": {
        "name": function_name(GITHUB_READ_PROJECT),
        "description": "Read one GitHub Project (for example the roadmap): its description, its fields with their options (Status, Priority, Iteration and the like), item counts by Status, and its items with their field values, repository, state, assignees and labels.",
        "parameters": {"type": "object", "properties": {
            "owner": {"type": "string", "description": "The organization or user login that owns the project."},
            "number": {"type": "integer", "description": "The project number, from github__list_projects (the number in its link)."},
            "max_items": {"type": "integer", "description": "At most this many items (default 100, at most 300)."}
        }, "required": ["owner", "number"]}
    }})
}

/// Run one `github.*` tool. Returns `(ok, summary for the trace, text for the model)`.
pub async fn call(tool: &str, args: &Value) -> (bool, String, String) {
    let api = Api::from_env();
    match run_tool(&api, tool, args).await {
        Ok((summary, v)) => (true, summary, fit(&v)),
        Err(e) => {
            let text = if e.starts_with("Error") {
                e
            } else {
                format!("Error: {e}")
            };
            (false, crate::util::one_line(&text, 200), text)
        }
    }
}

async fn run_tool(api: &Api, tool: &str, args: &Value) -> Result<(String, Value), String> {
    let conn = connection().await.ok_or_else(|| {
        "Error: GitHub is not connected right now. Tell the user they can connect it again in Kip's settings (Connections), then ask again.".to_string()
    })?;
    match tool {
        GITHUB_OVERVIEW => overview(api, &conn).await,
        GITHUB_LIST_REPOS => list_repos(api, &conn, args).await,
        GITHUB_LIST_PROJECTS => list_projects(api, &conn, args).await,
        GITHUB_READ_PROJECT => read_project(api, &conn, args).await,
        other => Err(format!("Error: there is no GitHub tool named `{other}`.")),
    }
}

async fn overview(api: &Api, conn: &Connection) -> Result<(String, Value), String> {
    let owners: Vec<Value> = conn
        .owners()
        .into_iter()
        .map(|(login, n)| {
            let kind = if login == conn.account {
                "the user's own account"
            } else {
                "organization or other owner"
            };
            json!({"login": login, "kind": kind, "connected_repositories": n})
        })
        .collect();
    // Public organization memberships, best effort: hidden memberships are not listed.
    let public_orgs: Vec<String> = match api
        .get(&format!("/users/{}/orgs?per_page=100", conn.account))
        .await
    {
        Ok(page) => page
            .body
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o["login"].as_str())
            .filter(|l| valid_owner(l))
            .map(str::to_string)
            .collect(),
        Err(_) => vec![],
    };
    let mut v = json!({
        "account": conn.account,
        "owners": owners,
        "repository_count": conn.repositories.len(),
        "repositories": conn.repositories,
        "next": "Use github__list_repos with an owner for repository details, github__list_projects with an owner for its GitHub Projects (roadmaps), and github__read_project to read one.",
    });
    if let Some(n) = &conn.account_name {
        v["name"] = json!(n);
    }
    if !public_orgs.is_empty() {
        v["public_organizations"] = json!(public_orgs);
    }
    Ok((
        format!(
            "connected as {}; {} repositories",
            conn.account,
            conn.repositories.len()
        ),
        v,
    ))
}

async fn list_repos(api: &Api, conn: &Connection, args: &Value) -> Result<(String, Value), String> {
    let owner = match args.get("owner").filter(|o| !o.is_null()) {
        Some(o) if o.as_str().is_some_and(|s| s.trim().is_empty()) => None,
        Some(o) => Some(owner_arg(o)?),
        None => None,
    };
    let Some(owner) = owner else {
        return Ok((
            format!("{} connected repositories", conn.repositories.len()),
            json!({
                "account": conn.account,
                "repository_count": conn.repositories.len(),
                "repositories": conn.repositories,
            }),
        ));
    };
    let connected = conn.repos_of(&owner);
    let mut v = json!({"owner": owner, "connected_repositories": connected});
    match api
        .get_pages(
            &format!("/users/{owner}/repos?per_page=100&sort=pushed"),
            MAX_ROWS,
        )
        .await
    {
        Ok(rows) => {
            let public: Vec<Value> = rows.iter().map(compact_repo).collect();
            v["public_repositories"] = json!(public);
        }
        Err(e) if e.status == Some(404) => {
            v["public_repositories_note"] =
                json!(format!("GitHub has no public account named {owner}."));
        }
        Err(e) => {
            v["public_repositories_note"] = json!(format!(
                "Could not list {owner}'s public repositories: {}",
                e.message
            ));
        }
    }
    let n_public = v["public_repositories"].as_array().map_or(0, Vec::len);
    Ok((
        format!(
            "{owner}: {} connected, {n_public} public repositories",
            connected.len()
        ),
        v,
    ))
}

fn compact_repo(r: &Value) -> Value {
    let mut m = Map::new();
    for (k, max) in [
        ("full_name", 140),
        ("description", MAX_TEXT),
        ("language", 40),
        ("pushed_at", 40),
        ("html_url", 200),
    ] {
        if let Some(s) = r[k].as_str().filter(|s| !s.is_empty()) {
            m.insert(k.into(), json!(clip(s, max)));
        }
    }
    for k in ["archived", "fork"] {
        if r[k].as_bool() == Some(true) {
            m.insert(k.into(), json!(true));
        }
    }
    if let Some(n) = r["open_issues_count"].as_u64() {
        m.insert("open_issues".into(), json!(n));
    }
    Value::Object(m)
}

/// Whether an owner's projects live under `/orgs` or `/users`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerKind {
    Org,
    User,
}

impl OwnerKind {
    fn segment(self) -> &'static str {
        match self {
            OwnerKind::Org => "orgs",
            OwnerKind::User => "users",
        }
    }
}

/// Try the owner as an organization, then as a user (the user's own account the other way
/// round). The first answer that is not "not found" wins.
async fn by_owner<T, F, Fut>(conn: &Connection, owner: &str, f: F) -> Result<T, GhError>
where
    F: Fn(OwnerKind) -> Fut,
    Fut: std::future::Future<Output = Result<T, GhError>>,
{
    let order = if owner.eq_ignore_ascii_case(&conn.account) {
        [OwnerKind::User, OwnerKind::Org]
    } else {
        [OwnerKind::Org, OwnerKind::User]
    };
    let mut last = None;
    for kind in order {
        match f(kind).await {
            Ok(t) => return Ok(t),
            Err(e) if e.status == Some(404) => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| GhError::other("no answer")))
}

async fn list_projects(
    api: &Api,
    conn: &Connection,
    args: &Value,
) -> Result<(String, Value), String> {
    let owner = owner_arg(&args["owner"])?;
    let include_closed = args["include_closed"].as_bool().unwrap_or(false);
    let (kind, rows) = by_owner(conn, &owner, |kind| {
        let path = format!("/{}/{owner}/projectsV2?per_page=100", kind.segment());
        async move { api.get_pages(&path, MAX_ROWS).await.map(|r| (kind, r)) }
    })
    .await
    .map_err(|e| e.explain(&format!("the GitHub Projects of {owner}"), true))?;
    let mut closed = 0;
    let projects: Vec<Value> = rows
        .iter()
        .filter(|p| {
            let c = p["closed"].as_bool() == Some(true);
            if c {
                closed += 1;
            }
            include_closed || !c
        })
        .map(|p| compact_project(p, kind, &owner))
        .collect();
    let mut v = json!({
        "owner": owner,
        "owner_type": if kind == OwnerKind::Org { "organization" } else { "user" },
        "projects": projects,
    });
    if !include_closed && closed > 0 {
        v["closed_projects_not_listed"] = json!(closed);
    }
    if projects.is_empty() {
        v["note"] = json!(format!("GitHub shows no public projects for {owner}. Private projects are not visible here; the repositories still are (github__list_repos)."));
    }
    Ok((format!("{owner}: {} projects", projects.len()), v))
}

fn compact_project(p: &Value, kind: OwnerKind, owner: &str) -> Value {
    let number = p["number"].as_u64().unwrap_or(0);
    let mut m = Map::new();
    m.insert("number".into(), json!(number));
    m.insert(
        "title".into(),
        json!(clip(p["title"].as_str().unwrap_or(""), MAX_TEXT)),
    );
    if let Some(d) = p["short_description"]
        .as_str()
        .or_else(|| p["description"].as_str())
        .filter(|d| !d.is_empty())
    {
        m.insert("description".into(), json!(clip(d, MAX_TEXT)));
    }
    m.insert("closed".into(), json!(p["closed"].as_bool() == Some(true)));
    if let Some(b) = p["public"].as_bool() {
        m.insert("public".into(), json!(b));
    }
    if let Some(u) = p["updated_at"].as_str() {
        m.insert("updated_at".into(), json!(u));
    }
    let url = p["html_url"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "https://github.com/{}/{owner}/projects/{number}",
                kind.segment()
            )
        });
    m.insert("url".into(), json!(url));
    Value::Object(m)
}

async fn read_project(
    api: &Api,
    conn: &Connection,
    args: &Value,
) -> Result<(String, Value), String> {
    let owner = owner_arg(&args["owner"])?;
    let number = project_number(&args["number"]).ok_or_else(|| {
        "Error: `number` must be the project's number, from github__list_projects.".to_string()
    })?;
    let max_items = args["max_items"]
        .as_u64()
        .map(|n| (n as usize).clamp(1, MAX_ITEMS))
        .unwrap_or(DEFAULT_ITEMS);
    let what = format!("project {number} of {owner}");
    let (kind, project) = by_owner(conn, &owner, |kind| {
        let path = format!("/{}/{owner}/projectsV2/{number}", kind.segment());
        async move { api.get(&path).await.map(|p| (kind, p.body)) }
    })
    .await
    .map_err(|e| e.explain(&what, true))?;
    let base = format!("/{}/{owner}/projectsV2/{number}", kind.segment());
    let fields = api
        .get_pages(&format!("{base}/fields?per_page=100"), 100)
        .await
        .map_err(|e| e.explain(&format!("the fields of {what}"), true))?;
    let ids: Vec<String> = fields
        .iter()
        .filter_map(|f| field_id(&f["id"]))
        .take(MAX_FIELD_IDS)
        .collect();
    let mut items_path = format!("{base}/items?per_page=100");
    for id in &ids {
        items_path.push_str(&format!("&fields%5B%5D={id}"));
    }
    let (rows, more) = api
        .get_rows(&items_path, max_items)
        .await
        .map_err(|e| e.explain(&format!("the items of {what}"), true))?;

    let mut v = compact_project(&project, kind, &owner);
    if let Some(r) = project["readme"].as_str().filter(|r| !r.is_empty()) {
        v["readme"] = json!(clip(r, 1200));
    }
    let fields_out: Vec<Value> = fields.iter().map(compact_field).collect();
    let items: Vec<Value> = rows.iter().map(compact_item).collect();
    let status_field = fields_out
        .iter()
        .filter_map(|f| f["name"].as_str())
        .find(|n| n.eq_ignore_ascii_case("status"))
        .map(str::to_string);
    if let Some(sf) = &status_field {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for it in &items {
            let s = it["fields"][sf]
                .as_str()
                .unwrap_or("(no status)")
                .to_string();
            *counts.entry(s).or_default() += 1;
        }
        v["items_by_status"] = json!(counts);
    }
    v["owner"] = json!(owner);
    v["fields"] = json!(fields_out);
    v["item_count"] = json!(items.len());
    if more {
        v["more_items"] = json!(format!(
            "Only the first {} items are listed; ask with a larger max_items (at most {MAX_ITEMS}) for more.",
            items.len()
        ));
    }
    v["items"] = json!(items);
    v["views"] = json!("Project views (saved board and table layouts) are not readable here; group the items by their Status or other fields instead.");
    Ok((
        format!(
            "{}: {} fields, {} items",
            clip(v["title"].as_str().unwrap_or(&what), 80),
            fields.len(),
            v["item_count"]
        ),
        v,
    ))
}

fn field_id(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => n.as_u64().map(|n| n.to_string()),
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            Some(s.clone())
        }
        _ => None,
    }
}

/// A field's type, whichever key GitHub uses for it.
fn field_type(f: &Value) -> &str {
    f["data_type"]
        .as_str()
        .or_else(|| f["type"].as_str())
        .unwrap_or("")
}

fn compact_field(f: &Value) -> Value {
    let mut m = Map::new();
    m.insert(
        "name".into(),
        json!(clip(&text_of(&f["name"]).unwrap_or_default(), 80)),
    );
    let t = field_type(f);
    if !t.is_empty() {
        m.insert("type".into(), json!(t));
    }
    let options: Vec<String> = f["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| text_of(&o["name"]))
        .take(50)
        .collect();
    if !options.is_empty() {
        m.insert("options".into(), json!(options));
    }
    let iterations: Vec<Value> = f["configuration"]["iterations"]
        .as_array()
        .into_iter()
        .flatten()
        .take(20)
        .map(|i| json!({"title": text_of(&i["title"]), "start_date": i["start_date"], "duration": i["duration"]}))
        .collect();
    if !iterations.is_empty() {
        m.insert("iterations".into(), json!(iterations));
    }
    Value::Object(m)
}

/// Plain text from a GitHub value that is a string, a `{raw, html}` pair or a named object.
fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Object(o) => [
            "raw",
            "name",
            "title",
            "login",
            "text",
            "date",
            "start_date",
        ]
        .iter()
        .find_map(|k| o.get(*k).and_then(text_of)),
        _ => None,
    }
}

/// A field value on an item, compact: a single-select's option name, an iteration's title, a
/// date, a number, text; lists (assignees, labels) as names.
pub fn field_value(v: &Value) -> Value {
    match v {
        Value::Null => Value::Null,
        Value::Array(a) => {
            let names: Vec<String> = a.iter().filter_map(text_of).take(20).collect();
            if names.is_empty() {
                Value::Null
            } else {
                json!(names.join(", "))
            }
        }
        Value::Number(_) | Value::Bool(_) => v.clone(),
        other => text_of(other)
            .filter(|s| !s.is_empty())
            .map(|s| json!(clip(&s, MAX_TEXT)))
            .unwrap_or(Value::Null),
    }
}

fn compact_item(it: &Value) -> Value {
    let content = &it["content"];
    let mut fields = Map::new();
    let mut title_field = None;
    for f in it["fields"].as_array().into_iter().flatten() {
        let Some(name) = text_of(&f["name"]).filter(|n| !n.is_empty()) else {
            continue;
        };
        let value = field_value(&f["value"]);
        if value.is_null() {
            continue;
        }
        if name.eq_ignore_ascii_case("title") {
            title_field = value.as_str().map(str::to_string);
            continue;
        }
        // Linked pull requests, assignees and labels are listed from the content instead.
        if matches!(
            field_type(f),
            "assignees" | "labels" | "linked_pull_requests" | "repository" | "title"
        ) {
            continue;
        }
        fields.insert(clip(&name, 80), value);
    }
    let mut m = Map::new();
    let title = content["title"]
        .as_str()
        .map(str::to_string)
        .or(title_field)
        .unwrap_or_default();
    m.insert("title".into(), json!(clip(&title, MAX_TEXT)));
    if let Some(t) = it["content_type"].as_str() {
        m.insert("type".into(), json!(t));
    }
    if let Some(n) = content["number"].as_u64() {
        m.insert("number".into(), json!(n));
    }
    if let Some(s) = content["state"].as_str() {
        m.insert("state".into(), json!(s));
    }
    let repo = content["repository"]["full_name"]
        .as_str()
        .map(str::to_string)
        .or_else(|| {
            content["repository_url"].as_str().and_then(|u| {
                let mut parts = u.rsplit('/');
                let r = parts.next()?;
                let o = parts.next()?;
                Some(format!("{o}/{r}"))
            })
        })
        .filter(|r| valid_full_name(r));
    if let Some(r) = repo {
        m.insert("repository".into(), json!(r));
    }
    if let Some(u) = content["html_url"].as_str() {
        m.insert("url".into(), json!(clip(u, 200)));
    }
    let assignees: Vec<String> = content["assignees"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["login"].as_str().map(str::to_string))
        .take(10)
        .collect();
    if !assignees.is_empty() {
        m.insert("assignees".into(), json!(assignees));
    }
    let labels: Vec<String> = content["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| text_of(&l["name"]).or_else(|| l.as_str().map(str::to_string)))
        .take(10)
        .collect();
    if !labels.is_empty() {
        m.insert("labels".into(), json!(labels));
    }
    if it["archived_at"].is_string() {
        m.insert("archived".into(), json!(true));
    }
    m.insert("fields".into(), Value::Object(fields));
    Value::Object(m)
}

/// The tool result as compact JSON under the size cap: long lists are shortened from the end
/// with a note, never cut mid-value.
pub fn fit(v: &Value) -> String {
    let text = v.to_string();
    if text.len() <= MAX_RESULT_BYTES {
        return text;
    }
    let mut v = v.clone();
    for key in ["items", "public_repositories", "repositories", "projects"] {
        let Some(list) = v.get(key).and_then(Value::as_array).cloned() else {
            continue;
        };
        let total = list.len();
        let mut keep = total;
        while keep > 0 {
            keep = keep * 3 / 4;
            v[key] = json!(list[..keep]);
            v[format!("{key}_shown")] = json!(format!(
                "{keep} of {total}; the rest were left out to keep this short"
            ));
            if v.to_string().len() <= MAX_RESULT_BYTES {
                return v.to_string();
            }
        }
    }
    let mut t = v.to_string();
    let mut cut = MAX_RESULT_BYTES.min(t.len());
    while !t.is_char_boundary(cut) {
        cut -= 1;
    }
    t.truncate(cut);
    t.push_str("\n[truncated]");
    t
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ---------- GitHub's REST API, unauthenticated ----------

/// A failed GitHub read: the status when GitHub answered, and plain words.
#[derive(Debug, Clone)]
struct GhError {
    status: Option<u16>,
    rate_limited: bool,
    message: String,
}

impl GhError {
    fn other(message: &str) -> Self {
        Self {
            status: None,
            rate_limited: false,
            message: message.to_string(),
        }
    }

    /// What the model reads. Never asks for links or a `gh` sign-in.
    fn explain(&self, what: &str, may_be_private: bool) -> String {
        if self.rate_limited {
            return format!("Error: GitHub is limiting how often {what} can be read without a sign-in. Wait a few minutes before reading it again, and work from what you already have meanwhile.");
        }
        match self.status {
            Some(401 | 403 | 404) if may_be_private => format!(
                "Error: GitHub did not show {what}. It may be private, or the name or number may be wrong: only public GitHub Projects can be read here, and the connected GitHub sign-in does not cover organization projects. Tell the user that plainly, check the owner and number with github__list_projects, and work from the repositories (github__list_repos) meanwhile."
            ),
            Some(404) => format!("Error: GitHub found nothing for {what}."),
            Some(s) if s >= 500 => format!("Error: GitHub had a problem answering for {what} (temporary)."),
            Some(_) => format!("Error: GitHub refused to show {what}: {}", self.message),
            None => format!("Error: could not reach GitHub for {what}: {}", self.message),
        }
    }
}

struct Page {
    body: Value,
    next: Option<String>,
}

struct Api {
    base: String,
    http: Option<reqwest::Client>,
}

impl Api {
    fn from_env() -> Self {
        let base = std::env::var(API_URL_ENV)
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
            .unwrap_or_else(|| DEFAULT_API_URL.to_string());
        let loopback = base.starts_with("http://127.0.0.1")
            || base.starts_with("http://localhost")
            || base.starts_with("http://[::1]");
        let mut b = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(HTTP_TIMEOUT)
            .user_agent(concat!("planloopd/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::limited(3));
        if loopback {
            b = b.no_proxy();
        }
        Self {
            base,
            http: b.build().ok(),
        }
    }

    async fn get(&self, path: &str) -> Result<Page, GhError> {
        self.get_url(&format!("{}{path}", self.base)).await
    }

    async fn get_url(&self, url: &str) -> Result<Page, GhError> {
        let http = self
            .http
            .as_ref()
            .ok_or_else(|| GhError::other("no HTTP client"))?;
        let r = http
            .get(url)
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
            .send()
            .await
            .map_err(|e| {
                GhError::other(&if e.is_timeout() {
                    "the request timed out".to_string()
                } else if !cfg!(target_os = "macos") && url.starts_with("https://") {
                    // Only the Mac build has TLS (Cargo.toml); elsewhere point the API at a
                    // plain-HTTP address with PLANLOOP_GITHUB_API_URL.
                    "this build reads GitHub over HTTPS only on macOS".to_string()
                } else {
                    redact(e)
                })
            })?;
        let status = r.status().as_u16();
        let remaining = r
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|h| h.to_str().ok())
            .map(str::to_string);
        let next = r
            .headers()
            .get("link")
            .and_then(|h| h.to_str().ok())
            .and_then(next_link)
            .filter(|n| n.starts_with(&format!("{}/", self.base)));
        let body: Value = r.json().await.unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let message = body["message"]
                .as_str()
                .map(|m| clip(m, 160))
                .unwrap_or_else(|| "no details".into());
            return Err(GhError {
                status: Some(status),
                rate_limited: status == 429
                    || (matches!(status, 403 | 429) && remaining.as_deref() == Some("0")),
                message,
            });
        }
        Ok(Page { body, next })
    }

    /// A list endpoint across at most `max_pages` pages, following `Link: rel="next"` on the
    /// same API address only.
    async fn get_pages(&self, path: &str, max_rows: usize) -> Result<Vec<Value>, GhError> {
        Ok(self.get_rows(path, max_rows).await?.0)
    }

    /// Rows from a list endpoint until `max_rows` are in (or [MAX_PAGES] pages were read),
    /// and whether GitHub has more.
    async fn get_rows(&self, path: &str, max_rows: usize) -> Result<(Vec<Value>, bool), GhError> {
        let mut out = Vec::new();
        let mut page = self.get(path).await?;
        for n in 1.. {
            match page.body {
                Value::Array(a) => out.extend(a),
                _ => return Err(GhError::other("GitHub's answer was not a list")),
            }
            let next = page.next.take();
            if out.len() >= max_rows || n >= MAX_PAGES {
                let more = out.len() > max_rows || next.is_some();
                out.truncate(max_rows);
                return Ok((out, more));
            }
            let Some(next) = next else {
                break;
            };
            page = self.get_url(&next).await?;
        }
        Ok((out, false))
    }
}

fn redact(e: reqwest::Error) -> String {
    clip(
        &planloop_contract::redact_secrets(&e.without_url().to_string()),
        160,
    )
}

/// The `rel="next"` address from a `Link` header.
pub fn next_link(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let mut bits = part.split(';');
        let url = bits.next()?.trim();
        let is_next = bits.any(|b| {
            let b = b.trim().replace(' ', "");
            b == "rel=\"next\"" || b == "rel=next"
        });
        (is_next && url.starts_with('<') && url.ends_with('>'))
            .then(|| url[1..url.len() - 1].to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        parse_status(&json!({
            "provider": "github",
            "state": "connected",
            "account": "dana",
            "account_name": "Dana Doe",
            "repositories": ["acme/web", "acme/api", "dana/notes", "beta-labs/site", "acme/web", "../etc", "bad name/x"],
            "sign_in": {"code": "ABCD-1234"}
        }))
        .unwrap()
    }

    #[test]
    fn parses_only_a_connected_status() {
        let c = conn();
        assert_eq!(c.account, "dana");
        assert_eq!(c.account_name.as_deref(), Some("Dana Doe"));
        assert_eq!(
            c.repositories,
            ["acme/web", "acme/api", "dana/notes", "beta-labs/site"]
        );
        for state in ["not_connected", "needs_sign_in", "signing_in", "not_set_up"] {
            assert!(
                parse_status(&json!({"state": state, "account": "dana"})).is_none(),
                "{state}"
            );
        }
        assert!(parse_status(&json!({"state": "connected"})).is_none());
        assert!(parse_status(&json!({"state": "connected", "account": "a/b"})).is_none());
        let objects = parse_status(&json!({"state": "connected", "account": "dana", "repositories": [{"full_name": "acme/x"}]})).unwrap();
        assert_eq!(objects.repositories, ["acme/x"]);
    }

    #[test]
    fn owners_put_the_account_first_then_by_repository_count() {
        let c = conn();
        assert_eq!(
            c.owners(),
            vec![
                ("dana".to_string(), 1),
                ("acme".to_string(), 2),
                ("beta-labs".to_string(), 1)
            ]
        );
        assert_eq!(c.repos_of("ACME"), ["acme/web", "acme/api"]);
        let alone = Connection {
            account: "solo".into(),
            account_name: None,
            repositories: vec!["acme/x".into()],
        };
        assert_eq!(alone.owners()[0], ("solo".to_string(), 0));
    }

    #[test]
    fn note_names_account_owners_and_tools_but_no_secrets() {
        let c = conn();
        let n = note(
            &c,
            &["github__overview".into(), "github__read_project".into()],
        );
        assert!(n.contains("GitHub is connected as dana (Dana Doe)"), "{n}");
        assert!(n.contains("acme (2)"), "{n}");
        assert!(n.contains("4 connected repositories"), "{n}");
        assert!(n.contains("github__overview, github__read_project"), "{n}");
        assert!(n.contains("Never ask them to paste"), "{n}");
        assert!(!n.contains("ABCD-1234"), "{n}");
        assert!(n.len() <= 900 * 4);
        // The note reads the same in Kip's voice.
        assert_eq!(crate::voice::plain(&n), n);
    }

    #[test]
    fn validates_owners_repos_and_numbers() {
        for ok in ["acme", "a-b", "x_y", "A1"] {
            assert!(valid_owner(ok), "{ok}");
        }
        for bad in ["", "-a", "a/b", "a.b", "..", "a b", "a%2F", &"x".repeat(40)] {
            assert!(!valid_owner(bad), "{bad}");
        }
        assert!(valid_full_name("acme/web.site"));
        assert!(!valid_full_name("acme/.."));
        assert!(!valid_full_name("acme"));
        assert_eq!(project_number(&json!(3)), Some(3));
        assert_eq!(project_number(&json!("#12")), Some(12));
        for bad in [
            json!(0),
            json!(-1),
            json!("1/../2"),
            json!("1e3"),
            json!(1.5),
            json!(null),
        ] {
            assert_eq!(project_number(&bad), None, "{bad}");
        }
        assert_eq!(owner_arg(&json!("acme")).unwrap(), "acme");
        assert_eq!(owner_arg(&json!("@acme")).unwrap(), "acme");
        assert_eq!(
            owner_arg(&json!("https://github.com/orgs/acme/projects/3")).unwrap(),
            "acme"
        );
        assert_eq!(owner_arg(&json!("github.com/acme/web")).unwrap(), "acme");
        assert!(owner_arg(&json!("../../user")).is_err());
        assert!(owner_arg(&json!("acme?x=1")).is_err());
        assert!(owner_arg(&json!("")).is_err());
    }

    #[test]
    fn compacts_project_items_with_field_values() {
        let it = json!({
            "id": 1,
            "content_type": "Issue",
            "content": {
                "title": "Ship billing v2",
                "number": 42,
                "state": "open",
                "html_url": "https://github.com/acme/api/issues/42",
                "repository_url": "https://api.github.com/repos/acme/api",
                "assignees": [{"login": "dana", "id": 9, "avatar_url": "x"}],
                "labels": [{"name": "roadmap"}],
                "user": {"login": "dana", "avatar_url": "x"}
            },
            "fields": [
                {"id": 1, "name": "Title", "data_type": "title", "value": {"raw": "Ship billing v2", "html": "Ship billing v2"}},
                {"id": 2, "name": "Status", "data_type": "single_select", "value": {"id": "x", "name": {"raw": "In progress", "html": "In progress"}, "color": "YELLOW"}},
                {"id": 3, "name": "Target", "data_type": "date", "value": "2027-03-01"},
                {"id": 4, "name": "Iteration", "data_type": "iteration", "value": {"id": "i", "title": {"raw": "Q1", "html": "Q1"}, "start_date": "2027-01-01"}},
                {"id": 5, "name": "Estimate", "data_type": "number", "value": 3},
                {"id": 6, "name": "Assignees", "data_type": "assignees", "value": [{"login": "dana"}]},
                {"id": 7, "name": "Notes", "data_type": "text", "value": null}
            ]
        });
        let c = compact_item(&it);
        assert_eq!(c["title"], "Ship billing v2");
        assert_eq!(c["repository"], "acme/api");
        assert_eq!(c["assignees"], json!(["dana"]));
        assert_eq!(c["labels"], json!(["roadmap"]));
        assert_eq!(
            c["fields"],
            json!({"Status": "In progress", "Target": "2027-03-01", "Iteration": "Q1", "Estimate": 3})
        );
        assert!(!c.to_string().contains("avatar_url"));

        let draft = json!({"content_type": "DraftIssue", "content": {"body": "x"}, "fields": [
            {"name": "Title", "data_type": "title", "value": {"raw": "Pricing page"}}
        ]});
        assert_eq!(compact_item(&draft)["title"], "Pricing page");

        let f = compact_field(
            &json!({"id": 2, "name": "Status", "data_type": "single_select", "options": [
                {"id": "a", "name": {"raw": "Todo"}}, {"id": "b", "name": "Done"}
            ]}),
        );
        assert_eq!(
            f,
            json!({"name": "Status", "type": "single_select", "options": ["Todo", "Done"]})
        );
    }

    #[test]
    fn fit_shortens_long_lists_whole() {
        let items: Vec<Value> = (0..2000)
            .map(|i| json!({"title": format!("item {i} with a fairly long title to fill space")}))
            .collect();
        let text = fit(&json!({"items": items}));
        assert!(text.len() <= MAX_RESULT_BYTES, "{}", text.len());
        let v: Value = serde_json::from_str(&text).unwrap();
        assert!(v["items_shown"]
            .as_str()
            .unwrap()
            .ends_with("keep this short"));
    }

    #[test]
    fn tool_texts_read_the_same_in_kips_voice() {
        for spec in [
            overview_spec(),
            list_repos_spec(),
            list_projects_spec(),
            read_project_spec(),
        ] {
            let d = spec["function"]["description"].as_str().unwrap();
            assert_eq!(crate::voice::plain(d), d);
            let name = spec["function"]["name"].as_str().unwrap();
            assert!(name.starts_with("github__"), "{name}");
        }
        assert_eq!(crate::voice::public_function(GITHUB_READ_PROJECT), None);
    }

    #[test]
    fn next_link_reads_rel_next() {
        let h = r#"<https://api.github.com/orgs/acme/projectsV2?after=abc&per_page=100>; rel="next", <https://api.github.com/x>; rel="prev""#;
        assert_eq!(
            next_link(h).unwrap(),
            "https://api.github.com/orgs/acme/projectsV2?after=abc&per_page=100"
        );
        assert_eq!(next_link(r#"<https://x>; rel="prev""#), None);
    }

    #[test]
    fn refusals_say_it_may_be_private_without_asking_for_links_or_gh() {
        let e = GhError {
            status: Some(404),
            rate_limited: false,
            message: "Not Found".into(),
        };
        let t = e.explain("project 3 of acme", true);
        assert!(t.contains("may be private"), "{t}");
        let l = t.to_lowercase();
        assert!(!l.contains("gh auth") && !l.contains("paste"), "{t}");
        let limited = GhError {
            status: Some(403),
            rate_limited: true,
            message: String::new(),
        };
        let t = limited.explain("x", true);
        assert!(t.contains("limiting"), "{t}");
        // Not a retry cue: waiting minutes is the person's call, not a quick retry.
        assert!(!crate::steps::transient_error(&t), "{t}");
    }
}
