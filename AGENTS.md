# Agent guide

Start with [CONTRIBUTING.md](CONTRIBUTING.md): its "Rules" section is binding. The protocol is described in [docs/protocol.md](docs/protocol.md).

## Commands

- `cargo test --workspace`: a fast loop.
- `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all`: run both before you finish.
- `bazel test //...`: the full hermetic run. It opens real Neovim and VS Code windows, which takes about a minute.
- `bazel test //... --config=fast`: the same run without clippy.
- `CARGO_BAZEL_REPIN=1 bazel mod tidy`: run it after any dependency change.

## Testing notes

- Engine behavior is tested by feeding `Input`s to `Core::reduce` with a `TestClock`. Never sleep in those tests.
- End-to-end tests use `pair_testkit::Session`, which spawns a real core (`PAIR_CLOCK=virtual`, `PAIR_TEST_CONTROL=1`) and an editor. They step time with `test.advance`.
- A behavior every editor must have belongs in `crates/pair-testkit/src/conformance.rs`, not in one editor's test.
- VS Code tests run with an isolated profile, `--use-mock-keychain` and `--password-store=basic`. They quit the editor through `test.editor quit` and never send SIGTERM, because SIGTERM makes VS Code show a crash dialog.

## Don't

- Don't mutate unrelated keys in a user's agent configs.
- Don't add network access or system dependencies to the default `bazel test //...`.
- Don't change `pair.editor/1` or `pair.agent/1` incompatibly.
- Don't publish anything (Marketplace, crates.io, Releases) without the maintainer's approval.
