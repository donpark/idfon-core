#!/usr/bin/env python3
"""Every piece of carried state must say what it belongs to and what ends it.

Carried state outlives the operation that made it (a call, a ring, a launch,
an install, a build) and can steer a later one. It keeps causing bugs:
a bad call that lowered the next call's video start (#151), an app's mic
pusher that kept the previous call's sample rate, and prompt dates that
buggy app builds wrote, fresh and false, which kept blocking the prompt
after the fix (2026-12-20). The rule and its reasons: docs/carried-state.md.

This check finds where such state is declared or written and fails unless
each has an annotation in the comment just above it (or on its line):

    // carried-state: scope=call, ends=media_call_close drops it

`scope=` is one of SCOPES (join two with `+`, e.g. `contact+network`).
`ends=` says what clears, resets or expires it. A defaults write that stores
a date or a time also needs `version=` (use the MemoSlot type, which writes
the version and the expiry for you, rather than a bare date). Declarations
on consecutive lines share the first one's annotation, and so do defaults
writes of the same key in one file (annotate one of them). A key written as
a string literal is the same key anywhere in the file; one written as a name
(`key`, `Self.key`) is the same key only inside one type, since two types
can each have their own `key`.

What it looks for:
  Rust   statics with interior mutability (Mutex, RwLock, atomics, OnceLock,
         LazyLock, Lazy, OnceCell, Cell, RefCell), `static mut`,
         `thread_local!`, `lazy_static!`, and struct fields holding a
         shared collection (`Mutex<HashMap…>`, `RwLock<Vec…>`, `DashMap`):
         a server's or daemon's long-lived state; not in test modules.
  Swift  stored `static var`/`class var`, file-scope `var`, `static let
         shared` singletons, and defaults writes (`.set(…, forKey:)`).
  TS/JS  module-level `let`/`var`, and module-level `new Map/Set/…`.

    scripts/carried-state.py PATH...           # check
    scripts/carried-state.py --list PATH...    # print every site and its scope
"""
import os
import re
import sys

SCOPES = {
    "call",        # one call (ends at hang-up)
    "leg",         # one listen or publish leg of a call
    "ring",        # one ring, until answered, declined or timed out
    "room",        # one room (group call) membership
    "session",     # one session: an agent turn loop, a sheet, a flow
    "connection",  # one connection to a peer
    "request",     # one request or operation in flight
    "launch",      # one app or daemon process launch
    "install",     # one install (survives launches and app updates)
    "contact",     # one contact or peer
    "network",     # one network (Wi-Fi, cellular, path)
    "process",     # the whole process, by design (counters, registered callbacks)
    "setting",     # a value the user chose, meant to persist
    "cache",       # a cache revalidated on every read
    "build",       # one build (values that a new build must not reuse)
    "test",        # test-only state
}

SKIP_DIRS = {".git", "node_modules", "dist", "build", "target", ".build", ".derived", ".derived-sim",
             "DerivedData", "Vendor", "vendor", "Pods", "tests", "Tests", "IdfonTests", "IdfonUITests",
             "Checks", "examples", "benches", "fixtures", "__tests__", "legacy", "coverage", ".next", "out"}

RUST_STATIC = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?static\s+(mut\s+)?([A-Za-z0-9_]+)\s*:\s*(.+)$")
RUST_MUTABLE = re.compile(r"\b(Mutex|RwLock|Atomic\w+|OnceLock|OnceCell|LazyLock|Lazy|Cell|RefCell|UnsafeCell|"
                          r"ArcSwap\w*|DashMap)\b")
RUST_MACRO = re.compile(r"^\s*(thread_local|lazy_static)!")
RUST_SHARED_FIELD = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?([a-z_][a-z0-9_]*)\s*:\s*(?:Arc<)?(?:std::sync::|tokio::sync::|parking_lot::)?"
    r"(?:(?:Mutex|RwLock)<\s*(?:std::collections::)?(?:HashMap|BTreeMap|HashSet|BTreeSet|Vec|VecDeque|IndexMap)\b|"
    r"DashMap<)")
RUST_TEST_ATTR = re.compile(r"^\s*#\[cfg\((?:all\()?test")

SWIFT_STATIC_VAR = re.compile(
    r"^\s*(?:@\w+(?:\([^)]*\))?\s+)*(?:(?:(?:private|fileprivate|internal|public|open)(?:\(set\))?|nonisolated(?:\(unsafe\))?|final|override)\s+)*"
    r"(?:static|class)\s+(?:(?:weak|unowned|lazy)\s+)*var\s+(\w+)(.*)$")
SWIFT_GLOBAL_VAR = re.compile(
    r"^(?:@\w+(?:\([^)]*\))?\s+)*(?:(?:private|fileprivate|internal|public)\s+)?(?:nonisolated\(unsafe\)\s+)?var\s+(\w+)")
