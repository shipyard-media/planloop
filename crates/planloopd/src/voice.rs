//! Who the agent says it is. A run started by Planloop's own CLI speaks as Planloop. A run
//! started by an app built on Planloop (today Kip, which sends `client: "kip"` with the message)
//! speaks as that app: it names itself and the model answering, and never the building blocks
//! behind it (planloop, exeat, Musterbook, Hashmark), their tool ids, sandbox or policy details,
//! or HTTP status codes. Its tools get plain names, and the error text it reads is reworded.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::config::Resolved;

/// The voice a run speaks in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Voice {
    /// Planloop's own CLI and API: unchanged.
    #[default]
    Planloop,
    /// Kip, the Mac, iPhone and iPad app.
    Kip,
}

/// Stands in the system prompt where the model answering goes. [with_model] puts in the model
/// of each call target, so a fallback model is named correctly too.
pub const MODEL_MARK: &str = "\u{27e6}model\u{27e7}";

impl Voice {
    /// The voice for the `client` a message names. Unknown clients get Planloop's voice.
    pub fn from_client(client: Option<&str>) -> Voice {
        match client.map(|c| c.trim().to_ascii_lowercase()) {
            Some(c) if c == "kip" => Voice::Kip,
            _ => Voice::Planloop,
        }
    }

