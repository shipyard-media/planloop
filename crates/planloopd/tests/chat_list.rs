//! What the list shows for conversations that were there before: names and symbols from Apple's
//! on-device model, here a stand-in for Kip's helper.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use planloopd::conversations::{self, Meta};
use planloopd::engine::Engine;
use planloopd::paths::Paths;
use serde_json::json;

/// Kip's helper as a script. It names every chat after an example it once saw, unless it's told
/// off for it, and thinks everything is work until it's asked twice.
const HELPER: &str = r#"#!/bin/sh
input=$(cat)
echo "$1" >> "$(dirname "$0")/asked"
case "$1:$input" in
  title:*"Not "*) echo '{"title":"Labeled Muffins."}' ;;
  title:*) echo '{"title":"Three.js demo"}' ;;
  route:*"Pick the group"*"office_work: "*) echo '{"route":"office_work"}' ;;
  route:*"Is this chat about"*) echo '{"route":"no"}' ;;
  route:*"Pick the group"*"six muffins"*) echo '{"route":"food"}' ;;
  route:*"Pick the group"*) echo '{"route":"none"}' ;;
  route:*) echo '{"route":"birthday.cake"}' ;;
esac
"#;

fn chat(paths: &Paths, conv: &str, said: &[(&str, &str)], meta: Meta) {
    let dir = paths.conv_dir(conv);
    std::fs::create_dir_all(&dir).unwrap();
    let lines: String = said
        .iter()
        .map(|(role, text)| {
            json!({"type": "message", "role": role, "content": text}).to_string() + "\n"
        })
        .collect();
    std::fs::write(paths.trace(conv), lines).unwrap();
    if !meta.is_empty() {
        conversations::write_meta(paths, conv, &meta).unwrap();
    }
}

fn asked(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("asked"))
        .unwrap_or_default()
        .lines()
        .count()
}

// The only test here: the helper's place is an environment variable, one for the process.
#[tokio::test(flavor = "multi_thread")]
async fn old_conversations_get_a_name_and_a_symbol_once() {
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("kip-connections");
    std::fs::write(&helper, HELPER).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("KIP_CONNECTIONS_BIN", &helper);
    let home = dir.path().join("home");
    let paths = Paths::under(&home);
    std::fs::create_dir_all(paths.sessions()).unwrap();
    std::fs::write(
        paths.config(),
        "schema: 1\nmodels:\n  default: local/m\n  aliases:\n    local/m: { base_url: \"http://127.0.0.1:9/v1\", model: m }\n",
    )
    .unwrap();

    let first = "Put a label under every one of these so I can sort them";
    let muffins = "conv_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    chat(
        &paths,
        muffins,
        &[("user", first), ("assistant", "Here are your six muffins.")],
        Meta {
            auto_title: conversations::first_words(first),
            symbol: Some("photo".into()),
            ..Meta::default()
        },
    );
    let own = "conv_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    chat(
        &paths,
        own,
        &[("user", "Zzyzx?"), ("assistant", "Yes?")],
        Meta {
            title: Some("My own name".into()),
            symbol: Some("pencil".into()),
            ..Meta::default()
        },
    );
    let unanswered = "conv_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    chat(&paths, unanswered, &[("user", "Hello?")], Meta::default());
    // What the first version did to a greeting, and to a name that worked.
    let hello = "conv_01ARZ3NDEKTSV4RRFFQ69G5FAY";
    let first_version = |name: &str| Meta {
        auto_title: Some(name.into()),
        symbol: Some("chart.bar".into()),
        symbol_list: Some(2),
        symbol_tries: Some(1),
        ..Meta::default()
    };
    chat(
        &paths,
        hello,
        &[("user", "Hey, are you there?"), ("assistant", "I am!")],
        first_version("Three.js greeting"),
    );
    let good = "conv_01ARZ3NDEKTSV4RRFFQ69G5FAZ";
    chat(
        &paths,
        good,
        &[("user", "When do tulips bloom?"), ("assistant", "In May.")],
        first_version("Tulip season"),
    );

    let engine = Engine::open_with_home(paths.clone(), None).unwrap();
    engine.clone().tidy_list().await;

    let meta = conversations::read_meta(&paths, muffins);
    assert_eq!(meta.auto_title.as_deref(), Some("Labeled Muffins"));
    assert_eq!(meta.symbol.as_deref(), Some("birthday.cake"));
    let meta = conversations::read_meta(&paths, own);
    assert_eq!(meta.title.as_deref(), Some("My own name"));
    assert_eq!(
        (meta.auto_title, meta.symbol),
        (None, None),
        "nothing fits: the speech bubble, not the old symbol"
    );
    assert!(conversations::read_meta(&paths, unanswered).is_empty());
    let meta = conversations::read_meta(&paths, hello);
    assert_eq!(
        (meta.auto_title.as_deref(), meta.symbol.as_deref()),
        (Some("Hey, are you there?"), Some("hand.wave")),
        "the person's own words"
    );
    assert!(meta.needs_name("Hey, are you there?") && meta.needs_symbol());
    let meta = conversations::read_meta(&paths, good);
    assert_eq!(meta.auto_title.as_deref(), Some("Tulip season"), "it works");
    assert_eq!(meta.symbol_list, Some(planloopd::symbols::LIST));

    // Done once: the next start asks nothing.
    let before = asked(dir.path());
    assert_eq!(
        before, 12,
        "a name twice, a group twice with the check between, and a symbol; then only groups"
    );
    engine.tidy_list().await;
    assert_eq!(asked(dir.path()), before);
}
