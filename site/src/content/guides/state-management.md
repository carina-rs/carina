---
title: "State Management"
description: "Learn how Carina tracks infrastructure state, configure an S3 backend, import existing resources, move and remove state entries, and reference upstream state."
---

Carina uses a state file to track which resources it manages and their current attributes. This guide covers how to configure state storage, manipulate state entries, and share state between projects.

## How state works

When you run `carina apply`, Carina records each managed resource and its attributes in a state file. On subsequent runs, it compares the desired state (your `.crn` files) with the recorded state to determine what needs to change.

By default, state is stored locally as `carina.state.json`. Use `backend local { path = '...' }` to store it at another local path, and configure the S3 backend for team usage.

`apply` and `destroy` checkpoint cumulative state while effects run. After interruption, the last durable checkpoint retains completed work; later work may require recovery. A create with a persisted continuation can be resumed.

### State format upgrades

Carina's full-state commands write state format v23 and upgrade v21 and v22 on read. State at v20 or older must be
rewritten once with carina v0.15.0: run `carina apply` or `carina state refresh`
with that release, then retry with the current binary. The state body version
is checked before exports-version validation and resource-row decoding.
`carina state migrate` has been removed. Saved plans from earlier formats must be regenerated with
`carina plan --out`.

`explicit` records authored fields. Unconfirmed removals are stored separately in
`pending_removals` as field paths without list indices. When reading v21, each
`whole-value` authoring node becomes `leaf` and its pending paths move to
`pending_removals`, prefixed by the node's path.

In-flight creates record the prefix-generated names sent to the provider in
`envelope.issued_names`. A resend reuses those names when the configured prefixes
still match. Older state without that record keeps its earlier behavior and
generates new names on resend.

Outcome-unknown creates retain the same sent names in `issued_names`, including
when the provider call was cancelled. The recovery hint includes those names
and redacts secret values. Older rows without a record keep the earlier hint.

Current and deposed `dependency_bindings` store complete managed resource IDs
and a dependency kind: `Value`, `OrderOnlyThroughWait`, or `NotRecorded`.
Dependencies decoded from v21/v22 have kind `NotRecorded` and retain conservative
ordering. Saved plans also supply desired edges as `NotRecorded`; retained edges
are merged using their recorded kinds. A v23 file written without dependency
kinds also reads as `NotRecorded`; current writes always include the kind.
Unknown kind strings are rejected. Persisted `directives.depends_on`
stores addresses only, with no kind, because explicit dependencies only
control ordering.

An apply that changes something rewrites every state row in v23. An apply with
no changes writes nothing, so it does not migrate the state file. Run
`carina state refresh` to migrate in that case.
A live apply records graph-derived dependency kinds for completed writes and
unchanged rows. A row whose change failed or was skipped keeps its recorded
edges, and adds desired edges only when its update was sent to the provider. A row
that `moved` transfers into a `for` over a list known only during apply also keeps
its recorded edges until a later apply updates it. `carina state refresh` retains recorded edges and fills
in missing kinds on edges also present in the configuration. It adds desired value dependencies only
when fresh provider values prove that every reference-bearing attribute matches
the final desired value; explicit `depends_on` edges remain recorded. If a replacement
is blocked by unrecorded wait dependencies, run `carina state refresh` to enable
the new ordering before planning again. The saved-plan format is unchanged.

Current instances distinguish applied
resources, resumable creates, missing identifiers, deposed-only rows, and
`create_outcome_unknown` recovery rows. Before sending an initial create to the
provider, Carina writes its `create_outcome_unknown` row and waits for the state
write to be acknowledged. A row left after termination can mean that the create
was recorded but never sent, or that it reached the cloud and its outcome is unknown.
Carina does not refresh, destroy, or re-create it automatically.
If the resource exists, add the import block shown by `carina plan` and run
`carina apply`. If it does not exist, use
`carina state forget <TYPE> <IDENTITY>` and plan again.
If the source row of a `moved` block has no provider identifier, has an unknown
create outcome, or cannot be resumed at the destination, `carina plan` names the
address stored in state and prints the recovery steps, including when to delete
the `moved` block.
`prevent_destroy` distinguishes an unspecified directive from explicit `false`,
so provider-schema defaults can protect an unspecified resource.

