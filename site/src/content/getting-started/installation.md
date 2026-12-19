---
title: Installation
description: How to install Carina and set up provider plugins.
---

## Homebrew (macOS)

```bash
brew install carina-rs/tap/carina
```

This installs both `carina` (CLI) and `carina-lsp` (Language Server). `carina --version` and `carina-lsp --version` print the installed version.

## GitHub Releases

Download pre-built binaries from [GitHub Releases](https://github.com/carina-rs/carina/releases/latest). Available for macOS (aarch64, x86_64) and Linux (aarch64, x86_64). Each archive contains both `carina` and `carina-lsp`.

```bash
# macOS (Apple Silicon) — replace <VERSION> with the latest release tag (e.g. 0.5.0)
curl -LO https://github.com/carina-rs/carina/releases/download/v<VERSION>/carina-<VERSION>-macos-aarch64.tar.gz
tar xzf carina-<VERSION>-macos-aarch64.tar.gz
sudo mv carina-<VERSION>-macos-aarch64/carina carina-<VERSION>-macos-aarch64/carina-lsp /usr/local/bin/
```

Each archive has a matching `.sha256` file, and `checksums-sha256.txt` lists them all.

Stable tags (`vX.Y.Z`) publish the latest release and update Homebrew. Release candidates (`vX.Y.Z-rc.N`) appear on the [releases page](https://github.com/carina-rs/carina/releases) rather than `/releases/latest`, and do not update Homebrew. To install one, use its version (for example `0.14.0-rc.1`) for `<VERSION>` above.

## Build from source

Install [rustup](https://rustup.rs/) (1.28.0 or newer). Rustup automatically reads
`rust-toolchain.toml` to select the pinned Rust toolchain, `clippy`, `rustfmt` and
`wasm32-wasip2` target. Toolchain upgrades are explicit pull requests that edit
that one file.

Clone the repository (with the WIT definitions submodule) and build in release mode:

```bash
git clone https://github.com/carina-rs/carina.git
cd carina
git submodule update --init --recursive
rustup toolchain install
cargo build --release
```

The binaries are at `target/release/carina` and `target/release/carina-lsp`. Add them to your `PATH` or copy it to a directory already on your `PATH`.

## Provider plugins

Carina uses WASM-based provider plugins. Declare each provider's `source` and `version` (a semver constraint) in a `provider` block, then run `carina init` in the configuration directory:

```crn
provider awscc {
  source  = 'carina-rs/awscc'
  version = '0.7.1'
  region  = awscc.Region.ap_northeast_1
}
```

```bash
carina init
```

`carina init` resolves the version through the provider registry (`registry.carina-rs.dev`), verifies the artifact's signature, installs the plugin into `.carina/providers/`, and records the resolved version and checksum in `carina-providers.lock`. For every remote source, it also records the downloaded artifact's canonical source, SHA-256, and verified signer when available in the current user's trust directory, `~/.carina/trust/` (overridable with `CARINA_TRUST_RECORD_DIR`). A cached copy is reused only when this user record exists; otherwise `carina init` downloads the artifact from its origin again before creating the record. The command fails if it cannot write the record.

After upgrading Carina, the first `carina init` may therefore download remote providers again and needs network access. Existing valid records permit cache reuse. For a GitHub `revision` source whose locked commit artifact has expired (GitHub normally retains artifacts for about 90 days), run `carina init --upgrade` to resolve a current artifact.

Commit the lock file; `carina init --upgrade` re-resolves versions from the constraints, and `carina init --locked` fails if the lock does not cover every provider (for CI). `validate`, `plan`, and `apply` do not download anything — they fail with `Run carina init` if a provider is missing. A remote provider whose verified signer belongs to the `carina-rs` organization receives egress and credential consent without a prompt only when the exact bytes match this user's trust record. A `carina-providers.lock` file or `.carina/` directory shipped in a repository cannot create that record. Without the record, the provider needs explicit consent like any other source. If the record exists but is unreadable or malformed, Carina fails before running the provider, reports that the verification record is unusable, and tells you to run `carina init`.

In CI, run `carina init` in the job or persist `~/.carina/trust/` together with `.carina/`; set `CARINA_TRUST_RECORD_DIR` when the CI cache uses another location. Provider credentials are covered in [AWS Credentials](/guides/aws-credentials/), and what a provider can and cannot do once installed in [Provider Sandbox](/guides/provider-sandbox/).

`source` takes one of three forms:

| Form | Example | Resolved from |
|------|---------|---------------|
| Registry | `carina-rs/awscc`, or `host/namespace/name` for another registry | The provider registry (default host `registry.carina-rs.dev`) |
| GitHub | `github.com/carina-rs/carina-provider-awscc` | The repository's GitHub Releases |
| Local file | `file:///path/to/provider.wasm` | A locally built component |

Instead of `version`, `revision` installs the build for a branch or tag. `version` only accepts a version constraint, so `version = 'main'` is an error.

With a registry source, the registry resolves the revision to the newest build it has for that branch or tag, so the build must be published there. The public registry serves releases only; branch builds are on the dev registry:

```crn
provider awscc {
  source   = 'registry-dev.carina-rs.dev/carina-rs/awscc'
  revision = 'main'
  region   = awscc.Region.ap_northeast_1
}
```

With a GitHub source, `revision` can also be a commit SHA and installs the CI build artifact for that commit. [Your First Provider](/providers/writing/getting-started/#use-it-from-github) describes which builds qualify. Resolving it calls the GitHub API, so it needs a token (`GITHUB_TOKEN`, or a logged-in `gh`). A registry source needs no token.

The two official AWS providers are:

| Provider | Source |
|----------|--------|
| AWSCC (Cloud Control API) | `carina-rs/awscc` (or `github.com/carina-rs/carina-provider-awscc`) |
| AWS (native SDK) | `carina-rs/aws` (or `github.com/carina-rs/carina-provider-aws`) |

### Building from source (optional)

If you need to build providers from source:

```bash
git clone https://github.com/carina-rs/carina-provider-awscc.git
cd carina-provider-awscc
cargo build -p carina-provider-awscc --target wasm32-wasip2 --release
```

The WASM component is at `target/wasm32-wasip2/release/carina-provider-awscc.wasm`.

### Building the AWS provider

```bash
git clone https://github.com/carina-rs/carina-provider-aws.git
cd carina-provider-aws
cargo build -p carina-provider-aws --target wasm32-wasip2 --release
```

The WASM component is at `target/wasm32-wasip2/release/carina-provider-aws.wasm`.

To use a locally built component, point `source` at it with a `file://` URL and run `carina init`:

```crn
provider aws {
  source = 'file:///path/to/carina-provider-aws/target/wasm32-wasip2/release/carina-provider-aws.wasm'
  region = aws.Region.ap_northeast_1
}
```

`carina init` asks for consent to the component's declared egress hosts and credential variable names, because a local file is never signature-checked. In a non-interactive run, name the source with `--accept-egress` and `--accept-credentials`, or set `CARINA_ACCEPT_EGRESS` and `CARINA_ACCEPT_CREDENTIALS`:

```bash
carina init --accept-egress /abs/path/carina-provider-aws.wasm \
  --accept-credentials /abs/path/carina-provider-aws.wasm
```

Re-run `carina init` after rebuilding the component so that commands use the new copy. An unchanged declaration keeps its consent; a changed one asks again. See [Provider egress consent](/reference/cli/init/#provider-egress-consent) and [Provider credential consent](/reference/cli/init/#provider-credential-consent).

## Shell completions

```bash
# Bash
carina completions bash > ~/.local/share/bash-completion/completions/carina

# Zsh
mkdir -p ~/.zfunc
carina completions zsh > ~/.zfunc/_carina
# Add to .zshrc: fpath=(~/.zfunc $fpath); autoload -Uz compinit; compinit

# Fish
carina completions fish > ~/.config/fish/completions/carina.fish
```

## Verify the installation

```bash
carina --help
```
