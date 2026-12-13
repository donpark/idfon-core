#!/usr/bin/env python3
"""Delete superseded and idle cargo build intermediates (`pnpm clean`;
`pnpm build` here and in idfon-sdk run it after building).

cargo never deletes a unit (one crate x target x features x profile x deps)
once built: every dependency bump or feature change leaves a full copy of each
downstream crate behind, so target/ grows by gigabytes per pin bump. This keeps

  - the newest copy of each unit config (same crate, target, features, profile,
    flags, built by any toolchain) built within --keep-days: the latest build
    of everything that was built in that window,
  - every unit built within --grace-days (recent builds, branch switches),
  - every unit those depend on (the deps in cargo's fingerprint files),

and deletes every other unit, plus incremental sessions untouched for
--grace-days. Superseded copies go once they are older than --grace-days.

Only cargo's profile dirs (those holding a .cargo-lock) are touched; anything
else under target/ (patchbay-video, clips, doc) is left alone. Top-level
outputs (target/release/idfond, the dylib) are copies, so they stay. If a cargo
build holds any profile dir's lock, nothing is deleted. `pnpm clean:all` is
`cargo clean`.

usage: cargo-gc.py [--dry-run] [-v] [--grace-days N] [--keep-days N] [--target-dir DIR]
"""
import argparse
import collections
import fcntl
import json
import os
import re
import shutil
import sys
import time

LOCK_FILES = ('.cargo-build-lock', '.cargo-lock')
HASH_RE = re.compile(r'-([0-9a-f]{16})(?=\.|$)')
# Fingerprint fields that name a unit config. Left out: deps (what a newer
# copy supersedes), rustc (a toolchain update supersedes), local and
# declared_features (change without making a different artifact). Build-script
# run units zero target/profile/path/config/compile_kind, so all of a package's
# runs in a profile share a key; the older ones stay live through the deps of
# the units that use them.
CONFIG_FIELDS = ('features', 'target', 'profile', 'path', 'rustflags', 'config', 'compile_kind')


class Unit:
    __slots__ = ('paths', 'deps', 'mtime', 'fps', 'key', 'pkg')

    def __init__(self, pkg):
        self.pkg, self.paths, self.deps, self.mtime, self.fps, self.key = pkg, [], [], 0.0, [], None


def read_fingerprint_dir(fpdir, unit, prof):
    keys = []
    for e in os.scandir(fpdir):
        try:
            unit.mtime = max(unit.mtime, e.stat(follow_symlinks=False).st_mtime)
        except FileNotFoundError:
            continue
        if not e.name.endswith('.json'):
            continue
        try:
            with open(e.path) as f:
                d = json.load(f)
            with open(e.path[:-5]) as f:
                # cargo writes the u64 fingerprint as hex of its little-endian bytes
                unit.fps.append(int.from_bytes(bytes.fromhex(f.read().strip()), 'little'))
        except (OSError, ValueError):
            continue
        unit.deps += [dep[3] for dep in d.get('deps', []) if isinstance(dep, list) and len(dep) >= 4]
        keys.append((e.name, json.dumps([d.get(k) for k in CONFIG_FIELDS])))
    if keys:
        unit.key = (prof, unit.pkg, tuple(sorted(keys)))


def profile_dirs(target):
    """target/<profile> and target/<triple>/<profile> dirs: those cargo locks."""
    out = []
    for e in os.scandir(target):
        if not e.is_dir(follow_symlinks=False):
            continue
        if any(os.path.exists(os.path.join(e.path, n)) for n in LOCK_FILES):
            out.append(e.path)
            continue
        for e2 in os.scandir(e.path):
            if e2.is_dir(follow_symlinks=False) and any(
                    os.path.exists(os.path.join(e2.path, n)) for n in LOCK_FILES):
                out.append(e2.path)
    return out


def lock_all(profs):
    """Take every profile dir's cargo locks without waiting; None if a build holds one."""
    fds = []
    for p in profs:
        for n in LOCK_FILES:
            path = os.path.join(p, n)
            if not os.path.exists(path):
                continue
            fd = os.open(path, os.O_RDWR)
            fds.append(fd)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                for f in fds:
                    os.close(f)
                return None
    return fds


