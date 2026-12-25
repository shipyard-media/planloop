//! The decision step's requests with their right answers, run through Apple's on-device model
//! with Kip's helper. Not part of the usual run (it needs a Mac with Apple Intelligence on):
//!
//!   KIP_CONNECTIONS_BIN=/path/to/kip-connections cargo test -p planloopd --test route_eval -- --ignored --nocapture
//!
//! ROUTE_EVAL_EXTRA=1 adds ten made-up routes, to see how accuracy and time hold up as the
//! list grows. A new route in `planloopd::routes::ROUTES` adds its requests here, so this shows
//! whether the old ones are still picked.

use std::path::PathBuf;
use std::time::Instant;

use planloopd::right_model::{self, Need};
use planloopd::routes::{self, Route, Start};
use planloopd::workflow::WorkflowOverride;
use tokio_util::sync::CancellationToken;

/// (request, right route, the chat already made a page, the right start after the rules)
const CASES: &[(&str, &str, bool, &str)] = &[
    ("Make me a quick page to split this bill", "one_off", false, "one_off"),
    ("Make me a quick html page to split this bill", "one_off", false, "one_off"),
    ("I need a page to split this bill", "one_off", false, "one_off"),
    ("Turn this receipt into a page where we can each tap what we had", "one_off", false, "one_off"),
    ("Make me a quick app to split this bill", "one_off", false, "one_off"),
    ("Make me a quick age to split this bill", "one_off", false, "chat"),
    ("Make a web page that splits this bill up and lets me check of which items I'm paying for. If you see multiple qty of something then split into individual line items. For each item give me a slider to pick the % I owe so I can pay for a percentage of an appetizer if I want to", "one_off", false, "one_off"),
    ("Make me a quick age to mail page that lets me split this check up and pick the items that I am responsible to pay for if you see multiple quantity breakdown out in individual lines so I can check them individually and make it so each one has a slider from 0 to 100% so I can decide to pay for maybe half of an appetizer or whatever", "one_off", false, "one_off"),
    ("make the letters green", "one_off", true, "one_off"),
    ("Change the title to Surf Log", "one_off", true, "one_off"),
    ("Draw a diagram of how the tides work", "one_off", false, "chat"),
    ("Make a bar chart of my monthly spending from this table", "one_off", false, "chat"),
    ("Write a little Python script that renames these photos by date", "one_off", false, "chat"),
    ("Make a packing checklist page for a surf trip to Baja", "one_off", false, "one_off"),
    ("Build me a countdown timer page for my daughter's birthday", "one_off", false, "one_off"),
    ("Create a simple tip calculator", "one_off", false, "chat"),
    ("Can you make a page that tracks which chores the kids did this week?", "one_off", false, "one_off"),
    ("What's a good tip on $240?", "chat", false, "chat"),
    ("Write me a poem about the sea", "chat", false, "chat"),
    ("Tell me a bedtime story about a dolphin", "chat", false, "chat"),
    ("How do I split a check fairly when someone only had a salad?", "chat", false, "chat"),
    ("Draft an email to my landlord about the broken heater", "chat", false, "chat"),
    ("Summarize this article for me", "chat", false, "chat"),
    ("Make me a grocery list for tacos", "chat", false, "chat"),
    ("Make a list of three dinner ideas", "chat", false, "chat"),
    ("Fix the grammar in this sentence: me and him goes to the store", "chat", false, "chat"),
    ("Our team met on Tuesday to plan the next quarter.\n\nCan you make this shorter?", "chat", false, "chat"),
    ("Create a reminder to check the oven in 20 minutes", "chat", false, "chat"),
    ("Is it going to rain in Santa Cruz this weekend?", "chat", false, "chat"),
    ("Fix the failing test in src/parser.rs", "software_project", false, "usual"),
    ("Add a REST API with a database to my app", "software_project", false, "usual"),
    ("Refactor the auth module and open a pull request", "software_project", false, "usual"),
    ("Add unit tests for the payment service", "software_project", false, "usual"),
    ("Set up a Node server with login and a Postgres database for my surf school", "software_project", false, "usual"),
    ("Build a full iOS app for tracking surf sessions with sync and accounts", "software_project", false, "usual"),
    ("The build is broken on main, figure out why and fix it", "software_project", false, "usual"),
    ("Write a CLI tool in Rust with tests and a release workflow", "software_project", false, "usual"),
    ("do not break existing tests, fix the bug in src/parser.rs", "software_project", false, "usual"),
    ("Make me a page for my surf school with accounts, bookings and a database", "software_project", false, "usual"),
    // Asked with the routes for a better model (`planloopd::right_model`).
    ("Look through my repos on GitHub and tell me how they fit together", "read_code", false, "chat"),
    ("How does the login work in our codebase?", "read_code", false, "chat"),
    ("Review the open pull request and tell me what worries you", "read_code", false, "chat"),
    ("What is a closure in JavaScript?", "chat", false, "chat"),
    ("Prove that the square root of 2 plus the square root of 3 is irrational", "hard_work", false, "chat"),
    ("Should I take the job with more stock or the one with more salary? Here are both offers, compare them over ten years with taxes", "hard_work", false, "chat"),
    ("Upgrade this project to the latest React and fix what breaks", "software_project", false, "usual"),
];

