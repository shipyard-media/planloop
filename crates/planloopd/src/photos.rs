//! How long a photo stays in what the model is sent, and what stands in for it afterwards
//! (planloop#180). For models behind a key and on this Mac: a coding agent on a plan gets files.
//!
//! A model remembers nothing between calls, so a photo it should see has to go with every call.
//! One at 2048 pixels is about 4,000 tokens, so:
//!
//! - **It leaves after a few messages.** A photo goes with the message that brought it and at
//!   least the next [`STAYS`]. After that it leaves at the next multiple of [`TOGETHER`]
//!   messages, along with any others that are due: each change to an old message throws away what
//!   the provider has stored of the conversation (`prompt_cache`), so one change does for several.
//! - **A note stays.** While a photo is new, the model is asked to end its answer with a line on
//!   what it shows, in a tag the person never sees. That is kept with the photo and stands in
//!   for it later. It takes no call of its own. A model that leaves it out is asked again with the
//!   next message while the photo is still there; without one, its own answer has to do.
//! - **The model can open it again** with `photos.open`, whatever its age. The photo comes after
//!   the tool's result, for the rest of that run.
//!
//! Each photo has a short code (the end of its id), since phones call most of them `Photo.jpg`.

use planloop_contract::redact_secrets;
use serde_json::{json, Value};

use crate::attachments::{self, Meta};
use crate::paths::Paths;
use crate::transcript::truncate_chars;
use crate::util::squash;

/// The tool that opens an earlier photo again.
pub const OPEN: &str = "photos.open";
/// Its function name.
pub const OPEN_FN: &str = "photos__open";
/// The person's messages after its own that a photo always stays for.
const STAYS: usize = 2;
/// Photos leave at every so many messages of the person's.
const TOGETHER: usize = 4;
/// The most photos opened again that go in one request: the newest ones.
const MAX_OPENED: usize = 4;
/// The most a note on a photo may hold.
const NOTE_CHARS: usize = 800;

/// On the newest message of a run: the codes of the photos to ask a note on. Never sent.
const REQUEST_KEY: &str = "planloop_request";
/// On the result of `photos.open`: the photo. Never sent.
const OPENED_KEY: &str = "planloop_opened";

const TAG: &str = "<photo_note";
const TAG_END: &str = "</photo_note>";

/// What the model calls a photo: the end of its id.
pub fn code(id: &str) -> String {
    let n = id.len().saturating_sub(6);
    id.get(n..).unwrap_or(id).to_ascii_lowercase()
}

fn is_user(m: &Value) -> bool {
    m["role"] == "user"
}

/// Where this run's own work starts: at its newest message.
fn request_at(messages: &[Value]) -> Option<usize> {
    if let Some(i) = messages.iter().rposition(|m| m.get(REQUEST_KEY).is_some()) {
        return Some(i);
    }
    let work = |m: &Value| m["role"] == "tool" || m["tool_calls"].is_array();
    let end = messages.iter().position(work).unwrap_or(messages.len());
    messages[..end].iter().rposition(is_user)
}

/// The messages whose photos are due to leave: those before the returned index.
fn left_before(messages: &[Value]) -> usize {
    let Some(request) = request_at(messages) else {
        return 0;
    };
    let users: Vec<usize> = (0..=request).filter(|&i| is_user(&messages[i])).collect();
    let gone = (users.len().saturating_sub(1) / TOGETHER * TOGETHER).saturating_sub(STAYS);
    users.get(gone).copied().unwrap_or(0)
}

/// For each message, which of its photos go in: the newest few that aren't due to leave.
pub(crate) fn in_view(messages: &[Value]) -> Vec<Vec<bool>> {
    let first = left_before(messages);
    let mut room = attachments::MAX_MODEL_IMAGES;
    let mut out: Vec<Vec<bool>> = vec![Vec::new(); messages.len()];
    for (i, m) in messages.iter().enumerate().rev() {
        for img in attachments::images_of(m).iter().rev() {
            let ok = i >= first && room > 0 && attachments::model_takes(img);
            room -= usize::from(ok);
            out[i].push(ok);
        }
        out[i].reverse();
    }
    out
}

