# Contributing

planloop is Apache-2.0. Contributions are accepted under the same license.

## Before you open a PR

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Rust 1.89 or newer (`rusqlite` 0.41 needs it). `cargo deny check` checks advisories and dependency licenses against `deny.toml`. CI runs the same three commands on Linux only, so run them on a Mac too before merging. CI also runs a locked release build, `cargo package --workspace`, `cargo deny check` and an end-to-end job against the real exeat egress code at a pinned commit. Opt-in tests (`musterbook_copies_match`, `exeat_real`) are `#[ignore]`d; the README says how to run them.

## Ground rules

- **No keys.** Never put a real API key in a commit, fixture, log or issue. The only key-shaped values allowed are the placeholders (`exeat-egress-{anthropic,openai,xai}-placeholder`, `exeat-placeholder-...`) and obviously fake test strings. planloop never reads `~/.exeat/secrets.env`.
- **planloop never runs code and never approves anything.** Code runs through exeat; approvals belong to you or exeat. `mac.run` keeps to this: Kip for Mac runs the command and checks the OK (`mac_command.rs`), and the daemon must never start that program or make its proof up.
- **Files on disk are the source of truth.** Markdown is written atomically (temp file, then rename). IDs use the prefixes `conv_`, `run_` and `tc_`.
- **Schemas are a contract.** `contract/schemas` use ids `urn:planloop:schema:1:*`. `common` and `plan` are copied verbatim into Musterbook, so change them together with it.
- **Config can only make tool policy stricter.** Memory write and append stay at `ask` or `deny`.
- **Kip's guide stays current.** `crates/planloopd/src/kip_guide.md` is what Kip's agent reads when someone asks how Kip works. A change to what people see or do in Kip (here or in shipyard-media/kip) updates it in plain words, with no building-block names; `kips_guide_names_no_building_blocks` checks that.
- Keep a change small enough to read, with a test. Commit as yourself and do not add `Co-authored-by` trailers for tools.

## Reporting a vulnerability

Do not open a public issue. See [SECURITY.md](SECURITY.md).
