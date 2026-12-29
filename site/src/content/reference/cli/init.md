---
title: init
---

Resolve and download the provider plugins declared in the directory's `.crn` files. Carina caches WASM plugin binaries locally and writes a lock file so subsequent runs use the same versions.

`init` also owns the backend lock (`carina-backend.lock`). It records which backend the directory was last initialized against, and is the single command that migrates state when the configured backend changes.

`init` checks the syntax of every immediate `.crn` file and reads provider loading attributes (`source`, `version`, and `revision`) as string literals. It evaluates backend attributes and the lets and functions they reference, including sibling files. As in `validate`, a function body or parameter default sees only its parameters, its own local lets and other functions, not top-level lets. Ordinary provider attributes, resource values, exports, module arguments, and unrelated lets and functions are left unevaluated. Module directories and upstream state are not loaded.

Backend values must be public and known before apply. References to resources, reads, upstream exports, module outputs, or named provider instances are rejected before provider resolution or lock creation. Duplicate declarations and forbidden `secret()` positions are checked throughout the backend's syntactic reference closure, including unselected branches and optional function defaults. Direct `secret()` calls in provider or backend configuration are also rejected.

## Usage

```bash
carina init [OPTIONS] [PATH]
```

**PATH** defaults to `.` (current directory). It must be a directory containing one or more `.crn` files.

## Provider Verification

Every installed or cached remote provider artifact is checked against the SHA-256 recorded in `carina-providers.lock`, and `validate`, `plan` and `apply` check the installed copy again before loading it. If a cached copy does not match, `init` stops without changing the lock file, removes the mismatched copy, and asks you to run `carina init` again to download a verified one. If a freshly downloaded artifact does not match the pin, `init` stops without installing the artifact or changing the provider's pin. A cached artifact that has no lock entry is never trusted; `init` downloads it from the origin instead. A `file://` provider is loaded from the copy installed by `init`; its recorded SHA-256 is informational for egress consent, which remains bound to the source path and declaration.