    /// The `client` value recorded on `run.start`, for a product voice.
    pub fn client(self) -> Option<&'static str> {
        match self {
            Voice::Planloop => None,
            Voice::Kip => Some("kip"),
        }
    }

    /// An app on top of Planloop, whose users never see the building blocks.
    pub fn is_product(self) -> bool {
        self != Voice::Planloop
    }

    pub fn name(self) -> &'static str {
        match self {
            Voice::Planloop => "Planloop",
            Voice::Kip => "Kip",
        }
    }

    /// The tag on notes the engine puts in the conversation (the plan, a step, a separator).
    pub fn tag(self) -> &'static str {
        match self {
            Voice::Planloop => "[planloop]",
            Voice::Kip => "[Kip]",
        }
    }

    /// The opening line of every system prompt.
    pub fn opening(self, today: &str) -> String {
        match self {
            Voice::Planloop => {
                format!("You are Planloop, an agent on the user's own computer. Today is {today}.")
            }
            Voice::Kip => format!(
                "You are Kip, a personal assistant that runs on the user's own Mac. They talk to you in the Kip app on their Mac, iPhone or iPad. Today is {today}."
            ),
        }
    }

    /// What a product voice says about itself: the model answering (as [MODEL_MARK]), the
    /// coding agents it can hand work to, and the names it never says. Empty for Planloop.
    pub fn identity(self, coding_agents: bool) -> String {
        if !self.is_product() {
            return String::new();
        }
        let name = self.name();
        let mut p = format!(
            "\n\nYou are answering with the model {MODEL_MARK}. When the user asks which model you are or what you run on, tell them that, in plain words. If an earlier message in this conversation named another model, the user has switched models since; the model named here is the one answering now."
        );
        if coding_agents {
            p.push_str(&format!(
                "\n\nFor coding work you can hand a task to a coding agent: {}. It works with its own model. When you use one, say which in plain words, such as \"I asked Grok Build to fix the test\".",
                agent_list()
            ));
        }
        p.push_str(&format!(
            "\n\nYou are {name}. Speak about yourself only as {name}. Never name the software {name} is built from or its parts: do not say planloop, planloopd, exeat, Musterbook or Hashmark. Never say the names you call tools by (such as files__read), ids such as tc_ or sbx_, or anything about sandboxes, proxies, policies, sockets, config files or HTTP status codes. Say what you did and what happened in everyday words: \"I read the file\", \"I couldn't open that site because it isn't allowed yet\", \"I couldn't reach the model\". If the user asks what you are built on, say you are {name}, an assistant that runs on their Mac with the model named above."
        ));
        p.push_str("\n\n");
        p.push_str(REPLY_SHAPES);
        p
    }

    /// What a product voice is told about the workspace its shell commands run in, when it has
    /// a shell (`shell`, the function name) and maybe an install tool (`install`). It does the
    /// work there itself: it installs what a task needs, with the user's OK, and never hands
    /// the user a command to run or calls its workspace "this Mac". Empty for Planloop.
    pub fn workspace_rule(self, shell: &str, install: Option<&str>) -> String {
        if !self.is_product() {
            return String::new();
        }
        let name = self.name();
        let mut p = format!(
            "\n\nYour commands ({shell}) run in your own workspace, which shares the project folder with the user's Mac but is not their Mac. Never call it \"this Mac\" or \"your Mac\", and never tell the user what is or isn't installed there: that is yours to sort out."
        );
        match install {
            Some(install) => p.push_str(&format!(
                " It already has Node.js 22 with npm, and Python 3. When a task needs anything else, such as a project's own packages, a command-line tool, Rust, Go or a system package, install it yourself with {install}, with a few plain words in why: the user is asked to allow it, and what you install stays for later conversations. Commands like npm install, pip install, apt-get or curl | sh don't work from {shell}; use {install}. If the user chooses not to allow an install, or it fails, go on another way if there is one, and otherwise say plainly what you couldn't do."
            )),
            None => p.push_str(" It has Node.js 22 with npm, and Python 3."),
        }
        p.push_str(&format!(
            " Never ask the user to run a command, install something or set anything up themselves: {name} does the work, or says plainly what it couldn't do and what it will try instead.\n\nFor a web project with a build step (Vite, React, three.js and the like), install its packages, build it to static files with relative paths (for Vite: npx vite build --base ./), and show the built index.html. A development server (npm run dev) can't be opened from the user's devices, so don't start one for them to visit, and don't swap the project for a plainer copy when you can build the real one."
        ));
        p
    }

    /// What a product voice is told about the checklist its app shows. The app shows the
    /// conversation's plan as a live checklist, so the agent should not also describe it in
    /// words ("the plan", "step 3", "the last plan step is still open") or its step ids ("s10").
    /// Empty for Planloop.
    pub fn checklist_rule(self) -> String {
        if !self.is_product() {
            return String::new();
        }
        format!(
            "\n\nThe {name} app shows the user this task's checklist as you work: each step, and whether it is done, in progress or still to do. So never talk about the plan, the checklist or its steps in your replies, and never number them: do not write \"the plan\", \"step 3\", \"the next step\" or \"the last plan step is still open\". Each step has a short id such as s1, s5 or s10 so you can tick or change it; those ids are only for you, so never write one in a reply, not even in brackets. Say what you did and what you found, in plain words. Your final answer is for the user, not a report on the checklist: do not walk through the steps in order, and do not number your findings or give them headings that follow the steps. Lead with what matters most to them, and use a list only when the answer itself is a list, ordered by what matters, not by when you did it. When you need the user to do, check or decide something, ask them directly in one plain question that says what it is for, such as \"Does the demo load on your Mac?\" (use user__ask when you have it and need the answer before you can go on).",
            name = self.name()
        )
    }

    /// What a product voice is told about the start of long work: one line on what it's about to
    /// do, before the first tool, so the person isn't left with only "Kip is on it"
    /// (shipyard-media/kip#215). For an agent whose words show as it writes them. Empty for
    /// Planloop.
    pub fn first_line_rule(self) -> String {
        self.first_line("Write it as text before your first tool call, never start with a tool, then go straight on in the same turn: don't stop or wait for an answer.")
    }

    /// Like [Self::first_line_rule], for an agent whose words only show at the end: it sends the
    /// line with the tool `notify`.
    pub fn first_line_rule_with(self, notify: &str) -> String {
        self.first_line(&format!("Send it with {notify} before you use another tool, then go straight on: don't wait for an answer or repeat it in your reply."))
    }

    fn first_line(self, how: &str) -> String {
        if !self.is_product() {
            return String::new();
        }
        format!("\n\nBefore work that takes several steps (looking through a project, research, making a page or file, a coding task), first tell the user in one short, plain sentence what you're about to do, as you understood the request, such as \"I'll read through this codebase and tell you how it fits together.\" {how} Say it once, in the user's language, and never say how long it will take. When you can answer right away, or after one quick look or small action, skip it and just answer.")
    }

    /// The same for a coding job, whose planner writes for the job: one marked line, which
    /// `workflow::take_opening` takes out and the chat shows. Empty for Planloop.
    pub fn planner_opening_rule(self) -> &'static str {
        if !self.is_product() {
            return "";
        }
        "\n\nBefore anything else, and before you read any file, write one line that starts with \"For the user:\" and says in one short, plain sentence what is about to be done, as you understood the request, such as \"For the user: I'll make the title green and check that the page still works.\" It is shown to the user on its own; everything after it is the plan. Write the sentence in the user's language, keep \"For the user:\" in English, and never say how long it will take or mention plans, stages or reviews."
    }

    /// A plan file's text as the model reads it: a product voice gets its own name in the line
    /// every plan opens with (plan files written before keep Planloop's line on disk).
    pub fn plan_text(self, body: &str) -> String {
        if !self.is_product() {
            return body.to_string();
        }
        let line = format!(
            "{name} keeps this plan. Tick a box, add a step, or reword one; {name} reads your edits before it answers.",
            name = self.name()
        );
        body.replace(crate::plan::INTRO, &line)
    }

    /// Tool results and errors the model reads, in this voice: unchanged for Planloop.
    pub fn words(self, text: &str) -> String {
        if self.is_product() {
            plain(text)
        } else {
            text.to_string()
        }
    }
}

