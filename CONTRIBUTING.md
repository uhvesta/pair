# Contributing

Thanks for helping. This page covers the layout, the build and the rules every change follows.

## Layout

| Path | What |
|---|---|
| `crates/pair-core` | The core. It is a reducer (`engine.rs`) driven by inputs, returning effects. `runtime.rs` runs it on real I/O. It has no editor-specific code. |
| `crates/pair` | The `pair` binary: `core`, `mcp`, `setup`, `vsix`, `instances`, `allow`, `demo`, and the hidden `fake-editor` (the reference adapter). |
| `crates/pair-testkit` | Test helpers and the adapter conformance suite. |
| `editors/nvim` | The Neovim plugin, in Lua. |
| `editors/vscode` | The VS Code extension, in plain JavaScript with no build step. `pair vsix` packs it from the copy embedded in the binary. |
| `bazel/` | The pinned Rust toolchain, the pinned editors and the host platform helper. |
| `docs/protocol.md` | The editor and agent protocols. |

## Build and test

```sh
bazel test //...                  # everything; clippy runs as part of the build
bazel test //... --config=fast    # skip clippy
cargo test --workspace            # quick loop with your installed nvim and VS Code
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

- **Pinned editors.** Under Bazel, the end-to-end tests use the pinned Neovim and VS Code from `bazel/editors/editors.bzl`, and fail if they are missing.
- **Editors under cargo.** Under cargo, a test skips when its editor isn't installed. Set `PAIR_NVIM` and `PAIR_VSCODE` to point at specific builds.
- **Dependencies.** After changing a `Cargo.toml` dependency, repin the Bazel crates with:

  ```sh
  CARGO_BAZEL_REPIN=1 bazel mod tidy
  ```

  Commit both `Cargo.lock` and `cargo-bazel-lock.json`.
- **Rust version.** To bump Rust, change `rust-version` in `Cargo.toml`, then follow the instructions in the error Bazel prints. It names the checksums to add to `bazel/toolchains/rust/toolchain.bzl`.
- **Editor versions.** To bump an editor, follow the docstring in `bazel/editors/editors.bzl`. Only pick a release that is at least 3 days old.

### Linux

The VS Code tests need a display. Without `DISPLAY` or `WAYLAND_DISPLAY`, the testkit runs VS Code under `xvfb-run -a`. Install `xvfb` and the libraries Electron needs:

```sh
sudo apt-get install -y xvfb libgtk-3-0 libnss3 libxss1 libasound2t64 libgbm1 libsecret-1-0
```

## Rules

- **The human comes first.** Any user edit, message or interrupt stops the agent before its next character plays.
- **The core does not know the editor.** Put editor behavior behind `pair.editor/1`. If a feature needs a new message, add it to the protocol, to [docs/protocol.md](docs/protocol.md), and to a conformance case.
- **Tests are deterministic.** No network, and no real sleeps in unit or protocol tests. Time comes from the injected clock: `Env`'s `Clock`, with `PAIR_CLOCK=virtual` and `test.advance` end to end.
- **Configs are touched minimally.** `pair setup` changes only its own key in each agent's config, keeps file permissions, and does nothing when run twice.
- **Local connections are private.** Discovery files are `0600`, and every connection presents the instance token.
- **No Node.js** is needed to build or run the binary or the core.
- **Protocol changes are additive.** Once v1 has shipped, a breaking protocol change needs a new protocol version and a maintainer's approval.

## Adding an editor

1. Implement `pair.editor/1` (see [docs/protocol.md](docs/protocol.md)), including the `test.*` hooks.
2. Add `crates/pair/tests/conformance_<editor>.rs`, listing every case from `pair_testkit::conformance`.
3. Pin the editor in `bazel/editors/editors.bzl` and add its test target to `crates/pair/BUILD.bazel`.