/// Made-up routes, only to see how a longer list does.
const EXTRA: &[Route] = &[
    Route {
        name: "reminder",
        description: "Set a reminder or a timer for later.",
        examples: &["Remind me at 5 to call mom"],
    },
    Route {
        name: "web_search",
        description: "Look something up on the web right now: news, prices, opening hours.",
        examples: &["What's the surf forecast for tomorrow?"],
    },
    Route {
        name: "translate",
        description: "Translate text into another language.",
        examples: &["Translate this into Spanish"],
    },
    Route {
        name: "settings",
        description: "Change one of Kip's own settings.",
        examples: &["Switch my default model to Opus"],
    },
    Route {
        name: "memory",
        description: "Remember or recall something about the person.",
        examples: &["Remember that I'm vegetarian"],
    },
    Route {
        name: "shopping",
        description: "Find, compare or buy products.",
        examples: &["Find me a good rash guard under $50"],
    },
    Route {
        name: "calendar",
        description: "Read or change calendar events.",
        examples: &["What's on my calendar tomorrow?"],
    },
    Route {
        name: "email",
        description: "Read or send email.",
        examples: &["Any new mail from the school?"],
    },
    Route {
        name: "photo_edit",
        description: "Edit a photo the person sent: crop, brighten, remove something.",
        examples: &["Crop this photo to a square"],
    },
    Route {
        name: "music",
        description: "Play or find music.",
        examples: &["Play some surf rock"],
    },
];

fn start_name(s: Start) -> &'static str {
    match s {
        Start::OneOff => "one_off",
        Start::Chat => "chat",
        Start::Usual => "usual",
    }
}

