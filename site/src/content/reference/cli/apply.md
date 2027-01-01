---
title: apply
---

Apply changes to reach the desired infrastructure state. Carina generates a plan, displays it for review, and then executes the effects after confirmation.

## Usage

```bash
carina apply [OPTIONS] [PATH]
```

**PATH** defaults to `.` (current directory). It must be either a directory containing one or more `.crn` files, or a saved plan file written by `carina plan --out` (any path that is not a directory is treated as a saved plan).

## Flags

### `--auto-approve`

Skip the interactive confirmation prompt and apply changes immediately. Use with caution.

```bash
carina apply --auto-approve
```

### `--lock <BOOL>`

Enable or disable state locking during apply. Defaults to `true`.

When locking is enabled, Carina acquires a lock on the state backend before applying changes. This prevents concurrent modifications from corrupting state.

```bash
carina apply --lock=false
```

### `--parallelism <N>`

Maximum number of effects executed concurrently. Defaults to `8`. Preparatory refresh and data-source reads have a separate concurrency limit of `5`.

```bash
carina apply --parallelism=2
```

## Applying a Saved Plan

You can apply a previously saved plan file (created with `carina plan --out`):

```bash
carina plan --out plan.json
carina apply plan.json
```

When applying a saved plan, Carina checks the state lineage and serial number against the current state to detect drift since the plan was created.

Every object the plan deletes must still be recorded in state where the plan found it. Otherwise nothing is changed, and Carina asks for a new plan. This also applies to a plan that was already applied in part: if it deleted one resource and then failed to create another, run `carina plan --out` again and apply the new plan to create the missing one.

A saved plan also records the providers it was computed with: for each provider, the SHA-256 of its WebAssembly component with its locked source and version (or `file` for a `file://` source), and a fingerprint of the schema of every resource type the plan touches. `carina apply <plan>` loads the providers named in the plan and compares both before it reads any resource or runs any effect. If a provider was re-installed or rebuilt since the plan was made (for example after `carina init --upgrade`, with a different lock file, or after rebuilding a `file://` component), or a resource type's schema changed, apply stops with `Provider artifact mismatch` or `Provider schema mismatch` and shows the `carina plan --out` command to re-run.

Saved plans are tied to the plan-file format of the Carina version that wrote them. A plan written by another version is rejected with `Unsupported plan file version`; create it again with `carina plan --out`.

