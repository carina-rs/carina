---
title: plan
---

Show an execution plan without applying changes. The plan compares the desired state defined in `.crn` files against the current infrastructure state and displays what actions Carina would take.

## Usage

```bash
carina plan [OPTIONS] [PATH]
```

**PATH** defaults to `.` (current directory). It must be a directory containing one or more `.crn` files — single-file paths are rejected.

KMS references may require `kms:DescribeKey` during planning. See [KMS reference planning permissions](/guides/aws-credentials/#kms-reference-planning-permissions), including key-policy authorization and first-use initialization of AWS-managed keys.

## Flags

### `--detail <LEVEL>`

Controls how much detail is shown in plan output.

| Value | Description |
|-------|-------------|
| `full` (default) | Show all attributes: user-specified, defaults, read-only, and unchanged (dimmed) |
| `explicit` | Show only attributes explicitly specified in the `.crn` file |
| `none` | Show resource names only (no attributes) |

### `--tui`

Display the plan in an interactive TUI (terminal user interface) mode. Allows navigating resources and viewing attribute details in a structured layout.

### `--out <FILE>`

Save the plan to a JSON file for later use with `carina apply`. The saved plan includes the effects, resource definitions, provider configurations, state metadata for drift detection, and the identity (SHA-256, source and version) and schema fingerprints of the providers it was computed with. Re-run `carina plan --out` after re-installing or upgrading a provider: `carina apply` rejects a saved plan whose providers no longer match (see [Applying a Saved Plan](/reference/cli/apply/#applying-a-saved-plan)).

Saved-plan format 56 supersedes 55 with the same contents. The number changed so that plans saved before Carina rejected a `moved` or `import` to an undeclared destination, or two `import` blocks for one destination, cannot be applied; plans saved by older releases must be re-planned.

The format records value dependency routes through waits so replay preserves
consumer placement. Generated replacement naming
metadata is omitted. A name generated from a prefix that is not yet fixed in state is
stored as an apply-time unknown with its prefix, never as a generated string;
the name is generated once when apply creates the resource.
It records satisfied waits that gate pending consumer changes against unchanged
targets, and retains module output reference hints for replacement cascades and
child moves and imports in deferred templates. Every replacement dependent is
stored in identity order. Required dependent lists cannot be empty. Diagnostics
use the existing 8 KiB truncation limit; saved plans retain the full set.
The format retains quoted condition string literals,
`require` messages, and wait RHS strings so decoding can reject interpolation.
It retains v13 schema fingerprints and
identity/member constraint layers. Older plans must be regenerated. It retains
replacement history and dependency requirements so loading a plan can
revalidate replacement order against each target's schema.
It retains typed secret expressions and the required source identity. It stores
the source path as an absolute locator, preserving symlinks, so apply can reload
the project from another working directory and reject a retargeted source alias.
It retains lifecycle directive values, per-element loop expressions, complete
resolved dependency addresses. Full-state reads accept v23 and convert v21/v22 on read; see
[State format upgrades](/guides/state-management/#state-format-upgrades) for
rewriting older state.
Older saved plans are rejected; regenerate them with
`carina plan --out`.

Managed-resource observations inherit the configuration's secret paths in text
plans, JSON and saved plans, destroy and orphan rows, saved-apply drift text,
apply diagnostics and provider free text, even when an external system changes
their contents or structure. Data-source read values do not inherit this output
protection. It grants no permission to read a secret-authored attribute or any
node containing one in an expression. Provider free-text substitution
enrolls strings classified secret in the actual sent patch. A change of value kind
on a path to a configured secret, or a change in the length of a secret-bearing
list, hides the observed subtree at the first divergence. `StringList` and `List`
are treated as the same kind. Maps match keys one to one: missing keys (including
write-only secrets) and extra observed keys never widen protection. Matching
keys retain their secret leaf or descendant protection; unmatched observed keys
remain ordinary values. Public siblings outside a hidden subtree remain visible.

`plan --json` and `plan --out` store a hash of the hidden observed subtree.
A newly hidden container has no stored digest to reuse, so its hash receives a
fresh random salt on every plan. This protection also applies to values selected
by `ignore_changes`; their normal text change rows remain omitted.

Provider function calls use `secret(instance.function(...))`. Plan checks the provider's declaration, argument count and types, then calls the authored instance after initialization, including aliases and module calls. Text shows `(secret)`; JSON and saved plans contain the existing secret hash. Live apply calls the function, and saved-plan apply calls it again during secret-hash verification. Validate, destroy, state refresh and state bucket deletion never execute provider functions.

Saved plans never contain secret plaintext. Carina stores each secret as a
typed placeholder containing only an Argon2id hash. Authored `secret()` calls are allowed only as complete resource attribute values or
literal map/struct field values along the attribute's literal path, including
fields in lists of structs. The payload must be a scalar: known map/list types
fail validation; unresolved types are checked during planning before any
provider mutation in live or saved-plan apply. Ordinary expressions, value bindings,
module arguments/outputs, exports, provider configuration and backend
configuration cannot contain these calls. Secret-authored attributes and nodes
containing them cannot be read. Reuse the public part from a `let`; see
[allowed and rejected examples](/reference/dsl/built-in-functions/#secret).
New placeholders use a self-contained PHC string with a randomly generated
salt and the Argon2id version and cost parameters used to create it. When an
unchanged secret already exists in state, the plan reuses that exact digest
and therefore keeps its salt. A pre-v12 digest may instead appear in the
self-contained `argon2-legacy` form until the next write that has the
plaintext available. Equal newly written secrets receive unrelated hashes,
and a resource move does not change how a stored digest is verified. For authored
secrets selected for state writeback, state stores the digest carried by the
corresponding desired-input placeholder. Protecting a provider observation in a
plan does not replace the stored authored digest. A placeholder is not a provider
value and cannot be applied directly.

```bash
carina plan --out plan.json
carina apply plan.json
```

If the configured backend differs from `carina-backend.lock`, `plan`
prints a backend-drift warning to stderr and reads state from the locked old
backend. In ordinary text output, the migration-pending note follows the plan
summary. A saved plan produced in this state records the locked backend that
supplied the state; run `carina init --migrate-state` before applying.

### `--detailed-exitcode`

Change the exit code behavior:

| Exit code | Meaning |
|-----------|---------|
| `0` | No mutating execution-plan effects; export/directive-only changes may still exist |
| `1` | Error occurred |
| `2` | Mutating execution-plan effects are present (only with `--detailed-exitcode`) |
| `130` | Interrupted by SIGINT or SIGTERM |

This is useful in CI pipelines to detect mutating execution-plan effects without parsing output.

### `--refresh <BOOL>`

Refresh managed-resource state from the cloud provider before planning. Defaults to `true`.

When set to `false`, Carina uses cached state for managed resources and prints a warning. Data-source reads are independent of this flag: available inputs are queried, while reads depending on new or unresolved resources, or on resources the plan replaces, are deferred to apply. The plan may not reflect the actual managed infrastructure.

```bash
carina plan --refresh=false
```

### `--json`

Output the plan as structured JSON instead of human-readable text. The output uses the same format as `--out` (PlanFile), including effects, resource definitions, and current states. Secrets are redacted.

The top-level `persisted_directive_changes` array records directive-only state
updates. It includes a desired resource only when that resource has no
mutating execution-plan effect; directives for resources being created,
updated, replaced, moved, or otherwise mutated are written by the normal
apply path and are not duplicated here. `resource_id` is the full routed
identity used for matching. Field names are limited to `force_delete`,
`create_before_destroy`, `prevent_destroy`, `depends_on`, and
`provider_instance`. Boolean fields use JSON booleans, `depends_on` uses an
array, `provider_instance` uses a string or `null`, and `prevent_destroy` uses
its tagged tri-state object:

```json
{
  "persisted_directive_changes": [
    {
      "resource_id": {
        "provider": "mock",
        "resource_type": "test.default_prevent_destroy",
        "identity": "account"
      },
      "fields": [
        {
          "name": "prevent_destroy",
          "from": { "kind": "unspecified" },
          "to": { "kind": "explicit", "value": false }
        }
      ]
    }
  ]
}
```

The array has been required since saved-plan format 35, even when it is empty.
Applying a saved plan recomputes it against locked state and refuses the plan
if the typed IDs or values differ.

```bash
carina plan --json
```

### `--image <FILE>`

Write the plan as a dependency-graph image, in addition to the normal text,
`--json`, or `--tui` output. The format is chosen by the file extension:
`.svg` or `.png` (case-insensitive). Any other extension is rejected before
planning starts.

The image is meant for reviewing a plan where the text output is hard to scan,
such as a pull request:

- Each changed resource is a card colored by its action (create, update,
  replace, delete, and so on). Update cards list the names of the changed
  attributes; replace cards list the attributes that force the replacement.
- Cards are laid out left to right in apply order. Cards in the same column
  have no ordering dependency on each other and can run in parallel. Solid
  arrows mean "runs before".
- Resources downstream of a replace or delete are highlighted with a halo,
  so the blast radius of a destructive change is visible at a glance.
- Dashed edges mean "references" and impose no ordering. Unchanged resources
  appear only when they connect two changed resources. A module call with no
  changes is collapsed into a single card.
- Resources inside a module call are grouped in a box labelled with the call.
- The header shows per-action counts, with replace and destroy counts in bold,
  and the state lineage and serial the plan was computed against.

The image never contains attribute values, so it can be shared without
exposing secrets.

The image is written last, after everything else in the command has
succeeded, so a failed `plan` never leaves a fresh image behind. The image is
rendered before the `--out` file is saved: if rendering fails, the command
exits with code `1` and writes neither file. Only an I/O error while writing
the image file itself can happen after `--out` has been saved. PNG output is
limited to 64 megapixels; for very large plans, use `.svg` instead.

`--image` does not change exit codes: with `--detailed-exitcode`, the exit
code is the same as without `--image`.

PNG output uses an embedded font, so it renders identically on every machine,
including CI runners without any fonts installed.

```bash
carina plan --image plan.png
```

In GitHub Actions, keep exit code `2` (changes present) from failing the job,
fail it on a real error (`1`), and post the image to the pull request with
`gh pr comment --attach` (GitHub CLI 2.99.0 or later):

```yaml
- id: plan
  run: |
    set +e
    carina plan --detailed-exitcode --image plan.png
    code=$?
    echo "exitcode=$code" >> "$GITHUB_OUTPUT"
    [ "$code" -ne 1 ]
- if: steps.plan.outputs.exitcode == '2'
  env:
    GH_TOKEN: ${{ secrets.PLAN_COMMENT_TOKEN }}
  run: gh pr comment "${{ github.event.pull_request.number }}" --attach 'plan.png#carina plan'
```

The workflow's own `GITHUB_TOKEN` cannot upload attachments: the upload
endpoint answers `404` to it even with `contents`, `issues`, and
`pull-requests` write permissions. Store a classic personal access token with
the `repo` scope, from a user with write access to the repository, as a secret
(`PLAN_COMMENT_TOKEN` above).

### `--image-inline`

Display the dependency graph directly in an image-capable terminal after the
normal text plan. Carina renders the graph as PNG and uses the Kitty graphics
protocol in Kitty and Ghostty, or the iTerm2 inline-image protocol in iTerm2
and WezTerm. In Kitty-compatible terminals, an image wider than the terminal
is scaled down to the available columns.

Any other terminal, including tmux, and output that is not a terminal are
rejected before planning starts; use `--image <FILE>` there. `--image-inline`
cannot be combined with `--json`, which keeps stdout as JSON, or `--tui`,
which owns the terminal. It can be combined with `--image <FILE>` to display
the graph and save it in one run.

```bash
carina plan --image-inline
```

### `--image-theme <THEME>`

Select the palette used by `--image` and `--image-inline`. The accepted values
are `light`, `dark`, and `auto`.

When this option is omitted, SVG and PNG files use the light palette, while
inline terminal images use `auto`. An explicit `light` or `dark` value applies
to every requested image output. For an SVG file, `auto` embeds both palettes
and switches them with `@media (prefers-color-scheme: dark)`. For inline
output, `auto` queries the terminal background and falls back to light if the
terminal does not reply. PNG colors are fixed at render time, so combining a
PNG file with explicit `--image-theme auto` is rejected before planning starts.

For a GitHub page or pull-request description, render separate light and dark
PNGs and select between them with `<picture>`:

```bash
carina plan --image-theme light --image plan-light.png
carina plan --image-theme dark --image plan-dark.png
```

```html
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="plan-dark.png">
  <img src="plan-light.png" alt="carina plan">
</picture>
```

## State Locking

`plan` does not acquire the state lock, so it never blocks or is blocked by other runs. Because a concurrent `apply` or `destroy` can change state while the plan is computed, `plan` re-reads state just before display. If the state's serial or lineage changed (or the state was removed), it prints a warning to stderr that the plan may be stale and still shows the plan. `--out` still writes the plan file; applying a stale saved plan is caught by the lineage/serial check in `carina apply`.

When a destroy and create have matching configured create-only values, `plan`
also warns on stderr about a possible state move; see
[Moving resources in state](/guides/state-management/#moving-resources-in-state).

## Examples

Plan from the current directory:

```bash
carina plan
```

Plan a specific directory with compact output:

```bash
carina plan --detail=none path/to/config
```

Save a plan for later apply:

```bash
carina plan --out plan.json
```

Use in CI to detect drift:

```bash
carina plan --detailed-exitcode
```

## Output Format

The plan output shows each resource with the action Carina will take:

- **Create** (`+`) -- new resource to be created
- **Update** (`~`) -- existing resource with attribute changes
- **Delete** (`-`) -- resource to be removed
- **Replace** (`+/-`) -- resource that must be destroyed and recreated; the plan
  holds a Delete and a Create for it, shown together as one line
- **Release** (`!`) -- an omitted key is no longer authored by the configuration,
  but the remote value is left unchanged because the API does not reset omitted keys

A summary line shows the total count of each action. Releases have their own
`to release` count; a plan containing only releases is not reported as "No changes."

## Map keys added outside Carina

A key that exists only on the real object, for example a tag added in a
console, is not a difference. The plan does not report it and it does not cause
an update.

An update that changes the map replaces it as a whole, which removes such a
key. The plan marks each one:

```
~ cloud.function.Function api
    labels:
      ~ team: 'web' → 'platform'
      - added_by_hand: 'yes'  # not managed by Carina
```

The same applies when the attribute is removed from the configuration, when
only `default_tags` change, and to a map inside a struct whenever the struct is
sent. That includes a struct sent again with unchanged values because it holds
a write-only field. `apply` shows the same rows, also when it applies a saved
plan.

The rows are not shown in these cases:

- A replacement creates a new object, so keys on the old one are not listed.
- A struct field that the configuration does not write stays hidden, because it
  is usually a default set by the service. This includes a map field that the
  configuration does not write.
- Maps inside list elements are not checked.
- If the state has no record of which keys the configuration wrote, the plan
  shows the removal without the comment, even when nothing else changes.

To keep such keys, see [`ignore_changes`](/reference/dsl/directives/#ignore_changes).

## Keyed partial-update list releases

Some provider list attributes are maps in list form: every element has a key,
and an update changes only the keys sent to the API. Omitting an element does
not delete or reset its remote value. When a provider declares this behavior,
Carina shows an authored key removed from configuration as a release instead of
as a misleading deletion:

```text
! target_group_attributes["stickiness.enabled"]: left as 'true' (the provider does not revert omitted keys; write the default value to revert)
```

Applying a release makes no provider API call for that key. It only stops
treating the element as authored in Carina state, so later plans hide it in the
same way as a service-added default. To reset the remote setting, keep the
element in configuration and write the API's default value explicitly.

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