State format v17 adds a top-level `exports_version` that versions the exports
encoding separately from the rest of the state file. Readers that only need
exports (`upstream_state` and `carina export`) check `exports_version` instead
of the state format version, so a later state format bump does not break a
downstream project that runs an older Carina, as long as that Carina supports
the exports encoding. `exports_version` changes only when the encoding of
exported values changes.

Whenever `exports_version` is present, exports-only reads do not inspect the
state body version or decode resource rows. This keeps v17 and later state,
including future state body versions, readable when their exports encoding is
supported. Exports-only reads always require `exports_version`, regardless of
the state body version.

`carina state lookup` reads resources only. To read exports from another
project's state, use `carina export --state-url <URL>`.

Redacted secrets are stored structurally as single-key objects:

```json
{"$secret":"$argon2id$..."}
```

Ordinary strings remain strings even when their text starts with `_secret:`.
Host-owned values use a reserved `$` namespace: canonical enums use `$enum`,
and user map keys beginning with `$` are escaped with one additional `$`.
For example, a user `$secret` key is stored as `$$secret`.

Self-contained `argon2-legacy:<salt-hex>:<hash-hex>` digests remain valid in
v23 `$secret` objects. Verification needs no original resource address. A state
write with matching plaintext replaces this digest with a standard
`$argon2id$...` PHC digest containing a fresh random salt and explicit Argon2
parameters.

## Configuring the S3 backend

Add a `backend` block to your `.crn` file:

```crn
backend s3 {
  bucket = 'my-carina-state'
  key    = 'production/carina.state.json'
  region = 'ap-northeast-1'
}

provider awscc {
  source  = 'carina-rs/awscc'
  version = '0.7.1'
  region  = awscc.Region.ap_northeast_1
}

awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'

  tags = {
    Name = 'my-vpc'
  }
}
```

The S3 backend stores state in the specified bucket and key. It also supports state locking to prevent concurrent modifications.

### Automatic bucket creation

By default, `carina apply` automatically creates the S3 bucket if it doesn't exist. This lets you get started without any manual setup:

```crn
backend s3 {
  bucket      = 'my-carina-state'
  key         = 'production/carina.state.json'
  region      = 'ap-northeast-1'
  auto_create = true  # This is the default; can be omitted
}
```

The S3 backend creates a private bucket with public access blocked, using its own S3 client and the backend's AWS SDK credential chain. No `provider aws` block is required. The bucket is not recorded in state or added to any `.crn` file; the state format is unchanged.

`carina plan` previews this creation before the main resource plan:

```text
Bootstrap Plan:
  + state bucket my-carina-state (created by the s3 backend)
```

Set `auto_create = false` to disable automatic bucket creation. A missing bucket is then an error, even if a matching bucket resource is declared in the configuration.

If your configuration still contains an old `aws.s3.Bucket` block marked `# Auto-generated by carina (state bucket)`, Carina no longer protects it: destroy will try to delete it. Add `directives { prevent_destroy = true }` to keep managing it, or remove the block and use a `removed` block with `carina apply` to remove its state row without deleting the bucket.

For an anonymous bucket block, run `carina state list` and copy its generated identity, such as `aws_s3_bucket_abcd1234`. Use that identity, rather than the bucket name, in the `removed` block:

```crn
removed {
  from = aws.s3.Bucket 'aws_s3_bucket_abcd1234'
}
```

