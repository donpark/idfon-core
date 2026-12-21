# Carried state

Carried state is any state that outlives the operation that made it and can
steer a later one: a process-wide static, a singleton's field, a value saved
to defaults or disk, a per-contact memory, a queued retry, a flag set in one
call and read in the next. Every idfon repo follows the rule below, and
`scripts/carried-state.py` checks it.

## Why

These bugs all came from state that outlived what it described, and code
that later trusted it:

- A remote that restarted elsewhere couldn't be dialed while an old
  connection held its dead path (our iroh fork, `docs/forks.md` in
  idfon-home).
- A bad call lowered the next call's video start (#151), and the video
  rate's target fell while the camera was off (#149).
- An app's mic pusher kept the previous call's sample rate when a new call
  started while it still ran (2026-12-20).
- Prompt dates that buggy app builds wrote (the date was saved even when the
  prompt never reached the screen) kept blocking the prompt after the fix
  shipped (2026-12-20).

The prompt dates had an age limit and it did not help: the value was
fresh, but wrong. An app update keeps everything the old build saved, so
updating quickly can't clear a wrong value either. Only code that knows which logic
wrote a value can tell a true one from a false one.

## The rule

Everything that carries state declares:

1. **Scope:** what it belongs to (a call, a ring, a launch, an install, a
   contact, a network…), and the point that ends it. At that point it is
   reset or dropped, and code checks it is still in scope before using it.
2. **Version,** for anything saved: which version of its logic wrote it.
   A change that alters what the value means, or fixes how it is written,
   bumps the version, and every value an older version wrote stops counting,
   however fresh.
3. **Expiry,** for anything that steers a decision (a prompt's "seen" date,
   a remembered rate, a preferred path). There is no "forever": a value the
   user chose is a setting, not a memo.
4. **An authoritative check** wherever one exists: the OS permission state,
   the live connection, the actual audio format, CallKit's call list. A
   memo may refine what the authority says; it must never override it.

Unknown is not fresh. A value whose age, version or scope can't be read
doesn't count.

## Heal, don't just log

idfon is built and supported by one person: there is no support desk, and
a user stuck in a bad state may never report it. So code that finds itself
stuck gets itself out, restoring the function rather than only logging
that it failed:

- A value that keeps a function from working (a permission never offered,
  a cursor from another store, a key a contact can't open, a grant the edge
  refuses) is dropped or refreshed when that is seen, and the function
  retries from a clean state.
- A stuck state has a way out that needs no reinstall and no developer:
  a version bump voids what older logic saved, an expiry ends what nothing
  else clears, and a check against the authority (the OS, the live
  connection, the edge's answer) overrides the memo.
- A fix to a writer heals the values the bug already wrote. A fix that only
  stops new bad values leaves every installed copy stuck until the user
  happens to clear them.
- What the code healed is logged, so a log still shows that it happened.

## How to apply it

- **Annotate** every site the check finds, in the comment just above it:

  ```
  // carried-state: scope=call, ends=media_call_close drops it
  ```

  `scope=` is one of `call leg ring room session connection request launch
  install contact network process setting cache build test` (join two with
  `+`); `ends=` says what clears, resets or expires it. Declarations on
  consecutive lines share the first one's annotation. `process` is for state
  that is meant to live as long as the process (counters read as deltas, a
  registered callback); say why in `ends=`.
- **Saved memos** in the apps use `MemoSlot` (idfon-apple `Memo.swift`):
  it stores the value with its write time, its version and the writing
  build, and a read drops anything expired, from another version, from the
  future, or in an older format. A defaults write that stores a bare date
  fails the check.
- **Saved memos** in Rust use `idfon_core::memo::Memo` (version, write time,
  expiry), the same rules.
- **Run the check** before a PR: `scripts/carried-state.py <paths>` from
  idfon-core, or the repo's own test script, which runs it. It fails on any
  site without an annotation. `--list` prints every site with its scope.

## Reviewing a change

- A new static, singleton field, saved value or queue: is its scope the
  smallest that works, and is the end point real (find the line)?
- A change to what a saved value means, or to how it is written: bump its
  version.
- A value read from storage or a static to make a decision: what happens if
  it came from an earlier call, launch or build?
- A failure path: does it recover by itself, or does it only log? If it is
  stuck, what gets it out without a reinstall?
