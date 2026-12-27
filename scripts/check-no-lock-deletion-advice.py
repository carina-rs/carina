#!/usr/bin/env python3
"""Keep provider-lock deletion advice out of tracked prose and Rust strings."""

import argparse
from collections import Counter
from pathlib import Path
import re
import subprocess
import sys


RULE = ('site/src/content/reference/registry/protocol.md, '
        '§2 "Operator recovery operations" / "Never entry deletion", and §9')
DELETE = re.compile(
    r"\b(?:delet(?:e|es|ed|ing|ion)|remov(?:e|es|ed|ing|al)|discard(?:s|ed|ing)?|"
    r"eras(?:e|es|ed|ing)|unlink(?:s|ed|ing)?|drop(?:s|ped|ping)?|"
    r"recreat(?:e|es|ed|ing|ion)|regenerat(?:e|es|ed|ing|ion)|"
    r"clear(?:s|ed|ing)?|renam(?:e|es|ed|ing)|mov(?:e|es|ed|ing)(?:\s+aside)?)\b",
    re.IGNORECASE,
)
LOCK_TARGET = (
    r"\bcarina-providers\.lock\b|(?<!state )(?<!backend )\block(?:[ -]?files?|\s+entr(?:y|ies))\b|"
    r"\bprovider\s+lock\b"
)
FORMAT_ONLY_FILE = r"\b(?:file|it)\b[^,;:.!?]*?\bversion\s+line\b"
TARGET = re.compile(
    rf"(?P<lock_target>{LOCK_TARGET})|(?P<entry>\bentr(?:y|ies)\b)|"
    rf"(?:{FORMAT_ONLY_FILE})|(?P<bare_lock>\block\b(?![.-]\w))",
    re.IGNORECASE,
)
LOCK_CONTEXT = re.compile(
    rf"(?:{LOCK_TARGET})|(?<![\w.-])(?<!state )(?<!backend )lock(?![\w.-])",
    re.IGNORECASE,
)
ANTECEDENT = re.compile(rf"{LOCK_CONTEXT.pattern}|{FORMAT_ONLY_FILE}", re.IGNORECASE)
OBJECT_GAP = re.compile(r"\s+(?:[^\s,;:]+\s+){0,4}")
PASSIVE_GAP = re.compile(
    r"\s+(?:(?:can|may|might|could|should|must|would|will)\s+(?:(?:not|never)\s+)*be|"
    r"(?:has|have|had|needs?|needed)\s+to\s+be|is|are|was|were|be)\s+"
    r"(?:(?:not|never|\w+ly)\s+){0,3}", re.IGNORECASE,
)
RUST_TOKEN = re.compile(
    r"(?P<test_module>#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{)|"
    r"//[^\n]*|(?P<block>/\*)|'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|[^\n])|[^'\\\n])'|"
    r'\b(?:br|cr|r)(?P<hashes>\#*)"(?P<raw>[\s\S]*?)"(?P=hashes)|'
    r'(?P<quoted>"(?:\\[\s\S]|[^"\\])*")|(?P<brace>[{}])', re.MULTILINE,
)


def normalized(text):
    return " ".join(text.split())


def sentences(text, line):
    start = 0
    for boundary in re.finditer(r"(?<=[.!?])\s+|\Z", text):
        piece = text[start:boundary.start()]
        if piece.strip():
            leading = len(piece) - len(piece.lstrip())
            yield line + text.count("\n", 0, start + leading), normalized(piece)
        start = boundary.end()


def markdown_strings(text):
    paragraph = []
    start = 1
    for line, body in enumerate(text.splitlines(keepends=True), 1):
        body = re.sub(r"^[ \t]*(?:>[ \t]*)+", "", body)
        if body.strip():
            if not paragraph:
                start = line
            paragraph.append(body)
        elif paragraph:
            yield "".join(paragraph), start
            paragraph = []
    if paragraph:
        yield "".join(paragraph), start


def rust_strings(text):
    position = 0
    test_depth = 0
    while match := RUST_TOKEN.search(text, position):
        position = match.end()
        if match.group("test_module"):
            test_depth += 1
        elif match.group("block"):
            depth = 1
            while depth and (marker := re.search(r"/\*|\*/", text[position:])):
                depth += 1 if marker[0] == "/*" else -1
                position += marker.end()
            if depth:
                return
        elif match.group("brace"):
            if test_depth:
                test_depth += 1 if match["brace"] == "{" else -1
        elif test_depth:
            continue
        elif match.group("raw") is not None:
            yield match["raw"], text.count("\n", 0, match.start("raw")) + 1
        elif match.group("quoted"):
            literal = match["quoted"][1:-1]
            # Rust's escaped newline consumes all following whitespace.
            literal = re.sub(r"\\\r?\n\s*", "", literal)
            literal = re.sub(r'\\(["\\nrt])',
                             lambda part: {"n": "\n", "r": "\r", "t": "\t"}.get(part[1], part[1]),
                             literal)
            yield literal, text.count("\n", 0, match.start()) + 1