Replace the example identity with the one from your state, then run `carina apply` (see [removing resources from state](#removing-resources-from-state)).

To manage the bucket as a declared resource, create it first, then declare and import it. Declaring it while auto-create creates it can fail with an "already exists" error. A declared bucket is an ordinary resource: destroy includes it even when its name matches the backend bucket. Protect it explicitly:

```crn
aws.s3.Bucket {
  bucket = 'my-carina-state'
  directives { prevent_destroy = true }
}
```

To delete an auto-created state bucket, use:

```bash
carina state bucket-delete <bucket-name> --force
```

This is a destructive operation that removes the bucket and every object and object version in it, including all state history.
The command also uses the backend's own S3 client and credentials, without a provider block. If the command is interrupted while emptying the bucket, the bucket is left partly emptied (the state file may already be gone), and running the same command again finishes the deletion.

## Configuring the GitHub backend

Store state in an existing GitHub.com repository and branch:

```crn
backend github {
  repository = 'owner/infra-state'
  branch = 'carina-state'
  path = 'states/prod/carina.state.json'
}
```

All three fields are required. Concrete expressions such as `env()` are
accepted. The repository and branch must already exist; Carina never creates
them or chooses a default branch. The path must be relative, with no empty or
`..` segments, and must not end in `.lock`. Carina stores its lease at
`<path>.lock`. Only `api.github.com` is supported.

Branch names are passed to GitHub as-is. GitHub rejects invalid ref names.

Authentication uses a non-empty `GITHUB_TOKEN`, otherwise
`gh auth token --hostname github.com`. Grant Contents read/write on the
state repository. Read-only consumers of `upstream_state`, exports, or state
commands need only Contents read. The token is kept outside backend
configuration, backend locks, and saved plans.

Carina trims surrounding ASCII whitespace from either credential source.
A whitespace-only `GITHUB_TOKEN` falls back to `gh`; control characters left
inside a token cause a credential error without displaying the token.
For fine-grained tokens, include the state repository in the repository selection.
The token must be allowed to push directly to the state branch. Rulesets or
branch protection must not block its direct pushes, including by requiring
changes through a pull request.

State and lease reads fail closed when Contents access is uncertain. If the path
returns 404, Carina makes one additional root Contents request at the same
commit. Only HTTP 200 proves Contents is readable and allows the path to be
treated as absent, including an empty root returning `[]`. Branch visibility
alone is insufficient; root HTTP 403/404 produces a Contents read permission
error, while other failures retain their API status.

For read-only access without a configuration directory, use:

```sh
carina state show --state-url 'github://owner/infra-state/states/prod/carina.state.json?branch=carina-state'
carina export --state-url 'github://owner/infra-state/states/prod/carina.state.json?branch=states%2Fprod'
```

The first URL uses the block's `carina-state` branch. The second shows
percent-encoding for a different branch named `states/prod`.
The `branch` query parameter is required. Percent-encode `/` in branch names
as `%2F`. These URLs never acquire a lock or modify state.

Use one branch per independently applied state. State and lease writes
use the Contents API with the observed blob SHA; mutations of different paths
on one branch can also conflict. Carina retries branch contention a bounded
number of times, and stops on a changed target or an unexpected response.
The maximum state size is 10,000,000 decoded bytes (10 MB), checked on reads
and before writes. Larger states fail with a size error; they are not split.

### Measured concurrency, not a GitHub guarantee

The concurrency behavior is measured, not guaranteed by GitHub's
documentation. In experiments on November 14, 2026, simultaneous creates
of the same lock file had exactly one winner in 50 of 50 trials, and
simultaneous updates using the same blob SHA had exactly one winner in
50 of 50 trials. Every loser returned HTTP 409. Simultaneous creates of
different paths on the same branch also conflicted in 50 of 50 trials.
These observations do not establish a guarantee during incidents or future
GitHub changes. Blob SHAs identify content, not monotonically increasing
generations, and checking the lease and writing state are separate requests.

M1 (measured November 15, 2026): GitHub ignores the SHA precondition when the
file is absent. A PUT carrying a deleted file's SHA recreates it with HTTP 201,
so a SHA precondition cannot detect a deletion.

Carina verifies that an acknowledged mutation's commit remains on the branch
with one compare request. A later commit on the same history is accepted;
a competing history is an unexpected outcome. This check does not prevent
later changes to the branch or file. Only the comparison's status and ahead/
behind counts are parsed. Compare responses have their own 1 MiB body
limit, separate from the state size limit. If that limit is exceeded, Carina
reports that the write was committed but could not be verified; it retains
the acknowledged state SHA for the next save. A November 15, 2026 measurement
across six commits adding 0.9–20 MB files returned 32,493 bytes: GitHub omitted
their large patches, though smaller text diffs do include patches.

When a renewal of an existing lease returns 201, Carina reports that the lock
is no longer held and attempts to delete the recreated lease using its returned
SHA. An expired lease that disappears during acquisition may still be created.
When a state write expected an existing file but returns 201, Carina reports
a concurrent-deletion conflict and keeps the created state file.

Locked state saves, including cleanup saves, require more than 65 seconds
remaining on the observed lease: 60 seconds plus a fixed 5-second clock-skew
allowance. This adds no request and does not change the cleanup time budget.
It narrows the expiry window; a force-unlock or takeover can still happen
between the ownership check and the state PUT. Removal of a recreated lease
can also fail or race with another client, and does not undo a successor's
work during that window.

If a mutation returns HTTP 500, 502, 503, or 504, Carina attempts to reconcile
it within the operation deadline, as it does for a lost transport reply. If
the outcome remains uncertain or a mutation times out, Carina returns the
error and remembers the uncertain write in memory. A mismatched blob
acknowledgement also retains this uncertainty. The next mutation in the same
process resolves it with a Contents metadata read (plus the root access check
if the path is absent): a blob SHA matching the exact sent bytes is treated
as our write. Observing the prior SHA means the PUT has not committed yet;
it can still commit after that observation. Carina keeps the pending sent SHA
until it is observed or superseded. If a later conditional mutation conflicts
and observes that pending SHA, Carina adopts it and retries the same mutation
within the existing retry limit and deadline. This also lets release delete
our own late renewal, checking both the pending SHA and our lock UUID.
A different SHA remains a conflict. An acquisition or renewal recovered this
way recognizes its own lock UUID. Other lost replies
can also be recovered within the original deadline. For a release or
force-unlock with a lost reply, an absent lease or a different lock UUID
confirms release and preserves any successor's lease.

An existing state must be loaded by the backend before it can be replaced.
A fresh backend may create an absent state; discovering an existing blob SHA
during a save or raw export does not authorize replacing its contents.
Releasing an already absent lease succeeds. A force-unlock that confirms the
lease is absent returns `LockNotFound`; recovery of an earlier lost DELETE
reply still follows the release rule above.

Accepted limitation: if a mutation reply is lost while another client
force-unlocks or deletes in the same window, matching bytes are treated as our
write even if the PUT recreated a deleted path. Subsequent state writes still
carry a SHA precondition, so one of the competing writers loses.

### Cancellation cleanup limits

If no cleanup is in progress when the first shutdown signal (SIGINT or
SIGTERM) arrives, Carina exits immediately with code 130. This covers `plan`,
`validate`, provider loading and compilation, and `apply`/`destroy` before they
touch state. Cleanup is in progress while a state lock is held, during a
`--lock=false` apply, destroy or refresh, during apply's state storage
bootstrap, and during `init --migrate-state`.

While cleanup is in progress, the first signal stops new provider work and lets
in-flight work drain. The second signal prioritizes state and lock cleanup and
starts these limits:

| Backend | State flush | Total cleanup | Backend I/O limit during cleanup |
| --- | --- | --- | --- |
| Local | 1s | 2s | Local file operations |
| S3 | 1s | 2s | 300ms per request, one attempt |
| GitHub | 5s | 8s | 4.5s per save; 3s reserved for lock release |

Commands without a published mutation backend keep the 2s total. A late state
flush receives only the time remaining since the second signal. When its limit
expires, Carina attempts lock release. GitHub bounds each save and release by
the time remaining until 500ms before the supervisor deadline. A third signal
exits immediately.

Whenever a dispatched state save's outcome is unknown, cleanup reports that
the save could not be confirmed and tells you to run `carina state refresh`.
This includes timeouts, lost transport replies, server errors, and failed
post-commit verification. A definite write denial still reports a state flush
failure.

GitHub writes each state or lock change as a separate commit. Measured GitHub
latencies were PUT p50 0.93s, p95 1.33s, max 1.88s; DELETE p50
0.85s; GET p50 0.28s. With an inline lease, a cleanup locked save with a
cached state SHA takes 3 requests (lease GET, conditional state PUT, compare),
and release takes 3 (lease GET, conditional DELETE, compare). A cold save
that discovers absent state takes 6, including a branch snapshot, state
metadata GET, and a root Contents readability proof. Before the inline-lease
optimization these paths took 4, 4, and 7, respectively. Split lease reads,
404 fallback, retries, and uncertain-outcome reconciliation can require more.
An experiment confirmed that the Contents API accepts the qualified
`refs/heads/<branch>` ref for both `main` and `exp/slash-branch`, returning
HTTP 200 and the same blob SHA as the short ref. This lets the inline lease
read use a qualified branch ref without an extra request. The ownership and
TTL check, SHA preconditions, and post-write reachability compare remain in place.

GitHub Actions sends SIGINT, then SIGTERM 7.5s later, then SIGKILL 2.5s
after SIGTERM. Carina's cleanup limit starts at the second signal, so Actions
can cut off GitHub's 8s cleanup with SIGKILL. The longer GitHub limit is
intentional given the measured request costs; it cannot extend the runner's
external deadline.

After a cut-off, run `carina state refresh` to reconcile state with the provider.
A cancelled run can leave its lock behind. The next run then reports:

```text
State is locked by <who> (lock ID: <id>, operation: apply, last updated <time>, expires <time>).
A previous run may have been stopped before it released the lock (for example, a CI job cancelled during cleanup); if so, the lock expires on its own at <time>.
If no other run is using this state, run: `carina force-unlock <id>`
```

Either wait for the 60-minute lease to expire or, once the previous process
has stopped, run the `carina force-unlock <id>` command it shows. Refresh
uses the state lock too, so resolve a leftover lock first.

### State history is kept

Keep the state repository **private, with narrow access**. Every version stays
in Git history. Once committed, a value cannot be removed from every copy,
including other people's clones; deleting it from the latest state does not
erase earlier versions. This retention is an explicit user decision, without
whole-state encryption.

State contains the following:

- **Plain text:** values not written as secrets, provider-populated outputs,
  and resume tokens of unfinished creates.
- **Hashed:** values written as secrets.

S3 by default keeps only the latest state. GitHub retains every committed
state and lease version, including values later changed or removed.

## Moving state to a different backend

<!-- derived-from ../reference/cli/init.md -->

When you change the `backend` block — switching between local, S3, and GitHub,
or changing the `key` while reorganizing component directories — the
state file must move with it. There is a single answer:

```bash
carina init --migrate-state
```

`init` compares the configured backend against the one recorded in
`carina-backend.lock`. If they differ, a bare `carina init` warns and
leaves migration pending. Project-backed readers — `plan`, `state list`,
`state show`, `state lookup`, `export`, and `upstream_state` consumers — warn
and read state from the old backend recorded in the lock. Explicit
`--state-url` reads bypass this selection. `apply`, `destroy`, and `state
refresh` refuse to run until you opt in with `--migrate-state` (or revert the
backend configuration), so you never silently abandon the old state. With
`--migrate-state`, `init` copies the state to the new backend, verifies the
copy, and rewrites the lock.

A local source is deleted after the verified copy; a remote source is
kept as a recoverable backup. Add `--force` only when a *different*
state already exists at the new backend and you intend to replace it.

See the [`init` reference](/reference/cli/init/) for the full semantics
and crash-recovery behavior.

## Importing existing resources

To bring an existing cloud resource under Carina management, use the `import` block:

```crn
import {
  to = awscc.ec2.Vpc 'main_vpc'
  id = 'vpc-0abc123def456'
}

let main_vpc = awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'

  tags = {
    Name = 'my-vpc'
  }
}
```

- `to` is the resource type plus the `let` binding name of the resource that adopts the existing one. The address must be declared: `carina validate` reports an `import` whose `to` matches no declared resource. For an anonymous resource, use the address shown by `carina plan`.
- `id` is the cloud provider's identifier for the existing resource

Run `carina plan` to verify the import matches the resource definition, then `carina apply` to record it in state.

`carina plan` reports an error when `id` names an object that the same plan
deletes. This happens in three cases:

- The object belongs to a resource that is no longer in the configuration, for
  example because its `let` name changed. Use a
  [`moved` block](#moving-resources-in-state) instead of `import`, or keep the
  `import` block and add a `removed` block for the old name.
- The object belongs to a resource that the plan replaces. Delete the `import`
  block, give the new definition another `let` name, and move the old name to
  the address that should keep the object.
- The object is an old generation, marked `deposed`, that is waiting to be
  deleted after a replacement. It cannot be imported. Delete the `import` block;
  a later apply then deletes the object.

The check compares the provider, its instance, the resource type and the
identifier. It cannot compare an `id` whose value is known only after apply.

`apply` runs an import before the resources, data sources and `wait` blocks that read the imported resource. If the import fails, they are skipped.

An import only records the existing resource; it does not change it. If an attribute in your definition differs from the cloud resource, a resource that reads that attribute gets the value from your definition, and the next `carina apply` updates the imported resource to match.

A resource address can be the `to` of at most one block, counting `import` and `moved` blocks together across all files of the directory. `carina validate` reports a second one, even when two `import` blocks have the same `id`. Delete one of the two blocks.

## Moving resources in state

When you rename a resource or reorganize your code, use the `moved` block to update the state without destroying and recreating the resource:

```crn
moved {
  from = awscc.ec2.Vpc 'vpc'
  to   = awscc.ec2.Vpc 'main_vpc'
}

let main_vpc = awscc.ec2.Vpc {
  cidr_block = '10.0.0.0/16'

  tags = {
    Name = 'my-vpc'
  }
}
```

Here the resource was previously bound as `let vpc` and is now bound as `let main_vpc`. `from` and `to` must use the same provider and resource type; changing either is not a move (use `removed` plus `import` instead). After the move is applied, you can remove the `moved` block from your code.

The `to` address must be declared, even after the move has been applied. `carina validate`, `plan` and `apply` stop when no resource declares it, and the editor shows the same error. A `moved` block that worked before can start to fail in these ways:

- You deleted the declaration of the `to` resource. Delete the `moved` block too.
- `to` is the address of an anonymous resource, and an edit to the resource changed that address.
- `to` is a loop child, and its element is no longer in the list.
- `to` is declared under an `if` whose condition is now false.
- `to` is inside a module that another module calls without `let`, and an argument of that inner call changed.

If the move has already been applied in every environment, delete the block. In an environment where it has not been applied, deleting the block leaves the old state row without a declaration, so the next plan destroys that object. To stop managing the object without destroying it, use a [`removed` block](#removing-resources-from-state) for the old address. `carina destroy` and `carina state refresh` do not make this check.

When `carina plan` or `carina apply` sees a destroy and create whose configured
create-only values match, it warns about a possible move. A unique match
includes the exact `moved` block to add; an ambiguous group lists every
destroyed and created address without choosing pairs. Resources with no
configured create-only values cannot be matched this way. Carina never rebinds
a named resource automatically, so the effects remain destroy and create until
you add the block explicitly.

### Moving a let-bound resource into a `for` loop

When a named resource becomes an element of a bound loop, move its state to
the expanded element address:

```crn
moved {
  from = awscc.ec2.Vpc 'vpc'
  to   = awscc.ec2.Vpc "vpcs['10.0.0.0/16']"
}

let vpcs = for cidr in ['10.0.0.0/16'] {
  awscc.ec2.Vpc {
    cidr_block = cidr
  }
}
```

A simple String-list loop and a map loop use `'vpcs.key'` for an identifier-safe key, or
`"vpcs['key with space']"` when the key needs quoting. Elements from unbound
`for` and `if` expressions are anonymous: Carina derives their stable identity
from the resource schema instead of their position. Legacy `_forN[i]` state
rows migrate automatically the first time you plan or apply the updated
configuration.

To move an existing resource into an unbound loop, use the anonymous address
shown by `carina plan` as the `to` address. To give loop elements explicit
names instead, bind the loop with `let` and target the expanded bound address,
as in the example above.

If the list is not known until apply, a bound loop accepts a child address such
as `'vpcs[0]'`, and apply fails if the loop does not produce that child. The
children of an unbound loop over such a list have no address before apply, so
`carina plan` rejects a block that would move or import one of them. Bind the
loop with `let`, or add the block once the list is known.

Resources inside a module that the root configuration calls without `let` have
an address that starts with the module name and a hash of the call's arguments.
Editing an argument changes
the hash, and Carina then looks for the old hash in state. `carina validate`
does not read state, so it accepts an address that differs from a declared one
only in that hash. `carina plan` checks it, and if the address is not the
current one, the error names the address to use.

A `moved` block whose `from` is inside such a module usually turns that lookup
off for the whole call. If an argument was edited as well, the call's other
resources then need a `moved` block each, or they are destroyed and created
again. The possible-move warning prints the blocks that are needed, with the
addresses `carina plan` accepts, so add every block it prints.

If more than one call to the same module was changed, added or removed, Carina
cannot tell which call the untouched resources belong to. The warning then
prints blocks only for the renamed resources. Add them, run `carina plan` again
before applying, and repeat until it prints no new block. The later plans find
the untouched resources by their create-only attributes. A resource whose
configuration sets no create-only attribute cannot be found this way, so no
block is printed for it and it is destroyed and created again. To keep it, write
its `moved` block by hand. Check the last plan before applying: when several calls
changed, Carina can also match a call to the recorded address of another one, and
the plan then shows its resources as replaced.

Delete these blocks once they are applied in every environment. If a later edit
gives the call its old arguments and address back, a block that is still there
can move the resource the wrong way, and `carina plan` then stops with an error.

`carina apply` of a saved plan cannot print blocks for such a call, because the
plan file does not record the current address. It asks you to run `carina plan`
instead.

### Migrating index-addressed list loops

Simple `let`-bound list loops now use each element's String value as identity. This breaks their old index addresses: `rs[0]` becomes `rs.a` for the original value `'a'`. There is no automatic move or legacy expansion mode. Anonymous loops are unaffected. To preserve positional addresses, opt into `for (i, x) in list` before planning.

To adopt value keys, inspect the original iterable and state, then author one `moved` block for each retained child:

```crn
moved {
  from = awscc.ec2.Vpc 'vpcs[0]'
  to   = awscc.ec2.Vpc 'vpcs.dev'
}

let vpcs = for env in ['dev'] {
  awscc.ec2.Vpc {
    cidr_block = '10.0.0.0/16'
    tags = { Name = env }
  }
}
```

Use the original element values to pair old indices with new keys. When the list is known at plan time, a `moved` block from `rs[0]` to `rs.<key>` carries the existing state row over to the new address. Check `carina plan`, then apply the moves before removing the blocks. Without moves, concrete children appear as destroy/create, with the existing possible-move hint where matching attributes allow it. Update references from `vpcs[0].vpc_id` to `vpcs['dev'].vpc_id`. Non-String or repeated elements require an indexed loop or a rewritten String list; protected values cannot supply keys. Strings that cannot round-trip through state address canonicalization and decomposition also require `(i, x)` until [carina#4552](https://github.com/carina-rs/carina/issues/4552) fixes key escaping. Map-loop keys are unchanged.

When the iterable is still unknown at plan time, the loop's existing children are replaced. To preserve the old addresses, keep `for (i, x) in list`. Materialize and inspect the collection, then switch to value keys and author moves when the list is known at plan time.

Regenerate saved plans after upgrading. The current saved-plan format is 56; plans from earlier formats, including 55, are rejected. Recreate them with `carina plan --out`. State uses version 23 and upgrades v21 and v22 on read without requiring a new format 56 plan.

## Removing resources from state

To stop managing a resource without destroying it in the cloud, use the `removed` block:

```crn
removed {
  from = awscc.ec2.Vpc 'main_vpc'
}
```

This removes the resource from Carina's state but leaves the actual cloud resource untouched. This is useful when transferring ownership of a resource to another tool or project.

`carina destroy` and `carina state refresh` treat the resource the same way: they drop it from state without reading it from the provider or deleting it in the cloud.

## Recovering from an unfinished create

When a create stops before the provider reports its result, state keeps the
unfinished create, and the next `carina apply` tries to resume it. Some creates
can no longer be resumed, for example because the request is too old. The
provider's error then says so, and every later apply fails the same way.

First check whether the cloud resource that this create requested exists. If the
create was part of a replacement, the old resource exists too; do not mistake it
for the new one. Then give the resource a new name and forget the old address.
In this example, the create of `cert` cannot be resumed, and `app` reads it.

Before:

```crn
let cert = mock.test.resource {
  name = 'cert'
}

let app = mock.test.resource {
  name    = 'app'
  comment = cert.identifier
}
```

After:

```crn
let new_cert = mock.test.resource {
  name = 'cert'
}

let app = mock.test.resource {
  name    = 'app'
  comment = new_cert.identifier
}

removed {
  from = mock.test.resource 'cert'
}

# Only if the requested cloud resource exists
import {
  to = mock.test.resource 'new_cert'
  id = '<provider identifier>'
}
```

Run `carina plan` and check that it deletes nothing you still need. Then run
`carina apply`.

- Without the `import` block, the resource is created again.
- With the `import` block, the requested cloud resource is imported, and then the
  resources that read it are updated.
- If the unfinished create was part of a replacement, state still holds the old
  generation, and the `removed` block also deletes it. The resources that read
  the new address are updated first. The plan marks the old generation as
  `deposed`. That identifier cannot be imported: `carina plan` reports an error.
  Do not write it into the resources that read it either, because the same plan
  deletes the object.

If a `moved` block still points to the old name, delete it. After the apply,
delete the `removed` and `import` blocks. To return to the old name after that,
rename the resource again with a [`moved` block](#moving-resources-in-state).

Do not take the definition out of the configuration instead. The resources that
read it would have to go too, and the plan would delete the ones that already
exist.

Renaming a `for` loop changes the address of every child, and renaming a
resource inside a module changes it in every call of that module. The plan then
also deletes and creates the siblings of the unfinished resource. Do not apply
such a plan. Add a `moved` block for each sibling first; `carina plan` prints
the ones it can match.

If you no longer want the resource, replace its definition with the `removed`
block, after changing the resources you want to keep so that they no longer read
it. The unfinished cloud resource, if there is one, stays in place. An old
generation left by an unfinished replacement is deleted.

If you want to destroy everything, delete that cloud resource yourself, add the
`removed` block, and run `carina destroy`. The definition can stay.

## Referencing upstream state

To read outputs from another Carina project's state, use `upstream_state`. The upstream project publishes values with an `exports` block:

```crn
# ../network/exports.crn
exports {
  vpc_id: aws.ec2.Vpc.Id = vpc.vpc_id
}
```

The downstream project reads them:

```crn
let network = upstream_state {
  source = "../network"
}

awscc.ec2.SecurityGroup {
  group_description = 'Web security group'
  vpc_id            = network.vpc_id

  tags = {
    Name = 'web-sg'
  }
}
```

The `upstream_state` expression points at an upstream project's directory. Carina loads that directory's configuration, resolves its backend, reads its state, and exposes the upstream's `exports` through the `let`-bound name. If that project has a pending backend migration, Carina warns and reads its locked old backend. In this example, `network.vpc_id` references the `vpc_id` value published by the `../network` project's `exports` block.

Exports and `upstream_state` are value-only state boundaries. A module may
expose a same-stack resource handle through `attributes`, but an `exports`
entry whose declared or inferred type is a resource handle is rejected. Export
an ID, ARN, or another resource attribute value instead; no handle is written
to state.

The consumer checks each export it uses against the export's type. If an
unannotated export forwards another `upstream_state` value or comes from a
provider the consumer does not declare, its type cannot be checked there, and
using it is a validation error. Annotate the export in the upstream to fix it.

`source` is required and resolved relative to the enclosing `.crn` file's directory. The upstream directory must contain a valid Carina configuration (one or more `.crn` files — no filename is privileged) with an `exports` block that publishes the values consumers need.

## State CLI commands

Carina provides several CLI commands for inspecting and managing state:

```bash
# List all managed resources
carina state list

# Show all resources with full attributes
carina state show

# Look up a specific resource or attribute
carina state lookup vpc
carina state lookup vpc.vpc_id

# Refresh state from cloud providers
carina state refresh

# Force unlock a stuck state lock
carina force-unlock <lock-id>

# Delete a state bucket (destructive)
carina state bucket-delete <bucket-name> --force
```

## State locking

Carina locks state during `apply` and `destroy` to prevent concurrent modifications, with both backends: the local backend writes a lock file next to the state file, and the S3 backend writes a `<key>.lock` object. `plan` does not take the lock; it warns if the state changed while it was planning. A running operation keeps renewing its lock, and a lock left behind by a crashed run expires after an hour and can then be taken over. To release a stuck lock sooner, use `carina force-unlock <lock-id>`.

You can disable locking with the `--lock=false` flag:

```bash
carina apply --lock=false
```
