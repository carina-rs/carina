---
title: force-unlock
---

Force-release a stuck state lock.

Carina takes a lock on the state backend during `apply`, `destroy`, `state forget` and `state refresh` to prevent concurrent writers. If a previous run was killed before it could release the lock, subsequent runs will refuse to proceed. `force-unlock` removes that lock manually.

If a command (`apply`, `destroy`, `state forget` or `state refresh`) fails and releasing the lock fails too, it reports its own error and also prints a warning with the reason. When the lock may still be held, the warning includes the `carina force-unlock` command to run.

If a command stops because of an internal error (a panic), it releases the lock only when it can confirm that every change it sent to a provider, and its last state write, were saved. Otherwise it keeps the lock, prints what could not be confirmed, and prints the `carina force-unlock` command. Check the listed changes against the provider before you run it. A process that is killed outright cannot release its lock.

Only use this when you are certain no other Carina process is currently writing to the same state. Releasing a lock while another process holds it can corrupt state.

During a pending backend migration, `force-unlock` targets the OLD backend recorded in `carina-backend.lock`.

## Usage

```bash
carina force-unlock <LOCK_ID> [PATH]
```

- **LOCK_ID** -- the ID printed by the failed run (or by the backend's lock metadata).
- **PATH** -- defaults to `.`. Must be a directory containing the backend configuration.

## Examples

Release the lock identified in a failed run:

```bash
carina force-unlock 1730000000000-abcd1234
```
