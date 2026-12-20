# Releasing planloop

This is the checklist for v0.1.0. Tags, GitHub releases, crates.io publishing and merging the
Homebrew tap are Todd's calls. Do each step only after he has approved it, and stop at the first
step that fails.

The three crates are published in this order:

1. `planloop-contract`
2. `planloop` (the `planloop` CLI, in `crates/planloop`)
3. `planloopd`

`planloop` and `planloopd` both depend on `planloop-contract`, so it goes first.
`planloopd` uses the CLI's `planloop_client` library only in its tests, as a dev-dependency with
a path and no version. Cargo drops that dev-dependency from the published `planloopd`, so
`planloopd` does not need `planloop` on crates.io. Publishing `planloop` before `planloopd`
still works and keeps the order safe if that dev-dependency ever gets a version.

## Before the tag

1. The rename PR (CLI crate `planloop-cli` -> `planloop`) is merged to `main`, and CI is green on `main`.
2. Bosun has re-run the full release validation on `main` with the step-check change (#7) and the
   rename, and reported PASS.
3. Check the crate names are still free (404 means free):

   ```sh
   for c in planloop-contract planloop planloopd; do
     printf '%s ' "$c"; curl -s -o /dev/null -w '%{http_code}\n' -A 'planloop-release' "https://crates.io/api/v1/crates/$c"
   done
   ```

4. Local checks on the release commit:

   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo test --workspace --locked
   cargo deny check
   cargo package --workspace --locked
   cargo publish -p planloop-contract --locked --dry-run
   ```

   Before `planloop-contract` is on crates.io, a dry run of `planloop` or `planloopd` fails at
   the registry lookup for `planloop-contract`. That is expected. `cargo package --workspace`
   checks all three instead. The publish workflow dry-runs each crate right before it uploads it,
   when its dependencies are already on crates.io.

`crates/planloop-contract` sets `exclude = ["tests/"]`, so its crate tarball carries no `tests/`
directory. Its integration tests read fixtures from the repository's `contract/` directory, which
is not part of the crate, so run those from a checkout of the repository. The crate's unit tests
run from the unpacked tarball.

`crates/planloopd` sets `exclude = ["tests/*.rs"]`, so its crate tarball leaves out the
integration test sources but keeps the test data under `tests/data/` and `tests/fixtures/`.
The daemon's unit tests read that data with `include_str!`, so `cargo test` run from the
unpacked tarball compiles and passes. The integration tests use the CLI's `planloop_client`
library through a path-only dev-dependency, which Cargo drops from the published crate, so run
them from a checkout of the repository.

## Tag and GitHub release

5. Tag the release commit on `main` and push the tag:

   ```sh
   git checkout main && git pull --ff-only
   git tag -a v0.1.0 -m "planloop v0.1.0"
   git push origin v0.1.0
   ```

6. Put the release date on the `[0.1.0]` heading in `CHANGELOG.md` if it is not there yet, and
   fold the `[Unreleased]` entries into `[0.1.0]` in a PR before tagging, so the tag has the final
   notes.
7. Create the GitHub release from the tag, with the `[0.1.0]` section of `CHANGELOG.md` as the notes:

   ```sh
   gh release create v0.1.0 -R shipyard-media/planloop --title "planloop v0.1.0" --notes-file <notes.md> --verify-tag
   ```

## Homebrew

8. Fill in the checksum in `Formula/planloop.rb` on the `planloop-formula` branch of
   `shipyard-media/homebrew-tap` (tap PR #2). The formula builds `crates/planloop` and
   `crates/planloopd` from the tag tarball:

   ```sh
   curl -sL https://github.com/shipyard-media/planloop/archive/refs/tags/v0.1.0.tar.gz | shasum -a 256
   ```

   Replace the `0000…` placeholder with that value, and commit.
9. Bosun reviews tap PR #2. After a PASS, merge it (Todd approved merging it).
10. Check the install: `brew install shipyard-media/tap/planloop`, then `planloop --version` and
    `planloopd --version`.

## crates.io

11. The repository needs a crates.io API token in the `CARGO_REGISTRY_TOKEN` Actions secret.
    Todd adds it himself at
    <https://github.com/shipyard-media/planloop/settings/secrets/actions> ("New repository secret",
    name `CARGO_REGISTRY_TOKEN`), or runs `gh secret set CARGO_REGISTRY_TOKEN -R shipyard-media/planloop`
    and pastes the token at the prompt. The token needs the `publish-new` and `publish-update`
    scopes for these crates. Never put the token in code, config, logs or a command line.
12. Publish with the manual workflow on the tag:

    ```sh
    gh workflow run publish.yml -R shipyard-media/planloop --ref v0.1.0
    gh run watch -R shipyard-media/planloop "$(gh run list -R shipyard-media/planloop --workflow publish.yml --limit 1 --json databaseId --jq '.[0].databaseId')"
    ```

    The workflow refuses to run on anything but `refs/tags/v0.1.0`. It checks the crate versions,
    then for each crate in order: skips it if that version is already on crates.io, dry-runs it in
    a step that has no token, publishes it with `--no-verify` in a step that has the token (the dry
    run already built it), and waits until crates.io serves it before the next crate.

    Or publish by hand from a clean checkout of the tag, logged in with `cargo login` (the token is
    typed at its prompt, never passed on the command line):

    ```sh
    cargo publish -p planloop-contract --locked --dry-run && cargo publish -p planloop-contract --locked --no-verify
    # wait until https://crates.io/crates/planloop-contract shows 0.1.0
    cargo publish -p planloop --locked --dry-run && cargo publish -p planloop --locked --no-verify
    # wait until https://crates.io/crates/planloop shows 0.1.0
    cargo publish -p planloopd --locked --dry-run && cargo publish -p planloopd --locked --no-verify
    ```

13. Check the result:

    ```sh
    cargo install --locked planloop
    cargo install --locked planloopd
    planloop --version && planloopd --version
    ```

crates.io versions cannot be replaced, only yanked, so fix anything wrong before step 12.