The current saved-plan format is `56`, superseding `55`. Its contents are
the same as format 55; the number changed so that plans saved before Carina
rejected a `moved` or `import` to an undeclared destination, or two `import`
blocks for one destination, cannot be applied. Plans saved by older releases
must be re-planned. The format does not record provider reference scopes. It
records value dependency routes through waits so replay preserves consumer
placement. It omits
generated replacement naming metadata and retains evidence of waits satisfied by unchanged
targets so their consumers can be scheduled, module output reference hints for
replacement cascades and child moves and imports in deferred templates, with
non-empty dependent lists ordered by system identity. It retains quoted condition
string literals,
`require` messages, and wait RHS strings checked for interpolation during decoding.
It retains v13 schema
fingerprints and identity/member constraint layers. It retains replacement
history and dependency requirements so apply can
revalidate replacement order against each target's schema. It also retains
typed secret expressions, the absolute source locator and canonical source
identity, resolved lifecycle directive values and per-element loop expressions,
and carries complete resolved dependency addresses. State reads accept v23 and
convert v21/v22 on read; see [State format upgrades](/guides/state-management/#state-format-upgrades) for
rewriting older state. Older plans must be regenerated.

Invalid condition literals, `require` messages, and wait operands are rejected
before effects run. The error includes a replan command naming the saved-plan
file and its recorded project directory, with paths quoted when needed. Use
that command even when applying from a different working directory.

When a saved plan contains secret placeholders, Carina also re-reads and
evaluates the configuration from the source directory recorded in the plan.
New saved secret hashes are PHC strings that embed their random salt and
Argon2id parameters; an unchanged secret may reuse the exact digest and salt
already in state. Upgraded pre-v12 values use the self-contained
`argon2-legacy` form until a plaintext write replaces them with PHC. Carina
verifies the re-evaluated scalar resource input against the digest, including
literal map/struct fields and resource attributes in deferred templates.
Public provider configuration keeps its recorded values. The provider then
receives the rehydrated plaintext, while state stores the exact digest carried
by the plan placeholder. If a secret changed or can no longer be found, apply stops
before planned provider mutations and asks you to run
`carina plan --out` again. Data-source cleanup may already have been persisted under the lock.
A secret authored at a resource attribute inside a module is matched to that
module instance by the call's position in the source, not by its name. Apply therefore also
stops if such a call has moved since the plan was made, for example when a line
was added above it or its file was renamed. The error names the call's file and
line. Saved-plan verification may perform additional
provider reads, including reads for resources scheduled for deletion. A saved
plan without secret placeholders does not revalidate unrelated source
configuration.

The same [authored-position restrictions](/reference/dsl/built-in-functions/#secret)
apply to live and saved plans. A map/list payload whose type was unresolved at
validation is rejected when planning resolves it, before either apply route
can dispatch a provider mutation.

Before applying either a live configuration or a saved plan, Carina also
checks the current project backend against `carina-backend.lock`. If the
backend changed, apply refuses and points at
`carina init --migrate-state`; this prevents silently writing state to
the new backend before migration is explicit. Saved-plan apply re-loads
the project's current `.crn` files from the plan's recorded source path
before running the same gate.
Carina also rejects a saved plan whose backend configuration differs
from the project's current `backend.crn`; re-run `carina plan` to
produce a fresh saved plan.

## Confirmation Flow

When `--auto-approve` is not set, Carina follows this flow:

1. Refreshes state from the cloud provider for all managed resources and reads data sources whose inputs are available; reads depending on new or unresolved resources, or on resources this plan replaces, are deferred to apply execution
2. Computes and displays the execution plan
3. If no changes are needed, prints "No changes needed." and exits
4. Prompts: "Do you want to perform these actions?"
5. Waits for the user to type `yes` to confirm (any other input cancels)
6. Executes the effects concurrently (up to `--parallelism` at a time, default 8) with progress output (see [Progress output](#progress-output)), saving state to the backend as effects complete
7. Saves the final state to the backend
8. Prints a summary of results

When `carina apply` creates a plan directly from a configuration directory, it reads data sources whose inputs are available and defers reads depending on new or unresolved resources, or on resources the plan replaces, to apply execution, where they run after the replacement is created. Likewise, `carina plan --refresh=false` skips only managed-resource refresh before writing a saved plan; it preserves this data-source read and deferral behavior.

## Progress Output

When stderr is a terminal, Carina shows a spinner for each running effect. Otherwise (for example in CI), it prints plain lines without colors or cursor movement. In plain mode, an effect that is still running after 30 seconds without printing anything gets a line such as `… Still running: Create aws.acm.Certificate cert [1m 30s elapsed]`, repeated every 30 seconds, so a long create does not look stalled. An effect that reports its own wait progress gets this line only after 60 seconds of silence. The same applies to `carina destroy` and `carina state refresh`.

## Error Handling

- If an effect fails, Carina refreshes the resource state from the provider to capture any partial changes
- If a create fails after the provider reported the new resource's identifier, the identifier is still recorded in state. When Carina could read the resource back, the note says `resource created; recorded in state, the next apply completes it`. When it could not, the note says the provider reported the identifier but the resource could not be observed, with the reason; the next `carina plan` checks it again
- State is written incrementally while effects run, so results of completed effects survive even if the process is killed before the final save
- Carina attempts to save final state even when effects fail, while it still owns the state lock. If lock ownership is lost, it stops without a final save; cancellation cleanup can also exhaust its flush budget. Previously persisted checkpoints remain available
- Failed, partial, skipped and interrupted effects are reported in the summary (e.g., "3 succeeded, 1 failed, 1 skipped, 1 outcome unknown"). An effect that was still running when apply stopped is shown as `? <effect> - interrupted (outcome unknown)`; run `carina plan` to see what it left behind
- Exit codes: `0` on success; `1` on an error or when any effect failed, was skipped or was interrupted; `2` when the only problem is creates that completed partially; `130` when cancelled with Ctrl+C

### Temporary Names Recorded by Older Versions

Carina no longer renames resources automatically. Older state may contain a
`name_overrides` record with a temporary name and the original configuration
value. If the configuration still writes the original value, both plan and
apply stop and show the real name to write. Writing that real name keeps the
resource; writing another name or a name prefix requests an ordinary change.
The next apply removes the admitted record, including when no resource changes
are needed. State refresh retains it until apply.

A record without an original value is rejected, including when the configuration
writes its temporary name. A configured value that cannot be known before apply
is also rejected. Removing the resource from the configuration permits its
normal deletion. Saved apply compares the saved inputs against the current
locked state, rather than using its embedded historical state as authorization.

### State Locking Errors

If the state is already locked by another process, Carina displays the lock holder, lock ID, operation, and last update and expiry times in UTC. The message explains that a previous run may have been interrupted before releasing the lock; if so, the lock expires on its own at the displayed time. A running process keeps extending its lock's expiry. If no other run is using the state, it suggests `carina force-unlock` to release the lock sooner.

If an apply fails and Carina then cannot release its own lock, it prints a warning with the reason, followed by the error that made the apply fail. When the lock may still be held, the warning includes the `carina force-unlock` command to run.

## Bootstrap

When an S3 backend is configured but its bucket does not exist, `carina apply` creates it before applying other changes if `auto_create` is enabled (the default). The backend uses its own S3 client and AWS SDK credential chain to create a private bucket with public access blocked. No `provider aws` block is required. The bucket is not recorded in state or added to any `.crn` file.

With `auto_create = false`, a missing bucket is an error even when a matching resource is declared. To manage the bucket as a declared resource, create it first, then declare and import it. Declaring it while auto-create creates it can fail with an "already exists" error. A declared bucket is an ordinary resource included in destroy; protect it with `directives { prevent_destroy = true }`.

## Examples

Apply from the current directory:

```bash
carina apply
```

Apply with auto-approval (for CI):

```bash
carina apply --auto-approve
```

Apply a saved plan:

```bash
carina apply plan.json
```

## Secret provider configuration

A provider-declared secret accepts a direct `env("NAME")`, or omission when
Optional or when the provider declares agreed defaults. Required omission without
defaults fails validation. Validate and LSP check syntax
without reading environment values; runtime rejects unset and empty variables.
The host masks provider diagnostics before callbacks. Human plans omit provider
configuration and state never stores it.

`plan --json` and `plan --out` contain the same document. Public provider fields
remain visible, while secrets use
`{"SecretEnv":{"variable":"NAME","hash":"$argon2id$..."}}`.
Saved apply re-reads the current configuration's checked env recipes and consented
default candidates, then
verifies the selected name and Argon2id hash before provider construction.
Changing the authored name fails even if its value is identical. Unset or
empty variables fail with the runtime environment diagnostic. Recreate the
plan after changing a provider secret. A saved marker cannot authorize an
environment read. Destroy and state refresh resolve the same protected values.

Omitted secrets read only defaults consented for the loaded source and declaration
by `carina init`. The first nonempty candidate wins; Optional absence creates no
marker, and Required absence lists the candidates in the error. Explicit env calls
never fall back. A changed selected fallback name rejects saved apply even when its
value is identical. JSON records the selected name and Argon2id hash, never the value.
