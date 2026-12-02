"""Register the Rust toolchain the Cargo workspace names (Cargo.toml's
`rust-version` and `edition`), so Cargo and Bazel build with the same Rust."""

load("@rules_rust//rust/private:repositories.bzl", "rust_register_toolchains")
load("@toml.bzl", "toml")
load("//bazel/platforms:host.bzl", "host_binary_key")

_TRIPLES = {
    "darwin_amd64": "x86_64-apple-darwin",
    "darwin_arm64": "aarch64-apple-darwin",
    "linux_amd64": "x86_64-unknown-linux-gnu",
    "linux_arm64": "aarch64-unknown-linux-gnu",
}

# The Rust release's archives, so the toolchain download is pinned too. When
# `rust-version` changes, replace these with the new release's: each archive
# has a `<archive>.sha256` next to it on https://static.rust-lang.org/dist/.
_SHA256S = {
    "rustc-1.100.0-aarch64-apple-darwin.tar.xz": "3fcd7f1709f62dda58bf4db2dcfd630a451e750aadaaa551a21cc4a627a37b4c",
    "clippy-1.100.0-aarch64-apple-darwin.tar.xz": "fb57f639b5b9bcf1262df1ff81bcfc9e44338fbc729b0d5aad531b96493d6391",
    "cargo-1.100.0-aarch64-apple-darwin.tar.xz": "7e18265d2d2cda8dec6cac4d0faa3bbafe927b401e5185350abc7d669f9adafb",
    "rustfmt-1.100.0-aarch64-apple-darwin.tar.xz": "dd5f60c6b87c9fae4bfa706d3b20ce648f9e5c595473aa9a4cfb31cec7a7a8fa",
    "llvm-tools-1.100.0-aarch64-apple-darwin.tar.xz": "855138deaa04b955a7dadef55e7d583c5bbefd9fb7db6879aac126c4e4c2e526",
    "rust-std-1.100.0-aarch64-apple-darwin.tar.xz": "9345645b6f56eea28bf8cc2c0f628a61d507a688f91c1bec5ae6bfad216a16c7",
    "rustc-1.100.0-x86_64-apple-darwin.tar.xz": "d788934c1fdca7f59217bc4de90641b80cc20e4764b449aaa2dda96392378c63",
    "clippy-1.100.0-x86_64-apple-darwin.tar.xz": "872a576dca1854cd01a84f9516cd095e12f8679a00b434ba27cf81ac0ef4bba9",
    "cargo-1.100.0-x86_64-apple-darwin.tar.xz": "b597b59d15b19469b8ee19d2800217d8946511e4a8d930ff839bf7688b15a7c6",
    "rustfmt-1.100.0-x86_64-apple-darwin.tar.xz": "9bec2335bf652abbba7de4be250a412cf8f3704edd84b6e8c90a709e33144d3f",
    "llvm-tools-1.100.0-x86_64-apple-darwin.tar.xz": "81aa2edc97c319d24bd76974dbbe2e41a357bb8cd6e877459abd61bb8e35e3cd",
    "rust-std-1.100.0-x86_64-apple-darwin.tar.xz": "1cc179e8e58af18b6fcfc095065a75fb6ed9afb9e33dc7fd596551cf755efe9f",
    "rustc-1.100.0-aarch64-unknown-linux-gnu.tar.xz": "fcbfa5b8a0cb28f0c4edfb6dda6910ee910993db31f05258613f5cd5b851263a",
    "clippy-1.100.0-aarch64-unknown-linux-gnu.tar.xz": "941f71acaf2a181d66776b3b889b72d64a90cc405b8f6c41a4b5ac8cd99a36b1",
    "cargo-1.100.0-aarch64-unknown-linux-gnu.tar.xz": "d07ee80eb6ba3c5845c554ac88086e1ff5d63f83d99c3c09cb32504cbedd6844",
    "rustfmt-1.100.0-aarch64-unknown-linux-gnu.tar.xz": "f99f80bcd169e8d7de018498d61a544315ead2060fb1e7d515f8ac82c088ef83",
    "llvm-tools-1.100.0-aarch64-unknown-linux-gnu.tar.xz": "929514c642010b884575525fce876d3fb9b9eeec76cd825b79b3b917a7088fc6",
    "rust-std-1.100.0-aarch64-unknown-linux-gnu.tar.xz": "c73f62fbe5d837f9807ed9e0076575dd8d3475c79af2b30e3570d328e6713f8f",
    "rustc-1.100.0-x86_64-unknown-linux-gnu.tar.xz": "f1d0b1dec81dab6f523cd098507763487b0d4bd7fd2c87582f154128719be03b",
    "clippy-1.100.0-x86_64-unknown-linux-gnu.tar.xz": "0d18df3bff6c852ef8243727fed075ecb33dbf93b8ab8c138c2f45e3f270102a",
    "cargo-1.100.0-x86_64-unknown-linux-gnu.tar.xz": "7e29ce07d7c6e92d1826870575ba27d57fff6cb3e754aa57d99099cb88fab35d",
    "rustfmt-1.100.0-x86_64-unknown-linux-gnu.tar.xz": "4c9389e4722b16499e5d47d89837ec84a4ef755f105ed2a84c038156064e01ab",
    "llvm-tools-1.100.0-x86_64-unknown-linux-gnu.tar.xz": "2c84cada1aef73339b1a2d101a35cd78d71072c8f6a3921bf1abb852c3f42ad3",
    "rust-std-1.100.0-x86_64-unknown-linux-gnu.tar.xz": "4591b6486594ded52ecd6135db95bf9355bbd3ca7a380888b141528bbcf9a5d4",
}

def _cargo_metadata_impl(repository_ctx):
    repository_ctx.file("BUILD.bazel", "")
    repository_ctx.file("cargo.bzl", "VERSION = {}\nEDITION = {}\n".format(repr(repository_ctx.attr.version), repr(repository_ctx.attr.edition)))

_cargo_metadata = repository_rule(
    implementation = _cargo_metadata_impl,
    attrs = {"edition": attr.string(mandatory = True), "version": attr.string(mandatory = True)},
)

def _rust_from_cargo_impl(module_ctx):
    cargo = toml.decode(module_ctx.read(Label("//:Cargo.toml")))
    package = cargo["workspace"]["package"]
    triple = _TRIPLES[host_binary_key(module_ctx.os)]
    triples = {triple: "rust_host"}
    pinned = "rustc-{}-{}.tar.xz".format(package["rust-version"], triple)
    if pinned not in _SHA256S:
        fail("Cargo.toml asks for Rust {}, but bazel/toolchains/rust/toolchain.bzl pins no {}: update _SHA256S there.".format(package["rust-version"], pinned))
    rust_register_toolchains(
        hub_name = "rust_toolchains",
        edition = package["edition"],
        versions = [package["rust-version"]],
        toolchain_triples = triples,
        rustfmt_toolchain_triples = triples,
        sha256s = _SHA256S,
    )

    # `@cargo//:cargo.bzl`: the workspace's version and edition for BUILD files.
    _cargo_metadata(name = "cargo", version = package["version"], edition = package["edition"])
    return module_ctx.extension_metadata(reproducible = True)

rust_from_cargo = module_extension(
    implementation = _rust_from_cargo_impl,
    os_dependent = True,
    arch_dependent = True,
)
