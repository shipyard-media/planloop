//! The small picture a conversation gets in the list: an SF Symbol for its subject, picked from
//! its name, its first message and its first answer by the same deciders as its starting route
//! ([`crate::routes::ask`]). It is kept in the conversation's `meta.json`, so every device shows
//! the same one, and each app draws it in its group's color.
//!
//! The list is long for a small model, so it is asked twice: which group ([`GROUPS`]), then
//! which symbol in it. No clear answer: no symbol, and the app shows its speech bubble.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::config::Resolved;
use crate::routes;

/// What the model answers when no group fits.
const NONE: &str = "none";

/// Which list a conversation's symbol was picked from (`conversations::Meta::symbol_list`). One
/// more whenever the list changes enough that older conversations should be picked again.
pub const LIST: u32 = 2;

/// Symbols that belong together. The apps give each group its color.
pub struct Group {
    pub name: &'static str,
    /// What it is for, for the model that decides.
    pub about: &'static str,
    /// The SF Symbols in it (all in macOS 14 and iOS 17), and what each is for.
    pub symbols: &'static [(&'static str, &'static str)],
}

pub const GROUPS: &[Group] = &[
    Group {
        name: "food",
        about: "eating, drinking, cooking, baking, recipes, restaurants",
        symbols: &[
            ("fork.knife", "meals, cooking, restaurants"),
            ("frying.pan", "recipes, pans, baking gear"),
            ("birthday.cake", "cakes, pies, cookies, baking"),
            ("cup.and.saucer", "coffee, tea, cacao"),
            ("wineglass", "wine, drinks, bars"),
            ("carrot", "vegetables, diet, groceries to cook"),
            ("takeoutbag.and.cup.and.straw", "takeout, delivery"),
            ("refrigerator", "fridge, leftovers, food storage"),
            ("popcorn", "snacks, movie night"),
        ],
    },
    Group {
        name: "shopping",
        about: "buying something, stores, prices, money, bills and splitting them, taxes, packages",
        symbols: &[
            ("cart", "shopping, buying something online"),
            ("bag", "stores, clothes shopping"),
            ("creditcard", "cards, payments, subscriptions"),
            ("dollarsign.circle", "prices, budgets, saving"),
            ("banknote", "pay, salary, cash"),
            ("percent", "discounts, interest, tips"),
            ("chart.line.uptrend.xyaxis", "investing, growth, trends"),
            ("building.columns", "banks, taxes, government, law"),
            ("shippingbox", "packages, orders, returns"),
        ],
    },
    Group {
        name: "work",
        about: "jobs, careers, meetings, coworkers, to-do lists, documents, emails, business reports",
        symbols: &[
            ("briefcase", "jobs, offers, business"),
            ("person.crop.rectangle", "résumés, interviews, contacts"),
            ("calendar", "schedules, dates, meetings"),
            ("checklist", "plans, lists, to-dos"),
            ("chart.bar", "business reports, sales, data"),
            ("tablecells", "spreadsheets, tables"),
            ("doc.text", "documents, contracts, forms"),
            ("envelope", "emails and letters"),
            ("megaphone", "ads, marketing, launches"),
            ("signature", "signing, agreements"),
            ("person.3", "work teams, coworkers"),
        ],
    },
    Group {
        name: "computers",
        about: "computers, phones, disk space, files, code, software tests and bugs, apps, websites, the internet, AI, countries of the world",
        symbols: &[
            ("internaldrive", "disk space, storage, backups"),
            ("laptopcomputer", "a Mac or laptop"),
            ("smartphone", "phones and phone apps"),
            ("chevron.left.forwardslash.chevron.right", "code, repos, programming"),
            ("terminal", "commands, scripts"),
            ("ladybug", "bugs, errors, fixes"),
            ("wifi", "internet, network, routers"),
            ("lock", "passwords, security, privacy"),
            ("server.rack", "servers, hosting"),
            ("cpu", "chips, hardware, local models"),
            ("sparkles", "AI, models, prompts"),
            ("globe", "websites, countries, capitals"),
            ("link", "links, connections, accounts"),
            ("printer", "printing, scanning"),
            ("puzzlepiece.extension", "plug-ins, add-ons"),
        ],
    },
    Group {
        name: "home",
        about: "the house, furniture, repairs, cleaning, laundry and stains, garden and house plants, power, water",
        symbols: &[
            ("house", "home, rent, moving"),
            ("sofa", "furniture, rooms"),
            ("hammer", "building, renovation"),
            ("wrench.and.screwdriver", "repairs, fixing things"),
            ("paintbrush", "painting, decorating"),
            ("lightbulb", "lights, ideas"),
            ("washer", "laundry, stains, appliances"),
            ("shower", "bathroom, plumbing"),
            ("key", "keys, locks, access"),
            ("leaf", "plants, garden, growing vegetables"),
            ("tree", "yard, trees, Christmas tree"),
            ("drop", "water, leaks"),
            ("flame", "heating, fire, grilling"),
            ("trash", "cleaning out, recycling"),
            ("bolt", "power, electricity, charging"),
        ],
    },
    Group {
        name: "people",
        about: "family, friends, children, presents, parties, holidays, love, pets, dogs and puppies, animals, a greeting",
        symbols: &[
            ("gift", "presents, gift ideas"),
            ("balloon.2", "birthdays, parties"),
            ("heart", "love, dating, weddings"),
            ("person.2", "family, friends"),
            ("figure.and.child.holdinghands", "children, parenting"),
            ("stroller", "babies"),
            ("hand.wave", "a greeting, small talk"),
            ("bubble.left.and.bubble.right", "what to say, hard talks"),
            ("snowflake", "winter, holidays"),
            ("pawprint", "pets, dogs, cats, animals, pet training"),
            ("bird", "birds"),
            ("fish", "fish, fishing, aquariums"),
        ],
    },
    Group {
        name: "health",
        about: "doctors, dentists, medicine, sleep, exercise, the gym, lifting, stress, the body, clothes",
        symbols: &[
            ("stethoscope", "doctors, dentists, checkups, symptoms"),
            ("pills", "medicine"),
            ("cross.case", "first aid, injuries"),
            ("heart.text.square", "health records, results"),
            ("brain.head.profile", "mind, stress, focus"),
            ("bed.double", "sleep"),
            ("dumbbell", "gym, strength, lifting"),
            ("figure.run", "running, workouts"),
            ("figure.yoga", "yoga, stretching"),
            ("bicycle", "cycling"),
            ("eyeglasses", "eyes, glasses"),
            ("tshirt", "clothes, outfits"),
        ],
    },
    Group {
        name: "travel",
        about: "trips, flights, cars and car trouble, places, directions, outdoors, the beach, weather and rain, the night sky",
        symbols: &[
            ("airplane", "flights, trips"),
            ("suitcase", "packing, vacations"),
            ("car", "cars, driving, a car that won't start"),
            ("fuelpump", "gas, fuel"),
            ("ev.charger", "electric cars, charging"),
            ("tram", "trains, transit"),
            ("sailboat", "boats, sailing"),
            ("map", "places, routes"),
            ("mappin.and.ellipse", "one place, an address"),
            ("building.2", "cities, hotels, offices"),
            ("tent", "camping"),
            ("mountain.2", "hiking, mountains"),
            ("beach.umbrella", "beach, surfing, sun"),
            ("figure.pool.swim", "swimming, pools"),
            ("cloud.sun", "weather, rain, forecasts"),
            ("sun.max", "summer, heat"),
            ("moon.stars", "night, stars, space"),
        ],
    },
    Group {
        name: "learning",
        about: "school, homework, books and book clubs, science, math, languages, history, news, a quick fact",
        symbols: &[
            ("book", "books, reading, book clubs"),
            ("graduationcap", "school, studying"),
            ("function", "math, algebra, formulas"),
            ("atom", "science"),
            ("character.book.closed", "languages, words"),
            ("newspaper", "news"),
            ("building.columns.circle", "history, museums"),
            ("magnifyingglass", "research, finding something"),
            ("questionmark.circle", "a quick fact, trivia"),
            ("number", "counting, numbers"),
            ("ruler", "measuring, sizes"),
            ("clock", "time, how long"),
            ("scroll", "poems, old texts"),
        ],
    },
    Group {
        name: "fun",
        about: "writing, art, photos, music, movies, games, sports, crafts, jokes",
        symbols: &[
            ("pencil.and.outline", "writing, editing"),
            ("paintpalette", "art, drawing"),
            ("photo", "pictures, photo edits"),
            ("camera", "cameras, taking photos"),
            ("scissors", "crafts, sewing, cutting"),
            ("cube", "3D models, printing"),
            ("film", "movies, shows, video"),
            ("music.note", "songs, playlists"),
            ("headphones", "podcasts, audio"),
            ("guitars", "playing an instrument"),
            ("gamecontroller", "video games"),
            ("dice", "board games, chance"),
            ("trophy", "sports, winning"),
            ("soccerball", "soccer, kids' sports"),
            ("theatermasks", "jokes, role play"),
            ("wand.and.stars", "magic, design polish"),
        ],
    },
    Group {
        name: "reminders",
        about: "an alarm or a timer, only when it doesn't say what it is for",
        symbols: &[
            ("alarm", "wake-ups, alarms"),
            ("timer", "timers, countdowns"),
            ("bell", "a reminder with no clear subject"),
        ],
    },
];