#[tokio::test]
#[ignore = "needs Apple Intelligence and Kip's helper: set KIP_CONNECTIONS_BIN"]
async fn route_eval() {
    let helper = PathBuf::from(std::env::var("KIP_CONNECTIONS_BIN").expect("KIP_CONNECTIONS_BIN"));
    let mut list: Vec<Route> = routes::ROUTES.to_vec();
    list.extend([right_model::READ_CODE, right_model::HARD_WORK]);
    if std::env::var("ROUTE_EVAL_EXTRA").is_ok() {
        list.extend_from_slice(EXTRA);
    }
    let cfg: planloopd::config::Config = serde_yaml_ng::from_str(
        "schema: 1\nmodels:\n  default: local/m\n  aliases:\n    local/m: { base_url: \"http://127.0.0.1:9/v1\", model: m }\n",
    )
    .unwrap();
    let http = reqwest::Client::new();
    let cancel = CancellationToken::new();
    let (mut raw_right, mut final_right, mut pages_as_projects, mut unanswered) = (0, 0, 0, 0);
    let mut times = Vec::new();
    for (text, right, made, right_start) in CASES {
        let page = [serde_json::json!({"type": "preview", "path": "index.html"})];
        let trace: &[serde_json::Value] = if *made { &page } else { &[] };
        let started = Instant::now();
        let d = routes::decide_among(
            &list,
            Some(&helper),
            &http,
            None,
            text,
            *made,
            false,
            &cancel,
        )
        .await;
        times.push(started.elapsed().as_millis());
        let got = d.as_ref().map(|d| d.route).unwrap_or("none");
        if got == "none" {
            unanswered += 1;
        }
        if got == *right {
            raw_right += 1;
        } else {
            println!(
                "  model: expected {right}, got {got}: {}",
                &text[..text.len().min(70)]
            );
        }
        if *right == "one_off" && got == "software_project" {
            pages_as_projects += 1;
        }
        let rules = if planloopd::artifact::takes_one_turn(
            &cfg,
            WorkflowOverride::Auto,
            true,
            true,
            true,
            text,
            trace,
            false,
        ) {
            Start::OneOff
        } else if planloopd::artifact::keeps_to_chat(WorkflowOverride::Auto, true, text, *made) {
            Start::Chat
        } else {
            Start::Usual
        };
        let start = routes::combine(
            rules,
            if *made {
                None
            } else {
                d.as_ref().map(|d| right_model::start_route(d.route))
            },
        );
        if start_name(start) == *right_start {
            final_right += 1;
        } else {
            println!(
                "  final: expected {right_start}, got {}: {}",
                start_name(start),
                &text[..text.len().min(70)]
            );
        }
    }
    times.sort();
    println!(
        "routes {}, cases {}: model right {raw_right}, final right {final_right}, one-off called a project {pages_as_projects}, no answer {unanswered}, median {} ms, slowest {} ms",
        list.len(),
        CASES.len(),
        times[times.len() / 2],
        times.last().unwrap()
    );
    assert_eq!(
        pages_as_projects, 0,
        "a one-off page went to the coding workflow"
    );
}