def collect(profs):
    """Units, incremental session dirs, and new-layout unit dirs that hold files
    but no fingerprint/ (a delete cut short, or a build that died mid-unit).
    Empty fingerprint-less dirs (cargo makes them for doctest units) stay."""
    units, incr, orphans = [], [], []
    for prof in profs:
        oldfp = os.path.join(prof, '.fingerprint')
        if os.path.isdir(oldfp):
            # Old layout: .fingerprint/<name>-<hash>, artifacts named *-<hash>*.
            byhash = {}
            for e in os.scandir(oldfp):
                m = HASH_RE.search(e.name)
                if not m:
                    continue
                u = Unit(e.name[:m.start()])
                read_fingerprint_dir(e.path, u, prof)
                u.paths.append(e.path)
                byhash[m.group(1)] = u
                units.append(u)
            for sub in ('deps', 'build', 'examples'):
                d = os.path.join(prof, sub)
                if os.path.isdir(d):
                    for e in os.scandir(d):
                        m = HASH_RE.search(e.name)
                        if m and m.group(1) in byhash:
                            byhash[m.group(1)].paths.append(e.path)
        else:
            # New layout: build/<pkg>/<hash>/{fingerprint,out,...}
            b = os.path.join(prof, 'build')
            if os.path.isdir(b):
                for pkg in os.scandir(b):
                    if not pkg.is_dir(follow_symlinks=False):
                        continue
                    for h in os.scandir(pkg.path):
                        fpd = os.path.join(h.path, 'fingerprint')
                        if not os.path.isdir(fpd):
                            if h.is_dir(follow_symlinks=False) and has_files(h.path):
                                orphans.append(h.path)
                            continue
                        u = Unit(pkg.name)
                        read_fingerprint_dir(fpd, u, prof)
                        u.paths.append(h.path)
                        units.append(u)
        inc = os.path.join(prof, 'incremental')
        if os.path.isdir(inc):
            incr += [e.path for e in os.scandir(inc) if e.is_dir(follow_symlinks=False)]
    return units, incr, orphans


def has_files(path):
    return any(fns for _, _, fns in os.walk(path))


def newest_mtime(path, depth):
    m = os.lstat(path).st_mtime
    if depth and os.path.isdir(path) and not os.path.islink(path):
        for e in os.scandir(path):
            try:
                m = max(m, newest_mtime(e.path, depth - 1))
            except FileNotFoundError:
                pass
    return m


def account(path, inodes):
    """Count path's files into inodes (inode -> [nlink, bytes, links seen]); a file
    is freed once all its links go (rustc hard-links object files between units
    and incremental sessions). Returns the inodes seen."""
    seen = []

    def add(p):
        try:
            st = os.lstat(p)
        except FileNotFoundError:
            return
        r = inodes.setdefault(st.st_ino, [st.st_nlink, st.st_blocks * 512, 0])
        r[2] += 1
        seen.append(st.st_ino)
    if os.path.isdir(path) and not os.path.islink(path):
        for dp, _, fns in os.walk(path):
            for fn in fns:
                add(os.path.join(dp, fn))
    else:
        add(path)
    return seen


def freed_bytes(inodes, keys):
    return sum(inodes[i][1] for i in set(keys) if inodes[i][2] >= inodes[i][0])


ERRORS = []


def _rmtree_error(func, path, exc):
    ERRORS.append(path)


def rmtree(path):
    if sys.version_info >= (3, 12):
        shutil.rmtree(path, onexc=_rmtree_error)
    else:
        shutil.rmtree(path, onerror=_rmtree_error)