/// Chats with their right group and symbol, to show the model what a subject is.
const EXAMPLES: &[(&str, &str, &str)] = &[
    ("Reminder to water the ferns", "home", "leaf"),
    ("Backup disk is full", "computers", "internaldrive"),
    ("Capital of Peru", "computers", "globe"),
    ("Comparing two suppliers", "work", "briefcase"),
    ("Labels on a muffin photo", "food", "birthday.cake"),
];

pub fn known(name: &str) -> bool {
    group_of(name).is_some()
}

/// The group a symbol is in.
pub fn group_of(symbol: &str) -> Option<&'static Group> {
    GROUPS
        .iter()
        .find(|g| g.symbols.iter().any(|(n, _)| *n == symbol))
}

/// The first question: which group a chat belongs to.
pub fn group_instructions() -> String {
    let mut out = String::from(
        "Pick the group that fits a chat's subject, for a list of chats. The subject is the thing the chat is about, not what was asked for: a reminder to buy milk is about food, and labels drawn on a photo of muffins are about food. Answer with one group name only.\n\n",
    );
    for g in GROUPS {
        out.push_str(&format!("{}: {}\n", g.name, g.about));
    }
    out.push_str(&format!(
        "{NONE}: nothing above clearly fits\n\nExamples:\n"
    ));
    for (chat, group, _) in EXAMPLES {
        out.push_str(&format!("\"{chat}\" -> {group}\n"));
    }
    out
}

