---
title: "Provider Sandbox"
description: "What the WebAssembly sandbox around a provider prevents, what it does not prevent once a provider holds credentials, and how to limit what a provider can do."
---

Every installed provider runs inside Carina as a WebAssembly component. Carina gives it only the inputs it needs to talk to its service, so a provider cannot reach the rest of your machine. A provider that is given cloud credentials can still use them while it runs, though, and the sandbox does not limit what it does with them. This page describes both sides and what you can do about the second.

## What a provider cannot do

These limits apply to every provider, whatever its source, and cannot be relaxed by configuration:

- **Environment.** A provider sees only the `HOME` and `RUST_LOG` environment variables. Other variables, including `AWS_*`, `GITHUB_TOKEN` and CI variables, are not visible to it. Credential values reach a provider only as configuration, as described under Credentials below.
- **Files.** A provider has no access to the filesystem. It cannot read your configuration directory, state files, `~/.aws`, SSH keys or anything else on disk. Carina sends it the configuration and state of the resources it manages, and nothing else.
- **Sockets.** Carina does not give providers raw TCP or UDP sockets. A provider can reach the network only through HTTP requests that Carina sends for it.
- **Output.** Anything a provider writes to standard output or standard error is discarded. Messages reach you only through Carina's diagnostics, where registered secret values are masked.
- **Destinations.** Carina sends a request only when its host name matches one of the host patterns the provider declares and you have consented to at `carina init` (see [Provider egress consent](/reference/cli/init/#provider-egress-consent)). A request to an IP address written directly is refused. After the host name is resolved, Carina refuses the request if any resolved address is a cloud metadata address, loopback, unspecified, link-local, private (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`) or CGNAT (`100.64.0.0/10`). This keeps providers away from your local network and from instance metadata credentials.
- **Encryption.** Carina sends provider requests only over HTTPS. A request for a plain `http://` URL is refused before any name lookup or connection, with an error that names the host and says TLS is required.
- **Credentials.** A provider receives credentials only for the configuration attributes it declares as secret, read from the environment variables it declares and you have consented to at `carina init` (see [Provider credential consent](/reference/cli/init/#provider-credential-consent)), or from variables you name yourself with `env(...)` in its provider block. Unless you name a variable with `env(...)`, the AWS providers therefore never see a GitHub token, and the GitHub provider never sees AWS keys.

Carina's state backends (S3 and GitHub) are not providers. Carina reads and writes state with its own clients, and their credentials are never passed to providers.

## How a provider build is checked

What runs as a provider depends on where it comes from:

- **Registry.** For a provider installed from the registry, such as `source = 'carina-rs/aws'`, `carina init` verifies the signature the registry publishes for the version before installing it (the `carina-rs` releases are signed). The signature names the GitHub organization, repository and release workflow that built the artifact. Once the lock has recorded a signed version of a provider, `init` refuses an unsigned one. When the signer belongs to the `carina-rs` organization, `init` records egress and credential consent without asking. At run time that consent applies only when your own trust record under `~/.carina/trust/`, written by `carina init` on your machine, matches the installed bytes; a lock file or `.carina/` directory committed to a repository cannot create it. A registry provider that is unsigned, or signed outside `carina-rs`, needs explicit consent like a GitHub source.
- **GitHub.** A provider taken directly from a GitHub release, such as `github.com/carina-rs/carina-provider-aws`, is not signature-checked, even when the repository belongs to `carina-rs`. `init` shows its declared hosts and credential variables and asks for consent.
- **Local file.** A `file://` build is never signature-checked, so it always needs explicit consent: `init` asks when it first sees the build's declaration and whenever that declaration changes, unless you pass `--accept-egress` / `--accept-credentials`.

For a remote provider, `carina-providers.lock` records the artifact's SHA-256, and `validate`, `plan` and `apply` check the installed copy against it before loading it, so the contents of a version already in the lock cannot be swapped. See [Installation](/getting-started/installation/) and [`carina init`](/reference/cli/init/) for the details.

## What the sandbox does not protect against

The sandbox limits what a provider can reach. It does not decide whether a provider is honest. A provider that you run and give credentials to is trusted with those credentials.

**It can use the credentials while it runs.** The AWS providers receive the access key ID, secret access key and session token as plain values and sign requests themselves. When a provider block sets `assume_role`, the provider calls STS itself and holds the assumed-role keys as well. A malicious or compromised build can call any API those credentials allow, for example creating IAM users or roles that outlast the run, or returning false results to `plan`. Carina cannot tell such calls apart from the provider's normal work.

**It can send data to any host its consented patterns admit.** The host check matches host names, not accounts. The AWS providers declare `**.amazonaws.com` and `**.amazonaws.com.cn`, which admit every AWS endpoint, including endpoints and buckets that belong to other AWS accounts. A malicious AWS provider build could send the credentials it holds, or data it read, to such an endpoint without leaving the consented patterns.

**Masking covers display only.** Registered secret values are masked in diagnostics and logs. Carina does not inspect the bodies of the HTTP requests a provider sends.

**A new signed release gets consent without a prompt.** If a provider's repository or release workflow were compromised, a release it published would carry a valid signature. When you upgrade to it, `init` records its declared hosts and credential variables without asking. It prints the hosts that were added or removed and the credential variables that changed, but it does not stop. Once `init` has finished, the change remains visible only in the diff of `carina-providers.lock`.

## What to do

- **Install signed builds from the registry.** Use a registry source such as `carina-rs/aws` rather than a GitHub or local source, so that the build must carry a valid signature from a `carina-rs` release workflow before it runs.
- **Give temporary, least-privilege credentials.** Prefer role sessions (for example through OIDC in CI, or `aws-vault exec`) over long-lived access keys, so that stolen keys expire. Grant each run only the permissions it needs; for example, give the job that runs `plan` a role that can only read. Set `allowed_account_ids` on AWS provider blocks so that a run with keys for the wrong account stops when the provider initializes. This check runs inside the provider, so it guards against mistakes, not against a malicious build. See [AWS Credentials](/guides/aws-credentials/).
- **Read the consent prompt at `carina init`.** For any provider not signed by the `carina-rs` organization, such as a GitHub or local source, `init` lists the hosts and environment variables the provider will receive. Check that they match what the provider needs, and be wary of broad `**.` patterns or credential variables it should not need.
- **Review lock file changes.** Treat a change to `carina-providers.lock` like a change to code. Whenever a provider version changes, check the recorded egress hosts (`[provider.egress]`) and credential variables (`[provider.credentials]`) in the diff, along with the new version, source and SHA-256, before merging. For a provider signed by the `carina-rs` organization, this diff is where a changed declaration shows, because `init` records it without asking. Run `carina init --locked` in CI: it never writes the lock or prompts, and fails when the committed lock does not cover every provider and its egress and credential declarations.
