//! The small picture a conversation gets in the list: an SF Symbol for its subject, picked from
//! its name, its first message and its first answer by the same deciders as its starting route
//! ([`crate::routes::ask`]). It is kept in the conversation's `meta.json`, so every device shows
//! the same one, and each app draws it in its group's color.
//!
//! The list is long for a small model, so it is asked twice: which group ([`GROUPS`]), then
//! which symbol in it. The work group is asked about once more, because its charts, documents
//! and lists are what an answer to anything can look like (planloop#176). No clear answer: no symbol, and the app shows its speech bubble.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::config::Resolved;
use crate::routes;
use crate::subject::Subject;

/// What the model answers when no group fits.
const NONE: &str = "none";

/// Which list a conversation's symbol was picked from (`conversations::Meta::symbol_list`). One
/// more whenever the list changes enough that older conversations should be picked again.
pub const LIST: u32 = 3;

/// What a conversation that has only said hello shows, without asking anyone.
pub const GREETING: &str = "hand.wave";

/// Symbols that belong together. The apps give each group its color.
pub struct Group {
    pub name: &'static str,
    /// What it is for, for the model that decides.
    pub about: &'static str,
    /// Symbols for the form something has, offered only when no other in the group fits.
    pub last: &'static [&'static str],
    /// The SF Symbols in it (all in macOS 14 and iOS 17), and what each is for.
    pub symbols: &'static [(&'static str, &'static str)],
}

pub const GROUPS: &[Group] = &[
    Group {
        name: "food",
        about: "eating, drinking, cooking, baking, recipes, restaurants",
        last: &[],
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
        name: "money_and_shopping",
        about: "buying something, stores, prices, who owes what, sharing or splitting a bill or a check, budgets, taxes, packages",
        last: &[],
        symbols: &[
            ("cart", "shopping, buying something online"),
            ("bag", "stores, clothes shopping"),
            ("creditcard", "splitting or paying a bill, cards, subscriptions"),
            ("dollarsign.circle", "prices, budgets, saving"),
            ("banknote", "pay, salary, cash"),
            ("percent", "discounts, interest, tips"),
            ("chart.line.uptrend.xyaxis", "investing, growth, trends"),
            ("building.columns", "banks, taxes, government, law"),
            ("shippingbox", "packages, orders, returns"),
        ],
    },
    Group {
        name: "office_work",
        about: "somebody's job, an office, a business, meetings, a résumé, an email to send, a to-do list",
        last: &["chart.bar", "tablecells", "doc.text"],
        symbols: &[
            ("briefcase", "jobs, offers, business"),
            ("person.crop.rectangle", "résumés, interviews, contacts"),
            ("calendar", "schedules, dates, meetings"),
            ("checklist", "plans, lists, to-dos"),
            ("chart.bar", "a business report or its numbers"),
            ("tablecells", "a spreadsheet file"),
            ("doc.text", "a contract or a form to fill in"),
            ("envelope", "emails and letters"),
            ("megaphone", "ads, marketing, launches"),
            ("signature", "signing, agreements"),
            ("person.3", "work teams, coworkers"),
        ],
    },
    Group {
        name: "computers_and_code",
        about: "code, repositories, bugs, scripts, apps, websites, disk space, files on a computer, phones, the internet, AI",
        last: &[],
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
        name: "home_and_garden",
        about: "the house, furniture, repairs, cleaning, laundry, plants, power, water",
        last: &[],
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
        name: "people_and_pets",
        about: "family, friends, children, presents, parties, holidays, love, pets, wild animals",
        last: &[],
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
        name: "health_and_body",
        about: "doctors, medicine, sleep, exercise, stress, clothes",
        last: &[],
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
        name: "travel_and_outdoors",
        about: "trips, flights, cars, places, directions, nature, the beach, weather, the night sky",
        last: &[],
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
        name: "school_and_facts",
        about: "homework, books, science, math, languages, history, news, how or why something in the world is so",
        last: &[],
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
        name: "stories_art_and_fun",
        about: "stories, poems, jokes, art, photos, music, movies, games, sports, crafts",
        last: &[],
        symbols: &[
            ("pencil.and.outline", "writing a story, editing words"),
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
        name: "reminder_or_timer",
        about: "a reminder, an alarm or a timer that doesn't say what it is for",
        last: &[],
        symbols: &[
            ("alarm", "wake-ups, alarms"),
            ("timer", "timers, countdowns"),
            ("bell", "a reminder"),
        ],
    },
];

/// Chats with their right group and symbol, to show the model what a subject is.
const EXAMPLES: &[(&str, &str, &str)] = &[
    ("Reminder to water the ferns", "home_and_garden", "leaf"),
    ("Backup disk is full", "computers_and_code", "internaldrive"),
    (
        "Why the import script stops",
        "computers_and_code",
        "ladybug",
    ),
    (
        "Who owes what after the picnic",
        "money_and_shopping",
        "creditcard",
    ),
    (
        "A tale about a sleepy otter",
        "stories_art_and_fun",
        "pencil.and.outline",
    ),
    ("Comparing two suppliers", "office_work", "briefcase"),
    ("Labels on a muffin photo", "food", "birthday.cake"),
];

/// The group that has to be confirmed.
const WORK: &str = "office_work";

pub fn known(name: &str) -> bool {
    group_of(name).is_some()
}

/// The group a symbol is in.
pub fn group_of(symbol: &str) -> Option<&'static Group> {
    GROUPS
        .iter()
        .find(|g| g.symbols.iter().any(|(n, _)| *n == symbol))
}

