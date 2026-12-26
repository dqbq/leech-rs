#!/usr/bin/env python3
"""Blood vs Rust measurement harness. Runs in CI only.

Usage: measure.py --blood BIN --rust BIN --upstream DIR --port DIR --out DIR
Writes OUT/results.json + OUT/summary.md + raw outputs + shots.
Every number comes from a run in this process; failures are recorded,
never hidden.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import time

FRAME = 2880 * 1800 * 4
HERE = os.path.dirname(os.path.abspath(__file__))


def run(cmd, timeout=900, env=None, stdout=subprocess.PIPE):
    t0 = time.perf_counter()
    try:
        p = subprocess.run(cmd, stdout=stdout, stderr=subprocess.PIPE,
                           timeout=timeout, env=env)
        wall = time.perf_counter() - t0
        return {"exit": p.returncode, "wall_s": wall,
                "stdout": p.stdout or b"", "stderr": p.stderr or b""}
    except subprocess.TimeoutExpired as e:
        return {"exit": "timeout", "wall_s": time.perf_counter() - t0,
                "stdout": e.stdout or b"", "stderr": e.stderr or b""}


def timed(binpath, args, env, timeout=900, sink_devnull=False):
    """/usr/bin/time -v wrapper; returns wall/rss/cpu + inner output."""
    cmd = ["/usr/bin/time", "-v", binpath] + args
    r = run(cmd, timeout=timeout, env=env,
            stdout=subprocess.DEVNULL if sink_devnull else subprocess.PIPE)
    err = r["stderr"].decode(errors="replace")
    def grab(pat, cast=float):
        m = re.search(pat, err)
        return cast(m.group(1)) if m else None
    r["max_rss_kb"] = grab(r"Maximum resident set size \(kbytes\): (\d+)", int)
    r["user_s"] = grab(r"User time \(seconds\): ([\d.]+)")
    r["sys_s"] = grab(r"System time \(seconds\): ([\d.]+)")
    r["cpu_pct"] = grab(r"Percent of CPU this job got: (\d+)%", int)
    # inner stderr = everything before GNU time block
    r["inner_stderr"] = err.split("\tCommand being timed:")[0]
    return r


def parse_time_output(text):
    lines = text.strip().splitlines()
    out = {"raw": text}
    if lines:
        m = re.match(r"([\d,]+) files, ([\d,]+) nodes, ([\d,]+) private, "
                     r"(.+?), (.+?) bloat in ([\d,]+) items", lines[0])
        if m:
            out.update(files=int(m.group(1).replace(",", "")),
                       nodes=int(m.group(2).replace(",", "")),
                       private=int(m.group(3).replace(",", "")),
                       total_text=m.group(4), bloat_text=m.group(5),
                       bloat_items=int(m.group(6).replace(",", "")))
    m = re.search(r"read (\d+) ms, finish (\d+) ms", text)
    if m:
        out["read_ms"] = int(m.group(1))
        out["finish_ms"] = int(m.group(2))
    m = re.search(r"(\d+) linked worktrees", text)
    if m:
        out["worktrees"] = int(m.group(1))
    kinds = {}
    for line in lines:
        m = re.match(r"\s+(.+?)\t(\d+)\t(.+)$", line)
        if m:
            kinds[m.group(3).strip()] = {"size_text": m.group(1).strip(),
                                         "count": int(m.group(2))}
    out["kinds"] = kinds
    return out


def stats(vals):
    vals = [v for v in vals if v is not None]
    if not vals:
        return None
    return {"n": len(vals), "median": statistics.median(vals),
            "min": min(vals), "max": max(vals)}


def abba(n):
    """Interleaved order cancelling drift: B R R B B R R B ..."""
    order = []
    pair = ["blood", "rust"]
    while len(order) < n * 2:
        order += pair
        pair = pair[::-1]
    return order[: n * 2]


def drop_caches():
    try:
        subprocess.run("sync; echo 3 | sudo tee /proc/sys/vm/drop_caches",
                       shell=True, timeout=60, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, check=True)
        return True
    except Exception:
        return False


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def loc(root, ext, test_pred):
    total = test = files = test_files = 0
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames
                       if d not in (".git", "target", "site", "node_modules")]
        for name in filenames:
            if not name.endswith(ext):
                continue
            p = os.path.join(dirpath, name)
            with open(p, errors="replace") as f:
                lines = f.read().splitlines()
            files += 1
            total += len(lines)
            if test_pred(name, lines):
                test_files += 1
                test += len(lines)
    return {"files": files, "lines": total, "test_files": test_files,
            "test_lines_by_file": test}


def rust_test_lines(root):
    """Lines inside #[cfg(test)] modules, brace-counted (stated method)."""
    total = 0
    for dirpath, dirnames, filenames in os.walk(os.path.join(root, "src")):
        dirnames[:] = [d for d in dirnames if d != "target"]
        for name in filenames:
            if not name.endswith(".rs"):
                continue
            lines = open(os.path.join(dirpath, name),
                         errors="replace").read().splitlines()
            i = 0
            while i < len(lines):
                if "#[cfg(test)]" in lines[i]:
                    depth = 0
                    started = False
                    while i < len(lines):
                        depth += lines[i].count("{") - lines[i].count("}")
                        if "{" in lines[i]:
                            started = True
                        total += 1
                        i += 1
                        if started and depth <= 0:
                            break
                    continue
                i += 1
    return total


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--blood", required=True)
    ap.add_argument("--rust", required=True)
    ap.add_argument("--upstream", required=True)
    ap.add_argument("--port", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--work", required=True)
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    os.makedirs(args.work, exist_ok=True)
    bins = {"blood": os.path.abspath(args.blood),
            "rust": os.path.abspath(args.rust)}
    env = dict(os.environ)
    R = {"bins": {}, "fixtures": {}, "correctness": {}, "scan": {},
         "render": {}, "startup": {}, "env": {}}

    # --- environment + binary identity ---
    for key in ("GITHUB_SHA", "GITHUB_RUN_ID", "RUNNER_OS", "ImageOS"):
        R["env"][key] = os.environ.get(key)
    for cmd, key in [(["uname", "-a"], "uname"), (["lscpu"], "lscpu"),
                     (["free", "-m"], "free"), (["df", "-T", args.work], "df"),
                     (["rustc", "--version"], "rustc")]:
        r = run(cmd, timeout=60)
        R["env"][key] = r["stdout"].decode(errors="replace").strip()
    flags = ""
    try:
        for line in open("/proc/cpuinfo"):
            if line.startswith("flags"):
                flags = line.strip()
                break
    except OSError:
        pass
    R["env"]["cpu_flags_has_avx2"] = " avx2 " in f" {flags} "
    R["env"]["cpu_flags_has_avx512"] = "avx512" in flags
    for side, path in bins.items():
        info = {"path": path, "size_bytes": os.path.getsize(path),
                "sha256": sha256(path)}
        for cmd, key in [(["file", path], "file"), (["ldd", path], "ldd")]:
            r = run(cmd, timeout=60, env=env)
            info[key] = (r["stdout"] + r["stderr"]).decode(
                errors="replace").strip()
        info["ldd_lines"] = len([l for l in info["ldd"].splitlines()
                                 if "=>" in l])
        R["bins"][side] = info

    fixture_roots = {}
    for size in ("S", "M", "L"):
        root = os.path.join(args.work, f"fixture-{size}")
        print(f"== fixture {size} ==", flush=True)
        r = run([sys.executable, os.path.join(HERE, "fixture.py"), root, size],
                timeout=1800)
        manifest = json.loads(r["stdout"].decode().strip().splitlines()[-1])
        fixture_roots[size] = root
        R["fixtures"][size] = manifest

        # --- correctness gate ---
        gate = {}
        for side in ("blood", "rust"):
            res = run([bins[side], root, "--time"], timeout=600, env=env)
            gate[side] = {"exit": res["exit"],
                          **parse_time_output(
                              res["stdout"].decode(errors="replace"))}
            with open(os.path.join(args.out, f"time-{size}-{side}.txt"),
                      "w") as f:
                f.write(gate[side]["raw"])
        diffs = []
        for field in ("files", "nodes", "private", "total_text",
                      "bloat_text", "bloat_items", "worktrees"):
            if gate["blood"].get(field) != gate["rust"].get(field):
                diffs.append({"field": field,
                              "blood": gate["blood"].get(field),
                              "rust": gate["rust"].get(field)})
        all_kinds = set(gate["blood"]["kinds"]) | set(gate["rust"]["kinds"])
        for kind in sorted(all_kinds):
            if gate["blood"]["kinds"].get(kind) != gate["rust"]["kinds"].get(kind):
                diffs.append({"field": f"kind:{kind}",
                              "blood": gate["blood"]["kinds"].get(kind),
                              "rust": gate["rust"]["kinds"].get(kind)})
        gate["diffs"] = diffs
        R["correctness"][size] = gate
        print(f"correctness {size}: diffs={diffs}", flush=True)

        # --- warm scan, 11 interleaved ABBA ---
        warm = {"blood": [], "rust": []}
        for side in abba(11):
            res = timed(bins[side], [root, "--time"], env, timeout=600)
            parsed = parse_time_output(res["stdout"].decode(errors="replace"))
            warm[side].append({"wall_s": res["wall_s"],
                               "read_ms": parsed.get("read_ms"),
                               "finish_ms": parsed.get("finish_ms"),
                               "max_rss_kb": res["max_rss_kb"],
                               "user_s": res["user_s"], "sys_s": res["sys_s"],
                               "cpu_pct": res["cpu_pct"], "exit": res["exit"]})
        # --- cold scan, 5 interleaved, drop caches before each ---
        cold = {"blood": [], "rust": []}
        cold_ok = True
        for side in abba(5):
            if not drop_caches():
                cold_ok = False
            res = timed(bins[side], [root, "--time"], env, timeout=900)
            parsed = parse_time_output(res["stdout"].decode(errors="replace"))
            cold[side].append({"wall_s": res["wall_s"],
                               "read_ms": parsed.get("read_ms"),
                               "max_rss_kb": res["max_rss_kb"],
                               "exit": res["exit"]})
        R["scan"][size] = {"drop_caches_worked": cold_ok}
        for label, data in (("warm", warm), ("cold", cold)):
            R["scan"][size][label] = {}
            for side in ("blood", "rust"):
                rows = data[side]
                R["scan"][size][label][side] = {
                    "runs": rows,
                    "wall_s": stats([r["wall_s"] for r in rows]),
                    "read_ms": stats([r["read_ms"] for r in rows]),
                    "max_rss_kb_max": max(
                        [r["max_rss_kb"] for r in rows if r["max_rss_kb"]],
                        default=None),
                    "cpu_pct": stats([r.get("cpu_pct") for r in rows]),
                }
        print(f"scan {size} warm median wall: "
              f"blood={R['scan'][size]['warm']['blood']['wall_s']} "
              f"rust={R['scan'][size]['warm']['rust']['wall_s']}", flush=True)

    # --- render exactness on S ---
    s_root = fixture_roots["S"]
    cases = [["0", "1"], ["0.5", "2"], ["0", "10", "1", "6"], ["2", "1"],
             ["0"], ]
    R["render"]["exactness"] = {}
    for side in ("blood", "rust"):
        rows = []
        for case in cases:
            # stream-count: frames are 20.7 MB each, never buffer them
            p = subprocess.Popen([bins[side], s_root, "--render"] + case,
                                 stdout=subprocess.PIPE,
                                 stderr=subprocess.PIPE, env=env)
            nbytes = 0
            nonzero = 0
            try:
                while True:
                    chunk = p.stdout.read(1 << 20)
                    if not chunk:
                        break
                    nbytes += len(chunk)
                    nonzero += sum(1 for b in chunk[::4096] if b)
                code = p.wait(timeout=600)
                err = p.stderr.read()
            except subprocess.TimeoutExpired:
                p.kill()
                code, err = "timeout", b""
            rows.append({"args": case, "exit": code,
                         "bytes": nbytes,
                         "frames": nbytes // FRAME,
                         "whole_frames": nbytes % FRAME == 0,
                         "sampled_nonzero_bytes": nonzero,
                         "stderr_tail": err.decode(
                             errors="replace").strip()[-300:]})
        # missing root + closed pipe
        res = run([bins[side], s_root + "-nope", "--render", "0", "1"],
                  timeout=120, env=env)
        rows.append({"args": ["missing-root"], "exit": res["exit"],
                     "bytes": len(res["stdout"])})
        p1 = subprocess.Popen([bins[side], s_root, "--render", "0", "10"],
                              stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, env=env)
        try:
            head = p1.stdout.read(100)
            p1.stdout.close()
            code = p1.wait(timeout=120)
        except subprocess.TimeoutExpired:
            p1.kill()
            code = "timeout"
            head = b""
        rows.append({"args": ["closed-pipe"], "exit": code,
                     "bytes_read": len(head)})
        R["render"]["exactness"][side] = rows

    # --- render timing on M: 5x 0 10, 3x 0 10 1 6, interleaved ---
    m_root = fixture_roots["M"]
    for label, rargs, n in (("0_10", ["0", "10"], 5),
                            ("0_10_1_6", ["0", "10", "1", "6"], 3)):
        data = {"blood": [], "rust": []}
        for side in abba(n):
            res = timed(bins[side], [m_root, "--render"] + rargs, env,
                        timeout=1200, sink_devnull=True)
            m = re.search(r"(\d+) cells, slowest frame on the CPU (\d+)",
                          res["inner_stderr"])
            data[side].append({
                "wall_s": res["wall_s"], "exit": res["exit"],
                "max_rss_kb": res["max_rss_kb"],
                "cells": int(m.group(1)) if m else None,
                "slowest_frame_us": int(m.group(2)) if m else None,
                "stderr_tail": res["inner_stderr"].strip()[-300:]})
            print(f"render {label} {side}: {res['wall_s']:.2f}s "
                  f"exit={res['exit']}", flush=True)
        R["render"][label] = {
            side: {"runs": data[side],
                   "wall_s": stats([r["wall_s"] for r in data[side]]),
                   "slowest_frame_us": stats(
                       [r["slowest_frame_us"] for r in data[side]]),
                   "cells": data[side][0]["cells"] if data[side] else None}
            for side in ("blood", "rust")}

    # --- startup: 20x --time S interleaved + first frame ---
    data = {"blood": [], "rust": []}
    for side in abba(20):
        res = run([bins[side], s_root, "--time"], timeout=300, env=env)
        data[side].append(res["wall_s"])
    R["startup"]["time_S_wall_s"] = {s: stats(data[s]) for s in data}
    data = {"blood": [], "rust": []}
    for side in abba(10):
        res = run([bins[side], s_root, "--render", "0", "0.0167"],
                  timeout=300, env=env, stdout=subprocess.DEVNULL)
        data[side].append(res["wall_s"])
    R["startup"]["first_frame_wall_s"] = {s: stats(data[s]) for s in data}

    # --- shots (rust) + upstream reference copies for artifact ---
    shots = os.path.join(args.out, "shots")
    os.makedirs(shots, exist_ok=True)
    for mode in ("flat", "3d", "review"):
        res = run([bins["rust"], s_root, "--shot",
                   os.path.join(shots, f"rust-{mode}.png"), mode],
                  timeout=300, env=env)
        R.setdefault("shots", {})[mode] = res["exit"]
    for name in ("treemap.jpg", "leech.png", "review.jpg"):
        src = os.path.join(args.upstream, "docs", name)
        if os.path.exists(src):
            shutil.copy(src, os.path.join(shots, f"blood-{name}"))

    # --- LOC ---
    R["loc"] = {
        "blood": loc(args.upstream, ".blood",
                     lambda n, lines: n.endswith("_tests.blood")),
        "rust": loc(args.port, ".rs", lambda n, lines: False),
    }
    R["loc"]["rust"]["test_lines_cfg_test"] = rust_test_lines(args.port)
    R["loc"]["rust"]["product_lines"] = (
        R["loc"]["rust"]["lines"] - R["loc"]["rust"]["test_lines_cfg_test"])
    R["loc"]["blood"]["product_lines"] = (
        R["loc"]["blood"]["lines"] - R["loc"]["blood"]["test_lines_by_file"])

    with open(os.path.join(args.out, "results.json"), "w") as f:
        json.dump(R, f, indent=1, default=str)
    print("results.json written", flush=True)


if __name__ == "__main__":
    main()