def remove(path):
    if os.path.isdir(path) and not os.path.islink(path):
        # fingerprint/ first: a unit cut short mid-delete must look unbuilt to
        # cargo, not fresh with half its out/ gone.
        fp = os.path.join(path, 'fingerprint')
        if os.path.isdir(fp):
            failed = len(ERRORS)
            rmtree(fp)
            if len(ERRORS) > failed:
                return  # keep out/: a fingerprint without its outputs would look fresh
        rmtree(path)
    else:
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        except OSError:
            ERRORS.append(path)


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    ap = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    ap.add_argument('--dry-run', '-n', action='store_true', help='report only')
    ap.add_argument('--verbose', '-v', action='store_true', help='list the biggest packages removed')
    ap.add_argument('--grace-days', type=float, default=2, help='keep every unit built this recently (default 2)')
    ap.add_argument('--keep-days', type=float, default=30,
                    help='keep the newest copy of each unit config built this recently (default 30)')
    ap.add_argument('--target-dir', default=os.environ.get('CARGO_TARGET_DIR') or os.path.join(here, '..', 'target'))
    a = ap.parse_args()

    target = os.path.abspath(a.target_dir)
    if not os.path.isdir(target):
        print(f'cargo-gc: no target dir at {target}')
        return 0
    now = time.time()
    grace_cut, keep_cut = now - a.grace_days * 86400, now - a.keep_days * 86400

    profs = profile_dirs(target)
    locks = [] if a.dry_run else lock_all(profs)  # a dry run never blocks a build
    if locks is None:
        print('cargo-gc: a cargo build is running in this target dir; skipped')
        return 0

    units, incr, orphans = collect(profs)
    roots = [u for u in units if u.mtime >= grace_cut]
    newest = {}
    for u in units:
        if u.key is not None and u.mtime >= keep_cut and (u.key not in newest or u.mtime > newest[u.key].mtime):
            newest[u.key] = u
    roots += newest.values()

    byfp = {fp: u for u in units for fp in u.fps}
    live, stack = set(), roots
    while stack:
        u = stack.pop()
        if id(u) in live:
            continue
        live.add(id(u))
        stack.extend(byfp[d] for d in u.deps if d in byfp and id(byfp[d]) not in live)

    garbage = [u for u in units if id(u) not in live]
    stale_incr = [p for p in incr if newest_mtime(p, 2) < grace_cut]
    stale_orphans = [p for p in orphans if newest_mtime(p, 2) < grace_cut]

    inodes, unit_inodes = {}, []
    for u in garbage:
        unit_inodes.append((u.pkg, [i for p in u.paths for i in account(p, inodes)]))
    for p in stale_incr + stale_orphans:
        account(p, inodes)
    freed = freed_bytes(inodes, inodes.keys())
    per_pkg = collections.Counter()
    if a.verbose:
        for pkg, keys in unit_inodes:
            per_pkg[pkg] += freed_bytes(inodes, keys)

    if not a.dry_run:
        for u in garbage:
            for p in u.paths:
                remove(p)
        for p in stale_incr + stale_orphans:
            rmtree(p)
        for prof in profs:  # new layout leaves empty build/<pkg>/ dirs
            b = os.path.join(prof, 'build')
            if os.path.isdir(b) and not os.path.isdir(os.path.join(prof, '.fingerprint')):
                for pkg in os.scandir(b):
                    if pkg.is_dir(follow_symlinks=False) and not any(os.scandir(pkg.path)):
                        try:
                            os.rmdir(pkg.path)
                        except OSError:
                            pass
    for fd in locks:
        os.close(fd)

    verb = 'would free' if a.dry_run else 'freed'
    print(f'cargo-gc: {verb} {freed / 2**30:.1f} GiB: {len(garbage)} of {len(units)} units, '
          f'{len(stale_incr)} of {len(incr)} incremental sessions'
          f'{f", {len(stale_orphans)} unbuilt unit dirs" if stale_orphans else ""} ({target})')
    if ERRORS:
        print(f'cargo-gc: {len(ERRORS)} paths could not be deleted (freed is an upper bound), e.g. {ERRORS[0]}')
    if a.verbose:
        for pkg, n in per_pkg.most_common(10):
            print(f'  {n / 2**30:6.2f} GiB  {pkg}')
    return 0


if __name__ == '__main__':
    sys.exit(main())
