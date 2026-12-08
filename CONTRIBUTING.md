# Contributing to Meku

Thanks for helping improve Meku. Bug reports, documentation improvements, and
pull requests are welcome.

## Before opening a pull request

- Search existing issues and pull requests first.
- Keep each pull request focused on one change.
- Discuss substantial UI, architecture, or dependency changes in an issue
  before implementing them.
- Preserve Meku's performance budgets: work outside the visible viewport,
  parsing, indexing, and decoding belong off the main thread.

## Development

Meku is written in Rust. A recent Rust toolchain and a graphical Wayland/X11
session with a Vulkan driver are needed to run the application.

```sh
cargo check -p meku --message-format short
cargo test -p meku
```

Run the relevant checks before submitting a pull request. Add or update tests
when changing behavior.

## Dependencies

Use `gpui-kit` for UI dependencies. Do not add `gpui`, `gpui-pre`, or
`gpui-component` directly: their versions must remain compatible through the
`gpui-kit` umbrella dependency. Check the current documentation before adding
or updating a library.

## Branches and releases

Open normal pull requests against `pre-release`. `main` is reserved for
release-ready changes: it is updated by merging the validated `pre-release`
branch for a release. If a pull request accidentally targets `main`, retarget
it before merging whenever possible.

## Code style

Follow the existing Rust style and keep the crate dependency direction intact:
markdown stays independent of filesystem and UI code; editor code does not
write files directly. Do not add wikilinks, backlinks, or graph features to
the v0.1 scope.

By contributing, you agree that your work may be distributed under the
[Apache License 2.0](LICENSE).
