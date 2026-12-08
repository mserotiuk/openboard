# Contributing

Thanks for helping. OpenBoard is kept small on purpose: one person's projects, on their Mac, with
no accounts or servers. Changes that keep it lean are the easiest to take.

## Before you start

- **Bugs:** open an issue with what you did, what you expected, and what happened. A screenshot
  helps for anything you see.
- **Features:** open an issue first, so we can agree it fits before you write it.
- **Small fixes** (typos, wording, a broken link) can go straight to a pull request.

## Making a change

1. Build it: `./build.sh --open` (see [Build from source](README.md#build-from-source)).
2. Rules and data changes go in the Rust core (`core/`), each with a test: `cd core && cargo test`.
3. A new stored field needs a migration appended to `MIGRATIONS` in `core/src/db.rs`, so existing
   data keeps loading.
4. UI changes: build with `./build.sh --test-tools`, run `tools/snap.sh` and look at the light and dark screenshots in
   `/tmp/OpenBoard-shots/`.
5. Every new action gets a menu item and a keyboard shortcut (`Sources/OpenBoard/AppCommands.swift`).

The second half of `AGENTS.md` (Working on OpenBoard's code) is the map of the code and its rules;
it's written for AI agents, and it's just as useful for people.

Tests and snapshots use a store in `/tmp`; they never touch your real data.

## Pull requests

- One change per pull request, with a sentence on why.
- `cargo test` passes and `./build.sh` builds without warnings.
- The release notes are written from pull request titles, so make yours read well as a line in a
  changelog: "Add due-date reminders", not "fix stuff".

By contributing you agree that your work is released under the [MIT license](LICENSE).