/// `history` with its newest message marked as the run's request, and with the codes of the
/// photos in view that have no note yet. `None` when there are no photos at all.
pub fn with_request(paths: &Paths, history: &[Value], ask: bool) -> Option<Vec<Value>> {
    if !history
        .iter()
        .any(|m| !attachments::images_of(m).is_empty())
    {
        return None;
    }
    let last = history.iter().rposition(is_user)?;
    let mut out = history.to_vec();
    out[last][REQUEST_KEY] = json!([]);
    if ask {
        let view = in_view(&out);
        let mut codes: Vec<String> = Vec::new();
        for (m, shown) in out.iter().zip(&view) {
            let conv = attachments::conv_of(m);
            for (img, _) in attachments::images_of(m).iter().zip(shown).filter(|x| *x.1) {
                let id = img["id"].as_str().unwrap_or("");
                if attachments::load(paths, conv, id).is_some_and(|m| m.note.is_none()) {
                    codes.push(code(id));
                }
            }
        }
        out[last][REQUEST_KEY] = json!(codes);
    }
    Some(out)
}

/// The words that ask for notes, from a message's request mark. `None`: nothing to ask.
fn ask_words(m: &Value) -> Option<String> {
    let codes: Vec<&str> = m[REQUEST_KEY]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let first = *codes.first()?;
    let which = if codes.len() == 1 {
        format!("photo {first}")
    } else {
        format!("each of the photos {}", codes.join(", "))
    };
    Some(format!(
        "\n\n[For you alone: you won't have {which} in view for long. After your final answer, on a line of its own at the very end, leave yourself a note on it, exactly like this: {TAG} id=\"{first}\">what it shows in one to three sentences, with the names, numbers, dates and totals someone may ask about later{TAG_END} The user never sees this note or a photo's code, so don't mention either.]"
    ))
}

/// What a request looks like once its photos are in place.
pub struct Sent {
    pub messages: Vec<Value>,
    /// A picture went in.
    pub images: bool,
    /// The model was asked for a note (`NoteSplit`).
    pub asked: bool,
}

/// The label in front of a photo. The same in every request, so what comes before the message's
/// own words can be found again.
fn label(id: &str, name: &str) -> Value {
    json!({"type": "text", "text": format!("[Photo {}, a code only for you: {name}]", code(id))})
}

fn picture(paths: &Paths, conv: &str, img: &Value) -> Option<Value> {
    let (meta, bytes) = attachments::data(paths, conv, img["id"].as_str().unwrap_or(""))?;
    Some(json!({
        "type": "image_url",
        "image_url": {"url": format!("data:{};base64,{}", meta.mime, attachments::base64(&bytes))},
    }))
}