/// The first question: which group a chat belongs to. `without_work`: the chat turned out not to
/// be about work.
pub fn group_instructions(without_work: bool) -> String {
    let left_out = |name: &str| without_work && name == WORK;
    let mut out = String::from(
        "Pick the group that fits a chat's subject, for a list of chats. The subject is the thing the chat is about. A reminder to buy milk is about food. How the answer looks doesn't matter: a list, a chart, a page or a document about a trip is about the trip. Answer with one group name only.\n\n",
    );
    for g in GROUPS.iter().filter(|g| !left_out(g.name)) {
        out.push_str(&format!("{}: {}\n", g.name, g.about));
    }
    out.push_str(&format!(
        "{NONE}: nothing above clearly fits\n\nExamples:\n"
    ));
    for (chat, group, _) in EXAMPLES.iter().filter(|e| !left_out(e.1)) {
        out.push_str(&format!("\"{chat}\" -> {group}\n"));
    }
    out
}

/// Asked when the work group was picked.
pub const IS_IT_WORK: &str = "Is this chat about somebody's job, an office or a business, or about an email, a meeting or a to-do list of their own? Answer yes or no.\n\nCode, apps and websites: no. Splitting a bill: no. A story or a poem: no. A reminder about something else: no. A page, a list or a chart about something else: no.\n\nExamples:\n\"Comparing two suppliers\" -> yes\n\"Email to a client\" -> yes\n\"Why the import script stops\" -> no\n\"Who owes what after the picnic\" -> no\n\"A tale about a sleepy otter\" -> no\n";

/// The second question: which of these symbols in the group.
pub fn symbol_instructions(group: &Group, names: &[&str]) -> String {
    let mut out = String::from(
        "Pick the picture that fits a chat's subject best, for a list of chats. Prefer the most exact one. Answer with one name from this list only, exactly as written.\n\n",
    );
    for (name, about) in group.symbols.iter().filter(|(n, _)| names.contains(n)) {
        out.push_str(&format!("{name}: {about}\n"));
    }
    if names.contains(&NONE) {
        out.push_str(&format!("{NONE}: nothing above fits\n"));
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

/// What the model reads about the chat. The answer is there only when the message doesn't say
/// what it's about ([`crate::subject::Subject`]).
pub fn question(title: &str, subject: &Subject) -> String {
    let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let mut out = format!(
        "The chat is called: {title}\nThe person wrote: {}",
        cut(&subject.said, 500)
    );
    if !subject.answer.trim().is_empty() {
        out.push_str(&format!(
            "\nThe answer began: {}",
            cut(&subject.answer, 300)
        ));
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
    subject: &Subject,
    cancel: &CancellationToken,
) -> Option<Option<&'static str>> {
    let question = question(title, subject);
    let ask = |instructions: String, names: Vec<&'static str>| {
        let question = &question;
        async move {
            routes::ask(
                helper,
                http,
                target,
                &instructions,
                question,
                &names,
                |a| whole_name(a, &names),
                cancel,
            )
            .await
            .map(|(name, _)| name)
        }
    };
    let groups = |without_work: bool| -> Vec<&'static str> {
        GROUPS
            .iter()
            .map(|g| g.name)
            .filter(|n| !(without_work && *n == WORK))
            .chain([NONE])
            .collect()
    };
    let mut picked = ask(group_instructions(false), groups(false)).await?;
    if picked == WORK && ask(IS_IT_WORK.to_string(), vec!["yes", "no"]).await? == "no" {
        picked = ask(group_instructions(true), groups(true)).await?;
    }
    let Some(group) = GROUPS.iter().find(|g| g.name == picked) else {
        return Some(None);
    };
    let (last, mut names): (Vec<_>, Vec<_>) = group
        .symbols
        .iter()
        .map(|(n, _)| *n)
        .partition(|n| group.last.contains(n));
    if !last.is_empty() {
        names.push(NONE);
    }
    let mut symbol = ask(symbol_instructions(group, &names), names).await?;
    if symbol == NONE {
        symbol = ask(symbol_instructions(group, &last), last).await?;
    }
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
        let groups = group_instructions(false);
        for g in GROUPS {
            assert!(groups.contains(&format!("{}: {}", g.name, g.about)));
            let all: Vec<&str> = g.symbols.iter().map(|(n, _)| *n).collect();
            let text = symbol_instructions(g, &all);
            assert!(g.last.iter().all(|n| all.contains(n)) && g.last.len() < all.len());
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
    fn the_answer_is_read_only_when_it_is_needed() {
        let about = |said: &str, answer: &str| Subject {
            said: said.into(),
            answer: answer.into(),
        };
        let q = question(
            "Photo",
            &about("Label them all", "Here are your six muffins."),
        );
        assert!(q.contains("Label them") && q.ends_with("six muffins."));
        assert!(!question("Tulips", &about("When do tulips bloom?", "")).contains("answer began"));
    }

    #[test]
    fn work_is_left_out_once_it_is_ruled_out() {
        assert!(group_instructions(false).contains(WORK));
        assert!(!group_instructions(true).contains(WORK));
    }
}
