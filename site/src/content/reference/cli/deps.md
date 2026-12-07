---
title: deps
---

List the direct `upstream_state` dependencies of configuration directories as JSON. Carina checks the full upstream graph before printing any output. No installed providers, backend access, or `carina init` are required.

## Usage

```bash
carina deps <DIR>... --json
```

At least one directory and `--json` are required. Module directories are accepted and have no upstream dependencies.

## Output

Each argument produces one JSON line, in argument order. Upstreams are sorted by binding name; separate bindings to the same source remain separate entries.

Paths resolve symlinks. Directories inside the current directory use normalized relative paths, including `.` for the current directory itself. Directories outside it use absolute paths.

```bash
carina deps chain/c chain/a --json
```

```json
{"directory":"chain/c","upstreams":[{"binding":"b","source":"chain/b"}]}
{"directory":"chain/a","upstreams":[]}
```

## Errors

Duplicate directory arguments, missing upstream directories, cycles, and configuration load errors exit with code `1`. A file or URL used as a source is treated as a missing directory. Every argument is checked before output: if any check fails, stdout is empty and errors go to stderr.

Cycles show only the cycle, excluding any path leading into it:

```text
upstream_state cycle: cyc/x → cyc/y → cyc/z → cyc/x
```

Missing sources identify the binding and its configuration directory:

```text
upstream_state 'nope' in miss/m: source '../nope' does not exist
```

Missing required arguments, including `--json`, produce a usage error with exit code `2`.