def deletion_advice(sentence, previous_sentence="", rust=False):
    # Formatting and quote marks do not change which noun is the object.
    sentence = re.sub(r"[`'\"*_]", "", sentence)
    previous_sentence = re.sub(r"[`'\"*_]", "", previous_sentence)
    if re.search(r"\brm\s+[^,;:\n]*\bcarina-providers\.lock\b", sentence):
        return True
    for verb in DELETE.finditer(sentence):
        moving = verb[0].lower().startswith("mov")
        if (verb[0].lower().startswith(("delet", "remov"))
                and re.match(r"\s+it\b", sentence[verb.end():], re.IGNORECASE)
                and (ANTECEDENT.search(sentence[:verb.start()])
                     or ANTECEDENT.search(previous_sentence))):
            return True
        for target in TARGET.finditer(sentence):
            gap = sentence[verb.end():target.start()]
            if target.group("bare_lock") and not (
                re.fullmatch(r"\s+the\s+", gap, re.IGNORECASE)
                and not re.match(r"\s+held\s+by\b", sentence[target.end():], re.IGNORECASE)
                and re.search(r"\bcarina\s+init\b|\{init\}|\bproviders?\b", sentence,
                              re.IGNORECASE)
            ):
                continue
            if target.group("entry") and not (
                LOCK_CONTEXT.search(sentence)
                or re.search(r"\bcarina\s+init\b|\bentr(?:y|ies)\s+from\b", sentence,
                             re.IGNORECASE)
                or (rust and re.search(r"\{[^{}]*\}", sentence)
                    and re.search(r"\bproviders?\b|\b(?:re-?)?run(?:ning)?\b", sentence,
                                  re.IGNORECASE)
                    and not re.search(r"\b(?:cache|cached|resource|state)\s+$",
                                      sentence[:target.start()], re.IGNORECASE))
            ):
                continue
            from_lock = (target.group("lock_target")
                         and re.fullmatch(r"\s+[^,;:]*\bfrom\s+(?:the\s+)?", gap,
                                          re.IGNORECASE))
            # A later clause describing reads from the lock is not a deletion object.
            if from_lock and re.search(r"\b(?:and|so|then|that|to)\b", gap, re.IGNORECASE):
                continue
            if (target.start() >= verb.end()
                    and (OBJECT_GAP.fullmatch(gap) or from_lock)):
                if not moving or "aside" in verb[0].lower() or re.match(
                    r"\s+aside\b", sentence[target.end():], re.IGNORECASE
                ):
                    return True
            # Negation is deliberately not an exemption for lock deletion advice.
            if (not moving and target.end() <= verb.start()
                    and PASSIVE_GAP.fullmatch(sentence[target.end():verb.start()])):
                return True
    return False


def included(path):
    if path.suffix == ".md":
        return (path.name != "CLAUDE.md" and path.parts[0] != "notes"
                and path.parts[:2] != ("docs", "specs"))
    return (path.suffix == ".rs" and len(path.parts) >= 3
            and path.parts[0].startswith("carina-") and path.parts[1] == "src"
            and path.parts[0] != "carina-state" and "tests" not in path.parts[2:-1]
            and not path.name.endswith("tests.rs"))


def scan(root):
    tracked = subprocess.run(["git", "ls-files", "-z"], cwd=root, check=True,
                             stdout=subprocess.PIPE).stdout.decode().split("\0")
    hits = []
    for name in sorted(set(tracked) - {""}):
        path = Path(name)
        if not included(path):
            continue
        text = (root / path).read_text()
        strings = markdown_strings(text) if path.suffix == ".md" else rust_strings(text)
        for literal, line in strings:
            previous_sentence = ""
            for location, sentence in sentences(literal, line):
                if deletion_advice(sentence, previous_sentence, rust=path.suffix == ".rs"):
                    hits.append((name, location, sentence))
                previous_sentence = sentence
    return hits


def read_allowlist(path):
    allowed = {}
    for line, body in enumerate(path.read_text().splitlines(), 1):
        if not body.strip() or body.startswith("#"):
            continue
        parts = body.split("\t")
        if (len(parts) != 3 or not parts[1].isdigit() or int(parts[1]) < 1
                or not parts[2] or parts[2] != normalized(parts[2])):
            raise ValueError(f"{path}:{line}: invalid allowlist entry")
        key = (parts[0], parts[2])
        if key in allowed:
            raise ValueError(f"{path}:{line}: duplicate allowlist entry: {parts[0]}: {parts[2]}")
        allowed[key] = int(parts[1])
    return allowed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--allowlist", type=Path)
    parser.add_argument("--list-hits", action="store_true")
    args = parser.parse_args()
    try:
        allowlist = args.allowlist or args.root / "scripts/lock-deletion-advice-allowlist.txt"
        allowed = read_allowlist(allowlist)
        hits = scan(args.root)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"ERROR: {error}\nSee {RULE}.", file=sys.stderr)
        return 1

    counts = Counter((path, sentence) for path, _, sentence in hits)
    failed = False
    for path, line, sentence in hits:
        key = (path, sentence)
        if key not in allowed:
            print(f"{path}:{line}: new hit: {sentence}")
            failed = True
        elif counts[key] != allowed[key]:
            print(f"{path}:{line}: changed count: expected {allowed[key]}, found {counts[key]}: {sentence}")
            failed = True
        elif args.list_hits:
            print(f"{path}:{line}: allowlisted: {sentence}")
    for (path, sentence), count in allowed.items():
        if (path, sentence) not in counts:
            print(f"{path}: stale entry: expected {count}, found 0: {sentence}")
            failed = True
    if failed:
        print(f"Provider-lock deletion advice check failed. See {RULE}.")
        return 1
    print(f"OK: provider-lock deletion advice check ({len(hits)} allowlisted hits).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
