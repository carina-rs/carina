#!/usr/bin/env bash
# Check published asset digests without contacting GitHub.
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
python3 - "$repo_root/scripts/release-published-state.sh" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

script = sys.argv[1]
tag = "v0.14.0-rc.1"
with tempfile.TemporaryDirectory(prefix="carina-published-release-") as temporary:
    root = Path(temporary)
    binary = root / "bin/gh"
    binary.parent.mkdir()
    binary.write_text(
        '#!/bin/sh\n'
        '[ "$*" = "api repos/carina-rs/carina/releases/tags/v0.14.0-rc.1" ] || exit 2\n'
        'printf "%s" "$GH_STDOUT"\n'
        'printf "%s" "$GH_STDERR" >&2\n'
        'exit "$GH_STATUS"\n'
    )
    binary.chmod(0o755)
    env = dict(os.environ, PATH=f"{binary.parent}:{os.environ['PATH']}",
               GITHUB_REPOSITORY="carina-rs/carina")
    assets = root / "release assets"
    assets.mkdir()
    for target in ("linux-x86_64", "linux-aarch64", "macos-x86_64", "macos-aarch64"):
        archive = assets / f"carina-0.14.0-rc.1-{target}.tar.gz"
        archive.write_bytes(target.encode())
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        (assets / f"{archive.name}.sha256").write_text(f"{digest}  {archive.name}\n")
    (assets / "checksums-sha256.txt").write_text(
        "".join(path.read_text() for path in sorted(assets.glob("*.sha256")))
    )
    release_assets = [
        {"name": path.name, "digest": "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()}
        for path in sorted(assets.iterdir())
    ]

    def run(response, error="", status=0, directory=assets):
        return subprocess.run(
            ["bash", script, tag, str(directory)], capture_output=True, text=True, timeout=10,
            env=dict(env, GH_STDOUT=json.dumps(response), GH_STDERR=error, GH_STATUS=str(status)),
        )

    result = run({"message": "Not Found", "status": "404"},
                 "gh: Not Found (HTTP 404)\n", 1)
    assert result.returncode == 0, result.stderr
    assert result.stdout == "published=false\n", result.stdout
    assert result.stderr == "", result.stderr

    for error in ("gh: Internal Server Error (HTTP 500)\n",
                  "gh: To get started with GitHub CLI, please run: gh auth login\n"):
        result = run({"message": "failure"}, error, 1)
        assert result.returncode != 0, error
        assert result.stdout == "", result.stdout
        assert error in result.stderr, result.stderr
        assert "::error::" in result.stderr, result.stderr

    result = run({"assets": release_assets})
    assert result.returncode == 0, result.stderr
    assert result.stdout == "published=true\n", result.stdout
    assert result.stderr == "", result.stderr

    result = run({"assets": release_assets, "draft": True})
    assert result.returncode == 0, result.stderr
    assert result.stdout == "published=false\n", result.stdout
    assert result.stderr == "", result.stderr

    for case, name in (
        ("different", "carina-0.14.0-rc.1-linux-x86_64.tar.gz"),
        ("missing", "checksums-sha256.txt"),
        ("null", "carina-0.14.0-rc.1-linux-aarch64.tar.gz.sha256"),
    ):
        changed = [dict(asset) for asset in release_assets]
        if case == "missing":
            changed = [asset for asset in changed if asset["name"] != name]
        else:
            next(asset for asset in changed if asset["name"] == name)["digest"] = (
                None if case == "null" else "sha256:" + "0" * 64
            )
        result = run({"assets": changed})
        assert result.returncode != 0, case
        assert result.stdout == "", (case, result.stdout)
        assert result.stderr == (
            f"::error::Asset '{name}' is missing from the published release or has a different digest.\n"
            '::error::The published release was left untouched. "Re-run all jobs" rebuilt the archives, '
            'so re-running this workflow run again cannot succeed. If the published assets are complete, '
            'only the Homebrew tap may need a manual update; otherwise tag a new version.\n'
        ), (case, result.stderr)

    empty = root / "empty"
    empty.mkdir()
    result = run({"assets": release_assets}, directory=empty)
    assert result.returncode != 0, result.stdout
    assert result.stdout == "", result.stdout
    assert "::error::" in result.stderr, result.stderr

print("OK: published releases require matching asset digests; missing releases and API errors are handled.")
PY
