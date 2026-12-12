# Contributing

planloop is Apache-2.0. Contributions are accepted under the same license.

## Before you open a PR

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Rust 1.88 or newer (the icu crates need it). `cargo deny check licenses` checks dependency licenses against `deny.toml`. CI runs the same three commands, plus an end-to-end job against the real exeat egress code at a pinned commit. Opt-in tests (`musterbook_copies_match`, `exeat_real`) are `#[ignore]`d; the README says how to run them.

## Ground rules

- **No keys.** Never put a real API key in a commit, fixture, log or issue. The only key-shaped values allowed are the placeholders (`exeat-egress-{anthropic,openai,xai}-placeholder`, `exeat-placeholder-...`) and obviously fake test strings. planloop never reads `~/.exeat/secrets.env`.
- **planloop never runs code and never approves anything.** Code runs through exeat; approvals belong to you or exeat.
- **Files on disk are the source of truth.** Markdown is written atomically (temp file, then rename). IDs use the prefixes `conv_`, `run_` and `tc_`.
- **Schemas are a contract.** `contract/schemas` use ids `urn:planloop:schema:1:*`. `common` and `plan` are copied verbatim into Musterbook, so change them together with it.
- **Config can only make tool policy stricter.** Memory write and append stay at `ask` or `deny`.
- Keep a change small enough to read, with a test. Commit as yourself and do not add `Co-authored-by` trailers for tools.

## Reporting a vulnerability

Do not open a public issue. See [SECURITY.md](SECURITY.md).