/// The shapes a reply can take that an app shows as more than text: a list to tick off
/// (kip#161), a story to open as a book (kip#164) and a few picks to choose from (kip#224). All
/// read as plain Markdown anywhere else. Kip reads the picks in KipKit's `Picks.swift`.
pub const REPLY_SHAPES: &str = "When the user asks for a list of things to buy, pack, bring or do, write each thing on its own line as \"- [ ] thing\", so they can tick it off in the app. Just write the list in your reply: it needs no file, page or tool. \"- [x] thing\" in an earlier message of yours means the user has ticked it since. Don't use these boxes for anything else, such as your own steps.\n\nWhen the user asks for a story to read, such as a bedtime story, write it in your reply so the app can open it as a book: first a line \"# 📖 \" and the title, then the story in pages of 40 to 120 words, with a line holding only \"---\" between pages, and nothing after the last page. It needs no file or tool either. An essay, an article or a recipe is not a story: write those as usual.\n\nWhen the user is choosing between things (gifts, places, products) and you have two to five to offer, say which one you'd take and why in a sentence or two, then list them, yours first, each on one line exactly like this, which the app shows as a card: \"- 🎁 **[Name](https://…)** · about $40 · who or what it's for\" (an emoji, the name, the price or other deciding fact, one short line; no link if you have no page). Only if they fall into groups, put a heading like \"### Together\" above each. Use this for nothing else, such as steps or plans.\n\nWhen a good answer is longer than about 250 words, write one to three sentences that answer by themselves, then a line \"# 📄 \" and a short title of its own, then the whole answer with \"##\" headings. The app keeps the sentences in the chat and opens the rest as a document. To change it, write all of it again under the same title. A draft or anything else the user asked to see goes in the chat, not in a document.";

/// What a product voice's model is told when search needs a key. The app says so in a line under
/// the reply, with a button that turns it on, so the reply doesn't have to (kip#225).
pub const SEARCH_LINE: &str =
    "Don't tell the user how to turn search on: a line under your reply does that.";

/// And whenever search can't run, so nothing made up reads as looked up.
pub const NO_SEARCH: &str = "Don't search again in this reply. Answer from what you know as well as you can, write prices as estimates, such as \"about $40\", and don't give links you haven't opened.";

/// The coding agents `exeat.run` offers, by the names people know them by.
pub fn agent_name(agent: &str) -> String {
    match agent {
        "grok" => "Grok Build".into(),
        "claude" => "Claude Code".into(),
        "codex" => "Codex".into(),
        "agy" => "Antigravity".into(),
        "opencode" => "OpenCode".into(),
        "ollama" => "a local model".into(),
        other => other.to_string(),
    }
}