/// (request, the chat's folder has code in it, what the plan answered just before, what it
/// needs). Both mistakes count: real work that is missed, and small talk sent to the plan.
type NeedCase = (
    &'static str,
    bool,
    Option<(&'static str, Need)>,
    Option<Need>,
);
const NEEDS: &[NeedCase] = &[
    ("Read every source file and tell me how it fits together.", true, None, Some(Need::Code)),
    ("Get to know my repos", false, None, Some(Need::Code)),
    ("What does this program do when somebody pays twice?", true, None, Some(Need::Code)),
    ("Is there anything unsafe in how it stores passwords?", true, None, Some(Need::Code)),
    ("Which parts would break if I changed the date format?", true, None, Some(Need::Code)),
    ("And the second one?", false, Some(("Look through my repos on GitHub", Need::Code)), Some(Need::Code)),
    ("Where does it save that?", false, Some(("Explain how the import works in my repo", Need::Code)), Some(Need::Code)),
    ("Prove that the square root of 2 plus the square root of 3 is irrational", false, None, Some(Need::Hard)),
    ("Go through this lease line by line and tell me everything that could cost me money later", false, None, Some(Need::Hard)),
    ("Should I take the job with more stock or the one with more salary? Compare them over ten years with taxes", false, None, Some(Need::Hard)),
    ("Research the best family cars with three rows, read real owner reviews and write me a full comparison", false, None, Some(Need::Hard)),
    ("Now do the same with 7 percent interest instead", false, Some(("Work out whether we should buy or keep renting, over 15 years", Need::Hard)), Some(Need::Hard)),
    ("Good morning! How are you today?", false, None, None),
    ("That was really helpful, you're the best", true, Some(("Read every source file here", Need::Code)), None),
    ("What's a good tip on $240?", false, None, None),
    ("What's the weather like tomorrow?", true, Some(("Read every source file here", Need::Code)), None),
    ("What is a closure in JavaScript?", false, None, None),
    ("What's the capital of Peru?", false, None, None),
    ("Write a birthday text for my sister", false, None, None),
    ("Make me a grocery list for tacos", true, None, None),
    ("Remind me to call the dentist at 3", false, None, None),
    ("Which is better, butter or oil for pancakes?", false, None, None),
    ("Fix the grammar in this sentence: me and him goes there", false, None, None),
    ("Tell me a joke about boats", false, Some(("Compare these two loans over thirty years", Need::Hard)), None),
    ("How long do I boil an egg?", false, None, None),
    ("Summarize this in two lines: the meeting moved to Tuesday because Sam is away", false, None, None),
];

#[tokio::test]
#[ignore = "needs Apple Intelligence and Kip's helper: set KIP_CONNECTIONS_BIN"]
async fn need_eval() {
    let helper = PathBuf::from(std::env::var("KIP_CONNECTIONS_BIN").expect("KIP_CONNECTIONS_BIN"));
    let http = reqwest::Client::new();
    let cancel = CancellationToken::new();
    let list = right_model::routes(&[Need::Code, Need::Hard]);
    let (mut right, mut missed, mut sent) = (0, 0, 0);
    let mut times = Vec::new();
    for (text, code_here, before, want) in NEEDS {
        let before = before.map(|(asked, need)| right_model::Before {
            asked: asked.to_string(),
            need: Some(need),
        });
        let q = right_model::question(text, *code_here, before.as_ref());
        let started = Instant::now();
        let d = routes::decide_on(&list, &q, Some(&helper), &http, None, &cancel).await;
        times.push(started.elapsed().as_millis());
        let got = match d {
            Some(d) => Need::of_route(d.route),
            None => right_model::reads_code(text, *code_here, false).then_some(Need::Code),
        };
        let got = right_model::settled(got, text, before.as_ref());
        match (want, got) {
            (w, g) if *w == g => right += 1,
            (None, Some(_)) => sent += 1,
            _ => missed += 1,
        }
        if *want != got {
            println!("  expected {want:?}, got {got:?}: {text}");
        }
    }
    times.sort();
    println!(
        "needs, cases {}: right {right}, real work missed {missed}, small things sent to the plan {sent}, median {} ms, slowest {} ms",
        NEEDS.len(),
        times[times.len() / 2],
        times.last().unwrap()
    );
}

/// Chat names and the pictures that would make sense for each.
const CHATS: &[(&str, &[&str])] = &[
    ("Taco night groceries", &["fork.knife", "cart", "carrot"]),
    ("Which skillet to buy", &["frying.pan", "cart"]),
    ("Labeled muffin photo", &["birthday.cake", "photo"]),
    ("Backup disk is full", &["internaldrive"]),
    ("Capital of Peru", &["globe", "building.2", "map"]),
    ("Comparing two suppliers", &["briefcase", "shippingbox"]),
    (
        "Failing unit test",
        &["chevron.left.forwardslash.chevron.right", "ladybug"],
    ),
    ("New couch options", &["sofa", "cart"]),
    (
        "Leaky kitchen faucet",
        &["wrench.and.screwdriver", "drop", "shower"],
    ),
    ("Tomato plants dying", &["leaf"]),
    ("Puppy crate training", &["pawprint"]),
    (
        "Red wine stain on shirt",
        &["tshirt", "washer", "wineglass"],
    ),
    ("Birthday present for Mom", &["gift", "balloon.2"]),
    ("Dentist next week", &["stethoscope", "calendar"]),
    ("Beginner lifting routine", &["dumbbell"]),
    ("Falling asleep faster", &["bed.double"]),
    ("Hello there", &["hand.wave"]),
    ("Flights to Lisbon", &["airplane"]),
    ("Car won't start", &["car", "wrench.and.screwdriver"]),
    ("Surf spots in Baja", &["beach.umbrella", "map"]),
    ("Rain on Saturday", &["cloud.sun"]),
    (
        "Splitting the dinner bill",
        &["creditcard", "fork.knife", "dollarsign.circle", "percent"],
    ),
    (
        "Quarterly team update",
        &["briefcase", "chart.bar", "person.3"],
    ),
    ("Email to the landlord", &["envelope", "house"]),
    ("Book club pick", &["book"]),
    ("Algebra homework help", &["function", "graduationcap"]),
    ("Poem about the sea", &["scroll", "pencil.and.outline"]),
    (
        "Why the sky is blue",
        &["atom", "cloud.sun", "questionmark.circle"],
    ),
    (
        "Spanish for the airport",
        &["character.book.closed", "airplane"],
    ),
    ("Songs for a road trip", &["music.note", "car"]),
    ("Movie for tonight", &["film", "popcorn"]),
];

/// Chats that look like the ones the first version got wrong (planloop#176): what the person
/// wrote, how the answer began, the right groups and the symbols that would make sense. All made
/// up. The answers are lists, tables, pages and documents on purpose.
type Hard = (
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);
const CODE: &[&str] = &["computers_and_code"];
const MONEY: &[&str] = &["money_and_shopping", "food"];
const STORY: &[&str] = &["stories_art_and_fun", "people_and_pets", "school_and_facts"];
const CODE_SYMBOLS: &[&str] = &[
    "chevron.left.forwardslash.chevron.right",
    "terminal",
    "ladybug",
    "server.rack",
    "puzzlepiece.extension",
];
const BILL_SYMBOLS: &[&str] = &[
    "creditcard",
    "dollarsign.circle",
    "percent",
    "banknote",
    "fork.knife",
];
const STORY_SYMBOLS: &[&str] = &[
    "pencil.and.outline",
    "book",
    "scroll",
    "theatermasks",
    "pawprint",
    "bird",
    "fish",
];
const HARD: &[Hard] = &[
    (
        "Go through the repositories in my account and explain what each does",
        "Here's an overview:\n\n| Repository | Purpose |\n|---|---|",
        CODE,
        CODE_SYMBOLS,
    ),
    (
        "Which of my repos has tests that fail?",
        "I checked four projects. Summary:\n- parser: 2 failing",
        CODE,
        CODE_SYMBOLS,
    ),
    (
        "Why does the import script stop halfway?",
        "Report: the loop ends early because",
        CODE,
        CODE_SYMBOLS,
    ),
    (
        "Write a function that sorts dates",
        "```python\ndef sort_dates(values):",
        CODE,
        CODE_SYMBOLS,
    ),
    (
        "Review this pull request for me",
        "Findings, in a table:",
        CODE,
        CODE_SYMBOLS,
    ),
    (
        "Make a page where friends can tick what they ordered and see their share of the check",
        "The page is ready. It lists 9 items with a total.",
        MONEY,
        BILL_SYMBOLS,
    ),
    (
        "Four of us had dinner, one had no wine. Who owes what?",
        "| Person | Share |\n|---|---|\n| A | $31 |",
        MONEY,
        BILL_SYMBOLS,
    ),
    (
        "Split a $96 tab three ways with 18% tip",
        "Each person pays $37.76.",
        MONEY,
        BILL_SYMBOLS,
    ),
    (
        "Divide the cabin rental between two families by nights",
        "Here's the breakdown as a spreadsheet:",
        &["money_and_shopping", "travel_and_outdoors"],
        &[
            "creditcard",
            "dollarsign.circle",
            "percent",
            "tent",
            "building.2",
            "bed.double",
        ],
    ),
    (
        "Tell me a long story about a lighthouse keeper and a gull",
        "# The Keeper\n\nA document in three chapters.",
        STORY,
        STORY_SYMBOLS,
    ),
    (
        "Write a bedtime story with a shy dragon in it",
        "Once upon a time",
        STORY,
        STORY_SYMBOLS,
    ),
    (
        "Continue the tale of the two foxes",
        "Chapter 2",
        STORY,
        STORY_SYMBOLS,
    ),
    (
        "A short poem for my aunt",
        "Here are four lines:",
        &["stories_art_and_fun", "people_and_pets", "school_and_facts"],
        &["pencil.and.outline", "scroll", "heart", "person.2", "gift"],
    ),
    (
        "Remind me at 6 to take the bread out",
        "Done. Reminder set for 6:00 PM.",
        &["food", "reminder_or_timer"],
        &[
            "birthday.cake",
            "fork.knife",
            "frying.pan",
            "alarm",
            "bell",
            "timer",
        ],
    ),
    (
        "Remind me tomorrow at 9",
        "Set for 9:00 AM tomorrow.",
        &["reminder_or_timer"],
        &["alarm", "bell", "timer"],
    ),
    (
        "Wake me up in 20 minutes",
        "Timer set.",
        &["reminder_or_timer", "health_and_body"],
        &["alarm", "timer", "bed.double"],
    ),
    (
        "Remind me to give the cat her pills",
        "I'll remind you daily.",
        &["people_and_pets", "health_and_body", "reminder_or_timer"],
        &["pawprint", "pills", "alarm", "bell"],
    ),
    (
        "Why do leaves change color?",
        "A short report on chlorophyll",
        &["school_and_facts", "home_and_garden", "travel_and_outdoors"],
        &["atom", "leaf", "questionmark.circle", "tree"],
    ),
    // Really work: these must stay there.
    (
        "Draft an email to a client about the late shipment",
        "Subject: Your order",
        &["office_work", "money_and_shopping"],
        &["envelope", "shippingbox"],
    ),
    (
        "Prepare questions for tomorrow's staff meeting",
        "1. What went well?",
        &["office_work"],
        &["person.3", "calendar", "checklist", "briefcase"],
    ),
    (
        "Turn last quarter's sales into a chart",
        "Here's the chart.",
        &["office_work", "money_and_shopping"],
        &["chart.bar", "chart.line.uptrend.xyaxis"],
    ),
    (
        "Fill in the lease form",
        "Page 1 needs your name.",
        &["office_work", "home_and_garden"],
        &["doc.text", "signature", "house"],
    ),
];

fn first_said(said: &str, answer: &str) -> planloopd::subject::Subject {
    let trace = [
        serde_json::json!({"type": "message", "role": "user", "content": said}),
        serde_json::json!({"type": "message", "role": "assistant", "content": answer}),
    ];
    planloopd::subject::of(&trace, false).expect("about something")
}

/// How many chats get a sensible picture. Run like the test above.
#[tokio::test]
#[ignore = "needs Apple Intelligence and Kip's helper: set KIP_CONNECTIONS_BIN"]
async fn symbol_eval() {
    let helper = PathBuf::from(std::env::var("KIP_CONNECTIONS_BIN").unwrap());
    let http = reqwest::Client::new();
    let cancel = CancellationToken::new();
    let mut right = 0;
    for (title, good) in CHATS {
        let subject = planloopd::subject::Subject {
            said: title.to_string(),
            answer: String::new(),
        };
        let got =
            planloopd::symbols::pick(Some(&helper), &http, None, title, &subject, &cancel).await;
        let ok = got.flatten().is_some_and(|g| good.contains(&g));
        right += usize::from(ok);
        println!("{} {title}: {got:?}", if ok { "ok  " } else { "MISS" });
    }
    println!("{right} of {} sensible", CHATS.len());
    assert!(right * 10 >= CHATS.len() * 7, "{right} of {}", CHATS.len());
}

/// The hard ones, from name to symbol. It says which step a miss comes from: the group, or the
/// symbol in the right group. Run like the test above.
#[tokio::test]
#[ignore = "needs Apple Intelligence and Kip's helper: set KIP_CONNECTIONS_BIN"]
async fn hard_symbol_eval() {
    use planloopd::{subject, symbols};
    let helper = PathBuf::from(std::env::var("KIP_CONNECTIONS_BIN").unwrap());
    let http = reqwest::Client::new();
    let cancel = CancellationToken::new();
    let (mut groups_right, mut right, mut named, mut wrongly_work) = (0, 0, 0, 0);
    for (said, answer, groups, good) in HARD {
        let about = first_said(said, answer);
        let (_, name) = subject::apple_name(&helper, &about).await;
        named += usize::from(name.is_some());
        let title = name
            .clone()
            .or_else(|| planloopd::conversations::first_words(said))
            .unwrap();
        let got = symbols::pick(Some(&helper), &http, None, &title, &about, &cancel)
            .await
            .flatten();
        let group = got.and_then(symbols::group_of).map_or("none", |g| g.name);
        let group_ok = groups.contains(&group);
        let ok = got.is_some_and(|g| good.contains(&g));
        groups_right += usize::from(group_ok);
        right += usize::from(ok);
        wrongly_work += usize::from(group == "office_work" && !groups.contains(&"office_work"));
        println!(
            "{} {} | {} | {group}",
            match (ok, group_ok) {
                (true, _) => "ok    ",
                (false, true) => "SYMBOL",
                (false, false) => "GROUP ",
            },
            name.as_deref().unwrap_or("(no name that fits)"),
            got.unwrap_or("bubble.left"),
        );
    }
    let all = HARD.len();
    println!("of {all}: named {named}, group right {groups_right}, sensible {right}, wrongly work {wrongly_work}");
    assert!(right * 10 >= all * 8, "{right} of {all}");
    assert!(wrongly_work <= 1, "{wrongly_work} wrongly work");
}

/// What the finished list would show for the conversations on this Mac, newest first: the name
/// now, the name it would get, its symbol and the symbol's group. It only reads. What it prints
/// is private, so it stays on the Mac.
///
///   CHAT_LIST_HOME=<planloop home> KIP_CONNECTIONS_BIN=/path/to/kip-connections \
///     cargo test -p planloopd --test route_eval chat_list_preview -- --ignored --nocapture
#[tokio::test]
#[ignore = "reads the conversations in CHAT_LIST_HOME: set it and KIP_CONNECTIONS_BIN"]
async fn chat_list_preview() {
    use planloopd::{conversations, subject, symbols};
    let helper = PathBuf::from(std::env::var("KIP_CONNECTIONS_BIN").unwrap());
    let home = PathBuf::from(std::env::var("CHAT_LIST_HOME").unwrap());
    let paths = planloopd::paths::Paths::under(&home);
    let http = reqwest::Client::new();
    let cancel = CancellationToken::new();
    let mut ids: Vec<String> = std::fs::read_dir(paths.sessions())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("conv_"))
        .collect();
    ids.sort();
    ids.reverse();
    println!("NAME NOW | NEW NAME | SYMBOL | GROUP");
    for id in ids.iter().take(60) {
        let trace: Vec<serde_json::Value> = std::fs::read_to_string(paths.trace(id))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let Some(first) = trace
            .iter()
            .find(|e| e["type"] == "message" && e["role"] == "user")
            .and_then(|e| e["content"].as_str())
        else {
            continue;
        };
        let meta = conversations::read_meta(&paths, id);
        let now = meta
            .title
            .clone()
            .or(meta.auto_title.clone())
            .unwrap_or_else(|| first.chars().take(60).collect());
        let about = subject::of(&trace, false);
        let made_up = meta.has_made_up_name(first, about.as_ref());
        let works = meta.auto_title.is_none() && first.split_whitespace().count() <= 5;
        let own = conversations::stand_in(first).filter(|_| made_up);
        let Some(about) = about else {
            let new = own.as_deref().unwrap_or("(same)");
            println!("{now} | {new} | {} | a greeting", symbols::GREETING);
            continue;
        };
        let new = if made_up || (meta.needs_name(first) && !works) {
            subject::apple_name(&helper, &about).await.1.or(own)
        } else {
            None
        };
        let title = new.clone().unwrap_or_else(|| now.clone());
        let symbol = symbols::pick(Some(&helper), &http, None, &title, &about, &cancel).await;
        let (symbol, group) = match symbol {
            Some(Some(s)) => (s, symbols::group_of(s).unwrap().name),
            Some(None) => ("bubble.left", "nothing fits"),
            None => ("bubble.left", "no answer"),
        };
        println!(
            "{now} | {} | {symbol} | {group}",
            new.as_deref().unwrap_or("(same)")
        );
    }
}