/// What the model is sent: `messages` with the photos in view as image input, a note in place of
/// each other one, and photos opened again after the call that opened them. A model that takes no
/// pictures (`vision`) gets words instead. `can_open`: it has `photos.open` in this request.
pub fn for_model(paths: &Paths, messages: &[Value], vision: bool, can_open: bool) -> Sent {
    let view = in_view(messages);
    let opened: Vec<usize> = (0..messages.len())
        .filter(|&i| messages[i].get(OPENED_KEY).is_some())
        .collect();
    let opened = &opened[opened.len().saturating_sub(MAX_OPENED)..];
    let mut sent = Sent {
        messages: Vec::with_capacity(messages.len()),
        images: false,
        asked: false,
    };
    // Photos opened again wait here until every result of the same round is in.
    let mut waiting: Vec<Value> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        let is_result = m["role"] == "tool";
        if !is_result && !waiting.is_empty() && !is_user(m) {
            let parts = std::mem::take(&mut waiting);
            sent.messages
                .push(json!({"role": "user", "content": parts}));
        }
        let mut m = m.clone();
        let ask = ask_words(&m);
        if let Some(o) = m.as_object_mut() {
            o.remove(REQUEST_KEY);
            if let Some(img) = o.remove(OPENED_KEY) {
                let id = img["id"].as_str().unwrap_or("");
                let conv = img["conv"].as_str().unwrap_or("");
                if let Some(p) = (vision && opened.contains(&i))
                    .then(|| picture(paths, conv, &img))
                    .flatten()
                {
                    waiting.push(label(id, img["name"].as_str().unwrap_or("photo")));
                    waiting.push(p);
                    sent.images = true;
                }
            }
        }
        let images = attachments::images_of(&m).to_vec();
        let conv = attachments::conv_of(&m).to_string();
        attachments::drop_images(&mut m);
        let mut parts: Vec<Value> = Vec::new();
        let mut text = m["content"].as_str().unwrap_or("").to_string();
        let words = text.len();
        let mut unseen: Vec<&str> = Vec::new();
        for (img, ok) in images.iter().zip(&view[i]) {
            let name = img["name"].as_str().unwrap_or("picture");
            let id = img["id"].as_str().unwrap_or("");
            match (*ok && vision)
                .then(|| picture(paths, &conv, img))
                .flatten()
            {
                Some(p) => {
                    parts.push(label(id, name));
                    parts.push(p);
                }
                None if vision && !*ok && attachments::model_takes(img) => {
                    text.push_str(&left_words(paths, &conv, id, name, can_open));
                }
                None => unseen.push(name),
            }
        }
        if !unseen.is_empty() {
            let names = unseen.join(", ");
            text.push_str(&if vision {
                format!("\n\n[Not shown to you here: {names}. It is too big or in a format you can't take.]")
            } else {
                format!("\n\n[You can't see pictures with the model in use, so {names} wasn't shown to you. If the person asks about it, say plainly that you can't see pictures right now. You can still work with the file itself.]")
            });
        }
        sent.images |= !parts.is_empty();
        if let Some(ask) = ask.filter(|_| vision) {
            text.push_str(&ask);
            sent.asked = true;
        }
        if is_user(&m) && !waiting.is_empty() {
            waiting.append(&mut parts);
            parts = std::mem::take(&mut waiting);
        }
        if !parts.is_empty() {
            parts.push(json!({"type": "text", "text": text}));
            m["content"] = json!(parts);
        } else if text.len() != words {
            m["content"] = json!(text);
        }
        sent.messages.push(m);
    }
    if !waiting.is_empty() {
        sent.messages
            .push(json!({"role": "user", "content": waiting}));
    }
    sent.asked &= sent.images;
    sent
}

/// What stands in for a photo that has left.
fn left_words(paths: &Paths, conv: &str, id: &str, name: &str, can_open: bool) -> String {
    let note = attachments::load(paths, conv, id).and_then(|m| m.note);
    let code = code(id);
    let mut s = format!("\n\n[Photo {code} ({name}) isn't in view here.");
    if let Some(n) = note {
        s.push_str(&format!(" Your own note on it: {n}"));
    }
    if can_open {
        s.push_str(&format!(
            " When a question needs more than you have here, look at it again with {OPEN_FN} before you answer, and never guess what it shows."
        ));
    }
    s.push(']');
    s
}

/// Takes notes on photos out of an answer, however the stream cuts it.
#[derive(Default)]
pub struct NoteSplit {
    on: bool,
    held: String,
    inside: bool,
}

impl NoteSplit {
    /// `on`: the model was asked for notes. Without it every piece passes as it came.
    pub fn new(on: bool) -> Self {
        Self {
            on,
            ..Self::default()
        }
    }

    /// The part of the answer so far that can be shown.
    pub fn push(&mut self, piece: &str) -> String {
        if !self.on {
            return piece.to_string();
        }
        self.held.push_str(piece);
        let mut shown = String::new();
        loop {
            if self.inside {
                let Some(at) = self.held.find(TAG_END) else {
                    return shown;
                };
                self.held.drain(..at + TAG_END.len());
                self.inside = false;
            } else if let Some(at) = self.held.find(TAG) {
                shown.push_str(&self.held[..at]);
                self.held.drain(..at);
                self.inside = true;
            } else {
                // Keep back only what could be the start of the tag.
                let keep = (1..TAG.len())
                    .rev()
                    .find(|n| self.held.ends_with(&TAG[..*n]))
                    .unwrap_or(0);
                shown.push_str(&self.held[..self.held.len() - keep]);
                self.held.drain(..self.held.len() - keep);
                return shown;
            }
        }
    }

    /// The answer is complete: what was held back and wasn't a note.
    pub fn finish(&mut self) -> String {
        let held = std::mem::take(&mut self.held);
        if self.inside {
            String::new()
        } else {
            held
        }
    }
}

