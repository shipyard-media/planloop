//! What a conversation is about, in the person's own words, and whether a suggested name keeps
//! to them (planloop#176). A small model names a greeting after the example in its
//! instructions, and a question after something in the answer, so nothing it says is taken
//! without a look.

use serde_json::Value;

/// The part of a conversation that says what it's about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    /// What the person wrote.
    pub said: String,
    /// The answer to it, when the message alone doesn't say what it's about ("put a label under
    /// each of these"). Empty otherwise: an answer's form and asides only mislead.
    pub answer: String,
}

/// Words that hold a sentence together or only ask for something: they name no subject.
const PLAIN: &[&str] = &[
    "a",
    "about",
    "actually",
    "after",
    "again",
    "all",
    "also",
    "am",
    "an",
    "and",
    "any",
    "anything",
    "are",
    "as",
    "at",
    "be",
    "been",
    "before",
    "but",
    "by",
    "can",
    "can't",
    "could",
    "did",
    "do",
    "does",
    "doesn't",
    "doing",
    "don't",
    "each",
    "else",
    "every",
    "find",
    "for",
    "from",
    "get",
    "give",
    "go",
    "had",
    "has",
    "have",
    "he",
    "help",
    "her",
    "here",
    "him",
    "his",
    "how",
    "how's",
    "i",
    "i'd",
    "i'll",
    "i'm",
    "i've",
    "if",
    "in",
    "into",
    "is",
    "isn't",
    "it",
    "it's",
    "its",
    "just",
    "know",
    "let",
    "let's",
    "like",
    "look",
    "make",
    "many",
    "may",
    "me",
    "more",
    "most",
    "much",
    "my",
    "need",
    "no",
    "not",
    "now",
    "of",
    "ok",
    "okay",
    "on",
    "one",
    "ones",
    "or",
    "other",
    "our",
    "out",
    "please",
    "put",
    "really",
    "she",
    "should",
    "show",
    "so",
    "some",
    "something",
    "tell",
    "than",
    "thanks",
    "thank",
    "that",
    "that's",
    "the",
    "their",
    "them",
    "then",
    "there",
    "these",
    "they",
    "thing",
    "things",
    "think",
    "this",
    "those",
    "to",
    "too",
    "try",
    "u",
    "under",
    "up",
    "us",
    "use",
    "very",
    "want",
    "was",
    "we",
    "were",
    "what",
    "what's",
    "when",
    "where",
    "which",
    "while",
    "who",
    "who's",
    "why",
    "will",
    "with",
    "without",
    "would",
    "yes",
    "you",
    "you're",
    "your",
];

/// What people write to see whether anyone is there. With nothing else in it, a message is a
/// greeting or a test.
const HELLO: &[&str] = &[
    "afternoon",
    "alive",
    "anybody",
    "anyone",
    "awake",
    "bye",
    "check",
    "checking",
    "cool",
    "day",
    "evening",
    "everything",
    "fine",
    "going",
    "good",
    "great",
    "greetings",
    "hear",
    "hello",
    "hey",
    "hi",
    "hiya",
    "home",
    "howdy",
    "kip",
    "lol",
    "morning",
    "nice",
    "night",
    "online",
    "ping",
    "running",
    "sup",
    "test",
    "testing",
    "today",
    "well",
    "work",
    "working",
    "works",
    "yo",
];

/// Words that say what kind of thing a chat is. A name may add one to the person's own.
const KINDS: &[&str] = &[
    "advice",
    "answer",
    "chat",
    "check",
    "comparison",
    "draft",
    "edit",
    "example",
    "explained",
    "explanation",
    "facts",
    "fix",
    "greeting",
    "guide",
    "idea",
    "ideas",
    "info",
    "list",
    "message",
    "note",
    "notes",
    "options",
    "overview",
    "page",
    "photo",
    "picks",
    "plan",
    "planning",
    "plans",
    "poem",
    "question",
    "questions",
    "recipe",
    "reminder",
    "request",
    "review",
    "search",
    "status",
    "steps",
    "story",
    "summary",
    "test",
    "tips",
    "weather",
];

/// Words that point at something the message doesn't name.
const POINTING: &[&str] = &[
    "each", "it", "one", "ones", "that", "them", "these", "this", "those",
];

fn words(text: &str) -> Vec<String> {
    text.replace(['\u{2019}', '\u{2018}'], "'")
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .map(|w| w.trim_matches('\'').to_string())
        .filter(|w| !w.is_empty())
        .collect()
}

fn is_plain(word: &str) -> bool {
    PLAIN.contains(&word)
}

/// Whether a message is about anything: more than a greeting, a thank you or a test.
pub fn has_subject(message: &str) -> bool {
    words(message)
        .iter()
        .any(|w| !is_plain(w) && !HELLO.contains(&w.as_str()) && w.chars().any(char::is_alphabetic))
}