SWIFT_SHARED = re.compile(r"^\s*(?:(?:(?:private|fileprivate|internal|public|open)(?:\(set\))?|nonisolated(?:\(unsafe\))?|final|override)\s+)*"
                          r"static\s+let\s+shared\b")
SWIFT_DEFAULTS_WRITE = re.compile(r"\.set\(.*forKey:")
SWIFT_DEFAULTS_KEY = re.compile(r"forKey:\s*([^)]+?)\s*\)")
SWIFT_TYPE_DECL = re.compile(
    r"^(\s*)(?:(?:public|private|fileprivate|internal|open|final|nonisolated|@\w+(?:\([^)]*\))?)\s+)*"
    r"(class|struct|enum|extension|actor)\s+([\w.]+)"
)


def enclosing_type(lines, index):
    """The type declaration (kind and name) that encloses line `index`: the
    nearest one above it that is indented less; None at file level."""
    indent = len(lines[index]) - len(lines[index].lstrip())
    for i in range(index - 1, -1, -1):
        match = SWIFT_TYPE_DECL.match(lines[i])
        if match and len(match.group(1)) < indent:
            return f"{match.group(2)} {match.group(3)}"
    return None


def defaults_key(lines, index):
    """The key a defaults write on line `index` writes, as the check groups
    writes: a string literal is one key file-wide, a name one per type."""
    key = SWIFT_DEFAULTS_KEY.search(lines[index])
    if not key:
        return None
    text = key.group(1)
    return text if text.startswith('"') else (enclosing_type(lines, index), text)
SWIFT_TIME_VALUE = re.compile(r"\.set\(\s*(Date\(|Date\.now|.*timeIntervalSince1970|.*timeIntervalSinceReferenceDate|"
                              r"[A-Za-z_.]*(?:date|Date|At|at|stamp|Stamp|time|Time)\b\s*,)")

TS_LET = re.compile(r"^(?:export\s+)?(?:let|var)\s+[A-Za-z_$]")
TS_COLLECTION = re.compile(r"^(?:export\s+)?const\s+[A-Za-z_$][\w$]*(?:\s*:\s*[^=]+)?\s*=\s*new\s+"
                           r"(?:Map|Set|WeakMap|WeakSet)\b")

ANNOTATION = re.compile(r"carried-state:\s*(.*)$")


def comment_line(line, lang):
    s = line.strip()
    if not s:
        return False
    if s.startswith(("//", "/*", "*", "*/")):
        return True
    if lang == "rust" and s.startswith("#["):
        return True
    if lang == "swift" and s.startswith("@") and not re.match(r"@\w+(\([^)]*\))?\s+\S", s):
        return True  # an attribute on its own line
    return False


def annotation_for(lines, index, lang):
    """The annotation on the line or in the comment block directly above."""
    m = ANNOTATION.search(lines[index])
    if m:
        return m.group(1)
    i = index - 1
    while i >= 0 and comment_line(lines[i], lang):
        m = ANNOTATION.search(lines[i])
        if m:
            # The annotation may continue on the following comment lines.
            text = m.group(1)
            j = i + 1
            while j < index and comment_line(lines[j], lang) and "carried-state:" not in lines[j]:
                more = re.sub(r"^\s*(///?|/?\*+|\*)\s?", "", lines[j]).strip()
                if not more or "=" not in more and not text.rstrip().endswith((",", ";")):
                    break
                text += " " + more
                j += 1
            return text
        i -= 1
    return None


def parse(text):
    fields = {}
    for part in re.split(r"[;,]\s*(?=[a-z-]+=)", text.strip()):
        if "=" in part:
            key, value = part.split("=", 1)
            fields[key.strip()] = value.strip()
    return fields