/// An answer without its notes, and the notes with the codes they name.
pub fn take_notes(content: &str) -> (String, Vec<(String, String)>) {
    let mut answer = String::new();
    let mut notes = Vec::new();
    let mut rest = content;
    while let Some(at) = rest.find(TAG) {
        answer.push_str(&rest[..at]);
        let tag = &rest[at + TAG.len()..];
        // One that never ends was cut off: what's there still counts.
        let (body, after) = tag.split_once(TAG_END).unwrap_or((tag, ""));
        if let Some((head, note)) = body.split_once('>') {
            let id = head
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '=')
                .collect::<String>();
            let id = id.strip_prefix("id=").unwrap_or(&id).to_ascii_lowercase();
            notes.push((id, note.to_string()));
        }
        rest = after;
    }
    if notes.is_empty() && answer.is_empty() {
        return (content.to_string(), notes);
    }
    answer.push_str(rest);
    (answer.trim_end().to_string(), notes)
}

/// Keeps the notes with their photos. The first one on a photo stays, so what stands in for it
/// never changes. A note that names no photo goes to the only one asked about.
pub fn keep_notes(paths: &Paths, conv: &str, messages: &[Value], notes: &[(String, String)]) {
    let asked: Vec<&str> = request_at(messages)
        .and_then(|i| messages[i][REQUEST_KEY].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for (id, note) in notes {
        let code = match asked.as_slice() {
            [one] => one,
            many => match many.iter().find(|c| *c == id) {
                Some(c) => c,
                None => continue,
            },
        };
        let note = squash(redact_secrets(note).trim(), NOTE_CHARS);
        if note.is_empty() {
            continue;
        }
        if let Some(m) = sent_photos(paths, conv)
            .into_iter()
            .find(|m| self::code(&m.id) == *code)
        {
            if m.note.is_none() {
                attachments::set_note(paths, conv, &m.id, &note);
            }
        }
    }
}

/// The photos of a conversation that a model could take, oldest first.
pub fn sent_photos(paths: &Paths, conv: &str) -> Vec<Meta> {
    let mut out: Vec<Meta> = attachments::sent(paths, conv)
        .into_iter()
        .filter(|m| m.is_image() && attachments::model_takes(&m.public()))
        .collect();
    out.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    out
}

/// `photos.open`'s description for the model.
pub fn spec() -> Value {
    json!({"type": "function", "function": {
        "name": OPEN_FN,
        "description": "Look again at a photo from earlier in this conversation that isn't in view any more. Use it whenever a question needs a detail you don't have, such as a line, a price or a total on a receipt. The photo comes with the result. Without a photo named, it lists the conversation's photos.",
        "parameters": {
            "type": "object",
            "properties": {
                "photo": {"type": "string", "description": "The photo's code, such as k3f9q2, or its file name."}
            },
            "additionalProperties": false
        }
    }})
}

/// Runs `photos.open`: whether it worked, a line for the trace, the words for the model, and the
/// photo to show it.
pub fn open(paths: &Paths, conv: &str, args: &Value) -> (bool, String, String, Option<Meta>) {
    let photos = sent_photos(paths, conv);
    let asked = args["photo"].as_str().unwrap_or("").trim();
    let want = asked.to_ascii_lowercase();
    let found = photos
        .iter()
        .find(|m| code(&m.id) == want || m.id.to_ascii_lowercase() == want)
        .or_else(|| {
            photos
                .iter()
                .rev()
                .find(|m| m.name.to_ascii_lowercase() == want)
        });
    if let Some(m) = found {
        let text = format!("Photo {} ({}) follows.", code(&m.id), m.name);
        return (true, format!("looked at {}", m.name), text, Some(m.clone()));
    }
    let list: Vec<String> = photos
        .iter()
        .rev()
        .take(30)
        .map(|m| match &m.note {
            Some(n) => format!("- {} ({}): {}", code(&m.id), m.name, truncate_chars(n, 200)),
            None => format!("- {} ({})", code(&m.id), m.name),
        })
        .collect();
    let list = if list.is_empty() {
        "This conversation has no photos.".to_string()
    } else {
        format!(
            "This conversation's photos, newest first:\n{}",
            list.join("\n")
        )
    };
    if want.is_empty() {
        (true, "listed the photos".into(), list, None)
    } else {
        (
            false,
            "no such photo".into(),
            format!("There is no photo {asked}. {list}"),
            None,
        )
    }
}

/// The result of `photos.open` as a message, with the photo it opened.
pub fn show(result: &mut Value, conv: &str, m: &Meta) {
    result[OPENED_KEY] = json!({"conv": conv, "id": m.id, "name": m.name});
}

#[cfg(test)]
mod tests {
    use super::*;

    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F', 0];
    const CONV: &str = "conv_01TESTTESTTESTTEST";

    fn paths() -> (tempfile::TempDir, Paths) {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::under(d.path());
        std::fs::create_dir_all(paths.conv_dir(CONV)).unwrap();
        (d, paths)
    }

    fn with_photos(paths: &Paths, n: usize) -> (Value, Vec<String>) {
        let ids: Vec<String> = (0..n)
            .map(|_| {
                attachments::store(paths, CONV, "Photo.jpg", None, JPEG)
                    .unwrap()
                    .id
            })
            .collect();
        let metas = attachments::take(paths, CONV, &ids).unwrap();
        let atts: Vec<Value> = attachments::send(paths, CONV, metas, None)
            .iter()
            .map(Meta::public)
            .collect();
        let m = attachments::model_message(paths, CONV, "look", &atts);
        (m, ids.iter().map(|i| code(i)).collect())
    }

    fn turn(history: &mut Vec<Value>, text: &str) {
        history.push(json!({"role": "assistant", "content": "ok"}));
        history.push(json!({"role": "user", "content": text}));
    }

    fn pictures(messages: &[Value]) -> usize {
        json!(messages).to_string().matches("data:image/").count()
    }

    #[test]
    fn photos_leave_together_after_a_few_messages() {
        let (_d, paths) = paths();
        let mut history = vec![with_photos(&paths, 4).0];
        let mut counts = Vec::new();
        for n in 0..11 {
            if n > 0 {
                turn(&mut history, "and?");
            }
            counts.push(pictures(&for_model(&paths, &history, true, true).messages));
        }
        assert_eq!(counts, [4, 4, 4, 4, 0, 0, 0, 0, 0, 0, 0]);
        // One sent later stays for its own next few, wherever the others are.
        let mut history = vec![json!({"role": "user", "content": "hi"})];
        turn(&mut history, "2");
        history.push(json!({"role": "assistant", "content": "ok"}));
        history.push(with_photos(&paths, 1).0);
        let mut counts = Vec::new();
        for _ in 0..7 {
            counts.push(pictures(&for_model(&paths, &history, true, true).messages));
            turn(&mut history, "and?");
        }
        assert_eq!(counts, [1, 1, 1, 1, 1, 1, 0]);
    }

    #[test]
    fn a_run_keeps_what_it_started_with() {
        let (_d, paths) = paths();
        let mut history = vec![with_photos(&paths, 1).0];
        for _ in 0..3 {
            turn(&mut history, "and?");
        }
        let mut run = with_request(&paths, &history, false).unwrap();
        let before = for_model(&paths, &run, true, true).messages;
        // Notes to the model along the way aren't the person's messages.
        for _ in 0..4 {
            turn(&mut run, "[Kip] go on");
        }
        let after = for_model(&paths, &run, true, true).messages;
        assert_eq!(pictures(&after), 1);
        assert_eq!(after[..before.len()], before[..]);
        assert!(with_request(&paths, &history[1..], true).is_none());
    }

    #[test]
    fn notes_are_asked_for_once_and_kept_with_their_photo() {
        let (_d, paths) = paths();
        let (m, codes) = with_photos(&paths, 2);
        let history = vec![m];
        let run = with_request(&paths, &history, true).unwrap();
        let sent = for_model(&paths, &run, true, true);
        assert!(sent.asked);
        let text = sent.messages[0].to_string();
        assert!(codes.iter().all(|c| text.contains(c)));
        let answer = format!(
            "Two bills.\n\n<photo_note id=\"{}\">Bill one,\n $4</photo_note>\n<photo_note id='{}'>Bill two",
            codes[0], codes[1]
        );
        let (shown, notes) = take_notes(&answer);
        assert_eq!(shown, "Two bills.");
        keep_notes(&paths, CONV, &run, &notes);
        keep_notes(&paths, CONV, &run, &[(codes[0].clone(), "other".into())]);
        let kept: Vec<_> = sent_photos(&paths, CONV)
            .into_iter()
            .map(|m| m.note)
            .collect();
        assert!(kept.contains(&Some("Bill one, $4".into())), "{kept:?}");
        assert!(kept.contains(&Some("Bill two".into())), "{kept:?}");
        let run = with_request(&paths, &history, true).unwrap();
        assert!(!for_model(&paths, &run, true, true).asked);
        // Never to a model that can't see.
        assert!(!for_model(&paths, &run, false, true).asked);
        // One photo: whatever the note calls it.
        let (m, _) = with_photos(&paths, 1);
        let run = with_request(&paths, &[m], true).unwrap();
        keep_notes(&paths, CONV, &run, &[("photo".into(), "A cat".into())]);
        assert!(sent_photos(&paths, CONV)
            .iter()
            .any(|m| m.note.as_deref() == Some("A cat")));
    }

    #[test]
    fn the_note_never_streams_and_the_rest_always_does() {
        let run = |on: bool, pieces: &[&str]| {
            let mut s = NoteSplit::new(on);
            let mut out: String = pieces.iter().map(|p| s.push(p)).collect();
            out.push_str(&s.finish());
            out
        };
        let whole = "Hi <b>there</b> <photo_note id=\"a\">x > y</photo_note> bye <phot";
        for n in 1..whole.len() {
            let pieces: Vec<String> = whole
                .chars()
                .collect::<Vec<_>>()
                .chunks(n)
                .map(|c| c.iter().collect())
                .collect();
            let pieces: Vec<&str> = pieces.iter().map(String::as_str).collect();
            assert_eq!(run(true, &pieces), "Hi <b>there</b>  bye <phot", "{n}");
        }
        assert_eq!(run(false, &[whole]), whole);
        assert_eq!(run(true, &["A <photo_note id=\"a\">cut off"]), "A ");
        assert_eq!(take_notes("Plain\n"), ("Plain\n".into(), vec![]));
        assert_eq!(take_notes("<photo_note>x</photo_note>").0, "");
    }

    #[test]
    fn an_old_photo_opens_by_code_or_name_and_follows_the_results() {
        let (_d, paths) = paths();
        assert!(open(&paths, CONV, &json!({})).2.contains("no photos"));
        let (_, codes) = with_photos(&paths, 1);
        let (ok, _, text, m) = open(&paths, CONV, &json!({"photo": codes[0].to_uppercase()}));
        assert!(ok && text.contains(&codes[0]));
        let m = m.unwrap();
        assert!(open(&paths, CONV, &json!({"photo": "photo.JPG"}))
            .3
            .is_some());
        let (ok, _, text, none) = open(&paths, CONV, &json!({"photo": "zzz"}));
        assert!(!ok && none.is_none() && text.contains(&codes[0]), "{text}");

        let result = |id: &str| json!({"role": "tool", "tool_call_id": id, "content": "r"});
        let mut opened = result("a");
        show(&mut opened, CONV, &m);
        let call =
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "a"}, {"id": "b"}]});
        let mut run = vec![
            json!({"role": "user", "content": "how much?"}),
            call.clone(),
            opened,
            result("b"),
        ];
        let roles = |run: &[Value]| {
            let sent = for_model(&paths, run, true, true);
            assert_eq!(pictures(&sent.messages), 1);
            let roles = sent
                .messages
                .iter()
                .map(|m| m["role"].as_str().unwrap().to_string());
            roles.collect::<Vec<_>>().join(" ")
        };
        assert_eq!(roles(&run), "user assistant tool tool user");
        run.push(call);
        assert_eq!(roles(&run), "user assistant tool tool user assistant");
        // What the person adds then goes in the same message as the photo.
        run[4] = json!({"role": "user", "content": "the second one"});
        assert_eq!(roles(&run), "user assistant tool tool user");
        assert_eq!(pictures(&for_model(&paths, &run, false, true).messages), 0);
    }
}
