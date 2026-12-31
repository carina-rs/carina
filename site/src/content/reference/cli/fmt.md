---
title: fmt
---

Format `.crn` files. The formatter aligns attributes within each block and applies consistent indentation, matching the formatting the LSP applies on **Format Document**.

The result depends only on the file contents. Formatting does not need providers or `carina init`. List literals (`attr = [{ ... }]`) and nested blocks are kept in the syntax you wrote; [`carina lint`](/reference/cli/lint/) suggests block syntax where appropriate.

A file that does not follow the Carina syntax is reported and left unchanged, and the command exits with a non-zero status. Other files in the directory are still formatted.

Heredocs are kept as written, and a `,` or `)` after one goes on the line below the closing marker. If text earlier on the output line would keep Carina from recognizing the `<<`, such as a comment with an apostrophe, the heredoc becomes an ordinary string with the same value.

Comments are never removed. A comment on the same line as an entry, an opening `{` or a closing `}` stays on that line. A `/* */` comment between a comma and the next entry on the same line belongs to that next entry. A comment on its own line between entries keeps its own line. Consecutive blank lines inside a block are reduced to one.

Trailing `#` and `//` comments on consecutive lines are aligned to one column, two spaces after the longest line of the group. Lines with an opening `{` or a closing `}`, `]` or `)` take part, so a group can span nesting levels:

```crn
mock.test.Resource {  # why
  tags = {            # t
    Name = 'x'        # n
  }                   # end
}                     # out
```

A line without a trailing comment, a blank line or a line with only a comment ends the group. A trailing `/* */` comment is not aligned and also ends the group. Full-width characters count as two columns.

## Usage

```bash
carina fmt [OPTIONS] [PATH]
```

**PATH** defaults to `.` (current directory). It must be a directory — single-file paths are rejected. Without `--recursive`, only the `.crn` files directly inside PATH are formatted.

## Flags

### `--check`, `-c`

Exit with a non-zero status if any file would be reformatted. Does not modify files. Intended for CI.

### `--diff`

Print the formatting diff to stdout without rewriting any files. Combine with `--check` to also exit non-zero when any file would be reformatted.

### `--recursive`, `-r`

Recurse into subdirectories of PATH and format `.crn` files, skipping hidden directories, `target`, and `node_modules`. Each canonical directory is visited once.

## Examples

Format every `.crn` file in the current directory:

```bash
carina fmt
```

Format the `.crn` files in another directory:

```bash
carina fmt infra/network
```

Format `.crn` files under the current tree, skipping hidden directories, `target`, and `node_modules`:

```bash
carina fmt --recursive
```

Show the diff without writing changes:

```bash
carina fmt --diff
```

Verify formatting in CI:

```bash
carina fmt --check --recursive
```
