---
title: destroy
---

Destroy all resources defined in the configuration. Carina computes a destroy plan and, after confirmation, deletes every managed resource recorded in state for the given directory.

The state decides what is deleted. Each recorded resource is listed under its address in state and deleted once, whatever `moved` blocks the configuration contains. Destroy does not stop on a chain of `moved` blocks (`a` to `b` and `b` to `c`), although `carina plan` rejects it. While the source of a `moved` block is in state, `prevent_destroy` on the declaration of its source or destination protects the resources recorded under both addresses, and under every address that further `moved` blocks connect to them. `prevent_destroy` also protects a resource whose declaration now names another provider instance, and the children of a `for` whose list is known only at apply; see [`prevent_destroy`](/reference/dsl/directives/#prevent_destroy).

Destroy stops without deleting anything if a `moved` block's destination uses another provider instance than the recorded resource, if the block changes the resource type, or if it is inside a module. Correct or remove the `moved` block, then run destroy again.

## Usage

```bash
carina destroy [OPTIONS] [PATH]
```

**PATH** defaults to `.` (current directory). It must be a directory containing one or more `.crn` files.

## Flags

### `--auto-approve`

Skip the interactive confirmation prompt and proceed with the destroy immediately.

### `--lock <BOOL>`

Enable or disable state locking during the destroy. Defaults to `true`. Disable only when you know no other process is touching the same state.

### `--refresh <BOOL>`

Refresh managed-resource state from the cloud provider before computing the destroy plan. Defaults to `true`. When set to `false`, Carina uses cached managed-resource state. Destroy does not evaluate data sources because they do not contribute managed objects to the destroy set.

### `--force`

Destroy even resources protected by an explicit `prevent_destroy = true` or by
their provider schema's destruction-protection default.

### `--parallelism <N>`

Maximum number of destroy effects executed concurrently. Defaults to `8`. The preparatory refresh phase has a separate concurrency limit of `5`.

## Progress and Errors

Every provider must load before destroy starts. Progress is shown the same way as for `carina apply`: spinners on a terminal, and plain lines with a periodic `… Still running` line otherwise (see [Progress output](/reference/cli/apply/#progress-output)).

## Exports After a Destroy

Destroy clears the `exports` values recorded in state only when every delete succeeded.

If a delete failed or was skipped, its outcome is unknown, or the run was interrupted before the final state save, all export values stay exactly as they were before the run. Resources that were deleted are still removed from state, so the kept exports may include stale values that point at resources that no longer exist. `carina export` and configurations that read this state through `upstream_state` see those values until the next successful `carina apply` or `carina destroy`.

To clear them, fix the cause and run `carina destroy` again. This also works when the interrupted run had already deleted every resource: destroy then finds no resources to destroy and clears the remaining exports without asking for confirmation.

## Backend Drift

Before destroying resources, Carina checks the current project backend
against `carina-backend.lock`. If the backend changed, destroy refuses
and points at `carina init --migrate-state`; this prevents silently
reading or writing state from the new backend before migration is
explicit.

## Examples

Destroy everything in the current directory after confirmation:

```bash
carina destroy
```

Destroy without prompting (e.g. in a CI teardown step):

```bash
carina destroy --auto-approve
```

Destroy a specific directory and bypass destruction protection:

```bash
carina destroy --force path/to/config
```