/// The second question: which symbol in the group.
pub fn symbol_instructions(group: &Group) -> String {
    let mut out = String::from(
        "Pick the picture that fits a chat's subject best, for a list of chats. Prefer the most exact one. Answer with one name from this list only, exactly as written.\n\n",
    );
    for (name, about) in group.symbols {
        out.push_str(&format!("{name}: {about}\n"));
    }
    let examples: Vec<_> = EXAMPLES.iter().filter(|e| e.1 == group.name).collect();
    if !examples.is_empty() {
        out.push_str("\nExamples:\n");
        for (chat, _, symbol) in examples {
            out.push_str(&format!("\"{chat}\" -> {symbol}\n"));
        }
    }
    out
}

/// What the model reads about the chat.
pub fn question(title: &str, first_message: &str, answer: &str) -> String {
    let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let mut out = format!(
        "The chat is called: {title}\nIts first message: {}",
        cut(first_message, 500)
    );
    if !answer.trim().is_empty() {
        out.push_str(&format!("\nThe answer began: {}", cut(answer, 400)));
    }
    out
}

/// The answer as one of `names`, or None when it is something else, so the next decider is
/// asked. Only a whole name counts: "cart" is not "car".
fn whole_name(answer: &str, names: &[&'static str]) -> Option<&'static str> {
    let name = answer
        .trim()
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_ascii_lowercase();
    names.iter().copied().find(|n| *n == name)
}

/// Picks the symbol for a conversation: `Some(None)` when nothing fits, and `None` when nobody
/// answered clearly in time.
pub async fn pick(
    helper: Option<&Path>,
    http: &reqwest::Client,
    target: Option<&Resolved>,
    title: &str,
    first_message: &str,
    answer: &str,
    cancel: &CancellationToken,
) -> Option<Option<&'static str>> {
    let question = question(title, first_message, answer);
    let mut groups: Vec<&'static str> = GROUPS.iter().map(|g| g.name).collect();
    groups.push(NONE);
    let (picked, _) = routes::ask(
        helper,
        http,
        target,
        &group_instructions(),
        &question,
        &groups,
        |a| whole_name(a, &groups),
        cancel,
    )
    .await?;
    let Some(group) = GROUPS.iter().find(|g| g.name == picked) else {
        return Some(None);
    };
    let names: Vec<&'static str> = group.symbols.iter().map(|(n, _)| *n).collect();
    let (symbol, _) = routes::ask(
        helper,
        http,
        target,
        &symbol_instructions(group),
        &question,
        &names,
        |a| whole_name(a, &names),
        cancel,
    )
    .await?;
    Some(Some(symbol))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_has_no_repeats_and_is_all_offered() {
        let names: Vec<&str> = GROUPS
            .iter()
            .flat_map(|g| g.symbols.iter().map(|(n, _)| *n))
            .collect();
        let once: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!((names.len(), once.len()), (132, 132));
        let groups = group_instructions();
        for g in GROUPS {
            assert!(groups.contains(&format!("{}: {}", g.name, g.about)));
            let text = symbol_instructions(g);
            assert!(g
                .symbols
                .iter()
                .all(|(n, about)| text.contains(&format!("{n}: {about}"))));
        }
        for (chat, group, symbol) in EXAMPLES {
            assert_eq!(group_of(symbol).map(|g| g.name), Some(*group), "{chat}");
        }
    }

    #[test]
    fn only_a_whole_name_on_the_list_counts() {
        let names = ["car", "cart", "character.book.closed", NONE];
        let read = |a: &str| whole_name(a, &names);
        assert_eq!(read("car"), Some("car"));
        assert_eq!(read(" \"cart\".\n"), Some("cart"));
        assert_eq!(read("Character.book.closed"), Some("character.book.closed"));
        assert_eq!(read("none"), Some("none"), "a clear no");
        assert_eq!(read("I'd pick car or cart"), None);
        assert_eq!(read("trash"), None);
        assert_eq!(read(""), None);
        assert!(known("fork.knife") && !known("not.a.symbol"));
    }

    #[test]
    fn the_answer_is_read_too() {
        let q = question("Photo", "Label them all", "Here are your six muffins.");
        assert!(q.contains("Photo") && q.contains("Label them") && q.ends_with("six muffins."));
        assert!(!question("Photo", "Hi", " ").contains("answer began"));
    }
}