def sites(path, lang, lines):
    """(line index, kind, needs_version) for every carried-state site."""
    out = []
    in_tests = False
    depth_at_test = None
    for i, line in enumerate(lines):
        if lang == "rust":
            if RUST_TEST_ATTR.match(line):
                # A test module from here on (they sit at the end of a file).
                nxt = "".join(lines[i + 1:i + 3])
                if re.search(r"^\s*(pub(\([^)]*\))?\s+)?mod\s+\w+", nxt, re.M):
                    in_tests = True
            if in_tests:
                continue
            m = RUST_STATIC.match(line)
            # A lock that guards nothing (`Mutex<()>`) holds no state.
            lock_only = m and re.match(r"(?:std::sync::|tokio::sync::)?(?:Mutex|RwLock)<\(\)>", m.group(3).strip())
            if m and not lock_only and (m.group(1) or RUST_MUTABLE.search(m.group(3))):
                out.append((i, "static " + m.group(2), False))
            elif RUST_MACRO.match(line):
                out.append((i, RUST_MACRO.match(line).group(1) + "!", False))
            elif RUST_SHARED_FIELD.match(line) and not re.search(r"\b(let|fn)\b", line):
                out.append((i, "shared field " + RUST_SHARED_FIELD.match(line).group(1), False))
        elif lang == "swift":
            code = line.split("//", 1)[0]
            m = SWIFT_STATIC_VAR.match(code)
            if m:
                rest = m.group(2)
                brace, equals = rest.find("{"), rest.find("=")
                computed = brace >= 0 and (equals < 0 or brace < equals)
                if not computed:
                    out.append((i, "static var " + m.group(1), False))
                continue
            m = SWIFT_GLOBAL_VAR.match(code)
            if m:
                out.append((i, "global var " + m.group(1), False))
                continue
            if SWIFT_SHARED.match(code):
                out.append((i, "singleton", False))
                continue
            if SWIFT_DEFAULTS_WRITE.search(code):
                out.append((i, "defaults write", bool(SWIFT_TIME_VALUE.search(code))))
        else:
            if TS_LET.match(line) or TS_COLLECTION.match(line):
                name = re.sub(r"^(export\s+)?(let|var|const)\s+", "", line).split()[0].rstrip(":=;")
                out.append((i, "module " + name, False))
    return out


def language(path):
    if path.endswith(".rs"):
        return "rust"
    if path.endswith(".swift"):
        return "swift"
    if path.endswith((".ts", ".mts", ".cts", ".js", ".mjs", ".cjs")) and not path.endswith(".d.ts"):
        return "ts"
    return None


def skipped_file(path):
    name = os.path.basename(path)
    return (name.endswith(("Tests.swift", "Test.swift", ".test.ts", ".test.js", ".spec.ts", ".test.mjs"))
            or name in {"build.rs"})


def walk(roots):
    for root in roots:
        if os.path.isfile(root):
            yield root
            continue
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = sorted(d for d in dirnames if d not in SKIP_DIRS and not d.startswith("."))
            for name in sorted(filenames):
                yield os.path.join(dirpath, name)


def main(argv):
    listing = "--list" in argv
    roots = [a for a in argv if not a.startswith("--")] or ["."]
    problems, count = [], 0
    for path in walk(roots):
        lang = language(path)
        if not lang or skipped_file(path):
            continue
        try:
            with open(path, encoding="utf-8") as handle:
                lines = handle.read().split("\n")
        except (UnicodeDecodeError, OSError):
            continue
        found = sites(path, lang, lines)
        # Defaults writes of one key share the annotation one of them has.
        by_key = {}
        for index, kind, _ in found:
            if kind == "defaults write":
                text = annotation_for(lines, index, lang)
                key = defaults_key(lines, index)
                if text is not None and key:
                    by_key.setdefault(key, parse(text))
        previous = None  # (line index, fields) of the last site, for runs
        for index, kind, needs_version in found:
            count += 1
            text = annotation_for(lines, index, lang)
            key = defaults_key(lines, index) if kind == "defaults write" else None
            if text is None and previous and previous[0] == index - 1:
                fields = previous[1]
            elif text is None and key and key in by_key:
                fields = by_key[key]
            else:
                fields = parse(text) if text is not None else None
            where = f"{path}:{index + 1}"
            if fields is None:
                problems.append(f"{where}: {kind} has no carried-state annotation")
            else:
                scopes = [s for s in fields.get("scope", "").split("+") if s]
                bad = [s for s in scopes if s not in SCOPES]
                if not scopes:
                    problems.append(f"{where}: {kind}: carried-state annotation has no scope=")
                elif bad:
                    problems.append(f"{where}: {kind}: unknown scope {'+'.join(bad)}")
                if not fields.get("ends"):
                    problems.append(f"{where}: {kind}: carried-state annotation has no ends=")
                if needs_version and "version" not in fields:
                    problems.append(f"{where}: {kind} stores a time: use MemoSlot, or add version= and an expiry")
                if listing:
                    print(f"{where}: {kind}: scope={fields.get('scope', '?')} ends={fields.get('ends', '?')}")
            previous = (index, fields)
    if problems:
        print("\n".join(problems), file=sys.stderr)
        print(f"\ncarried-state: {len(problems)} problem(s) in {count} site(s). Annotate each as\n"
              f"  // carried-state: scope=<{'|'.join(sorted(SCOPES))}>, ends=<what clears it>\n"
              f"(rule and reasons: idfon-core docs/carried-state.md)", file=sys.stderr)
        return 1
    if not listing:
        print(f"carried-state: {count} site(s), all annotated")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
