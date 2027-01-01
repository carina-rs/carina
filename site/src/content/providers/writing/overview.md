---
title: "Writing a Provider"
description: "What a Carina provider is: a WebAssembly component that receives typed create, read, update and delete requests from the host over a versioned WIT interface."
---

A provider teaches Carina how to manage one kind of infrastructure. The official providers include `carina-rs/aws` and `carina-rs/awscc` for AWS, and `carina-rs/github` for GitHub. Anyone can write another one with the same SDK they use.

This section covers writing a provider, building it, and using it from a local file or a GitHub repository. Publishing to the provider registry is not open to third parties yet; see [Publishing](/providers/writing/publishing/).

## What a provider is

A provider is a [WebAssembly component](https://component-model.bytecodealliance.org/) built for the `wasm32-wasip2` target. Carina (the host) loads it into a sandbox and calls it through the interface defined in [carina-plugin-wit](https://github.com/carina-rs/carina-plugin-wit). It exports one of two WIT worlds:

| World | Use it when |
|-------|-------------|
| `carina-provider` | The provider needs no network access. |
| `carina-provider-with-http` | The provider calls an HTTP API through `wasi:http` and declares the hosts it may reach. |

The `carina-plugin-sdk` crate defines a `CarinaProvider` trait and supplies bindings generated in Carina-owned crates from the SDK revision's WIT and binding generator. Its `export_provider!` macro connects those bindings to your implementation. Your provider needs no WIT submodule, `wit-bindgen` dependency, or direct dependency on the binding crates. The SDK re-exports the request and schema types from `carina-provider-protocol`.

`export_provider!(MyProvider)` exports `carina-provider`. To export `carina-provider-with-http`, declare every hostname the provider may contact:

```rust
carina_plugin_sdk::export_provider!(
    MyProvider,
    http,
    egress: ["api.example.com", "*.service.example.com"],
);
```

The SDK supplies the WASI imports. Its `carina_plugin_sdk::wasi_http::send_request` sends an `http::Request` through the host. Add a direct `wasi` dependency only if your own code calls WASI APIs.

The HTTP form embeds a versioned `carina:egress` custom section in the component. The declaration is mandatory. The host reads it from the exact bytes being loaded and permits only consented patterns:

- `api.example.com` matches exactly that host.
- `*.example.com` matches one label, such as `api.example.com`, but not `v1.api.example.com`.
- `**.example.com` matches one or more labels at any depth below `example.com`. It does not match `example.com` itself.

Wildcards are allowed only as the complete leftmost label and cannot sit directly above a public suffix. IP literals, localhost, metadata and link-local names, non-ASCII labels, empty labels, and labels longer than 63 bytes are rejected. DNS resolution is checked separately: loopback, unspecified, link-local, cloud metadata, private IPv4 and IPv6, and CGNAT addresses are denied for every provider, with no exception and no setting. A request whose host resolves to a private address fails with an error that names the resolved address and the private ranges; this happens, for example, when a VPC interface endpoint with private DNS answers for a service's host name. Requests must use `https://`: the host refuses a plain `http://` request before resolving or connecting, with an error that names the host.

A provider that needs credentials, such as an AWS provider, uses the same HTTP world. It declares the credentials as Secret attributes of its configuration and, optionally, default environment variable names; see [Declared secret defaults](#declared-secret-defaults). The host never resolves cloud credentials for a provider. See [AWS Credentials](/guides/aws-credentials/) for how the official AWS providers use this.

In native provider tests, validate declaration patterns with `carina_plugin_sdk::protocol::HostPattern::parse`.

`carina init` copies the normalized declaration into `carina-providers.lock`. A declaration from a remote provider whose verified signer belongs to the `carina-rs` organization is recorded without a prompt. Other providers require explicit consent; see [`carina init`](/reference/cli/init/#provider-egress-consent). Runtime operations fail closed when the record is absent or stale, while schema loading for `validate` and the LSP never receives network access.

### Non-Rust components

`wasm-tools` 1.246 does not have a command that adds an arbitrary custom section. Add the annotation to the language toolchain's core module in text form before wrapping it as a component:

```bash
# core.wasm: the language toolchain's core module output
wasm-tools print core.wasm > core.wat
# Insert this annotation before the module's final ")":
#   (@custom "carina:egress" "{\"version\":1,\"hosts\":[\"api.example.com\"]}")
wasm-tools parse core.wat -o core-with-egress.wasm
wasm-tools component embed carina-plugin-wit/wit --world carina-provider-with-http \
  core-with-egress.wasm -o embedded.wasm
wasm-tools component new embedded.wasm -o provider.wasm
```

For a toolchain that already emits a component, add the same annotation to its core module before `component new`. Do not run `wasm-tools strip` on the finished provider unless the command is configured to preserve `carina:egress`; both the default strip operation and `strip --all` remove the declaration, and an HTTP provider without it is rejected at load time.

## How the host calls a provider

When a command such as `carina plan` loads a provider, the host:

1. Calls `info` to get the provider's name and the protocol version it was built against, and rejects it if that version is not supported (see [Protocol version](#protocol-version)).
2. Calls `schemas` to get every resource type the provider manages. Schemas cross the boundary as JSON, and the host validates them when it decodes them, so a malformed schema fails at load, not halfway through an apply.
3. Validates the `provider` block's attributes against the types from `provider_config_attribute_types`, then calls `validate_config` for checks the types cannot express, and `initialize` once for each `provider` block, with that block's configuration.
4. Calls `call_function` for each [provider function](/providers/writing/schemas/#secret-returning-functions) the configuration uses, after `initialize`, during `plan`, `apply` and saved-plan verification.
5. Calls `read`, `create`, `update` and `delete` as the plan requires.

## The provider executes; Carina decides

Carina computes the plan itself: it compares the configuration with state and with what `read` returns, and turns the difference into effects. A provider never decides what should change. It receives one typed request per operation and carries it out:

| Operation | The provider receives |
|-----------|----------------------|
| `read` | The resource's identifier. It returns `NotFound`, or `Found` with the current attributes. |
| `create` | The desired resource with resolved attribute values. |
| `update` | The identifier, the last persisted state (`from`), and a patch. |
| `delete` | The identifier and Carina's directives for the resource. |

The identifier is the provider's own name for the resource, such as a cloud ID. A provider returns it from `create` and receives it on every later call. It is never empty: the type that carries it, `AppliedIdentifier`, cannot be built from an empty string.

An update never receives the full desired resource. It receives a patch, a list of operations on top-level attributes:

| Patch op | Meaning |
|----------|---------|
| `Add` | The attribute was not set and now has a value. |
| `Replace` | The attribute's value changed. |
| `Remove` | The attribute was removed from the configuration. |
| `Reassert` | A write-only attribute that has not changed, sent again because the API cannot read it back and the update would otherwise drop it. |

The patch is the whole update. A provider must not change any attribute the patch does not mention.

A write-only attribute (one the API accepts but never returns, such as a password) still gets `Add`, `Replace` and `Remove` when its value changes: Carina records which write-only values it last sent and compares the configuration with that record. `Reassert` is different. It carries a write-only attribute whose value has not changed, and Carina adds it only to an update that something else already caused.

## Short calls; the host waits

Every call must return quickly. The host stops a call whose WebAssembly code has computed for more than 30 seconds in total (time spent waiting in host I/O, such as an HTTP request or a clock sleep, does not count), stops any call that is still running 60 minutes after it began, and limits each HTTP request's connect, first-byte and between-bytes waits to 30 seconds each. A stopped call also breaks that provider instance, so its later calls in the same run fail. A provider never sleeps or polls inside a call. When a create or update has not finished, the provider returns a pending result that carries a token it defines, an `operation` or `read-back` phase, and a hint for when to ask again. Delete pending is phase-less because delete has no post-apply read-back. The host then calls `poll_create`, `poll_update` or `poll_delete` with the original request and that token, until the operation finishes or the resource's time budget (15 minutes by default) runs out.

Post-create and post-update reads have a separate host-owned budget. It starts at the first `read-back` pending result, defaults to two minutes, and is clipped to the operation's original deadline, so it never extends the operation. A resource schema can set a non-zero `operation_config.read_back.timeout_secs`. The host marks the one poll at the active deadline as `final-attempt` in `poll_create`, `resume_create`, and `poll_update`. The phase of the continuation sent that request controls the result: pending after a final attempt sent to an `operation` continuation is over budget, even if the response moves to `read-back`; pending in either phase after a final attempt sent to a `read-back` continuation is a protocol violation. Returning from `read-back` to `operation` at any time is also a violation. Do not put attempt counters in a read-back token—the host owns the deadline and finality.

A pending create is also saved in state. If Carina is interrupted, the next apply calls `resume_create` with the saved token instead of creating the resource again. The token is stored and passed around, so it must hold only what the provider needs to find the operation again, never request values or secrets. State retains the token and identifier but no poll scheduling metadata, so the host sends `operating` on the first resume call. A saved read-back token with an identifier can resume from a fresh provider instance through an identifier-bearing handle. Its next pending or preserved result reports read-back progress. SDK dispatch rejects only a backward transition: host progress is read-back while the token is operation-phase. For create poll and resume this returns `unchanged` and keeps the previous continuation; update decoding rejects the same backward pairing. An identifier-less read-back token ends create polling with `READ_BACK_WITHOUT_IDENTIFIER`.

Create results go through a typestate in the SDK, so a provider must say what it knows. There is no conversion from a plain error into a create result; every failure has to be classified:

- `not-created` is produced from an unissued attempt and means nothing was created: no request left the provider, or the cloud rejected it without creating anything. Unissued means no identifier has been reported; a request may already have been sent. Carina keeps no record of the resource.
- If the request may have reached the API but you have no identifier (a timeout, or a server error with no ID), return `pending` with an operation payload and settle it in `poll_create`. When a usable continuation also has an error to report, return `preserve`. Carina keeps the attempt and the error.
- Call `issued` as soon as the provider reports the resource's identifier. An `IssuedCreate` can then end or transition through `succeeded`, `partial`, `identifier_reported`, `no_resource`, `pending`, `preserve`, or `canonicalize`; only an explicit `no_resource` leaves no record. `canonicalize` replaces the provisional identifier and returns a finishing handle that cannot go back to pending.
- `identifier_reported` returns the `identifier-reported` wire verdict with the identifier and a read-back observation. The observation may find the resource, return not found, or fail; the identifier alone does not prove the resource exists.
- `no_resource` returns the `no-resource` wire verdict: the provider knows no cloud resource remains, so Carina keeps no record of it. If the resource may still exist, report it with `identifier_reported` instead.

Create and update tokens implement `PhasedToken` with an associated operation payload `type Operation`, an infallible `from_operation`, a consuming `into_operation`, and a borrowed `operation` view. The default `phase()` derives `Operation` from `Some` and `ReadBack` from `None`; providers do not write a second phase match. Identifier-bearing `pending` and `preserve` accept the full token. Handles without an identifier take `T::Operation` directly, and `Poll::Unissued` / `Resume::Unissued` carry that payload. Provider code constructs operation payloads without a fallible wrapper; only SDK dispatch narrows host tokens. Updates use `Pending::new(token, poll_after_secs)` and derive their phase through `Pending::phase()`. `Never` implements the trait for providers that never defer an operation.

For a token type `T: PhasedToken`, the continuation signatures are:

| Handle | `pending` | `preserve` |
|--------|-----------|------------|
| `CreateAttempt` | `(T::Operation, Sent, u32) -> CreateStep<T>` | `(T::Operation, Sent, u32, ProviderError) -> CreateVerdict<T>` |
| `PollAttempt` | `(T::Operation, u32) -> CreateStep<T>` | `(T::Operation, u32, ProviderError) -> PollVerdict<T>` |
| `ResumeAttempt` | `(T::Operation, u32) -> ResumeStep<T>` | `(T::Operation, u32, ProviderError) -> ResumeVerdict<T>` |
| `IssuedCreate` | `(T, u32) -> CreateStep<T>` | `(T, u32, ProviderError) -> CreateVerdict<T>` |
| `ResumedCreate` | `(T, u32) -> ResumeStep<T>` | `(T, u32, ProviderError) -> ResumeVerdict<T>` |

Each method consumes its handle. The `u32` is the poll delay in seconds.

## The sandbox

A provider runs with no filesystem access. It sees only the `HOME` and `RUST_LOG` environment variables. Credential variables reach a provider only as declared Secret configuration attributes, never through its environment.

Guest stdout and stderr are discarded. Use the SDK's typed `ProviderDiagnostics` channel for warnings and other diagnostics. `CARINA_WASI_HTTP_TRACE=1` is a host-only option: it enables redacted typed HTTP traces in host output and is never forwarded to the guest.

For a remote provider, the host hashes the bytes being loaded and looks for that SHA-256 and canonical source in a user-owned record under `~/.carina/trust/`, written by this user's `carina init`. Registry records are written only after the registry signature verifies. Only a record whose current signer pin belongs to the `carina-rs` organization grants egress and credential consent without a prompt. A missing record, an unsigned source (such as a GitHub source, including one under `github.com/carina-rs/`) or a local file needs explicit consent at `carina init`. An existing but unreadable or malformed record is a load error that tells the user to run `carina init`. A `carina-providers.lock` file or `.carina/` directory shipped in a repository cannot create a record. In CI, run `carina init` or persist the trust directory (`CARINA_TRUST_RECORD_DIR` can relocate it).

A local `file://` build needs explicit egress and credential consent at `carina init`, given at the prompt or with `--accept-egress` / `--accept-credentials` (`CARINA_ACCEPT_EGRESS` / `CARINA_ACCEPT_CREDENTIALS`). Declare ordinary settings as Public attributes of the `provider` block. Declare service credentials as Secret attributes, supplied by direct `env("NAME")` or consented defaults. The host masks config secrets before callbacks; they never enter the guest environment. `secret()` remain validation errors in provider configuration. For sensitive resource inputs, users write `secret(env('NAME'))` directly at the resource attribute or a literal map/struct field along its literal path; see the [security function reference](/reference/dsl/built-in-functions/#secret).

Cloud metadata addresses are withheld from every provider. Only Carina's own S3 state backend uses the AWS default credential chain, which may include ECS or EC2 metadata; those endpoints and credentials are never exposed to providers.

See [Provider Sandbox](/guides/provider-sandbox/) for what these limits protect against and what they do not.

## Protocol version

Carina v0.21.0, v0.22.0, v0.23.0, v0.23.1, v0.24.0, v0.25.0, v0.26.0, v0.27.0 and v0.28.0 speak protocol 30 and require at least 30, using WIT package 0.5.0. Protocol 30 removes the AWS credential interfaces and adds provider functions; every schema must carry a `functions` list. Carina v0.20.0 speaks protocol 29 and requires at least 29, using WIT package 0.4.0. Carina v0.14.0, v0.14.1, v0.15.0, v0.16.0, v0.17.0, v0.18.0 and v0.19.0 speak protocol 28 and require at least 28, using WIT package 0.3.0. Protocol 28 carries a required exclusive error retryability class; message, cause and code never change that verdict. Protocol 27 requires separate identity and member constraint records for refined String and Int, and protocol 26 requires typed input-rule conditions and Struct-local rules. Released Carina v0.13.0 and v0.13.1 speak version 24. The SDK records the version it was built with in the provider's `info` response, so you do not set it yourself. Carina v0.12.0 and v0.12.1 speak version 23; v0.11.0 speaks version 21; v0.10.0 speaks version 19; v0.7.0 through v0.9.0 speak version 12. Protocol 24 requires [explicit pattern match modes, with reasons containing visible text for substring exceptions](/providers/writing/schemas/#attribute-types). Protocol 23 requires an `input_rules` array on every resource schema, `[]` when none are declared. Protocol 22 adds an optional entry-count bound to map attribute types. Protocol 21 requires provider-wide identity assignability declarations in the schema envelope and the SDK's `assignability_edges` method, including explicit empty collections. Protocol 25 introduced typed diagnostics and credential registration; older WIT packages are rejected before linking. Providers built for protocol 29 or earlier must rebuild against the current SDK.

Protocol 26 introduced required `InputRule.condition` and Struct `input_rules` arrays to the protocol-25 diagnostics contract, retaining WIT 0.2.0. CreateOnly input-rule violations are validate/LSP warnings with `(rejected if this resource is created)` wording and plan errors only at create-capable sites; EveryWrite violations remain errors. Protocol 27 adds separate identity/member layers for String and Int. Carina v0.14.0, v0.14.1, v0.15.0, v0.16.0, v0.17.0, v0.18.0 and v0.19.0 require the matching protocol-28 SDK; v0.13.1 remains protocol 24/24. Schema fingerprint encoding stays v13.

When the versions do not match, the host refuses to load the provider and tells you which side to update: rebuild the provider against the current SDK, or upgrade Carina. [docs/protocol.md](https://github.com/carina-rs/carina/blob/main/docs/protocol.md) records what each version changed, and [Versioning and Compatibility](/providers/writing/versioning/) explains what to do when the version changes.

## Next steps

[Your First Provider](/providers/writing/getting-started/) builds a small provider and uses it from a configuration.

## Declared secret defaults

Any provider world can add ordered default names to `export_provider!`:

```rust
carina_plugin_sdk::export_provider!(
    WidgetProvider, http, egress: ["api.example.com"],
    credentials: { api_token: ["ACME_TOKEN", "ACME_TOKEN_FALLBACK"] },
);
```

Declare `api_token` Secret in the configuration schema. The SDK embeds a version-1
`carina:credentials` section; preserve it when processing the component. Init reads
bytes without guest execution and records source/declaration consent in lock 6.
Adding, removing or reordering candidates requires renewed consent. Credential
consent is independent of egress; see [init](/reference/cli/init/#provider-credential-consent).

## Generic secret registration

The current SDK uses WIT `carina:provider@0.5.0` and protocol 30. Register a secret
with `ProviderDiagnostics::register_secret(SecretMaterial::new(value))` to obtain
an opaque `RegisteredSecret`. Its `authorize_bearer` and `authorize_header` methods
create `RegisteredRequest` values for the buffered WASI HTTP transport. Registration
is required for provider-created secrets and harmless for config secrets already
masked by the host. No service-specific trust class or environment allowlist is
needed; remote providers signed by the `carina-rs` organization receive consent without a prompt.