/// Whether what a message is about is only in the answer: it points at a photo or an earlier
/// thing, or says next to nothing.
fn points_elsewhere(message: &str) -> bool {
    let words = words(message);
    let own = words
        .iter()
        .filter(|w| !is_plain(w) && !HELLO.contains(&w.as_str()))
        .count();
    own < 2 || (own < 5 && words.iter().any(|w| POINTING.contains(&w.as_str())))
}

/// The first thing the person wrote that is about something, and its answer when that's needed.
/// None while they've only said hello. `again`: a first try didn't settle it, so the newest
/// thing they wrote counts too.
pub fn of(trace: &[Value], again: bool) -> Option<Subject> {
    let is =
        |e: &Value, role: &str| e["type"] == "message" && e["role"] == role && e["opening"] != true;
    let text = |e: &Value| e["content"].as_str().unwrap_or_default().trim().to_string();
    let sent_something = |e: &Value| e["attachments"].as_array().is_some_and(|a| !a.is_empty());
    let at = trace
        .iter()
        .position(|e| is(e, "user") && (sent_something(e) || has_subject(&text(e))))?;
    let mut said = text(&trace[at]);
    let answer = if sent_something(&trace[at]) || points_elsewhere(&said) {
        trace[at..]
            .iter()
            .filter(|e| is(e, "assistant"))
            .map(text)
            .find(|t| !t.is_empty())
            .unwrap_or_default()
    } else {
        String::new()
    };
    if again {
        let newest = trace[at + 1..]
            .iter()
            .rev()
            .filter(|e| is(e, "user"))
            .map(text)
            .find(|t| has_subject(t));
        if let Some(newest) = newest {
            said = format!("{}\n{newest}", cut(&said, 600));
        }
    }
    Some(Subject { said, answer })
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Whether `word` is one of `said`, give or take its ending: "labeled" is "label", "baking" is
/// "bake". A language written without spaces counts when two letters in a row are there.
fn is_said(word: &str, said: &[String]) -> bool {
    let letters: Vec<char> = word.chars().collect();
    if letters.iter().any(|c| *c as u32 >= 0x2E80) {
        return letters.windows(letters.len().min(2)).any(|pair| {
            said.iter()
                .any(|w| w.contains(&pair.iter().collect::<String>()))
        });
    }
    said.iter().any(|w| {
        let same = w
            .chars()
            .zip(word.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let shorter = w.chars().count().min(letters.len());
        w == word || (shorter >= 3 && same >= 3 && same + 2 > shorter)
    })
}

/// The words of a name that say something, without the kind of thing it is.
fn telling(name: &str) -> Vec<String> {
    let mut out = words(name);
    out.retain(|w| !is_plain(w) && !KINDS.contains(&w.as_str()));
    out
}

/// Whether a name keeps to the subject: at least one word in it is the person's, and so is every
/// other, but for the kind of thing it is.
pub fn fits(name: &str, subject: &Subject) -> bool {
    let mut said = words(&subject.said);
    said.extend(words(&subject.answer));
    let telling = telling(name);
    if telling.is_empty() {
        // "Weather question", to a question about the weather.
        return words(name)
            .iter()
            .any(|w| !is_plain(w) && is_said(w, &said));
    }
    telling.iter().all(|w| is_said(w, &said))
}

/// Whether a name has nothing to do with what was said, as the first version could give one
/// (planloop#176). One that only puts things differently is left alone.
pub fn is_made_up(name: &str, said: &str, subject: Option<&Subject>) -> bool {
    let mut heard = words(said);
    if let Some(s) = subject {
        heard.extend(words(&s.said));
        heard.extend(words(&s.answer));
    }
    let telling = telling(name);
    !telling.is_empty() && !telling.iter().any(|w| is_said(w, &heard))
}

/// What a model is told when it names a conversation. No example names: a small model hands
/// them back.
pub const NAMING: &str = "You name chat conversations for a list, like a note's title. Reply with a title of 2 to 4 words for the conversation below, in the language it is written in. Use the person's own words and add nothing they didn't say. Name the thing it is about, not the request, and never answer it. When the message only points at something (\"this\", \"each of these\"), the reply says what it is. No quotes, no ending punctuation, no emoji, nothing else.";

/// The conversation as the model that names it reads it.
pub fn naming_question(subject: &Subject) -> String {
    let mut out = format!("The person wrote:\n{}", cut(&subject.said, 1200));
    if !subject.answer.is_empty() {
        out.push_str(&format!(
            "\n\nThe reply began:\n{}",
            cut(&subject.answer, 800)
        ));
    }
    out
}

/// The same question after a name was refused.
fn naming_again(subject: &Subject, refused: &str) -> String {
    format!(
        "{}\n\nNot \"{refused}\": the person didn't say that. Use only words from the text above.",
        naming_question(subject)
    )
}

/// A name for the subject from Apple's on-device model, asked once more when the first one says
/// something the person didn't. The first value is whether it answered at all.
pub async fn apple_name(helper: &std::path::Path, subject: &Subject) -> (bool, Option<String>) {
    let mut question = naming_question(subject);
    for _ in 0..2 {
        let Some(said) = crate::routes::apple_title(helper, NAMING, &question).await else {
            return (false, None);
        };
        let name = crate::conversations::clean_auto_title(&said);
        if let Some(name) = name.as_ref().filter(|n| fits(n, subject)) {
            return (true, Some(name.clone()));
        }
        question = naming_again(subject, name.as_deref().unwrap_or(&cut(&said, 60)));
    }
    (true, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn about(said: &str, answer: &str) -> Subject {
        Subject {
            said: said.into(),
            answer: answer.into(),
        }
    }

    fn user(text: &str) -> Value {
        json!({"type": "message", "role": "user", "content": text})
    }

    fn kip(text: &str) -> Value {
        json!({"type": "message", "role": "assistant", "content": text})
    }

    #[test]
    fn a_greeting_or_a_test_has_no_subject() {
        for m in [
            "hi",
            "Hello!",
            "are you there?",
            "Hey Kip, does this work?",
            "testing 1 2 3",
            "ping",
            "Good morning, how are you?",
            "Is anybody home?",
            "what can you do",
            "Thanks!",
            "",
            "👋",
        ] {
            assert!(!has_subject(m), "{m}");
        }
        for m in [
            "Hi, when do tulips bloom?",
            "why do cats purr",
            "Fix my resume",
            "Test the login page",
            "Is the bakery open today?",
            "東京の天気は?",
            "¿Dónde está la biblioteca?",
        ] {
            assert!(has_subject(m), "{m}");
        }
    }

    #[test]
    fn the_subject_is_the_first_message_about_something() {
        let hello = [user("Hey, are you there?"), kip("Yes! What's up?")];
        assert_eq!(of(&hello, false), None);
        let mut later = hello.to_vec();
        later.extend([user("When do tulips bloom in Oslo?"), kip("In May.")]);
        let s = of(&later, false).unwrap();
        assert_eq!(
            s,
            about("When do tulips bloom in Oslo?", ""),
            "no answer: it's all said"
        );
        // Pointing at something: the answer to that message says what it is.
        let mut line = kip("I'll look at the photo.");
        line["opening"] = json!(true);
        let trace = [
            user("hi"),
            kip("Hello."),
            user("Put a label under each of these"),
            line,
            kip("Six muffins, labeled."),
        ];
        assert_eq!(of(&trace, false).unwrap().answer, "Six muffins, labeled.");
        // A photo with no words is about something too.
        let photo = json!({"type": "message", "role": "user", "content": "", "attachments": [{"id": "att_1"}]});
        assert_eq!(
            of(&[photo, kip("A red barn.")], false),
            Some(about("", "A red barn."))
        );
        // A second try hears the newest message too.
        later.extend([user("And crocuses?"), kip("March.")]);
        assert_eq!(
            of(&later, true).unwrap().said,
            "When do tulips bloom in Oslo?\nAnd crocuses?"
        );
    }

    #[test]
    fn a_name_keeps_to_what_was_said() {
        let tulips = about("When do tulips bloom in Oslo?", "");
        for ok in [
            "Tulips in Oslo",
            "Oslo tulip bloom",
            "Blooming tulips",
            "Tulip question",
        ] {
            assert!(fits(ok, &tulips), "{ok}");
        }
        for no in [
            "Three.js demo",
            "Norwegian flower season",
            "Tulip bulb planting",
            "Question",
        ] {
            assert!(!fits(no, &tulips), "{no}");
        }
        let photo = about("Put a label under each of these", "Six muffins, labeled.");
        assert!(fits("Labeled muffins", &photo));
        assert!(!fits("Bakery inventory", &photo));
        assert!(fits(
            "Weather question",
            &about("What's the weather in Oslo?", "")
        ));
        assert!(fits("東京の天気", &about("東京の天気は?", "")));
        assert!(!fits("大阪旅行", &about("東京の天気は?", "")));
    }

    #[test]
    fn only_a_name_with_nothing_of_the_chat_is_made_up() {
        assert!(is_made_up("Three.js demo", "are you there?", None));
        assert!(!is_made_up("Friendly greeting", "Friendly hello", None));
        assert!(!is_made_up("Greeting", "hi", None), "it works");
        let s = about("why do cats purr", "");
        assert!(is_made_up("Diesel engines", &s.said, Some(&s)));
        // Said differently, but it works.
        assert!(!is_made_up("Feline purring science", &s.said, Some(&s)));
    }

    #[test]
    fn the_instructions_hold_no_name_to_hand_back() {
        assert!(!NAMING.contains("demo") && !NAMING.to_lowercase().contains("three.js"));
        assert!(!naming_question(&about("Tulips", "")).contains("reply began"));
    }
}