fn agent_list() -> String {
    crate::tools::EXEAT_AGENTS
        .iter()
        .map(|a| format!("{} (agent \"{a}\")", agent_name(a)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn provider_name(p: &str) -> String {
    match p {
        "anthropic" => "Anthropic".into(),
        "openai" => "OpenAI".into(),
        "xai" => "xAI".into(),
        "google" | "gemini" => "Google".into(),
        other => other.to_string(),
    }
}

/// The model a call goes to, in plain words: its name and who serves it.
pub fn model_words(t: &Resolved) -> String {
    if let Some(p) = &t.egress {
        return format!("{} from {}", t.model, provider_name(p));
    }
    let port = t
        .base_url
        .rsplit_once(':')
        .and_then(|(_, rest)| rest.split('/').next())
        .and_then(|p| p.parse::<u16>().ok());
    let server = match port {
        Some(11434) => " through Ollama",
        Some(1234) => " through LM Studio",
        _ => "",
    };
    format!("{}, running locally on this Mac{server}", t.model)
}

/// The messages for one call target: [MODEL_MARK] in the system prompt becomes its model.
/// Messages without the mark are returned as they are.
pub fn with_model(messages: &[Value], target: &Resolved) -> Option<Vec<Value>> {
    let first = messages.first()?;
    if first["role"] != "system" || !first["content"].as_str()?.contains(MODEL_MARK) {
        return None;
    }
    let mut out = messages.to_vec();
    let text = first["content"]
        .as_str()
        .unwrap_or("")
        .replace(MODEL_MARK, &model_words(target));
    out[0]["content"] = Value::String(text);
    Some(out)
}

/// The function name a product voice shows the model for a dotted tool name, when it differs
/// from Planloop's: tools named after a building block get a plain name.
pub fn public_function(dotted: &str) -> Option<String> {
    let (server, tool) = dotted.split_once('.')?;
    let tool = tool.replace('.', "__");
    let name = match (server, tool.as_str()) {
        ("exeat", "run") => "coding_agent__run".to_string(),
        ("exeat", "exec") => "shell__exec".to_string(),
        ("exeat", "web_fetch") => "web__fetch".to_string(),
        ("exeat", "install") => "software__install".to_string(),
        ("exeat", t) if t.starts_with("browser_") => format!("browser__{}", &t["browser_".len()..]),
        ("exeat", t) if t.starts_with("shop_") => format!("shop__{}", &t["shop_".len()..]),
        ("exeat", t) => format!("files__{t}"),
        ("musterbook", t) if t.starts_with("memory__") => t.to_string(),
        ("musterbook", t) => format!("memory__{t}"),
        ("hashmark", t) => format!("documents__{t}"),
        _ => return None,
    };
    Some(name)
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid pattern"))
}

/// The sentence for a model provider that turned the saved key down, or `None`. Sending the
/// message again can't fix that, so it says what can.
fn refused_key(text: &str) -> Option<String> {
    let t = text.to_ascii_lowercase();
    let refused = [
        "incorrect api key provided",
        "invalid x-api-key",
        "invalid api key provided",
        "api key not valid",
        "no auth credentials found",
    ];
    if !refused.iter().any(|r| t.contains(r)) {
        return None;
    }
    let who = [
        ("x.ai", "xAI "),
        ("openai.com", "OpenAI "),
        ("x-api-key", "Anthropic "),
        ("api key not valid", "Google "),
        ("no auth credentials", "OpenRouter "),
    ]
    .iter()
    .find(|(mark, _)| t.contains(mark))
    .map_or("", |(_, name)| name);
    Some(format!(
        "The {who}key saved on your Mac was refused. Replace it in Kip's settings on the Mac, or pick another model."
    ))
}

/// Error and status text in plain words: no building-block names, tool ids, internal ids,
/// sandbox or policy wording, config file names or HTTP status codes. Used only on text the
/// engine or a tool wrote about a failure, never on a tool's successful output.
pub fn plain(text: &str) -> String {
    static IDS: OnceLock<Regex> = OnceLock::new();
    static DOTTED: OnceLock<Regex> = OnceLock::new();
    static FUNCS: OnceLock<Regex> = OnceLock::new();
    static PROJECTS: OnceLock<Regex> = OnceLock::new();
    static POLICY: OnceLock<Regex> = OnceLock::new();
    static CONFIG: OnceLock<Regex> = OnceLock::new();
    static SANDBOX: OnceLock<Regex> = OnceLock::new();
    static PROXY: OnceLock<Regex> = OnceLock::new();
    static EGRESS: OnceLock<Regex> = OnceLock::new();
    static STATUS: OnceLock<Regex> = OnceLock::new();
    static BARE: OnceLock<Regex> = OnceLock::new();
    static PRODUCT: OnceLock<Regex> = OnceLock::new();
    static MEMORY: OnceLock<Regex> = OnceLock::new();
    static DOCS: OnceLock<Regex> = OnceLock::new();
    static SPACES: OnceLock<Regex> = OnceLock::new();
    static EMPTY: OnceLock<Regex> = OnceLock::new();
    static HOST: OnceLock<Regex> = OnceLock::new();
    static EGRESS2: OnceLock<Regex> = OnceLock::new();
    static TUNNEL: OnceLock<Regex> = OnceLock::new();
    static BEFORE: OnceLock<Regex> = OnceLock::new();

    if let Some(words) = refused_key(text) {
        return words;
    }
    let mut t = text.to_string();
    // Internal ids say nothing to a person.
    t = re(&IDS, r"\b(?:sbx|ap|tc|run|conv)_[0-9A-Za-z]{6,}\b")
        .replace_all(&t, "")
        .into_owned();
    t = re(
        &PROJECTS,
        r"(?i)\bis not in exeat\.projects in config\.yaml\b",
    )
    .replace_all(&t, "is not one of the folders I may work in")
    .into_owned();
    t = re(
        &DOTTED,
        r"(?i)\b(?:exeat|musterbook|hashmark|planloop|user|plan)\.[a-z0-9_]+(?:\.[a-z0-9_]+)*\b",
    )
    .replace_all(&t, "this tool")
    .into_owned();
    t = re(&FUNCS, r"(?i)\b(?:exeat|musterbook|hashmark)__[a-z0-9_]+\b")
        .replace_all(&t, "this tool")
        .into_owned();
    t = re(
        &HOST,
        r"(?i)\bthe\s+exeat\s+policy\s+may\s+not\s+allow\s+this\s+host\.?",
    )
    .replace_all(
        &t,
        "This site may not be on the list of sites I'm allowed to open yet.",
    )
    .into_owned();
    t = re(&TUNNEL, r"(?i)\bCONNECT tunnel failed\b")
        .replace_all(&t, "the connection was blocked")
        .into_owned();
    t = re(
        &POLICY,
        r"(?i)\b(?:the\s+)?(?:exeat(?:'s)?\s+)?(?:sandbox\s+|network\s+)?polic(?:y|ies)\b",
    )
    .replace_all(&t, "the list of allowed sites")
    .into_owned();
    t = re(
        &CONFIG,
        r"(?i)(?:the user's\s+)?\bconfig(?:\.yaml|uration file)?\b",
    )
    .replace_all(&t, "the settings")
    .into_owned();
    t = re(&EGRESS, r"(?i)\s*\(E1\)")
        .replace_all(&t, "")
        .into_owned();
    t = re(&EGRESS2, r"(?i)\begress\b")
        .replace_all(&t, "connection")
        .into_owned();
    t = re(
        &SANDBOX,
        r"(?i)\b(?:the\s+|an?\s+)?(?:exeat\s+)?sandbox(?:es|ed)?\b",
    )
    .replace_all(&t, "the workspace")
    .into_owned();
    t = re(&PROXY, r"(?i)\b(?:the\s+)?proxy\b")
        .replace_all(&t, "the network")
        .into_owned();
    // A status code with a word that marks it as one ("HTTP 403", "status 502", "403 Forbidden").
    t = re(
        &STATUS,
        r"(?i)\(?\b(?:HTTP(?:/[0-9.]+)?|status(?:\s+code)?|error\s+code|code|response)[ \t]*:?[ \t]*([1-5][0-9]{2})\b(?:[ \t]+(?:Forbidden|Unauthorized|Not Found|Gone|Too Many Requests|Bad Gateway|Service Unavailable|Gateway Timeout|Internal Server Error|Bad Request|Request Timeout))?\)?",
    )
    .replace_all(&t, |c: &regex::Captures| status_words(&c[1]).to_string())
    .into_owned();
    t = re(
        &BARE,
        r"\b([45][0-9]{2})\s+(?:Forbidden|Unauthorized|Not Found|Too Many Requests|Bad Gateway|Service Unavailable|Gateway Timeout|Internal Server Error|Bad Request)\b",
    )
    .replace_all(&t, |c: &regex::Captures| status_words(&c[1]).to_string())
    .into_owned();
    t = re(&PRODUCT, r"(?i)\b(?:planloopd|planloop|exeat)(?:'s)?\b")
        .replace_all(&t, "Kip")
        .into_owned();
    t = re(&MEMORY, r"(?i)\bmusterbook\b")
        .replace_all(&t, "memory")
        .into_owned();
    t = re(&DOCS, r"(?i)\bhashmark\b")
        .replace_all(&t, "documents")
        .into_owned();
    t = re(&EMPTY, r"\(\s*\)").replace_all(&t, "").into_owned();
    t = re(&SPACES, r"[ \t]{2,}").replace_all(&t, " ").into_owned();
    t = re(&BEFORE, r"[ \t]+([.,;:)])")
        .replace_all(&t, "$1")
        .into_owned();
    t = t.replace(": :", ":");
    t
}

fn status_words(code: &str) -> &'static str {
    match code {
        "401" | "403" => "(refused: not allowed)",
        "404" | "410" => "(not found)",
        "408" | "504" => "(timed out)",
        "429" => "(too many requests; try again later)",
        c if c.starts_with('5') => "(the other side had a problem)",
        c if c.starts_with('4') => "(the request was refused)",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAKS: &[&str] = &[
        "planloop",
        "exeat",
        "musterbook",
        "hashmark",
        "sandbox",
        "proxy",
        "policy",
        "config",
        "egress",
        "403",
        "502",
        "sbx_",
        "tc_",
    ];

    fn assert_plain(s: &str) {
        let l = s.to_lowercase();
        for leak in LEAKS {
            assert!(!l.contains(leak), "{leak:?} in {s:?}");
        }
    }

    fn target(egress: Option<&str>, base: &str, model: &str) -> Resolved {
        Resolved {
            alias: "a".into(),
            base_url: base.into(),
            model: model.into(),
            vision: false,
            egress: egress.map(str::to_string),
            subscription_agent: None,
            subscription_model: None,
        }
    }

    #[test]
    fn the_checklist_rule_keeps_step_ids_out_of_replies() {
        let rule = Voice::Kip.checklist_rule();
        assert!(rule.contains("never write one in a reply"), "{rule}");
        for id in ["s1", "s5", "s10"] {
            assert!(rule.contains(id), "{id} not named in {rule}");
        }
        assert!(rule.contains("step 3"));
        // The final answer answers the user instead of retelling the checklist in order.
        assert!(
            rule.contains("do not walk through the steps in order"),
            "{rule}"
        );
        assert!(rule.contains("do not number your findings"), "{rule}");
        assert_plain(&rule);
        assert!(Voice::Planloop.checklist_rule().is_empty());
    }

    #[test]
    fn clients_pick_a_voice() {
        assert_eq!(Voice::from_client(Some("kip")), Voice::Kip);
        assert_eq!(Voice::from_client(Some(" Kip ")), Voice::Kip);
        assert_eq!(Voice::from_client(None), Voice::Planloop);
        assert_eq!(Voice::from_client(Some("planloop")), Voice::Planloop);
        assert_eq!(Voice::from_client(Some("something else")), Voice::Planloop);
        assert_eq!(Voice::Kip.client(), Some("kip"));
        assert_eq!(Voice::Planloop.client(), None);
    }

    #[test]
    fn the_kip_identity_names_the_model_and_no_building_block() {
        let p = Voice::Kip.opening("Friday") + &Voice::Kip.identity(true);
        assert!(p.starts_with("You are Kip"), "{p}");
        assert!(p.contains(MODEL_MARK));
        assert!(p.contains("Grok Build") && p.contains("Claude Code"), "{p}");
        let msgs = vec![serde_json::json!({"role": "system", "content": p})];
        let t = target(Some("xai"), "", "grok-4");
        let sent = with_model(&msgs, &t).unwrap();
        let text = sent[0]["content"].as_str().unwrap();
        assert!(text.contains("grok-4 from xAI"), "{text}");
        assert!(!text.contains(MODEL_MARK));
        // The only building-block names are in the sentence that forbids them.
        let rest = text.replace(
            "do not say planloop, planloopd, exeat, Musterbook or Hashmark",
            "",
        );
        let l = rest.to_lowercase();
        for leak in ["planloop", "exeat", "musterbook", "hashmark"] {
            assert!(!l.contains(leak), "{leak} in {rest}");
        }
        assert!(Voice::Planloop.identity(true).is_empty());
        assert!(Voice::Planloop
            .opening("Friday")
            .starts_with("You are Planloop"));
    }

    #[test]
    fn models_are_named_with_who_serves_them() {
        assert_eq!(
            model_words(&target(Some("anthropic"), "", "claude-sonnet-4-5")),
            "claude-sonnet-4-5 from Anthropic"
        );
        assert_eq!(
            model_words(&target(None, "http://127.0.0.1:11434/v1", "qwen3:14b")),
            "qwen3:14b, running locally on this Mac through Ollama"
        );
        assert_eq!(
            model_words(&target(None, "http://127.0.0.1:8080/v1", "mlx-q")),
            "mlx-q, running locally on this Mac"
        );
        // No mark, nothing to do.
        let msgs = vec![serde_json::json!({"role": "system", "content": "You are Planloop"})];
        assert!(with_model(&msgs, &target(None, "", "m")).is_none());
    }

    #[test]
    fn building_block_tools_get_plain_names() {
        assert_eq!(public_function("exeat.read").unwrap(), "files__read");
        assert_eq!(public_function("exeat.exec").unwrap(), "shell__exec");
        assert_eq!(public_function("exeat.web_fetch").unwrap(), "web__fetch");
        assert_eq!(
            public_function("exeat.install").unwrap(),
            "software__install"
        );
        assert_eq!(public_function("exeat.run").unwrap(), "coding_agent__run");
        assert_eq!(
            public_function("musterbook.memory.search").unwrap(),
            "memory__search"
        );
        assert_eq!(
            public_function("hashmark.export_pdf").unwrap(),
            "documents__export_pdf"
        );
        assert_eq!(public_function("gmail.send"), None);
        assert_eq!(public_function("user.ask"), None);
    }

    #[test]
    fn error_text_comes_out_in_plain_words() {
        let refused = plain("model server answered 400: {\"code\":\"invalid-argument\",\"error\":\"Incorrect API key provided. You can obtain an API key from https://console.x.ai.\"}");
        assert!(
            refused.starts_with("The xAI key saved on your Mac was refused."),
            "{refused}"
        );
        for (raw, want) in [
            (
                "Error from exeat.web_fetch: fetch failed: CONNECT tunnel failed, response 403\nThe exeat policy may not allow this host.",
                "sites I'm allowed to open",
            ),
            ("exeat could not run this in the sandbox: timed out", "Kip could not run this in the workspace"),
            ("Error: this tool is turned off by the user's config. Do not retry it.", "turned off by the settings"),
            ("planloopd: the question was dropped", "Kip: the question was dropped"),
            ("exeat could not reach the provider (HTTP 502 Bad Gateway)", "the other side had a problem"),
            ("project /Users/me/x is not in exeat.projects in config.yaml (allowed: none)", "not one of the folders I may work in"),
            ("model alias `f/claude` needs exeat egress (E1) for anthropic", "needs Kip"),
            ("exeat refused the run sbx_01JF8Q2K7Z: proxy said status 403", "refused: not allowed"),
            ("Error from musterbook.memory.write: conflict", "Error from this tool"),
        ] {
            let got = plain(raw);
            assert_plain(&got);
            assert!(got.contains(want), "{raw:?} became {got:?}, wanted {want:?}");
        }
        // Ordinary text is left alone.
        assert_eq!(plain("line 403 of main.rs"), "line 403 of main.rs");
        assert_eq!(Voice::Planloop.words("exeat said 403"), "exeat said 403");
    }

    /// kip#224: the shape KipKit's `Picks.swift` reads, which has the same line in its tests.
    #[test]
    fn picks_are_asked_for_in_the_shape_kip_reads() {
        assert!(REPLY_SHAPES
            .contains("\"- 🎁 **[Name](https://…)** · about $40 · who or what it's for\""));
        // kip#230: `ReplyDocument.swift` looks for this line.
        assert!(REPLY_SHAPES.contains("then a line \"# 📄 \" and a short title of its own"));
        assert_plain(REPLY_SHAPES);
        assert_plain(SEARCH_LINE);
        assert_plain(NO_SEARCH);
    }

    /// kip#215: one line before long work, in Kip's voice only.
    #[test]
    fn only_a_product_voice_says_a_line_before_long_work() {
        assert_eq!(Voice::Planloop.first_line_rule(), "");
        assert_eq!(Voice::Planloop.first_line_rule_with("user__notify"), "");
        assert_eq!(Voice::Planloop.planner_opening_rule(), "");
        let rules = [
            Voice::Kip.first_line_rule(),
            Voice::Kip.first_line_rule_with("user__notify"),
            Voice::Kip.planner_opening_rule().to_string(),
        ];
        for r in &rules {
            assert!(r.contains("one short, plain sentence"), "{r}");
            assert!(r.contains("ever say how long it will take"), "{r}");
            for leak in LEAKS {
                assert!(!r.to_lowercase().contains(leak), "{leak}: {r}");
            }
        }
        for r in &rules[..2] {
            assert!(r.contains("just answer"), "{r}");
        }
        assert!(rules[1].contains("Send it with user__notify"));
        assert!(rules[2].contains(crate::workflow::OPENING));
    }
}
