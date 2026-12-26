#!/usr/bin/env python3
"""Deterministic shared fixture for Blood vs Rust comparison.

Usage: fixture.py ROOT {S|M|L}
Real allocated bytes via fallocate (os.posix_fallocate), never sparse.
Prints a JSON manifest line: file count, allocated bytes (du blocks).
"""
import json
import os
import random
import subprocess
import sys

CACHEDIR_SIG = b"Signature: 8a477f597d28d172789f06886806bc55\n"  # 43 bytes


def alloc(path, size):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        if size > 0:
            try:
                os.posix_fallocate(fd, 0, size)
            except OSError:
                os.write(fd, b"\0" * size)
    finally:
        os.close(fd)


def text(path, body):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(body)


def core(root, scale):
    """Bloat kinds with markers, loose large files, edge entries."""
    u = scale  # unit multiplier for hero sizes
    # node_modules beside package.json
    text(f"{root}/Projects/Orchard/package.json", "{}")
    alloc(f"{root}/Projects/Orchard/node_modules/pkg/bundle.js", 12_000_000 * u)
    alloc(f"{root}/Projects/Orchard/node_modules/pkg/index.js", 300_000)
    alloc(f"{root}/Projects/Orchard/src/main.ts", 40_000)
    # Rust target beside Cargo.toml
    text(f"{root}/Projects/Beacon/Cargo.toml", "[package]\nname='beacon'\n")
    alloc(f"{root}/Projects/Beacon/target/debug/beacon", 9_000_000 * u)
    alloc(f"{root}/Projects/Beacon/src/main.rs", 30_000)
    # .venv with pyvenv.cfg
    text(f"{root}/Projects/Py/pyvenv.cfg", "home = /usr/bin\n")
    alloc(f"{root}/Projects/Py/.venv/lib/python3.12/site.py", 2_000_000 * u)
    text(f"{root}/Projects/Py/app.py", "print(1)\n")
    # .next + dist beside package.json
    text(f"{root}/Projects/Lantern/package.json", "{}")
    alloc(f"{root}/Projects/Lantern/.next/build.js", 5_000_000 * u)
    alloc(f"{root}/Projects/Lantern/dist/app.js", 3_000_000 * u)
    # caches: .cache tree + CACHEDIR.TAG cache
    alloc(f"{root}/.cache/tool/blob.bin", 4_000_000 * u)
    text(f"{root}/CacheDir/CACHEDIR.TAG", CACHEDIR_SIG.decode())
    alloc(f"{root}/CacheDir/entry.bin", 2_500_000 * u)
    # loose large files, one per extension family
    alloc(f"{root}/Movies/Field.mov", 8_000_000 * u)
    alloc(f"{root}/Movies/clip.mp4", 6_000_000 * u)
    alloc(f"{root}/Pictures/photo.jpg", 2_000_000 * u)
    alloc(f"{root}/Music/song.mp3", 3_000_000 * u)
    alloc(f"{root}/Archive/backup.zip", 5_000_000 * u)
    alloc(f"{root}/Docs/manual.pdf", 1_500_000 * u)
    # nested source tree 8 deep
    deep = root + "/Deep" + "".join(f"/level{i}" for i in range(8))
    alloc(f"{deep}/leaf.rs", 120_000)
    alloc(f"{deep}/notes.md", 20_000)
    # edge entries
    alloc(f"{root}/Edge/real.bin", 1_200_000)
    os.link(f"{root}/Edge/real.bin", f"{root}/Edge/hardlink.bin")
    os.symlink(f"{root}/Projects", f"{root}/Edge/projects-link")
    alloc(f"{root}/Edge/with space.bin", 700_000)
    alloc(f"{root}/Edge/বাংলা ফাইল.bin", 800_000)
    os.makedirs(f"{root}/Edge/empty", exist_ok=True)
    alloc(f"{root}/Edge/zero.bin", 0)
    alloc(f"{root}/Edge/private/secret.bin", 900_000)
    os.chmod(f"{root}/Edge/private", 0o000)
    # git checkout + linked worktree (real git if available)
    repo = f"{root}/Projects/Repo"
    os.makedirs(repo, exist_ok=True)
    text(f"{repo}/README.md", "# repo\n")
    alloc(f"{repo}/data.bin", 1_100_000)
    try:
        env = dict(os.environ, GIT_AUTHOR_NAME="cmp", GIT_AUTHOR_EMAIL="c@c",
                   GIT_COMMITTER_NAME="cmp", GIT_COMMITTER_EMAIL="c@c")
        subprocess.run(["git", "init", "-q", repo], check=True, env=env)
        subprocess.run(["git", "-C", repo, "add", "-A"], check=True, env=env)
        subprocess.run(["git", "-C", repo, "commit", "-qm", "init"],
                       check=True, env=env)
        subprocess.run(["git", "-C", repo, "worktree", "add", "-q",
                        f"{root}/Projects/Repo-wt"], check=True, env=env)
        alloc(f"{root}/Projects/Repo-wt/wt.bin", 600_000)
    except Exception as e:  # git absent: hand-made .git file shape
        print(f"git worktree fallback: {e}", file=sys.stderr)
        os.makedirs(f"{repo}/.git/worktrees/Repo-wt", exist_ok=True)
        os.makedirs(f"{root}/Projects/Repo-wt", exist_ok=True)
        text(f"{root}/Projects/Repo-wt/.git",
             f"gitdir: {repo}/.git/worktrees/Repo-wt\n")
        alloc(f"{root}/Projects/Repo-wt/wt.bin", 600_000)


def filler(root, count, avg_bytes, seed):
    """Many small files across project trees + node_modules."""
    rng = random.Random(seed)
    exts = [".rs", ".ts", ".md", ".json", ".js", ".txt"]
    for i in range(count):
        bucket = i % 10
        if bucket < 4:
            path = f"{root}/Filler/src/mod{i % 97}/file{i}{exts[i % len(exts)]}"
        elif bucket < 7:
            path = f"{root}/Projects/Orchard/node_modules/dep{i % 53}/f{i}.js"
        elif bucket < 9:
            path = f"{root}/Filler/docs/section{i % 31}/doc{i}.md"
        else:
            path = f"{root}/.cache/tool/entries/e{i}.bin"
        size = max(1024, int(rng.gauss(avg_bytes, avg_bytes / 2)))
        alloc(path, size)


def manifest(root):
    files = 0
    allocated = 0
    for dirpath, dirnames, filenames in os.walk(root):
        # do not descend the private dir for counting either
        dirnames[:] = [d for d in dirnames
                       if os.access(os.path.join(dirpath, d), os.R_OK)]
        for name in filenames:
            p = os.path.join(dirpath, name)
            try:
                st = os.lstat(p)
            except OSError:
                continue
            files += 1
            allocated += st.st_blocks * 512
    return {"files_on_disk": files, "allocated_bytes": allocated}


def main():
    root, size = sys.argv[1], sys.argv[2]
    os.makedirs(root, exist_ok=True)
    if size == "S":
        core(root, 1)
        filler(root, 150, 8192, seed=1)
    elif size == "M":
        core(root, 4)
        filler(root, 19_800, 90_000, seed=2)
    elif size == "L":
        core(root, 4)
        filler(root, 199_800, 10_000, seed=3)
    else:
        sys.exit(f"unknown size {size}")
    print(json.dumps({"fixture": size, **manifest(root)}))


if __name__ == "__main__":
    main()
