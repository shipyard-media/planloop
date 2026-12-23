//! The small picture a plain conversation gets in the list: one of [`SYMBOLS`], picked once,
//! right after the conversation is named, by the same deciders as its starting route
//! ([`crate::routes::ask`]). It is kept in the conversation's `meta.json`, so every device shows
//! the same one. No clear answer: no symbol, and the app shows its speech bubble.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::config::Resolved;
use crate::routes;

/// What the model answers when nothing on the list fits.
const NONE: &str = "none";

/// The SF Symbols a conversation can have (all in macOS 14 and iOS 17), and what each is for.
pub const SYMBOLS: &[(&str, &str)] = &[
    ("fork.knife", "food, recipes, restaurants"),
    ("cart", "shopping, groceries, buying something"),
    ("house", "home, rent, moving, furniture"),
    ("hammer", "repairs, tools, building things"),
    ("leaf", "plants, garden, nature"),
    ("pawprint", "pets and animals"),
    ("tshirt", "clothes and laundry"),
    ("person.2", "family, friends, children"),
    ("heart", "love, dating, weddings"),
    ("gift", "presents, birthdays, parties"),
    ("stethoscope", "health, doctors, medicine"),
    ("dumbbell", "exercise and fitness"),
    ("bed.double", "sleep, hotels"),
    ("hand.wave", "a greeting or small talk"),
    ("airplane", "flights, trips, vacations"),
    ("car", "cars and driving"),
    ("map", "places, directions, routes"),
    ("mountain.2", "hiking, camping, surfing, outdoors"),
    ("cloud.sun", "weather and the sky"),
    ("camera", "photos and cameras"),
    ("trophy", "sports, teams, competitions"),
    ("creditcard", "money, bills, budgets, taxes"),
    ("briefcase", "work, jobs, meetings, business"),
    ("envelope", "emails, letters, messages to write"),
    ("checklist", "plans, lists, things to do"),
    ("chart.bar", "numbers, data, statistics"),
    ("desktopcomputer", "computers, phones, software"),
    ("building.columns", "law, government, banks, history"),
    ("book", "books, reading, stories"),
    ("graduationcap", "school, homework, studying"),
    ("scroll", "poems and old texts"),
    ("atom", "science and space"),
    ("x.squareroot", "math"),
    (
        "character.book.closed",
        "languages, translation, words, grammar",
    ),
    ("newspaper", "news and current events"),
    ("lightbulb", "ideas and brainstorming"),
    ("pencil", "writing and editing"),
    ("music.note", "music and songs"),
    ("film", "movies and shows"),
    ("gamecontroller", "games and puzzles"),
    ("paintpalette", "art, design, drawing, crafts"),
    ("theatermasks", "theater, jokes, role play"),
];

pub fn known(name: &str) -> bool {
    SYMBOLS.iter().any(|(n, _)| *n == name)
}

pub fn instructions() -> String {
    let mut out = String::from(
        "Pick the picture that fits a chat's subject, for a list of chats. Answer with one name from this list only, exactly as written.\n\n",
    );
    for (name, about) in SYMBOLS {
        out.push_str(&format!("{name}: {about}\n"));
    }
    out.push_str(&format!("{NONE}: nothing above clearly fits\n"));
    out
}

pub fn question(title: &str, first_message: &str) -> String {
    let cut: String = first_message.chars().take(600).collect();
    format!("The chat is called: {title}\nIts first message: {cut}")
}

/// The answer as a decision: a symbol on the list, or `Some(None)` for a clear "none".
/// `None` when it is neither, so the next decider is asked. Only a whole name counts:
/// "cart" is not "car".
pub fn parse_answer(answer: &str) -> Option<Option<&'static str>> {
    let name = answer
        .trim()
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_ascii_lowercase();
    if name == NONE {
        return Some(None);
    }
    SYMBOLS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(n, _)| Some(*n))
}

/// Picks the symbol for a conversation, or none when nothing fits or nobody answers in time.
pub async fn pick(
    helper: Option<&Path>,
    http: &reqwest::Client,
    target: Option<&Resolved>,
    title: &str,
    first_message: &str,
    cancel: &CancellationToken,
) -> Option<&'static str> {
    let mut names: Vec<&str> = SYMBOLS.iter().map(|(n, _)| *n).collect();
    names.push(NONE);
    routes::ask(
        helper,
        http,
        target,
        &instructions(),
        &question(title, first_message),
        &names,
        parse_answer,
        cancel,
    )
    .await
    .and_then(|(symbol, _)| symbol)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_has_no_repeats_and_is_all_offered() {
        let names: std::collections::HashSet<&str> = SYMBOLS.iter().map(|(n, _)| *n).collect();
        assert_eq!(names.len(), SYMBOLS.len());
        let text = instructions();
        assert!(SYMBOLS
            .iter()
            .all(|(n, about)| text.contains(&format!("{n}: {about}"))));
    }

    #[test]
    fn only_a_whole_name_on_the_list_counts() {
        assert_eq!(parse_answer("car"), Some(Some("car")));
        assert_eq!(parse_answer(" \"cart\".\n"), Some(Some("cart")));
        assert_eq!(
            parse_answer("Character.book.closed"),
            Some(Some("character.book.closed"))
        );
        assert_eq!(parse_answer("none"), Some(None), "a clear no");
        assert_eq!(parse_answer("I'd pick car or cart"), None);
        assert_eq!(parse_answer("trash"), None);
        assert_eq!(parse_answer(""), None);
        assert!(known("fork.knife") && !known("trash"));
    }
}
