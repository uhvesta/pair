"""The editors the end-to-end tests drive, pinned by version and SHA-256.

`@nvim//:nvim` is Neovim's release binary (with its runtime next to it) and
`@vscode//:app` is VS Code's application directory, for the host platform.
Both download only when a test needs them, into Bazel's repository cache.

To update Neovim, pick the newest release of neovim/neovim at least 3 days
old, set `_NVIM_VERSION`, and take the digests from
`gh release view v<version> -R neovim/neovim --json assets` (the
`nvim-<platform>.tar.gz` entries).

To update VS Code, pick a stable release at least 3 days old and, for each
platform, read the URL and `sha256hash` from
`https://update.code.visualstudio.com/api/versions/<version>/<platform>/stable`.
Then run `bazel test //crates/pair:all`.
"""

load("//bazel/platforms:host.bzl", "host_binary_key")

_NVIM_VERSION = "0.12.6"

_NVIM = {
    "darwin_amd64": ("macos-x86_64", "481424f1dbc85f637d57e47d27d042aa9c883e5a4fe9ee64fc4ee9573b221998"),
    "darwin_arm64": ("macos-arm64", "1dbd148222b051ba6c307c4d17a318ed083df018a4f6a5a0ce46955ffc9ab87b"),
    "linux_amd64": ("linux-x86_64", "474430d53e6264f6d6dd18db42d6dc9df3a1b56ca9e88a325bbf860e1a811d87"),
    "linux_arm64": ("linux-arm64", "8f1f64a0bdb97247034038c3823c6cbad5bdf9ecd5751b85494b71c3ee04c815"),
}

_VSCODE_VERSION = "1.148.0"
_VSCODE_COMMIT = "661626d0e72f97806550790a98fb87116c9db825"

# platform: (update-service name, file, strip prefix, binary in the app, sha256)
# On macOS the bundle keeps a name ending in .app: its `code` script finds
# the app by that.
_VSCODE = {
    "darwin_amd64": ("darwin", "VSCode-darwin.zip", "Visual Studio Code.app", "Code.app/Contents/MacOS/Code", "6fbb0b8ef92530b28c8eb944fc47f129e40305b1913987af2b0e1553ca14ad6b"),
    "darwin_arm64": ("darwin-arm64", "VSCode-darwin-arm64.zip", "Visual Studio Code.app", "Code.app/Contents/MacOS/Code", "5a6d11ecf8bed45860f81379bc55d1551e561c37076cb4ab8e2c562b3017e183"),
    "linux_amd64": ("linux-x64", "code-stable-x64-1795525921.tar.gz", "VSCode-linux-x64", "code", "7acdaf01a1d7a27c55828156ec3fdbe75b8e0809070fecd10de022c4982a0f16"),
    "linux_arm64": ("linux-arm64", "code-stable-arm64-1795525818.tar.gz", "VSCode-linux-arm64", "code", "fb3dddbe4eae3561c50c8ac13b5e99b85815b8a3e53c7212d1c8c116d0e4e97e"),
}

def _check(repository_ctx, member, what):
    if not repository_ctx.path(member).exists:
        fail("The {} download has no '{}' in it, so its layout changed: fix bazel/editors/editors.bzl.".format(what, member))

def _nvim_impl(repository_ctx):
    asset, sha256 = _NVIM[host_binary_key(repository_ctx.os)]
    repository_ctx.download_and_extract(
        url = "https://github.com/neovim/neovim/releases/download/v{}/nvim-{}.tar.gz".format(_NVIM_VERSION, asset),
        sha256 = sha256,
        stripPrefix = "nvim-" + asset,
    )
    _check(repository_ctx, "bin/nvim", "Neovim " + _NVIM_VERSION)
    repository_ctx.file("BUILD.bazel", """\
package(default_visibility = ["//visibility:public"])

# Neovim finds its runtime (share/nvim) from the binary's real path.
filegroup(
    name = "nvim",
    srcs = ["bin/nvim"],
    data = glob(["lib/**", "share/**"]),
)
""")

nvim = repository_rule(implementation = _nvim_impl)

def _vscode_impl(repository_ctx):
    platform, file, prefix, exe, sha256 = _VSCODE[host_binary_key(repository_ctx.os)]
    repository_ctx.download_and_extract(
        url = [
            "https://vscode.download.prss.microsoft.com/dbazure/download/stable/{}/{}".format(_VSCODE_COMMIT, file),
            "https://update.code.visualstudio.com/{}/{}/stable".format(_VSCODE_VERSION, platform),
        ],
        sha256 = sha256,
        type = "zip" if file.endswith(".zip") else "tar.gz",
        output = "app/Code.app" if exe.startswith("Code.app/") else "app",
        stripPrefix = prefix,
    )
    _check(repository_ctx, "app/" + exe, "VS Code " + _VSCODE_VERSION)
    repository_ctx.file("defs.bzl", 'VSCODE_EXE = "{}"\n'.format(exe))
    repository_ctx.file("BUILD.bazel", """\
package(default_visibility = ["//visibility:public"])

exports_files(["defs.bzl"])

# The application directory, whole: an app bundle's files must stay where
# it expects them, so tests get it as one directory and run defs.bzl's
# VSCODE_EXE inside it.
exports_files(["app"])
""")

vscode = repository_rule(implementation = _vscode_impl)