For a provider pinned to a published version, that mismatch means the origin changed the artifact after you pinned it. A published version must never change, so do not proceed with it. Check with the provider's publisher. To move on, set `version` to another, newer release and run `carina init --upgrade`. For a registry provider selected with `revision`, run `carina init --upgrade` once the publisher has published a new build, or set `revision` to another branch or tag. Keep the provider's lock entry: for a registry provider it holds the [verification records](#--upgrade) that the new version is checked against.

The same applies when the registry itself reports another checksum for the pinned version. If only the downloaded bytes differ from the registry's checksum, run `carina init` once more first, in case the transfer was damaged. A provider taken from GitHub by `revision` follows different rules; see [Your First Provider](/providers/writing/getting-started/#use-it-from-github).

For every remote provider, `init` also records the verified artifact for the current user under `~/.carina/trust/` (override with `CARINA_TRUST_RECORD_DIR`). Cached copies are reused only when this record exists, so the first `init` after upgrading Carina may download remote providers again. A provider signed by the `carina-rs` organization receives consent without a prompt only when this record matches the installed bytes. See [Installation](/getting-started/installation/) for details.

Concurrent `carina init` runs in the same project are serialized: a second run waits and prints `Waiting for provider install lock at <path> (held by another carina process)...`.

## Provider egress consent

An HTTP provider embeds the hostname patterns it may contact in its WASM component. `init` validates the declaration from the exact installed bytes and records the normalized, sorted hosts under `[provider.egress]` in `carina-providers.lock`.

For a remote provider whose verified signer belongs to the `carina-rs` organization, the signature is enough to record a new or changed declaration without prompting. For a local or other provider, `init` displays the declaration and asks `y/N` on a terminal. In a non-interactive process it fails unless the source is named by the repeatable `--accept-egress <SOURCE>` option or `CARINA_ACCEPT_EGRESS`.

Consent belongs to the canonical source and declaration, not to the provider block's configured name. When explicitly consented hosts are unchanged across a new build of the same source, `init` prints `egress hosts unchanged` and carries the consent forward. When they change, it displays the added and removed patterns and asks again. A `**.` pattern is called out because it permits a host at any depth below its suffix.

Plan, apply, and destroy refuse to create runtime provider instances when the lock has no matching consent record and tell you to run `carina init`. After rebuilding a `file://` provider, run `carina init` so runtime commands use the newly installed copy. On that init, an unchanged declaration carries consent forward without a prompt, while a changed declaration shows the diff and asks again. `validate` and the LSP validate the section but use a schema-only instance with no network access, so they do not require consent.

## Flags

### `--upgrade`

Re-resolve all provider versions from the constraints in `providers.crn`, ignoring any pinned versions in the existing lock file. Use when you want to pull in newer provider releases that satisfy your constraints.

`--upgrade` adds or updates entries for the providers you declare; it does not remove the others. If you change a provider's `source`, or remove a provider, its old entry and the old registry's host record stay in `carina-providers.lock`. This is intended, and the extra entries do not affect the providers you still declare.

For a registry provider, the old entry holds verification records: the listing `sequence`, the versions reported as yanked, whether `valid_until` and a signature were present, and the signer identity. The host record holds the registry's pinned discovery values. If you declare that source again, `init` checks the registry against these records and refuses one that rolled its `sequence` back, dropped a yank flag, `valid_until` or a signature, changed its signer, or changed a pinned discovery value. Without the records, the source would be a first contact and none of this would be noticed.

Do not delete the old entries, or the lock file, to tidy up. The [`carina providers`](/reference/cli/providers/) subcommands reset the `sequence`, the signer identity or the discovery pin after a legitimate change, each without touching the other records. The other records have no reset; see [Operator recovery operations](/reference/registry/protocol/#operator-recovery-operations) in the registry protocol.

### `--locked`

Require the lock file to match `providers.crn` exactly. Errors if any declared provider or current egress declaration is missing from the lock file. The command never writes the lock or prompts. Intended for CI, similar to `cargo --locked`.

Carina reads and writes only provider lock format 6. Formats 1–5, GitHub entries without an exact release tag and asset ID or revision artifact ID, and legacy signer pins are rejected in every mode. This also applies when no provider is declared: `init` still reads an existing lock file, without changing it, and fails with the same lock error as `validate`. If there is no lock file, it does not create one.

For a format-5 lock, run `carina init [path]` with Carina v0.21.0, the last release that reads format 5, to rewrite it as format 6, then upgrade. It rewrites the lock when the project declares a provider that init resolves.

If the project declares no provider to install, v0.21.0 leaves the file unchanged. What to do depends on what the file holds:

- If it contains nothing but the `version` line, you can delete it. `carina init [path]` writes a new lock once the project declares a provider to install.
- Otherwise it still holds records of providers the project used to declare, so keep it. Declare one provider temporarily, run `carina init [path]` with Carina v0.21.0, then remove the declaration. Any provider that init resolves will do, including a `file://` one. This rewrites the file as format 6 and keeps the existing records. The entry of the temporary provider stays in the lock as well; leave it there.

For formats 1–4, first run `carina init [path]` with Carina v0.15.0. If it requires a recovery command such as `providers repin-discovery` or `providers repin-identity`, run that command with v0.15.0 first, then run `carina init [path]` again. This writes format 5, so next run `carina init [path]` with Carina v0.21.0 to rewrite it as format 6 before using the current Carina.

`--upgrade` and `--locked` are mutually exclusive. `--accept-egress` and `--accept-credentials` also conflict with `--locked`.

### `--accept-egress <SOURCE>`

Give non-interactive `carina init` explicit consent to record one provider source's declared egress hosts. The flag is repeatable and matches the canonical source, never the configured provider name. A relative `file://` value is resolved from the directory containing `carina-providers.lock`; an absolute `file://` value is normalized into that same lock-directory-relative coordinate system. Use the canonical registry or GitHub source for a remote provider:

```bash
carina init --accept-egress /abs/path/provider.wasm
carina init --accept-egress github.com/example/carina-provider-example
```

Two configured provider blocks that share a source share one consent record. The option does not widen a provider's declaration and is rejected together with `--locked`.

`CARINA_ACCEPT_EGRESS` supplies the same sources as a comma-separated list. Whitespace around entries is ignored, and `file://` sources can be used directly:

```bash
export CARINA_ACCEPT_EGRESS='file:///abs/path/one.wasm, file:///abs/path/two.wasm'
carina init
```

The consent is written to `[provider.egress]` in `carina-providers.lock`; the option and environment variable themselves are not persisted.

### `--migrate-state`

Migrate the state file when the configured backend differs from the one
recorded in `carina-backend.lock`. This covers backend changes such as
moving from local state to a remote backend, or changing the
`backend s3 { key = ... }` value during a directory refactor.

Without this flag, a backend change is a warning, not a hard error:
`carina init` still resolves provider plugins and exits successfully, but
it leaves `carina-backend.lock` unchanged and points you at
`--migrate-state`. Project-backed readers (`plan`, `state list`, `state show`,
`state lookup`, `export`, and `upstream_state` consumers) also warn and read
state from the old backend recorded in the lock. This keeps inspection and
PR-time plans accurate across backend-key changes. Explicit `--state-url`
reads bypass project backend selection. `apply`, `destroy`, and `state
refresh` refuse until state migration is explicit.

With the flag, `init` reads the state from the locked (old) backend,
writes it to the configured backend, and verifies the copy. It then
rewrites `carina-backend.lock` to the new address — this is the commit
point. The old source is only touched *after* the lock is rewritten, so
an interrupted migration is always recoverable: a crash before the
commit leaves the lock and the untouched source both describing the old
backend (a re-run retries the whole migration), and a crash after the
commit leaves the lock describing the new, verified state (a re-run is a
no-op).

- **local source** (local → remote, or a local → local path change such
  as a directory rename): the old local state file is deleted after a
  verified copy.
- **remote source** (remote → remote): the old object is **kept** as a
  recoverable backup; remove it manually once you have confirmed the new
  backend.

### `--force`

When migrating, overwrite a target backend that already contains a
*different* state (different lineage, or any resources). Without
`--force`, a populated target aborts the migration loudly so a
mistargeted backend cannot silently clobber live state. Requires
`--migrate-state`; passing `--force` alone is a usage error.

## Examples

Download providers for the current directory:

```bash
carina init
```

Upgrade all providers to the latest versions allowed by the constraints:

```bash
carina init --upgrade
```

Verify the lock file is up to date in CI:

```bash
carina init --locked
```

Migrate state after changing the backend (e.g. a directory refactor that
changes the `backend s3 { key }`):

```bash
carina init --migrate-state
```

Migrate and replace a stale state already present at the new backend:

```bash
carina init --migrate-state --force
```

## Provider credential consent

A provider may declare default environment variable names for its secret configuration
attributes. Init reads these names from the component bytes without running the provider
or reading environment values. Other than remote providers whose verified signer belongs
to the `carina-rs` organization, each source needs consent, including a GitHub source
under `github.com/carina-rs/`, which is not signature-checked: init displays the attribute and ordered candidates, then asks
`Allow? [y/N]` on a terminal. Refusal leaves the existing provider lock intact.

Use repeatable `--accept-credentials <SOURCE>` or comma-separated
`CARINA_ACCEPT_CREDENTIALS` in non-interactive runs. Source and relative file-path
matching follow `--accept-egress`, but the two permissions are independent:

```sh
carina init --accept-credentials github.com/example/carina-provider-example
CARINA_ACCEPT_CREDENTIALS='file://provider.wasm,example/provider' carina init
```

The lock records names only:

```toml
version = 6

[[provider]]
name = "example"
source = "file://provider.wasm"
mode = "file"
sha256 = "..."

[provider.credentials]
consent = "explicit"
attributes = { api_token = ["ACME_TOKEN", "ACME_TOKEN_FALLBACK"] }
```

Adding, removing or reordering candidates in a nonempty declaration requires renewed
consent; init displays the previous and current names. When the declaration becomes
empty, init displays the removed names and removes the credential record without
prompting, including in non-interactive runs. Runtime commands reject a stale record
until init updates the lock. An unchanged declaration reuses consent. When two
sources name the same variable, init adds `(also read by SOURCE)` and still requires
each source's consent. Named instances share their source's consent, while an authored
`env("NAME")` selects its own variable without additional consent.

`init --locked` verifies the exact declaration and never prompts or accepts changed
permissions from the environment. Provider locks older than format 6 are rejected.
A provider declaring defaults requires init consent when its format-6 lock has no
matching credential record. Live and saved apply refuse missing or stale consent
and direct the user to init.
