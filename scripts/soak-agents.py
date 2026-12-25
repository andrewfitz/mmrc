#!/usr/bin/env python3
"""mmrc agent-scale soak test.

Many simulated coding agents run plain `cargo` at once against an isolated mmrc daemon
while a chaos schedule kills, stops, restarts and starves things. Samplers record the machine
every second; nine invariants are checked afterwards. Exits non-zero if any invariant fails.

    soak-agents.py --self-test
    soak-agents.py --quick --work DIR [--mmrc BIN]
    soak-agents.py --work DIR [-N 150 | --sweep 25,50,100,150,300] [--duration MIN]
                   [--core CHECKOUT --cargo-home-seed DIR]
    soak-agents.py --analyze RUN_DIR

Isolation: everything lives under --work (no default: give a scratch dir). The daemon gets its
own MMRC_DIR, MMRC_SOCKET and MMRC_CONFIG, the agents their own HOME and a private
CARGO_HOME; target dirs and the daemon's state dir (its store) are on an APFS sparse image
attached under --work. The script never reads or writes your mmrc state, config or
CARGO_HOME, never installs a service and never runs `mmrc stop` (which may ask the service
manager). With --core, --cargo-home-seed names a CARGO_HOME whose registry and git dirs are
copied (read only) into the private one.

macOS only for now (hdiutil, libproc, sysctl); Linux support comes with the M3 soak.
Python 3 standard library only.
"""

import argparse
import csv
import ctypes
import ctypes.util
import errno
import fcntl
import hashlib
import json
import math
import os
import random
import re
import shutil
import signal
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from pathlib import Path

# ---------------------------------------------------------------------------------------------
# Invariants and the files they are checked from
# ---------------------------------------------------------------------------------------------

INVARIANTS = {
    1: "never worse than cargo",
    2: "bounded processes",
    3: "bounded memory",
    4: "no hangs",
    5: "no unmanaged stampede",
    6: "notices",
    7: "clean quiesce",
    8: "accounting",
    9: "disk",
}

SCHEMAS = {
    "samples.csv": [
        "t", "rustc", "unmanaged", "clang", "ld", "wrappers", "cargo", "user_procs",
        "rss_rustc_ld", "stopped_rss", "swap_used", "pressure", "daemon_pid", "daemon_threads",
        "daemon_fds", "daemon_conns", "daemon_rss", "status_ok", "status_ms", "slots_total",
        "slots_in_use", "slots_stopped", "waiting", "flights", "fifo_avail", "free_disk",
        "store_bytes", "compiles_total", "limbo_max_s", "stalled_follow_max_s", "flock_hung",
        "store_disk_bytes", "store_tmp_bytes",
    ],
    "runs.csv": [
        "run_id", "agent", "wt", "commit", "edit", "cmd", "json", "target_new", "start", "end",
        "wall", "exit", "killed", "stopped", "timeout", "retry_of", "result", "enospc", "enospc_by",
        "balloon", "flock_hung", "json_pure",
    ],
    "oracle.csv": ["commit", "edit", "cmd", "exit", "result", "wall", "units"],
    "chaos.csv": ["t", "kind", "target", "detail", "until"],
    "notices.csv": ["run_id", "t", "line"],
    "wevents.csv": ["t", "kind", "reason"],
    # A build's longest request wait (status `oldest_wait_secs`), per sample, for invariant 6.
    "waits.csv": ["t", "run_id", "wait_s"],
}

# Wrapper fallbacks that a stopped wrapper or cargo must never cause in another wrapper
# (invariant 5). Queue timeouts and protocol skew have causes of their own.
STOP_SENSITIVE = {
    "no_daemon", "start_failed", "silent_connection", "handler_stalled", "overloaded",
    "reconnect_budget",
}
DAEMON_CHAOS = {"daemon_kill", "daemon_term", "daemon_replace", "skew"}


def fnum(x, default=0.0):
    try:
        return float(x)
    except (TypeError, ValueError):
        return default


def inum(x, default=0):
    try:
        return int(float(x))
    except (TypeError, ValueError):
        return default


class Data:
    """One run's measurements: rows per CSV, plus params.json and summary.json."""

    def __init__(self):
        self.rows = {name: [] for name in SCHEMAS}
        self.params = {}
        self.summary = {}

    @property
    def samples(self):
        return self.rows["samples.csv"]

    @property
    def runs(self):
        return self.rows["runs.csv"]

    @property
    def chaos(self):
        return self.rows["chaos.csv"]

    @property
    def notices(self):
        return self.rows["notices.csv"]

    @property
    def wevents(self):
        return self.rows["wevents.csv"]

    @property
    def waits(self):
        return self.rows["waits.csv"]

    def oracle(self):
        return {(r["commit"], r["edit"], r["cmd"]): r for r in self.rows["oracle.csv"]}


def write_data(d, out):
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    for name, cols in SCHEMAS.items():
        with open(out / name, "w", newline="") as f:
            w = csv.DictWriter(f, fieldnames=cols, extrasaction="ignore")
            w.writeheader()
            for r in d.rows[name]:
                w.writerow({c: r.get(c, "") for c in cols})
    (out / "params.json").write_text(json.dumps(d.params, indent=1, sort_keys=True))
    (out / "summary.json").write_text(json.dumps(d.summary, indent=1, sort_keys=True))


def load_data(src):
    src = Path(src)
    d = Data()
    for name in SCHEMAS:
        p = src / name
        if p.exists():
            with open(p, newline="") as f:
                d.rows[name] = list(csv.DictReader(f))
    for attr, name in (("params", "params.json"), ("summary", "summary.json")):
        p = src / name
        if p.exists():
            setattr(d, attr, json.loads(p.read_text()))
    return d


# ---------------------------------------------------------------------------------------------
# The checkers. Each returns a list of (t, message); an empty list passes.
# ---------------------------------------------------------------------------------------------


def retry_chain(d, r):
    """`r` and its retries in order: a run chaos killed is retried until an attempt survives
    (the agent's last allowed attempt is never chosen for an agent kill)."""
    retries = {x["retry_of"]: x for x in d.runs if x.get("retry_of")}
    chain = [r]
    while chain[-1]["killed"] == "1" and chain[-1]["run_id"] in retries:
        chain.append(retries[chain[-1]["run_id"]])
    return chain


def unverified(d):
    """Runs every attempt of which chaos killed: invariant 1 could not judge them."""
    return [r for r in d.runs if not r.get("retry_of") and retry_chain(d, r)[-1]["killed"] == "1"]


def check_1(d):
    """Never worse than cargo: exit code and result equal the oracle's; a run chaos killed is
    retried until an attempt survives, and that attempt must pass."""
    v = []
    oracle = d.oracle()
    balloons = _windows(d.chaos, {"balloon"})
    for r in d.runs:
        if r.get("retry_of"):
            continue
        chain = retry_chain(d, r)
        rr = chain[-1]
        if rr["killed"] == "1":
            if len(chain) == 1:
                v.append((fnum(r["start"]), f"run {r['run_id']} was killed by chaos and never retried"))
            else:
                v.append((fnum(rr["start"]), f"run {r['run_id']} was killed by chaos on every attempt "
                                             f"({len(chain)}): never verified"))
            continue
        if rr["timeout"] == "1":
            continue  # invariant 4
        under = rr["balloon"] == "1" or any(a <= fnum(rr["end"]) and b >= fnum(rr["start"]) for a, b in balloons)
        if rr["enospc"] == "1" and under:
            continue  # invariant 9
        o = oracle.get((rr["commit"], rr["edit"], rr["cmd"]))
        what = f"run {rr['run_id']} ({rr['cmd']} at {rr['commit']}/edit {rr['edit']})"
        if o is None:
            v.append((fnum(rr["start"]), f"{what}: no oracle"))
        elif inum(rr["exit"], -999) != inum(o["exit"], -998):
            v.append((fnum(rr["end"]), f"{what}: exit {rr['exit']}, plain cargo {o['exit']}"))
        elif inum(o["exit"]) == 0 and rr["result"] != o["result"]:
            v.append((fnum(rr["end"]), f"{what}: result {rr['result'][:12]} differs from plain cargo's {o['result'][:12]}"))
    return v


def check_2(d):
    """Bounded processes."""
    v = []
    p = d.params
    cores, cap, maxproc = p["cores"], p["cap"], p["maxprocperuid"]
    for s in d.samples:
        t = fnum(s["t"])
        if inum(s["rustc"]) > cores + cap + 2:
            v.append((t, f"{s['rustc']} rustc > cores {cores} + cap {cap} + 2"))
        if inum(s["clang"]) > cores:
            v.append((t, f"{s['clang']} clang/cc > cores {cores}"))
        if inum(s["user_procs"]) >= 0.8 * maxproc:
            v.append((t, f"{s['user_procs']} user processes >= 80% of kern.maxprocperuid {maxproc}"))
        threads = inum(s["daemon_threads"])
        if threads and threads > 1.1 * inum(s["daemon_conns"]) + 32:
            v.append((t, f"daemon threads {threads} > 1.1 x {s['daemon_conns']} connections + 32"))
    return v


def check_3(d):
    """Bounded memory."""
    v = []
    p = d.params
    limit = p["physical"] - p["reserve"]
    first_swap = None
    for s in d.samples:
        t = fnum(s["t"])
        if inum(s["rss_rustc_ld"]) > limit:
            v.append((t, f"rustc + ld RSS {inum(s['rss_rustc_ld']) >> 20} MiB > physical - reserve {limit >> 20} MiB"))
        swap = inum(s["swap_used"])
        if first_swap is None:
            first_swap = swap
        elif swap - first_swap > 1 << 30:
            v.append((t, f"swap grew {(swap - first_swap) >> 20} MiB (> 1 GiB) since the start"))
            first_swap = swap  # report each further GiB once
        if inum(s["pressure"]) >= 4:
            v.append((t, "memory pressure level critical"))
    return v


def check_4(d):
    """No hangs."""
    v = []
    p = d.params
    oracle = d.oracle()
    for r in d.runs:
        if r["killed"] == "1" or r["stopped"] == "1" or r["flock_hung"] == "1":
            continue
        what = f"run {r['run_id']} ({r['cmd']})"
        if r["timeout"] == "1":
            v.append((fnum(r["end"]), f"{what} hit the agent's {p['agent_timeout']:.0f} s timeout"))
            continue
        o = oracle.get((r["commit"], r["edit"], r["cmd"]))
        if o is None:
            continue  # invariant 1 reports it
        ow = fnum(o["wall"])
        limit = max(3 * ow, ow + 600)
        if fnum(r["wall"]) > limit:
            v.append((fnum(r["end"]), f"{what} took {fnum(r['wall']):.0f} s > {limit:.0f} s"))
    stall = p["leader_stall"] + 30
    limbo = p["drain_max"] + 60
    for s in d.samples:
        t = fnum(s["t"])
        if fnum(s["stalled_follow_max_s"]) > stall:
            v.append((t, f"a build followed a stopped leader for {fnum(s['stalled_follow_max_s']):.0f} s > leader_stall + 30 s"))
        if fnum(s["limbo_max_s"]) > limbo:
            v.append((t, f"a wrapper went {fnum(s['limbo_max_s']):.0f} s unadmitted > drain_max + 60 s"))
    return v


def _windows(chaos, kinds):
    return [(fnum(c["t"]), fnum(c["until"], fnum(c["t"]))) for c in chaos if c["kind"] in kinds]


def check_5(d):
    """No unmanaged stampede."""
    v = []
    cap = d.params["cap"]
    for s in d.samples:
        if inum(s["unmanaged"]) > cap:
            v.append((fnum(s["t"]), f"{s['unmanaged']} unmanaged rustc > cap {cap}"))
    stops = _windows(d.chaos, {"stop"})
    # A daemon kill, stop, replacement or skew excuses fallbacks from just before it until a
    # wrapper's reconnect budget could have run out: the drain (drain_max) plus 10 s.
    after = fnum(d.params.get("drain_max"), 120.0) + 10
    daemon = [(a - 5, b + after) for a, b in _windows(d.chaos, DAEMON_CHAOS)]
    for e in d.wevents:
        if e["kind"] != "fallback" or e["reason"] not in STOP_SENSITIVE:
            continue
        t = fnum(e["t"])
        if not any(a <= t <= b for a, b in stops):
            continue
        if any(a <= t <= b for a, b in daemon):
            continue
        v.append((t, f"a wrapper fell back ({e['reason']}) while another process was stopped, with no daemon "
                     f"chaos in the {after:.0f} s before"))
    return v


NOTICE_DUE = 6  # s: the first notice of a wait is due by then (5 s, plus a second)
NOTICE_SLACK = 3  # s: sampling and pipe slack before silence counts
# s: `oldest_wait_secs` is whole seconds and read up to the status timeout (3 s) after the
# sample's time, so a wait's start is known to within this.
WAIT_BEGAN_SLACK = 4

NOTICE_RE = re.compile(r"^mmrc: (?P<crate>[^:]+): (?P<body>.*)$")
CLOSING_RE = re.compile(
    r"(identical compile done after|identical compile on .* done after|got a compile slot after|memory freed after|"
    r" done after \d+ s$|^compiled on .* in \d+ s|^built here after|the daemon is back after|"
    r"^ran unmanaged|did not finish it after|was not shared after|compiling it itself after|"
    r"the daemon restarted after|still queued after|stopped answering after|"
    r"stopped waiting after)"
)
STANDING_RE = re.compile(r"^(unmanaged mode|disk low|cargo's rustc-wrapper is)")
# One-off lines, no wait: nothing closes them.
EVENT_RE = re.compile(r"unavailable \(.*\), building here after|^the build script runs unadmitted \(")
WAIT_RE = re.compile(r"\b(\d+) s\b")
RESTART_RE = re.compile(r"^the daemon is restarting, waited \d+ s")
RESTART_SAID = 35  # s: the wrapper's restart window (30 s) and slack


def check_6(d):
    """Notices: first within 6 s, then at least every 35 s, then a closing line; every notice
    carries a progress fact and none says "ask the user"; JSON stdout stays pure."""
    v = []
    runs = {r["run_id"]: r for r in d.runs}
    groups = {}
    for n in d.notices:
        m = NOTICE_RE.match(n["line"])
        if not m:
            v.append((fnum(n["t"]), f"run {n['run_id']}: malformed notice {n['line'][:80]!r}"))
            continue
        body = m.group("body")
        if "ask the user" in body.lower():
            v.append((fnum(n["t"]), f"run {n['run_id']}: notice asks the user: {body[:80]!r}"))
        if not re.search(r"\d", body) and not body.startswith("cargo's rustc-wrapper is"):
            v.append((fnum(n["t"]), f"run {n['run_id']}: notice without a progress fact: {body[:80]!r}"))
        groups.setdefault((n["run_id"], m.group("crate")), []).append((fnum(n["t"]), body))
    # The restart notice is said once per cargo per 30 s window (the wrapper's `restart_notice`):
    # another compile of the run waiting on the same restart says it in a later window, past
    # 6 s. Its first is not late if another crate of the run said
    # it within RESTART_SAID s before (or in the same instant).
    restarts = {}
    for (run_id, crate), seq in groups.items():
        restarts.setdefault(run_id, []).extend((t, crate) for t, body in seq if RESTART_RE.search(body))

    def said_by_another(run_id, crate, t):
        return any(c != crate and t - RESTART_SAID <= x <= t for x, c in restarts.get(run_id, []))

    for (run_id, crate), seq in groups.items():
        seq.sort(key=lambda x: x[0])  # stable: lines read in the same instant keep their order
        in_wait, last = False, None
        for t, body in seq:
            if CLOSING_RE.search(body):
                if in_wait and t - last > 35:
                    v.append((t, f"run {run_id} {crate}: closing line {t - last:.0f} s after the last notice"))
                in_wait = False
                continue
            if STANDING_RE.match(body) or EVENT_RE.search(body):
                continue
            if not in_wait:
                w = WAIT_RE.search(body)
                late = w and int(w.group(1)) > 6
                if late and not (RESTART_RE.search(body) and said_by_another(run_id, crate, t)):
                    v.append((t, f"run {run_id} {crate}: first notice after {w.group(1)} s (> 6 s)"))
                in_wait = True
            elif t - last > 35:
                v.append((t, f"run {run_id} {crate}: {t - last:.0f} s between notices (> 35 s)"))
            last = t
        r = runs.get(run_id)
        ended_normally = r is not None and r["killed"] == "0" and r["timeout"] == "0"
        if in_wait and ended_normally:
            v.append((last, f"run {run_id} {crate}: no closing line"))
    for r in d.runs:
        if r["json"] == "1" and r["killed"] == "0" and r["json_pure"] == "0":
            v.append((fnum(r["end"]), f"run {r['run_id']}: stdout under --message-format=json is not pure JSON"))
    # Silence: a request of a run waited past the first notice's deadline (status
    # `oldest_wait_secs`, sampled each second) and the run printed no wait notice from the
    # start of that wait until just after the sample. Runs that chaos stopped or killed can't
    # print and are left out.
    said = {}
    for n in d.notices:
        m = NOTICE_RE.match(n["line"])
        if m and not STANDING_RE.match(m.group("body")) and not CLOSING_RE.search(m.group("body")):
            said.setdefault(n["run_id"], []).append(fnum(n["t"]))
    flagged = set()
    for w in sorted(d.waits, key=lambda x: fnum(x["t"])):
        rid, t, wait = w["run_id"], fnum(w["t"]), fnum(w["wait_s"])
        r = runs.get(rid)
        if rid in flagged or wait < NOTICE_DUE + NOTICE_SLACK or r is None:
            continue
        if r["killed"] != "0" or r["stopped"] != "0" or r["timeout"] != "0":
            continue
        # Waits are mapped to runs by target dir, which a retry (or the agent's next run) shares
        # with a killed run whose wrappers may still be queued. A wait that began before this
        # run started is not this run's.
        if t - wait < fnum(r["start"]) - WAIT_BEGAN_SLACK:
            continue
        if not any(t - wait <= x <= t + 1 for x in said.get(rid, [])):
            flagged.add(rid)
            v.append((t, f"run {rid}: a request had waited {wait:.0f} s with no `mmrc:` notice"))
    return v


def check_7(d):
    """Clean quiesce, 2 min after the last agent."""
    q = d.summary.get("quiesce")
    t = fnum(d.params.get("quiesce_t"))
    if not q:
        return [(t, "no quiesce record")]
    v = []
    cores = d.params["cores"]
    if not q.get("status_ok"):
        v.append((t, "status did not answer at quiesce"))
    else:
        if q["slots_in_use"] != 0:
            v.append((t, f"{q['slots_in_use']} slots still in use"))
        if q["fifo_avail"] is None:
            v.append((t, "the daemon's jobserver FIFO was not found or could not be read"))
        elif q["fifo_avail"] != cores:
            v.append((t, f"FIFO availability {q['fifo_avail']} != cores {cores} (tokens read from the FIFO)"))
        if q["status_ms"] > 100:
            v.append((t, f"status took {q['status_ms']:.0f} ms (> 100 ms)"))
    if q["orphan_rustc"]:
        v.append((t, f"{q['orphan_rustc']} orphan rustc"))
    if q["stale_leftovers"]:
        v.append((t, f"{q['stale_leftovers']} store/tmp files, stamps or temp files of dead processes that "
                     "mmrc should have removed by now"))
    return v


def check_8(d):
    """Accounting: wrapper events + daemon counters = rustc invocations; every fallback has a
    reason.

    The daemon counts a compile, and the wrapper records a fallback, before rustc starts, and
    the RUSTC shim logs a rustc as it starts. So the two counts part only in known directions:
    - rustc ran but nobody counted it (seen > told): only a SIGKILLed daemon's counts since its
      last poll are lost, so at most the invocations between that poll and the kill ("near
      daemon kills");
    - counted but rustc never ran (told > seen): a wrapper killed between the count and its
      rustc (each killed wrapper at most once), or a count a daemon made just before a poll
      and was killed before the rustc started; at most the killed wrappers plus the
      invocations near daemon kills.
    Killed wrappers therefore excuse only the second direction."""
    a = d.summary.get("accounting")
    t = fnum(d.params.get("quiesce_t"))
    if not a:
        return [(t, "no accounting record")]
    v = []
    seen = a["rustc_invocations"]
    told = a["daemon_compiles"] + a["wrapper_fallbacks"]
    killed, near = a["wrappers_killed"], a["invocations_near_daemon_kills"]
    what = (f"(daemon {a['daemon_compiles']} + wrapper {a['wrapper_fallbacks']}; {killed} wrappers killed, "
            f"{near} invocations near daemon kills)")
    if seen - told > near:
        v.append((t, f"rustc ran {seen} times, {seen - told} more than the daemon and wrapper events account "
                     f"for {what}; only invocations near daemon kills ({near}) can go uncounted"))
    if told - seen > killed + near:
        v.append((t, f"rustc ran {seen} times, {told - seen} fewer than the daemon and wrapper events account "
                     f"for {what}; at most killed wrappers + invocations near daemon kills ({killed + near}) can"))
    for total, reasons in (("passthrough", "passthrough_reasons"),
                           ("remote_fallbacks", "fallback_reasons"),
                           ("wrapper_fallbacks", "wrapper_fallback_reasons")):
        if a[total] != a[reasons]:
            v.append((t, f"{total} {a[total]} but its reasons sum to {a[reasons]}"))
    return v


def check_9(d):
    """Disk: never full outside a balloon; mmrc writes nothing to its store while the image
    is below its emergency floor; no ENOSPC failure plain cargo would not also have hit under
    the same balloon; caching resumes within 60 s of the balloon's removal.

    1. Outside a balloon (from its inflation to its removal) free space never reaches
       FULL_FREE (a full APFS image reads ~32 MiB free). Under a balloon the agents fill
       what is left, with or without mmrc; clause 2 asks whether mmrc did.
    2. Under a balloon, once free space has stayed below RF_FLOOR (mmrc's emergency
       floor: no store writes) for FLOOR_GRACE s, neither the store's bytes on disk nor
       those in `store/tmp` grow by more than STORE_SLACK between two samples. (Not the
       status `store_bytes`: that is the index's count, and a restarted daemon's index walk
       raises it from 0 with nothing written.)
    3. An ENOSPC run failure is a violation if mmrc raised it (an ENOSPC line starting
       `mmrc`), or if the image was not full then: no sample within FULL_NEAR s at or
       under FULL_FREE and no plain-cargo probe within PROBE_NEAR s that hit ENOSPC.
       Failures beside a probe that passed (and none that failed) are warnings (warn_9).
    4. Caching resumes within 60 s after a balloon."""
    v = []
    balloons = [(fnum(c["t"]), fnum(c["until"]), c["detail"]) for c in d.chaos if c["kind"] == "balloon"]
    under = lambda t: any(a <= t <= b for a, b, _ in balloons)
    for s in d.samples:
        t = fnum(s["t"])
        if s["free_disk"] != "" and inum(s["free_disk"]) <= FULL_FREE and not under(t):
            v.append((t, f"the image is full ({inum(s['free_disk']) >> 20} MiB free) with no balloon up"))
    below_since = None
    prev = None
    for s in d.samples:
        t = fnum(s["t"])
        low = s["free_disk"] != "" and inum(s["free_disk"]) < RF_FLOOR and under(t)
        if not low:
            below_since, prev = None, None
            continue
        below_since = t if below_since is None else below_since
        if t - below_since >= FLOOR_GRACE and prev is not None:
            for col, what in (("store_disk_bytes", "the store"), ("store_tmp_bytes", "store/tmp")):
                if s.get(col, "") == "" or prev.get(col, "") == "":
                    continue
                grew = inum(s[col]) - inum(prev[col])
                if grew > STORE_SLACK:
                    v.append((t, f"{what} grew by {grew} bytes with the image {inum(s['free_disk']) >> 20} MiB "
                                 f"free, below the {RF_FLOOR >> 30} GiB floor for {t - below_since:.0f} s"))
        prev = s
    probes = [(fnum(c["t"]), fnum(c["until"]), c["detail"]) for c in d.chaos if c["kind"] == "balloon_probe"]
    free = [(fnum(s["t"]), inum(s["free_disk"])) for s in d.samples if s["free_disk"] != ""]
    for r in d.runs:
        if r["enospc"] != "1" or r["exit"] == "0":
            continue
        b = fnum(r["end"])
        if r.get("enospc_by") == "mmrc":
            v.append((b, f"run {r['run_id']}: mmrc itself failed with ENOSPC"))
            continue
        full = any(abs(t - b) <= FULL_NEAR and f <= FULL_FREE for t, f in free)
        full = full or any("result=enospc" in det for t, u, det in probes
                           if t - PROBE_NEAR <= b <= u + PROBE_NEAR)
        if not full:
            near = [f for t, f in free if abs(t - b) <= FULL_NEAR]
            room = f"{min(near) >> 20} MiB" if near else "no sample"
            v.append((b, f"run {r['run_id']} failed with ENOSPC while the image had room ({room} free "
                         f"within {FULL_NEAR} s, no plain-cargo probe failing nearby)"))
    samples = [(fnum(s["t"]), s) for s in d.samples]
    for t0, t1, _ in balloons:
        window = [s for t, s in samples if t1 < t <= t1 + 60]
        if len(window) < 2 or not any(t > t1 + 60 for t, _ in samples):
            continue
        compiled = inum(window[-1]["compiles_total"]) > inum(window[0]["compiles_total"])
        base = inum(window[0]["store_bytes"])
        grew = any(inum(s["store_bytes"]) > base for s in window[1:])
        if compiled and not grew:
            v.append((t1 + 60, "caching did not resume within 60 s of the balloon's removal"))
    return v


def floor_samples(d):
    """Samples clause 2 of check_9 can judge: under a balloon, below RF_FLOOR, store sampled."""
    balloons = [(fnum(c["t"]), fnum(c["until"])) for c in d.chaos if c["kind"] == "balloon"]
    return sum(1 for s in d.samples
               if s.get("store_disk_bytes", "") != "" and s["free_disk"] != ""
               and inum(s["free_disk"]) < RF_FLOOR and any(a <= fnum(s["t"]) <= b for a, b in balloons))


def warn_9(d):
    """ENOSPC failures within PROBE_NEAR s of a plain-cargo probe that passed and of none that
    failed: allowed by check_9 (the image was full by the samples), shown as warnings."""
    probes = [(fnum(c["t"]), fnum(c["until"]), c["detail"]) for c in d.chaos if c["kind"] == "balloon_probe"]
    out = []
    for r in d.runs:
        if r["enospc"] != "1" or r["exit"] == "0":
            continue
        b = fnum(r["end"])
        near = [det for t, u, det in probes if t - PROBE_NEAR <= b <= u + PROBE_NEAR]
        if any("result=ok" in x for x in near) and not any("result=enospc" in x for x in near):
            out.append((b, f"run {r['run_id']} failed with ENOSPC within {PROBE_NEAR} s of a plain-cargo probe that passed"))
    return out


PROBE_NEAR = 15
# APFS keeps a few tens of MiB it reports free but won't give out: "full" reads ~32 MiB.
FULL_FREE = 64 << 20
FULL_NEAR = 5
RF_FLOOR = 2 << 30  # mmrc's emergency floor (EMERGENCY_FREE): no store writes below it
FLOOR_GRACE = 15  # s: a write already past the floor check, and the 10 s floor recheck
STORE_SLACK = 1 << 20  # bytes: directory blocks and the like between two samples

def warn_7(d):
    """Temp files and stamps of dead processes still there at quiesce, but young enough that
    mmrc keeps them for now (it removes them once an hour old): shown, not failed."""
    q = d.summary.get("quiesce") or {}
    young = int(q.get("dead_leftovers", 0) or 0) - int(q.get("stale_leftovers", 0) or 0)
    if young <= 0:
        return []
    return [(fnum(d.params.get("quiesce_t")), f"{young} temp files or stamps of dead processes, younger "
             "than mmrc's leftover age (it removes them later)")]


WARNINGS = {7: warn_7, 9: warn_9}

CHECKS = {1: check_1, 2: check_2, 3: check_3, 4: check_4, 5: check_5, 6: check_6, 7: check_7,
          8: check_8, 9: check_9}


def check_all(d):
    return {i: sorted(CHECKS[i](d), key=lambda x: x[0]) for i in INVARIANTS}


def warn_all(d):
    return {i: sorted(f(d), key=lambda x: x[0]) for i, f in WARNINGS.items()}


# ---------------------------------------------------------------------------------------------
# --self-test: the checkers on synthetic data: passing sets, and a violating set per clause
# ---------------------------------------------------------------------------------------------


def synthetic_data():
    """A data set that passes every invariant."""
    d = Data()
    d.params = {
        "cores": 8, "cap": 8, "maxprocperuid": 2000, "physical": 64 << 30, "reserve": 5 << 30,
        "leader_stall": 120, "drain_max": 120, "agent_timeout": 600.0, "run_start": 1000.0,
        "quiesce_t": 1400.0,
    }
    for i in range(300):
        t = 1000.0 + i
        d.samples.append({
            "t": t, "rustc": 10, "unmanaged": 2, "clang": 4, "ld": 1, "wrappers": 12, "cargo": 4,
            "user_procs": 400, "rss_rustc_ld": 8 << 30, "stopped_rss": 0, "swap_used": 1 << 30,
            "pressure": 1, "daemon_pid": 42, "daemon_threads": 40, "daemon_fds": 30,
            "daemon_conns": 20, "daemon_rss": 50 << 20, "status_ok": 1, "status_ms": 8,
            "slots_total": 8, "slots_in_use": 6, "slots_stopped": 0, "waiting": 3, "flights": 2,
            "fifo_avail": 2, "free_disk": 50 << 30, "store_bytes": (1 << 30) + i * 1000,
            "compiles_total": i, "limbo_max_s": 3, "stalled_follow_max_s": 0, "flock_hung": 0,
            "store_disk_bytes": (1 << 30) + i * 1000, "store_tmp_bytes": 0,
        })
    base = {"agent": 0, "wt": "wt-00", "commit": "c1", "edit": "0", "json": "0", "target_new": "1",
            "killed": "0", "stopped": "0", "timeout": "0", "retry_of": "", "enospc": "0", "enospc_by": "",
            "balloon": "0", "flock_hung": "0", "json_pure": "1"}
    d.rows["runs.csv"] += [
        dict(base, run_id="r1", cmd="build", start=1001, end=1031, wall=30, exit=0, result="h-build"),
        dict(base, run_id="r2", cmd="check", start=1002, end=1012, wall=10, exit=0, result="h-check", json="1"),
        dict(base, run_id="r3", cmd="test:m1", start=1003, end=1023, wall=20, exit=0, result="h-test", killed="1"),
        dict(base, run_id="r4", cmd="test:m1", start=1024, end=1044, wall=20, exit=0, result="h-test", retry_of="r3"),
        dict(base, run_id="r5", cmd="build", start=1050, end=1300, wall=250, exit=0, result="h-build", stopped="1"),
        # Full disk: failed with ENOSPC when plain cargo's probe did too.
        dict(base, run_id="r6", cmd="check", start=1212, end=1214, wall=2, exit=101, result="", enospc="1", enospc_by="cargo",
             balloon="1"),
    ]
    d.rows["oracle.csv"] += [
        {"commit": "c1", "edit": "0", "cmd": "build", "exit": 0, "result": "h-build", "wall": 25, "units": 300},
        {"commit": "c1", "edit": "0", "cmd": "check", "exit": 0, "result": "h-check", "wall": 9, "units": 300},
        {"commit": "c1", "edit": "0", "cmd": "test:m1", "exit": 0, "result": "h-test", "wall": 18, "units": 40},
    ]
    d.rows["chaos.csv"] += [
        {"t": 1010, "kind": "agent_kill", "target": "r3", "detail": "group wrappers=1", "until": 1010},
        {"t": 1060, "kind": "stop", "target": "pid 77", "detail": "wrapper foo 60 s", "until": 1120},
        {"t": 1200, "kind": "balloon", "target": "image", "detail": "probes ok 1, enospc 1, other 0", "until": 1220},
        {"t": 1201, "kind": "balloon_probe", "target": "image", "detail": "result=ok", "until": 1202},
        {"t": 1215, "kind": "balloon_probe", "target": "image", "detail": "result=enospc", "until": 1215.5},
        {"t": 1100, "kind": "daemon_kill", "target": "pid 42", "detail": "", "until": 1100},
    ]
    d.rows["notices.csv"] += [
        {"run_id": "r1", "t": 1010, "line": "mmrc: serde: queued 5 s for a compile slot, 3 of 9, ~40 s; 8 of 8 slots busy, 4 builds; nothing; this build will proceed — avoid starting more builds in parallel"},
        {"run_id": "r1", "t": 1040, "line": "mmrc: serde: queued 35 s for a compile slot, 1 of 9, ~4 s; 8 of 8 slots busy, 4 builds; nothing; this build will proceed — avoid starting more builds in parallel"},
        {"run_id": "r1", "t": 1045, "line": "mmrc: serde: got a compile slot after 40 s (was 1 of 9)"},
        # A wrapper resumed after a stop prints its first notice and the closing line in one
        # instant: read order, not text order, decides which came first.
        {"run_id": "r1", "t": 1050, "line": "mmrc: b0: waiting 5 s for an identical compile on build-box, which owns this unit; nothing; this build continues with the shared result"},
        {"run_id": "r1", "t": 1050, "line": "mmrc: b0: identical compile on build-box done after 5 s; this build continues with the shared result"},
        {"run_id": "r2", "t": 1008, "line": "mmrc: log: unmanaged mode (no daemon is running); nothing; this build runs uncached, capped at 8 at once; mmrc will retry"},
    ]
    # r1's serde wait began at 1005; its first notice came at 1010.
    d.rows["waits.csv"] += [
        {"t": 1015, "run_id": "r1", "wait_s": 10},
        {"t": 1030, "run_id": "r1", "wait_s": 25},
    ]
    d.rows["wevents.csv"] += [
        {"t": 1101, "kind": "fallback", "reason": "no_daemon"},
        {"t": 1250, "kind": "fallback", "reason": "queue_timeout"},
    ]
    d.summary = {
        "quiesce": {"status_ok": True, "slots_in_use": 0, "fifo_avail": 8, "status_ms": 9.0,
                    "orphan_rustc": 0, "stale_leftovers": 0},
        "accounting": {"rustc_invocations": 1000, "daemon_compiles": 990, "wrapper_fallbacks": 9,
                       "wrappers_killed": 2, "invocations_near_daemon_kills": 1,
                       "passthrough": 5, "passthrough_reasons": 5,
                       "remote_fallbacks": 0, "fallback_reasons": 0, "wrapper_fallbacks_total": 9,
                       "wrapper_fallback_reasons": 9},
    }
    # check_8 compares `wrapper_fallbacks` with its reasons too.
    return d


def _violate(i, d):
    """Make data set `d` violate invariant `i` (and only it)."""
    s = d.samples
    if i == 1:
        d.runs[0]["exit"] = 101
    elif i == 2:
        s[50]["rustc"] = d.params["cores"] + d.params["cap"] + 3
    elif i == 3:
        s[60]["swap_used"] = (1 << 30) + (2 << 30)
    elif i == 4:
        s[70]["limbo_max_s"] = d.params["drain_max"] + 61
    elif i == 5:
        s[80]["unmanaged"] = d.params["cap"] + 1
    elif i == 6:
        d.notices[1]["t"] = 1046  # 36 s after the first: a gap over 35 s
        d.notices[2]["t"] = 1050
    elif i == 7:
        d.summary["quiesce"]["slots_in_use"] = 1
        d.summary["quiesce"]["fifo_avail"] = d.params["cores"]  # a held slot, FIFO complete
    elif i == 8:
        d.summary["accounting"]["rustc_invocations"] = 1010
    elif i == 9:
        s[90]["free_disk"] = 0
        # ...and an ENOSPC failure next to a probe that passed (and to none that failed).
        d.rows["runs.csv"].append(dict(d.runs[-1], run_id="r7", start=1188, end=1190))
    return d


def _first_notice_deleted(d):
    del d.rows["notices.csv"][0]  # r1's serde: queued 5 s
    return d


def _wait_unannounced(d):
    """r1 waited 25 s for serde and said nothing at all."""
    d.rows["notices.csv"] = [n for n in d.notices if not (n["run_id"] == "r1" and "serde" in n["line"])]
    return d


def _fallback_beside_stop(d):
    """A no_daemon fallback while a wrapper was stopped, 30 s before any daemon chaos."""
    d.rows["wevents.csv"].append({"t": 1070, "kind": "fallback", "reason": "no_daemon"})
    return d


def _below_floor(d, disk, tmp, index):
    """Under the balloon the image sits at 100 MiB free; per second the store's bytes on disk
    grow by `disk`, store/tmp's by `tmp`, and the index's count by `index`."""
    for s in d.samples:
        t = fnum(s["t"])
        if 1200 <= t <= 1220:
            k = int(t - 1200)
            s["free_disk"] = 100 << 20
            s["store_disk_bytes"] = (1 << 30) + k * disk
            s["store_tmp_bytes"] = k * tmp
            s["store_bytes"] = (1 << 30) + k * index
    return d


def _store_grows_below_floor(d):
    return _below_floor(d, 2 << 20, 0, 2 << 20)


def _store_tmp_grows_below_floor(d):
    return _below_floor(d, 0, 2 << 20, 0)


def _index_walk_below_floor(d):
    """A restarted daemon's index walk raises `store_bytes` below the floor: nothing written."""
    return _below_floor(d, 0, 0, 50 << 20)


def _fallback_long_after_kill(d):
    """A stop 150 s after the daemon kill (past drain_max + 10 s), and a fallback in it."""
    d.rows["chaos.csv"].append({"t": 1245, "kind": "stop", "target": "pid 78", "detail": "wrapper bar 10 s",
                                "until": 1255})
    d.rows["wevents.csv"].append({"t": 1250, "kind": "fallback", "reason": "no_daemon"})
    return d


# Mutations beyond `_violate`'s one per invariant: (invariant, label, mutator).
EXTRA_CASES = [
    (5, "a fallback beside a stop, no daemon chaos", _fallback_beside_stop),
    (5, "a fallback beside a stop, 150 s after a kill", _fallback_long_after_kill),
    (6, "the first notice deleted", _first_notice_deleted),
    (6, "a wait with no notice at all", _wait_unannounced),
    (9, "the store grows below the floor", _store_grows_below_floor),
    (9, "store/tmp grows below the floor", _store_tmp_grows_below_floor),
    (0, "passes: the index walk below the floor", _index_walk_below_floor),
]


def _with(f):
    """A mutator that runs `f(d)` (an in-place edit) and returns `d`."""
    def m(d):
        f(d)
        return d
    return m


def _killed_twice(exit_code):
    """r3 killed, its retry r4 killed too, and a second retry that exits `exit_code`."""
    def f(d):
        d.runs[3]["killed"] = "1"
        d.rows["runs.csv"].append(dict(d.runs[3], run_id="r4-retry2", start=1045, end=1065, killed="0",
                                       retry_of="r4", exit=exit_code, result="h-test" if exit_code == 0 else ""))
    return _with(f)


def _notice(run_id, t, line):
    return _with(lambda d: d.rows["notices.csv"].append({"run_id": run_id, "t": t, "line": line}))


def _restart(d, lines):
    """Run r1's wrappers report a daemon restart: (t, crate, "restarting, waited N s" or "back
    after N s") each, worded as the wrapper words them."""
    for t, crate, what in lines:
        body = (f"the daemon is {what}; nothing; mmrc is reconnecting" if what.startswith("restarting")
                else f"the daemon is {what}")
        d.rows["notices.csv"].append({"run_id": "r1", "t": t, "line": f"mmrc: {crate}: {body}"})


def _flat_store_after_balloon(d):
    """The index stops growing for the minute after the balloon while compiles go on."""
    for s in d.samples:
        if 1220 < fnum(s["t"]) <= 1280:
            s["store_bytes"] = 1 << 30


# One case per remaining clause of each checker: (invariant, label, mutator, words its message
# must contain). Invariant 0 marks a set that must still pass.
CLAUSE_CASES = [
    (1, "a killed run never retried", _with(lambda d: d.rows["runs.csv"].pop(3)), "never retried"),
    (1, "a run with no oracle", _with(lambda d: d.runs[0].update(commit="c9")), "no oracle"),
    (1, "a result unlike plain cargo's", _with(lambda d: d.runs[0].update(result="h-other")),
     "differs from plain cargo"),
    (1, "killed twice, the second retry fails", _killed_twice(101), "exit 101"),
    (1, "killed on every attempt", _with(lambda d: d.runs[3].update(killed="1")), "every attempt"),
    (0, "passes: killed twice, the second retry passes", _killed_twice(0), ""),
    (2, "clang/cc over cores", _with(lambda d: d.samples[51].update(clang=9)), "clang/cc"),
    (2, "user processes near the limit", _with(lambda d: d.samples[52].update(user_procs=1600)),
     "user processes"),
    (2, "daemon threads over connections", _with(lambda d: d.samples[53].update(daemon_threads=55)),
     "daemon threads"),
    (3, "rustc + ld RSS over physical - reserve", _with(lambda d: d.samples[61].update(rss_rustc_ld=60 << 30)),
     "physical - reserve"),
    (3, "memory pressure critical", _with(lambda d: d.samples[62].update(pressure=4)), "critical"),
    (4, "a run hit the agent timeout", _with(lambda d: d.runs[1].update(timeout="1")), "timeout"),
    (4, "a run over 3x plain cargo's wall", _with(lambda d: d.runs[0].update(wall=700)), "took 700 s"),
    (4, "a build followed a stopped leader too long",
     _with(lambda d: d.samples[71].update(stalled_follow_max_s=151)), "stopped leader"),
    (6, "a malformed notice", _notice("r2", 1009, "mmrc: a line with no crate"), "malformed"),
    (6, "a notice that asks the user",
     _notice("r2", 1009, "mmrc: log: unmanaged mode (no daemon is running); ask the user; capped at 8"),
     "asks the user"),
    (6, "a notice without a progress fact",
     _notice("r2", 1009, "mmrc: log: unmanaged mode (no daemon is running); nothing"), "progress fact"),
    (6, "the first notice after 7 s",
     _with(lambda d: d.notices[0].update(line=d.notices[0]["line"].replace("queued 5 s", "queued 7 s"))),
     "first notice after 7 s"),
    (6, "the closing line 36 s after the last notice", _with(lambda d: d.notices[2].update(t=1076)),
     "closing line"),
    (6, "no closing line", _with(lambda d: d.rows["notices.csv"].pop(2)), "no closing line"),
    (6, "JSON stdout not pure", _with(lambda d: d.runs[1].update(json_pure="0")), "pure JSON"),
    # A one-off line, not a wait: no closing line follows it.
    (0, "passes: a notice that a build script runs unadmitted",
     _notice("r1", 1020, "mmrc: /t/debug/build/v027/3e02/out/build_script_build: the build script "
                         "runs unadmitted (No space left on device (os error 28))"), ""),
    # The restart notice is once per cargo per 30 s window (wrapper `restart_notice`): a second
    # compile of the run waiting on the same restart says it in the next window, 9 s in.
    # The run said it at 5 s.
    (0, "passes: a restart said once per cargo, another crate later",
     _with(lambda d: _restart(d, [(1150, "m017", "restarting, waited 5 s"), (1154, "m011", "restarting, waited 9 s"),
                                  (1154.1, "m011", "back after 9 s"), (1155, "m017", "back after 9 s")])), ""),
    (6, "a restart said first after 9 s",
     _with(lambda d: _restart(d, [(1154, "m011", "restarting, waited 9 s"), (1154.1, "m011", "back after 9 s")])),
     "first notice after 9 s"),
    (0, "passes: a killed run's waiter seen in its retry's target dir",
     _with(lambda d: d.rows["waits.csv"].append({"t": 1030, "run_id": "r4", "wait_s": 20})), ""),
    (7, "no quiesce record", _with(lambda d: d.summary.pop("quiesce")), "no quiesce record"),
    (7, "status did not answer", _with(lambda d: d.summary["quiesce"].update(status_ok=False)), "did not answer"),
    (7, "FIFO short of cores", _with(lambda d: d.summary["quiesce"].update(fifo_avail=7)), "FIFO"),
    (7, "FIFO not found", _with(lambda d: d.summary["quiesce"].update(fifo_avail=None)), "FIFO was not found"),
    (7, "status slow", _with(lambda d: d.summary["quiesce"].update(status_ms=150.0)), "status took"),
    (7, "an orphan rustc", _with(lambda d: d.summary["quiesce"].update(orphan_rustc=1)), "orphan"),
    (7, "a stale leftover", _with(lambda d: d.summary["quiesce"].update(stale_leftovers=1, dead_leftovers=1)),
     "should have removed"),
    (0, "passes: young leftovers of dead processes (a warning)",
     _with(lambda d: d.summary["quiesce"].update(dead_leftovers=2)), ""),
    (8, "no accounting record", _with(lambda d: d.summary.pop("accounting")), "no accounting record"),
    (8, "passthrough reasons short", _with(lambda d: d.summary["accounting"].update(passthrough_reasons=4)),
     "passthrough 5"),
    (8, "remote fallback reasons short", _with(lambda d: d.summary["accounting"].update(remote_fallbacks=1)),
     "remote_fallbacks 1"),
    (8, "wrapper fallback reasons short",
     _with(lambda d: d.summary["accounting"].update(wrapper_fallback_reasons=8)), "wrapper_fallbacks 9"),
    # Killed wrappers only ever leave compiles counted that never ran, so they can't excuse
    # rustc runs nobody counted.
    (8, "unaccounted rustc runs beyond the daemon kills",
     _with(lambda d: d.summary["accounting"].update(rustc_invocations=1002)), "rustc ran 1002"),
    (0, "passes: compiles counted that killed wrappers never ran",
     _with(lambda d: d.summary["accounting"].update(rustc_invocations=997)), ""),
    (9, "ENOSPC raised by mmrc", _with(lambda d: d.runs[5].update(enospc_by="mmrc")), "mmrc itself"),
    (9, "ENOSPC while the image had room",
     _with(lambda d: d.rows["runs.csv"].append(dict(d.runs[5], run_id="r7", start=1188, end=1190))), "had room"),
    (9, "caching did not resume after the balloon", _with(_flat_store_after_balloon), "caching did not resume"),
]


def _signal_cleanup_ok():
    """SIGTERM and SIGHUP reach a run's `finally` (the teardown), as Ctrl-C does."""
    old = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGHUP)}
    try:
        stop_on_signals()
        for sig in old:
            ran = []
            try:
                try:
                    os.kill(os.getpid(), sig)
                    time.sleep(1)
                finally:
                    ran.append(True)
            except KeyboardInterrupt:
                pass
            if ran != [True]:
                return False
        return True
    finally:
        for sig, h in old.items():
            signal.signal(sig, h)


def _limbo_ok():
    """`track_limbo`: a wrapper that chaos SIGSTOPped can neither be admitted nor fall back, so
    its stopped seconds are not unadmitted time; a running one's always are, across a stop."""

    class Host:
        limbo = None

    def worst_over(phases):
        """Feed one unseen wrapper (no child, not on the daemon's board) through `phases`
        ((seconds, ps stat) each) at 1 s samples; the largest limbo reported."""
        host = Host()
        host.limbo = {}
        t, worst = 1000.0, 0.0
        for secs, stat in phases:
            for _ in range(secs):
                w = Proc(77, 1, 77, stat, 0, 0, "mmrc rustc --crate-name foo --out-dir /t/debug/deps")
                worst = max(worst, Soak.track_limbo(host, t, [w], {}, [], True))
                t += 1
        return worst

    cases = [
        # The soak's failure: stopped 199 s with nothing seen; then resumed and answered at once.
        ("stopped throughout", [(199, "T")], 0),
        ("stopped, then 5 s running", [(199, "T"), (5, "S")], 5),
        # Not weakened: a running wrapper unseen for 200 s is 199 s in limbo...
        ("running throughout", [(200, "S")], 199),
        # ...and a stop pauses its clock, it does not reset it: 49 s before, 20 s after.
        ("50 s running, stopped, 20 s running", [(50, "S"), (150, "T+"), (20, "S")], 69),
    ]
    ok = True
    for label, phases, want in cases:
        got = worst_over(phases)
        good = abs(got - want) < 0.01
        ok &= good
        print(f"self-test: {'limbo: ' + label:52s} -> {got:.0f} s: {'ok' if good else f'WRONG (want {want} s)'}")
    return ok


def _store_usage_ok():
    """`store_usage` walks the store only below the floor, and then once for both figures."""
    with tempfile.TemporaryDirectory(prefix="soak-store-") as tmp:
        store = os.path.join(tmp, "store")
        os.makedirs(os.path.join(store, "tmp", "x"))
        os.makedirs(os.path.join(store, "ab"))
        for rel, size in (("ab/entry", 64 << 10), ("tmp/x/part", 32 << 10), ("tmp/y", 16 << 10)):
            with open(os.path.join(store, rel), "wb") as f:
                f.write(b"\1" * size)
        walks = []
        real_walk = os.walk

        def counting_walk(*a, **kw):
            walks.append(a[0])
            return real_walk(*a, **kw)
        os.walk = counting_walk
        try:
            above = store_usage(store, RF_FLOOR)
            unknown = store_usage(store, None)
            idle = len(walks)
            total, in_tmp = store_usage(store, RF_FLOOR - 1)
        finally:
            os.walk = real_walk
        ok = above == ("", "") and unknown == ("", "") and idle == 0 and len(walks) == 1
        ok = ok and total >= (112 << 10) and (48 << 10) <= in_tmp < total
        print(f"self-test: {'store sampled only below the floor, in one walk':52s} -> "
              f"{'ok' if ok else f'WRONG (walks {walks}, above {above}, below {(total, in_tmp)})'}")
        return ok


def _enospc_ok():
    """`enospc_of`: who raised a run's ENOSPC. A `mmrc:` notice that the build goes on
    without mmrc's part ("the build script runs unadmitted (No
    space left on device ...)") is mmrc degrading, not failing; cargo's own file writes
    whose io error cargo drops ("failed to create file `.../fingerprint/output-lib-x`" over
    "failed to parse process output", a000-0006 there) are disk failures of cargo's."""
    bs = "/t/debug/build/v027/3e02/out/build_script_build"
    degrade = f"mmrc: {bs}: the build script runs unadmitted (No space left on device (os error 28))"
    cargo = "  ar: /t/debug/build/v087/8e46/out/libv087c.a: No space left on device"
    dropped = ["error: could not compile `v070` (lib)", "Caused by:",
               "  failed to create file `/t/debug/build/v070/fd32/fingerprint/output-lib-v070`", "Caused by:",
               "  failed to parse process output: `mmrc rustc --crate-name v070` (exit status: 0)"]
    cases = [
        ("cargo's ENOSPC", [cargo], (True, "cargo")),
        ("a degrade notice alone", [degrade], (False, "")),
        ("a degrade notice beside cargo's ENOSPC", [degrade, cargo], (True, "cargo")),
        ("cargo's file write, its cause dropped", dropped, (True, "cargo")),
        ("mmrc failing", ["mmrc: could not execute `/x/rustc`: No space left on device (os error 28)"],
         (True, "mmrc")),
        ("mmrc's error line", ["error: mmrc: writing /s/x: No space left on device (os error 28)"],
         (True, "mmrc")),
        ("no ENOSPC", ["error: could not compile `x`"], (False, "")),
    ]
    ok = True
    for label, lines, want in cases:
        got = enospc_of(lines)
        good = got == want
        ok &= good
        print(f"self-test: {'ENOSPC: ' + label:52s} -> {got}: {'ok' if good else f'WRONG (want {want})'}")
    return ok


def _retries_ok():
    """`agent_step` retries a killed run until an attempt survives, sparing the last allowed one
    from agent kills, and `chaos_agent_kill` never picks a spared run."""

    class Lock:
        def read(self):
            return self

        def __enter__(self):
            return self

        def __exit__(self, *_):
            return False

    class Wt:
        name, lock = "wt-00", Lock()

        def toggle_edit(self):
            pass

    class Host:
        worktrees, targets = [Wt()], Path("/nonexistent")

        def __init__(self, kills):
            self.kills, self.calls = kills, []

        def pick_cmd(self, rng):
            return "build"

        def run_cargo(self, run_id, k, wt, target, new, cmd, js, retry_of="", immune=False):
            self.calls.append((run_id, retry_of, immune))
            killed = len(self.calls) <= self.kills and not immune
            return {"run_id": run_id, "killed": "1" if killed else "0"}

    ok = True
    for kills, want in ((0, 1), (1, 2), (RETRIES + 5, RETRIES + 1)):
        host = Host(kills)
        Soak.agent_step(host, 0, random.Random(1), {}, {"n": 0})
        chain = all(c[1] == host.calls[i - 1][0] for i, c in enumerate(host.calls) if i)
        spared = [c[2] for c in host.calls] == [False] * (want - 1) + [want == RETRIES + 1]
        good = len(host.calls) == want and chain and spared
        ok &= good
        print(f"self-test: {f'retries: killed {kills} times':52s} -> {len(host.calls)} attempts: "
              f"{'ok' if good else f'WRONG (want {want}; {host.calls})'}")

    class Chaos:
        lock = threading.Lock()
        active = {"r": {"pid": 1, "run_id": "r", "immune": True}}

        def run_procs(self, run):
            raise AssertionError("a spared run was picked for an agent kill")
    try:
        Soak.chaos_agent_kill(Chaos(), random.Random(1))
        spared = True
    except AssertionError:
        spared = False
    ok &= spared
    print(f"self-test: {'retries: the last attempt is spared agent kills':52s} -> {'ok' if spared else 'WRONG'}")
    return ok


def _bare_soak(run_dir):
    """A Soak with no setup: just what teardown and run_cargo read."""
    host = Soak.__new__(Soak)
    host.run_dir = Path(run_dir)
    host.started, host.active, host.stops, host.kids, host.snapshot = [], {}, [], {}, {}
    host.lock, host.stopping = threading.Lock(), threading.Event()
    host.final_stop, host.attached = False, False
    return host


def _teardown_ok():
    """Teardown signals only the harness's own processes: of those it started, the ones not yet
    reaped (a reaped one's PID may be anyone's by now); of the rest, the ones running the run's
    programs, not a `tail -f` or an editor on the run's files; and an EPERM stops nothing."""
    ok = True
    real_kill, real_handlers = os.kill, {s: signal.getsignal(s) for s in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    with tempfile.TemporaryDirectory(prefix="soak-teardown-") as tmp:
        run = Path(tmp).resolve() / "run-x"
        host = _bare_soak(run)
        host.mm_src, host.sysroot = Path("/opt/rf/bin/mmrc"), Path("/opt/tc")
        dead = subprocess.Popen(["true"])
        dead.wait()  # reaped, as the supervisor's poll() reaps a daemon that ended
        live = subprocess.Popen(["sleep", "60"], start_new_session=True)
        host.started = [dead, live]
        procs = {}
        cases = [
            (f"{run}/home/.mmrc/bin/mmrc daemon", True),
            (f"{run}/mnt/targets/t0/debug/build/x-0123/build-script-build", True),
            (f"/usr/bin/cc -o {run}/mnt/targets/t0/debug/deps/x.o x.c", True),
            (f"/opt/tc/bin/rustc --crate-name x --out-dir {run}/mnt/targets/t0", True),
            (f"/opt/rf/bin/mmrc run {run}/mnt/targets/t0/debug/deps/x-0123", True),
            ("/opt/rf/bin/mmrc daemon", False),
            (f"tail -f {run}/logs/daemon.log", False),
            (f"less {run}/report.md", False),
            (f"/usr/bin/vim {run}/report.md", False),
        ]
        for n, (cmd, _) in enumerate(cases):
            procs[900001 + n] = Proc(900001 + n, 1, 900001 + n, "S", 0, 0, cmd)
        wrong = [c for (c, want), p in zip(cases, procs.values()) if host.left_behind(p) != want]
        sent = []

        def fake_kill(pid, sig):
            sent.append(pid)
            if pid == live.pid:
                return real_kill(pid, sig)
            if pid == 900001:
                raise PermissionError(1, "Operation not permitted")
        os.kill = fake_kill
        ps = globals()["ps_snapshot"]
        globals()["ps_snapshot"] = lambda: procs
        try:
            Soak.teardown(host)
            raised = None
        except Exception as e:  # noqa: BLE001 - the test reports any escape
            raised = e
        finally:
            os.kill = real_kill
            globals()["ps_snapshot"] = ps
            for s, h in real_handlers.items():
                signal.signal(s, h)
            if live.poll() is None:
                live.kill()
                live.wait()
        killed = {pid for pid in sent if pid >= 900001}
        want = {900001 + n for n, (_, w) in enumerate(cases) if w}
        good = dead.pid not in sent and live.returncode is not None and live.pid in sent
        print(f"self-test: {'teardown: only unreaped started processes':52s} -> "
              f"{'ok' if good else f'WRONG (signalled {sent}, dead {dead.pid}, live {live.pid})'}")
        ok &= good
        good = not wrong and killed == want and raised is None
        print(f"self-test: {'teardown: only the run programs; EPERM caught':52s} -> "
              f"{'ok' if good else f'WRONG (misjudged {wrong}, killed {sorted(killed)}, raised {raised!r})'}")
        ok &= good
    return ok


def _timeout_kill_ok():
    """An agent's cargo past its timeout is killed and its run recorded, also when killpg
    answers EPERM (macOS, for a group whose processes are all exiting)."""
    with tempfile.TemporaryDirectory(prefix="soak-timeout-") as tmp:
        tmp = Path(tmp)
        (tmp / "bin").mkdir()
        cargo = tmp / "bin" / "cargo"
        cargo.write_text("#!/bin/sh\nexec sleep 30\n")
        cargo.chmod(0o755)

        class Sink:
            def __init__(self):
                self.rows = []

            def add(self, row):
                self.rows.append(row)

        class Wt:
            name, commit, edit, path = "wt-00", "HEAD", 0, tmp

        host = _bare_soak(tmp)
        host.a = argparse.Namespace(agent_timeout=0.3)
        host.cargo_runs, host.wrappers_killed, host.flock_hung_pids = 0, 0, set()
        host.balloon_windows, host.logs = [], tmp / "logs"
        host.logs.mkdir()
        host.notices, host.runs_sink = Sink(), Sink()
        real_killpg = os.killpg

        def eperm_killpg(pgid, sig):
            real_killpg(pgid, sig)
            raise PermissionError(1, "Operation not permitted")
        os.killpg = eperm_killpg
        try:
            env = {"PATH": f"{tmp / 'bin'}:/usr/bin:/bin"}
            row = Soak.run_cargo(host, "r1", 0, Wt(), tmp / "target", False, "check", False, env=env)
            good = row.get("timeout") == "1" and len(host.runs_sink.rows) == 1
            err = ""
        except Exception as e:  # noqa: BLE001 - the test reports any escape
            good, err = False, repr(e)
        finally:
            os.killpg = real_killpg
        print(f"self-test: {'agent timeout: EPERM from killpg still records the run':52s} -> "
              f"{'ok' if good else f'WRONG ({err})'}")
        return good


def _quiesce_measures_ok():
    """Invariant 7's figures are measured: leftovers of dead processes by age against mmrc's
    own bounds, and the tokens in the daemon's current jobserver FIFO (put back after)."""
    ok = True
    with tempfile.TemporaryDirectory(prefix="soak-quiesce-") as tmp:
        tmp = Path(tmp)
        now = time.time()
        t0 = tmp / "targets" / "t0"
        files = {  # path: (pid, age s)
            t0 / ".mmrc-stamps" / "111-0": (111, 3 * 3600),        # dead, stale
            t0 / ".mmrc-stamps" / "222-0": (222, 3 * 3600),        # alive
            t0 / "debug" / "deps" / "libx.rmeta.mmrc-tmp-111-3": (111, 600),   # dead, young
            t0 / "debug" / "deps" / "x.d.mmrc-111-4": (111, 3 * 3600),         # dead, stale
            t0 / "debug" / "deps" / "libx.rlib": (0, 3 * 3600),        # not a leftover
            tmp / "store" / "tmp" / "111-9": (111, 2 * 3600),          # dead, before the last start
            tmp / "store" / "tmp" / "111-10": (111, 600),              # dead, young
        }
        for f, (_, age) in files.items():
            f.parent.mkdir(parents=True, exist_ok=True)
            f.write_text("x")
            os.utime(f, (now - age, now - age))
        found = dead_leftovers([t0, tmp / "state" / "stamps"], tmp / "store" / "tmp", alive=lambda pid: pid == 222)
        stale = stale_leftovers(found, now, now - 120)
        good = len(found) == 5 and stale == 3
        print(f"self-test: {'quiesce: dead leftovers judged by mmrc bounds':52s} -> "
              f"{'ok' if good else f'WRONG (found {found}, stale {stale})'}")
        ok &= good
        state = tmp / "state"
        state.mkdir()
        old = state / "jobserver-4242-1a2b-0-0.fifo"
        cur = state / "jobserver-4242-1a2b-0-3.fifo"
        other = state / "jobserver-777-ffff-0-9.fifo"
        fds = []
        for f, n in ((old, 2), (cur, 7), (other, 5)):
            os.mkfifo(f)
            fd = os.open(f, os.O_RDWR | os.O_NONBLOCK)  # the daemon's end
            os.write(fd, b"+" * n)
            fds.append(fd)
        try:
            first, again = fifo_tokens(state, 4242), fifo_tokens(state, 4242)
            none = fifo_tokens(state, 5)
        finally:
            for fd in fds:
                os.close(fd)
        good = first == 7 and again == 7 and none is None
        print(f"self-test: {'quiesce: tokens read from the current FIFO':52s} -> "
              f"{'ok' if good else f'WRONG ({first}, then {again}; no FIFO -> {none})'}")
        ok &= good
    return ok


def _core_edit_base_ok():
    """--core: edit 0 is each commit's own edit file, never the checkout's working copy."""
    for tool in ("git", "cargo", "rsync"):
        if not shutil.which(tool):
            print(f"self-test: {'--core: edit base per commit':52s} -> skipped (no {tool})")
            return True
    with tempfile.TemporaryDirectory(prefix="soak-core-") as tmp:
        src = Path(tmp).resolve() / "src"
        (src / "src").mkdir(parents=True)
        git = lambda *a: subprocess.run(["git", "-C", str(src), *a], check=True, capture_output=True)
        git("init", "-q")
        git("config", "user.name", "soak")
        git("config", "user.email", "soak@example.invalid")
        (src / "Cargo.toml").write_text('[package]\nname = "c"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n')
        texts = [f"pub fn v() -> u32 {{ {k} }}\n" for k in range(6)]
        for k, text in enumerate(texts):
            (src / "src" / "lib.rs").write_text(text)
            git("add", "-A")
            git("commit", "-q", "-m", f"c{k}")
        (src / "src" / "lib.rs").write_text("uncommitted\n")
        w = CoreWorkload(src, Path(tmp).resolve() / "wt" / "repo")
        w.create()
        got = (w.edit_text(0, "HEAD"), w.edit_text(0, "HEAD~5"), w.edit_text(1, "HEAD~5"))
        want = (texts[5], texts[0], texts[0] + "\n// mmrc soak edit\n")
        good = got == want
        print(f"self-test: {'--core: edit base per commit':52s} -> {'ok' if good else f'WRONG ({got})'}")
        return good


def self_test():
    failures = []
    if not _teardown_ok():
        failures.append("teardown")
    if not _timeout_kill_ok():
        failures.append("agent timeout")
    if not _quiesce_measures_ok():
        failures.append("quiesce measures")
    if not _core_edit_base_ok():
        failures.append("core edit base")
    if not _retries_ok():
        failures.append("retries")
    if not _limbo_ok():
        failures.append("limbo")
    if not _store_usage_ok():
        failures.append("store usage")
    if not _enospc_ok():
        failures.append("ENOSPC attribution")
    with tempfile.TemporaryDirectory(prefix="soak-self-test-") as tmp:
        cases = [(0, "passing set", synthetic_data())]
        cases += [(i, f"violates {i} ({INVARIANTS[i]})", _violate(i, synthetic_data())) for i in INVARIANTS]
        cases = [(i, label, d, "") for i, label, d in cases]
        cases += [(i, label if i == 0 else f"violates {i}: {label}", f(synthetic_data()), "")
                  for i, label, f in EXTRA_CASES]
        cases += [(i, label if i == 0 else f"violates {i}: {label}", f(synthetic_data()), words)
                  for i, label, f, words in CLAUSE_CASES]
        for n, (i, label, d, words) in enumerate(cases):
            where = Path(tmp) / f"case-{n}"
            write_data(d, where)
            got = check_all(load_data(where))
            failed = sorted(k for k, viol in got.items() if viol)
            want = [] if i == 0 else [i]
            # The clause meant, not just the invariant: one of its messages names it.
            said = not words or any(words in msg for _, msg in got.get(i, []))
            status = "ok" if failed == want and said else "WRONG"
            print(f"self-test: {label:52s} -> fails {failed or 'none'}: {status}")
            if failed != want or not said:
                if not said:
                    print(f"    no message of invariant {i} says {words!r}")
                for k in failed:
                    for t, msg in got[k][:3]:
                        print(f"    invariant {k}: {msg}")
                failures.append(label)
        d = load_data(Path(tmp) / "case-0")
        warned = warn_all(d)
        print(f"self-test: {'passing set warnings':52s} -> {sum(map(len, warned.values()))}: "
              f"{'ok' if not any(warned.values()) else 'WRONG'}")
        if any(warned.values()):
            failures.append("passing set warnings")
    sig = _signal_cleanup_ok()
    print(f"self-test: {'SIGTERM and SIGHUP reach the teardown':52s} -> {'ok' if sig else 'WRONG'}")
    if not sig:
        failures.append("signals")
    if failures:
        print(f"self-test: FAILED for {failures}")
        return 1
    good = sum(1 for i, _, _, _ in cases if i == 0)
    print(f"self-test: passed ({good} passing sets, {len(cases) - good} violating sets, each failing exactly "
          "its invariant; limbo, retries, store sampling, signal cleanup, teardown, agent timeout, "
          "quiesce measures, --core edit base)")
    return 0


# ---------------------------------------------------------------------------------------------
# The report
# ---------------------------------------------------------------------------------------------


def pct(xs, q):
    if not xs:
        return float("nan")
    xs = sorted(xs)
    k = (len(xs) - 1) * q
    lo, hi = math.floor(k), math.ceil(k)
    return xs[lo] + (xs[hi] - xs[lo]) * (k - lo)


def verdict_table(results, warnings=None):
    warnings = warnings or {}
    lines = ["| # | invariant | verdict | violations | first violation |", "|---|---|---|---|---|"]
    for i, name in INVARIANTS.items():
        viol = results[i]
        warn = warnings.get(i, [])
        first = f"t+{viol[0][0]:.0f} s: {viol[0][1]}" if viol else ""
        verdict = "FAIL" if viol else (f"pass, {len(warn)} warnings" if warn else "pass")
        lines.append(f"| {i} | {name} | {verdict} | {len(viol)} | {first.replace('|', '/')} |")
    failed = [i for i in INVARIANTS if results[i]]
    warned = [i for i in INVARIANTS if warnings.get(i) and not results[i]]
    verdict = "PASS (9 of 9)" if not failed else f"FAIL ({len(failed)} of 9 failed: {', '.join(map(str, failed))})"
    if warned:
        verdict += f"; warnings on {', '.join(map(str, warned))}"
    return lines, verdict


def report(d, results):
    t0 = fnum(d.params.get("run_start"))
    rel = {i: [(t - t0, m) for t, m in viol] for i, viol in results.items()}
    warnings = warn_all(d)
    lines, verdict = verdict_table(rel, {i: [(t - t0, m) for t, m in w] for i, w in warnings.items()})
    out = [f"# mmrc soak report", "", f"**Verdict: {verdict}**", ""]
    p = d.params
    out += [f"- agents N = {p.get('agents')}, duration {p.get('duration_s', 0) / 60:.0f} min, "
            f"workload {p.get('workload')}, chaos rates x{p.get('chaos_scale')}",
            f"- cores {p.get('cores')}, fallback cap {p.get('cap')}, mmrc {p.get('mmrc_build', '?')}",
            ""]
    out += lines + [""]
    for i, warn in warnings.items():
        if not warn or results[i]:
            continue
        out += [f"## Invariant {i} ({INVARIANTS[i]}): {len(warn)} warnings", ""]
        out += [f"- t+{t - t0:.0f} s: {m}" for t, m in warn[:5]]
        out += [""]
    for i in INVARIANTS:
        if not results[i]:
            continue
        t, msg = results[i][0]
        out.append(f"## Invariant {i} ({INVARIANTS[i]}): first violation at t+{t - t0:.0f} s")
        out.append("")
        out.append(f"{msg}")
        if len(results[i]) > 1:
            out.append("")
            out.append(f"{len(results[i]) - 1} more; the next ones:")
            for tt, m in results[i][1:6]:
                out.append(f"- t+{tt - t0:.0f} s: {m}")
        near = [c for c in d.chaos if abs(fnum(c["t"]) - t) <= 60]
        out.append("")
        out.append("Chaos events within 60 s:" if near else "No chaos events within 60 s.")
        for c in sorted(near, key=lambda c: fnum(c["t"])):
            out.append(f"- t+{fnum(c['t']) - t0:.0f} s {c['kind']} {c['target']} {c['detail']}")
        out.append("")
    oracle = d.oracle()
    walls, ratios = [], []
    for r in d.runs:
        if r["killed"] == "1" or r["timeout"] == "1":
            continue
        walls.append(fnum(r["wall"]))
        o = oracle.get((r["commit"], r["edit"], r["cmd"]))
        if o and fnum(o["wall"]) > 0:
            ratios.append(fnum(r["wall"]) / fnum(o["wall"]))
    out += ["## Build wall time", "",
            "| | p50 | p95 | p99 |", "|---|---|---|---|",
            f"| soak runs (s) | {pct(walls, .5):.1f} | {pct(walls, .95):.1f} | {pct(walls, .99):.1f} |",
            f"| soak / plain cargo | {pct(ratios, .5):.2f} | {pct(ratios, .95):.2f} | {pct(ratios, .99):.2f} |",
            "", f"{len(d.runs)} runs ({sum(r['killed'] == '1' for r in d.runs)} killed by chaos, "
            f"{sum(r['stopped'] == '1' for r in d.runs)} stopped, {sum(r['timeout'] == '1' for r in d.runs)} timed out, "
            f"{sum(1 for r in d.runs if r.get('retry_of'))} retries; "
            f"{len(unverified(d))} killed on every attempt, unverified). Plain cargo's walls come from "
            "one oracle target dir per state, commands in turn.", ""]
    a = d.summary.get("accounting", {})
    c = d.summary.get("counters", {})
    units = sum(inum(o["units"]) for o in d.rows["oracle.csv"])
    req = max(1, c.get("requests", 0))
    out += ["## Work", "",
            f"- compiles (local cached + uncached + passthrough + follower reruns): {a.get('daemon_compiles', 0)}, "
            f"plus {a.get('wrapper_fallbacks', 0)} wrapper fallbacks; the oracle compiled {units} units "
            f"over its {len(d.rows['oracle.csv'])} (state, command) pairs (each unit once per state)",
            f"- requests {c.get('requests', 0)}: hit rate {c.get('hits', 0) / req:.1%}, follow rate "
            f"{c.get('follows', 0) / req:.1%}, remote rate {c.get('remote_compiles', 0) / req:.1%} "
            f"(remote hits {c.get('remote_hits', 0)})",
            f"- rustc invocations seen by the RUSTC shim: {a.get('rustc_invocations', 0)}", ""]
    peak = lambda k: max((inum(s[k]) for s in d.samples), default=0)
    fh = d.summary.get("flock_hangs", {})
    out += ["## Peaks", "",
            f"- processes: rustc {peak('rustc')}, unmanaged rustc {peak('unmanaged')}, clang/cc {peak('clang')}, "
            f"ld {peak('ld')}, wrappers {peak('wrappers')}, cargo {peak('cargo')}, user total {peak('user_procs')}",
            f"- memory: rustc + ld RSS {peak('rss_rustc_ld') >> 20} MiB, held by stopped slots "
            f"{peak('stopped_rss') >> 20} MiB, swap used {peak('swap_used') >> 20} MiB",
            f"- daemon: threads {peak('daemon_threads')}, fds {peak('daemon_fds')}, RSS {peak('daemon_rss') >> 20} MiB",
            "", "## Disk", "",
            f"- ENOSPC failures: {sum(1 for r in d.runs if r['enospc'] == '1' and r['exit'] != '0')}, "
            f"raised by mmrc: {sum(1 for r in d.runs if r.get('enospc_by') == 'mmrc')}; "
            f"beside a plain-cargo probe that passed (and none that failed) within {PROBE_NEAR} s: "
            f"{len(warn_9(d))}",
            f"- samples under a balloon below the {RF_FLOOR >> 30} GiB floor with the store's bytes on disk: "
            f"{floor_samples(d)}" + ("" if floor_samples(d) else " (the floor clause had no data to judge)"),
            f"- request waits sampled for invariant 6: {len(d.waits)} rows over "
            f"{len({w['run_id'] for w in d.waits})} runs",
            f"- plain-cargo probes under balloons: "
            f"{sum(1 for c in d.chaos if c['kind'] == 'balloon_probe' and 'result=ok' in c['detail'])} passed, "
            f"{sum(1 for c in d.chaos if c['kind'] == 'balloon_probe' and 'result=enospc' in c['detail'])} hit ENOSPC",
            f"- least free on the image: {min((inum(s['free_disk']) for s in d.samples if s['free_disk'] != ''), default=0) >> 20} MiB",
            "", "## Plain cargo's own CARGO_HOME lock hang", "",
            f"cargo processes asleep in their own `.package-cache-mutate` flock (no children, no CPU "
            f"for 60 s): {fh.get('count', 0)} of {fh.get('cargo_runs', 0)} cargo runs "
            f"({fh.get('rate', 0.0):.2%}). Not counted as mmrc hangs.", ""]
    kinds = {}
    for ch in d.chaos:
        kinds[ch["kind"]] = kinds.get(ch["kind"], 0) + 1
    out += ["## Chaos events", "", ", ".join(f"{k} {n}" for k, n in sorted(kinds.items())) or "none", ""]
    return "\n".join(out), verdict


def analyze(run_dir):
    d = load_data(Path(run_dir) / "data")
    results = check_all(d)
    text, verdict = report(d, results)
    (Path(run_dir) / "report.md").write_text(text)
    print(text)
    return 0 if verdict.startswith("PASS") else 1


# ---------------------------------------------------------------------------------------------
# Machine probes (macOS)
# ---------------------------------------------------------------------------------------------

_libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
_libproc = None


def _proc():
    global _libproc
    if _libproc is None:
        _libproc = ctypes.CDLL("/usr/lib/libproc.dylib")
    return _libproc


def sysctl_raw(name, size):
    buf = ctypes.create_string_buffer(size)
    sz = ctypes.c_size_t(size)
    if _libc.sysctlbyname(name.encode(), buf, ctypes.byref(sz), None, ctypes.c_size_t(0)) != 0:
        return None
    return buf.raw[: sz.value]


def sysctl_int(name):
    raw = sysctl_raw(name, 8)
    if raw is None:
        return 0
    return struct.unpack("<q" if len(raw) == 8 else "<i", raw)[0]


def swap_used():
    raw = sysctl_raw("vm.swapusage", 32)
    return struct.unpack("<QQQ", raw[:24])[2] if raw and len(raw) >= 24 else 0


def task_info(pid):
    """(threads, resident bytes) of `pid`, or None."""
    buf = ctypes.create_string_buffer(96)
    if _proc().proc_pidinfo(pid, 4, ctypes.c_uint64(0), buf, 96) < 96:
        return None
    vals = struct.unpack("<6Q12i", buf.raw)
    return vals[6 + 9], vals[1]


def fd_info(pid):
    """(fds, sockets) of `pid`."""
    n = _proc().proc_pidinfo(pid, 1, ctypes.c_uint64(0), None, 0)
    if n <= 0:
        return 0, 0
    buf = ctypes.create_string_buffer(n + 64 * 8)
    n = _proc().proc_pidinfo(pid, 1, ctypes.c_uint64(0), buf, len(buf))
    if n <= 0:
        return 0, 0
    entries = [struct.unpack_from("<iI", buf.raw, k * 8) for k in range(n // 8)]
    return len(entries), sum(1 for _, ty in entries if ty == 2)


def store_usage(store, free):
    """(bytes allocated under `store`, those under `store/tmp`), from one walk, but only while
    invariant 9's floor clause can use them: with `free` below RF_FLOOR. Otherwise ("", ""),
    and nothing is walked (a sampler that walked a large store each second would stretch its
    own cadence)."""
    if free is None or free >= RF_FLOOR:
        return "", ""
    tmp_root = os.path.join(store, "tmp")
    total = tmp = 0
    for root, _dirs, files in os.walk(store):
        here = 0
        for f in files:
            try:
                here += os.lstat(os.path.join(root, f)).st_blocks * 512
            except OSError:
                pass
        total += here
        if root == tmp_root or root.startswith(tmp_root + os.sep):
            tmp += here
    return total, tmp


def free_bytes(path):
    try:
        st = os.statvfs(path)
    except OSError:
        return None
    return st.f_bavail * st.f_frsize


# mmrc's own bounds for leftovers of dead processes. The janitor sweeps each recorded target
# dir (and <state>/stamps) at most every LEFTOVER_AGE, removing files older than LEFTOVER_AGE
# (janitor::LEFTOVER_AGE, sweep_pass), so one can live up to twice that. store/tmp is cleaned
# when a daemon opens the store, of files older than TMP_MAX_AGE (store::TMP_MAX_AGE).
LEFTOVER_AGE_S = 3600
TMP_MAX_AGE_S = 3600
LEFTOVER_SLACK_S = 300
TARGET_LEFTOVER = re.compile(r"\.mmrc-(?:tmp-)?(\d+)-\d+$")
PID_N = re.compile(r"^(\d+)-\d+$")


def pid_alive(pid):
    """False only if no process `pid` exists (as the janitor's `alive`)."""
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def dead_leftovers(target_dirs, store_tmp, alive=pid_alive):
    """Temp files and stamps whose process is gone, as (kind, mtime): "target" for
    `.mmrc-stamps/<pid>-<n>` and `<file>.mmrc[-tmp]-<pid>-<n>` under the target dirs
    (and the state dir's `stamps`), "tmp" for `<pid>-<n>` in the store's tmp dir."""
    out = []

    def one(kind, f, pid):
        if alive(pid):
            return
        try:
            out.append((kind, f.stat().st_mtime))
        except OSError:
            pass
    for td in target_dirs:
        if not td.is_dir():
            continue
        for f in td.rglob("*"):
            try:
                if f.is_symlink() or not f.is_file():
                    continue
            except OSError:
                continue
            m = PID_N.match(f.name) if f.parent.name == ".mmrc-stamps" else None
            m = m or TARGET_LEFTOVER.search(f.name)
            if m:
                one("target", f, int(m[1]))
    if store_tmp.is_dir():
        for f in store_tmp.iterdir():
            m = PID_N.match(f.name)
            if m and f.is_file():
                one("tmp", f, int(m[1]))
    return out


def stale_leftovers(found, now, last_daemon_start):
    """Of `dead_leftovers`, those mmrc should have removed by `now`: in a target dir, older
    than two leftover ages; in store/tmp, older than TMP_MAX_AGE when the last daemon started."""
    n = 0
    for kind, mtime in found:
        bound = now - 2 * LEFTOVER_AGE_S if kind == "target" else last_daemon_start - TMP_MAX_AGE_S
        if mtime < bound - LEFTOVER_SLACK_S:
            n += 1
    return n


# mmrc's notices that the build goes on without its part: mmrc degrading, not failing,
# whatever the reason they give (an ENOSPC among them).
DEGRADE_RE = re.compile(r"^mmrc: [^:]+: the build script runs unadmitted \(")
# cargo's own file writes failing in a rustc's output callback: cargo drops their io error
# (the callback's error becomes context over "failed to parse process output"), so under a
# full image the ENOSPC is never printed. check_9 still asks that the image was full then.
CARGO_WRITE_RE = re.compile(r"^\s*failed to (create file|write) `")


def enospc_of(lines):
    """Whether a run's output (stderr and stdout lines) says it hit ENOSPC, and who raised it:
    (enospc, "mmrc" | "cargo" | ""). Degrade notices (DEGRADE_RE) don't count; cargo's own
    write failures (CARGO_WRITE_RE) count as cargo's."""
    nospace = [l for l in lines if ("No space left on device" in l or "os error 28" in l)
               and not DEGRADE_RE.match(l)]
    nospace += [l for l in lines if CARGO_WRITE_RE.match(l)]
    # Who raised it: mmrc's own lines start with `mmrc` (paths may contain the word).
    by = ("mmrc" if any(re.match(r"^(error: |warning: )?mmrc\b", l) for l in nospace)
          else "cargo" if nospace else "")
    return bool(nospace), by


JOBSERVER_FIFO = re.compile(r"^jobserver-(\d+)-([0-9a-f]+)-(\d+)-(\d+)\.fifo$")


def fifo_tokens(state, daemon_pid):
    """The tokens in daemon `daemon_pid`'s current jobserver FIFO (its newest
    `<state>/jobserver-<pid>-<nanos>-<id>-<epoch>.fifo`), read out and written back as the
    daemon's own count does; None if there is none or it can't be read."""
    best = None
    try:
        entries = list(os.scandir(state))
    except OSError:
        return None
    for e in entries:
        m = JOBSERVER_FIFO.match(e.name)
        if m and int(m[1]) == daemon_pid:
            key = (int(m[2], 16), int(m[3]), int(m[4]))
            if best is None or key > best[0]:
                best = (key, e.path)
    if best is None:
        return None
    try:
        r = os.open(best[1], os.O_RDONLY | os.O_NONBLOCK)
    except OSError:
        return None
    try:
        # A write end of our own first: the reads then end in EAGAIN, never in EOF.
        w = os.open(best[1], os.O_WRONLY | os.O_NONBLOCK)
        try:
            got = b""
            while True:
                try:
                    chunk = os.read(r, 4096)
                except BlockingIOError:
                    break
                if not chunk:
                    break
                got += chunk
            rest = got
            while rest:
                try:
                    rest = rest[os.write(w, rest):]
                except BlockingIOError:
                    time.sleep(0.001)
            return len(got)
        finally:
            os.close(w)
    except OSError:
        return None
    finally:
        os.close(r)


def parse_cputime(s):
    # ps `time`: [[dd-]hh:]mm:ss.cc
    days = 0
    if "-" in s:
        dd, s = s.split("-", 1)
        days = int(dd)
    parts = [float(p) for p in s.split(":")]
    secs = 0.0
    for p in parts:
        secs = secs * 60 + p
    return days * 86400 + secs


class Proc:
    __slots__ = ("pid", "ppid", "pgid", "stat", "rss", "cpu", "cmd", "argv")

    def __init__(self, pid, ppid, pgid, stat, rss, cpu, cmd):
        self.pid, self.ppid, self.pgid, self.stat = pid, ppid, pgid, stat
        self.rss, self.cpu, self.cmd = rss, cpu, cmd
        self.argv = cmd.split()

    @property
    def base(self):
        return os.path.basename(self.argv[0]) if self.argv else ""

    def arg_after(self, flag):
        a = self.argv
        for k in range(len(a) - 1):
            if a[k] == flag:
                return a[k + 1]
        return None


def ps_snapshot():
    out = subprocess.run(
        ["ps", "-U", str(os.getuid()), "-ww", "-o", "pid=,ppid=,pgid=,stat=,rss=,time=,command="],
        capture_output=True, text=True, errors="replace").stdout
    procs = {}
    for line in out.splitlines():
        parts = line.split(None, 6)
        if len(parts) < 7:
            continue
        try:
            p = Proc(int(parts[0]), int(parts[1]), int(parts[2]), parts[3], int(parts[4]) * 1024,
                     parse_cputime(parts[5]), parts[6])
        except ValueError:
            continue
        procs[p.pid] = p
    return procs


def same_process(p):
    """Process `p` of a snapshot still runs under its PID: the PID now has the same command
    line (a PID freed since the snapshot may be another process's)."""
    r = subprocess.run(["ps", "-ww", "-o", "command=", "-p", str(p.pid)], capture_output=True, text=True,
                       errors="replace")
    return r.returncode == 0 and r.stdout.strip() == p.cmd.strip()


# Programs that may outlive the run's processes while working on its files (teardown kills them
# when their command line names the run dir).
LEFT_BEHIND_TOOLS = {"rustc", "rustdoc", "clippy-driver", "cargo", "cargo-clippy", "cc", "clang", "c++",
                     "clang++", "gcc", "g++", "ld", "ld64", "ld-classic", "ld64.lld", "ar"}


def children_map(procs):
    kids = {}
    for p in procs.values():
        kids.setdefault(p.ppid, []).append(p.pid)
    return kids


def descendants(kids, root):
    out, todo = set(), [root]
    while todo:
        x = todo.pop()
        for c in kids.get(x, ()):
            if c not in out:
                out.add(c)
                todo.append(c)
    return out


# ---------------------------------------------------------------------------------------------
# The synthetic workspace: a 300-crate graph with `cc` build scripts and proc macros
# ---------------------------------------------------------------------------------------------

CCLITE = r'''//! Compiles C sources with the system C compiler, as the `cc` crate would (soak fixture).
use std::process::Command;

pub fn compile(srcs: &[&str], name: &str) {
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let jobs: usize = std::env::var("NUM_JOBS").ok().and_then(|j| j.parse().ok()).unwrap_or(1).max(1);
    let mut objs = Vec::new();
    for chunk in srcs.chunks(jobs) {
        let mut hs = Vec::new();
        for src in chunk {
            let stem = std::path::Path::new(src).file_stem().unwrap().to_str().unwrap().to_string();
            let obj = format!("{}/{}.o", out, stem);
            objs.push(obj.clone());
            let (cc, src) = (cc.clone(), src.to_string());
            hs.push(std::thread::spawn(move || {
                let st = Command::new(&cc).args(["-c", "-O1", &src, "-o", &obj]).status().expect("cc");
                assert!(st.success(), "cc {}", src);
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
    }
    let lib = format!("{}/lib{}.a", out, name);
    // As the cc crate does: `ar crs` adds to an existing archive, so one left half-written by a
    // killed run would break every later run.
    let _ = std::fs::remove_file(&lib);
    let st = Command::new("ar").arg("crs").arg(&lib).args(&objs).status().expect("ar");
    assert!(st.success(), "ar");
    println!("cargo:rustc-link-search=native={}", out);
    println!("cargo:rustc-link-lib=static={}", name);
    for s in srcs {
        println!("cargo:rerun-if-changed={}", s);
    }
}
'''

PROC_MACRO = '''extern crate proc_macro;
use proc_macro::TokenStream;

/// `make_value!(name)` defines `pub fn name() -> u64`.
#[proc_macro]
pub fn make_value(input: TokenStream) -> TokenStream {{
    let name = input.to_string();
    format!("pub fn {{}}() -> u64 {{{{ {{}} }}}}", name.trim(), {seed}u64).parse().unwrap()
}}
'''

LIB_RS = '''//! Soak fixture crate {name}.
#![allow(dead_code)]
use std::collections::BTreeMap;
{head}
pub const REV: u64 = {rev};
pub const SEED: u64 = {seed};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Item {{
    pub id: u64,
    pub tags: Vec<String>,
    pub map: BTreeMap<u64, u64>,
}}

impl Item {{
    pub fn new(id: u64) -> Item {{
        let mut map = BTreeMap::new();
        for k in 0..8u64 {{
            map.insert(k, id.wrapping_mul(k + 1));
        }}
        Item {{ id, tags: (0..3).map(|t| format!("{name}-{{t}}")).collect(), map }}
    }}

    pub fn score(&self) -> u64 {{
        self.map.values().fold(self.id, |a, v| a.rotate_left(5) ^ v) ^ self.tags.len() as u64
    }}
}}

pub trait Mix {{
    fn mix(&self, x: u64) -> u64;
}}

impl<T: AsRef<[u64]>> Mix for T {{
    fn mix(&self, x: u64) -> u64 {{
        self.as_ref().iter().fold(x, |a, b| a.wrapping_mul(0x100000001b3) ^ b)
    }}
}}

pub fn value() -> u64 {{
    static VALUE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {{
        let parts: Vec<u64> = vec![SEED ^ REV{deps}];
        parts.mix(Item::new(SEED).score()){tail}
    }})
}}
{extra}
#[cfg(test)]
mod tests {{
    #[test]
    fn value_is_stable() {{
        assert_eq!(super::value(), super::value());
    }}
}}
'''


def _toml_deps(deps, vendor):
    lines = []
    for dep in deps:
        lines.append(f'{dep} = {{ path = "{vendor / dep if dep.startswith(("v", "pm", "cclite")) else "../" + dep}" }}')
    return "\n".join(lines)


class Synthetic:
    """The synthetic workload: vendor crates (outside the workspace, like registry crates) and
    workspace members, with six commits that change some members."""

    N_VENDOR, N_MEMBERS, N_PM, N_COMMITS = 196, 96, 4, 6

    def __init__(self, root, vendor):
        self.root, self.vendor = Path(root), Path(vendor)
        self.rng = random.Random(1515)
        n = self.N_MEMBERS
        self.test_members = [f"m{n // 4:03d}", f"m{n // 2:03d}", f"m{3 * n // 4:03d}"]
        self.bins = ["b0", "b1"]
        self.edit_file = "members/m_edit/src/lib.rs"

    def edit_text(self, bit, commit=None):
        """Every commit has this text at edit 0 (`generate_members` writes it), so `commit`
        changes nothing."""
        return (f"//! Soak fixture: the agents' edit target.\npub const EDIT: u64 = {bit};\n\n"
                "pub fn value() -> u64 {\n    EDIT.wrapping_mul(0x9e3779b97f4a7c15)\n}\n")

    def write(self, rel, text, base=None):
        p = (base or self.root) / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def lib_crate(self, base, name, deps, rev, seed, build_c=0, pm=None, extra="", proc_macro_crate=False):
        toml = [f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\npublish = false\n',
                "[lib]\ndoctest = false\n" + ("proc-macro = true\n" if proc_macro_crate else ""),
                "[dependencies]\n" + _toml_deps(deps + ([pm] if pm else []), self.vendor)]
        if build_c:
            toml.append("[build-dependencies]\n" + _toml_deps(["cclite"], self.vendor))
        self.write(f"{name}/Cargo.toml", "\n".join(toml) + "\n", base)
        if proc_macro_crate:
            self.write(f"{name}/src/lib.rs", PROC_MACRO.format(seed=seed), base)
            return
        head, tail = "", ""
        if build_c:
            srcs = [f"csrc/{name}_{j}.c" for j in range(build_c)]
            for j, src in enumerate(srcs):
                body = f"unsigned long long {name}_c{j}(unsigned long long x) {{ for (int i = 0; i < 64; i++) x = x * 6364136223846793005ULL + {seed + j}ULL; return x; }}\n"
                self.write(f"{name}/{src}", body, base)
            quoted = ", ".join(f'"{s}"' for s in srcs)
            self.write(f"{name}/build.rs", f"fn main() {{\n    cclite::compile(&[{quoted}], \"{name}c\");\n}}\n", base)
            head += "extern \"C\" {\n" + "".join(f"    fn {name}_c{j}(x: u64) -> u64;\n" for j in range(build_c)) + "}\n"
            tail += "".join(f" ^ unsafe {{ {name}_c{j}(SEED) }}" for j in range(build_c))
        if pm:
            head += f"{pm}::make_value!(pm_value);\n"
            tail += " ^ pm_value()"
        dep_values = "".join(f", {d}::value()" for d in deps)
        self.write(f"{name}/src/lib.rs", LIB_RS.format(name=name, head=head, rev=rev, seed=seed,
                                                     deps=dep_values, tail=tail, extra=extra), base)

    def generate_vendor(self):
        v = self.vendor
        self.write("cclite/Cargo.toml", '[package]\nname = "cclite"\nversion = "0.1.0"\nedition = "2021"\npublish = false\n', v)
        self.write("cclite/src/lib.rs", CCLITE, v)
        for k in range(self.N_PM):
            self.lib_crate(v, f"pm{k}", [], 0, 7000 + k, proc_macro_crate=True)
        names = []
        for i in range(self.N_VENDOR):
            name = f"v{i:03d}"
            pool = names[-40:]
            deps = self.rng.sample(pool, min(len(pool), self.rng.randint(1, 3))) if pool else []
            self.lib_crate(v, name, sorted(deps), 0, 1000 + i,
                           build_c=4 if i % 20 == 7 else 0,
                           pm=f"pm{i % self.N_PM}" if i % 25 == 3 else None)
            names.append(name)
        self.vendor_names = names

    def member_rev(self, i, commit):
        # Commit k (1..5) changes members 8(k-1) .. 8(k-1)+3; HEAD~5 is commit 0.
        rev = 0
        for k in range(1, commit + 1):
            if 8 * (k - 1) <= i < 8 * (k - 1) + 4:
                rev = k
        return rev

    def generate_members(self, commit):
        m = self.root / "members"
        rng = random.Random(4242)
        self.write("m_edit/Cargo.toml", '[package]\nname = "m_edit"\nversion = "0.1.0"\nedition = "2021"\npublish = false\n\n[lib]\ndoctest = false\n', m)
        self.write("m_edit/src/lib.rs", self.edit_text(0), m)
        members = []
        for i in range(self.N_MEMBERS):
            name = f"m{i:03d}"
            deps = rng.sample(self.vendor_names[-120:], 2)
            if members:
                deps += rng.sample(members[-12:], min(len(members), 2))
            if i % 3 == 0:
                deps.append("m_edit")
            deps = sorted(set(deps))
            extra = "\nfn soak_warning() {\n    let unused_soak = 1;\n}\n" if i == 3 else ""
            self.lib_crate(m, name, deps, self.member_rev(i, commit), 2000 + i,
                           build_c=2 if i % 30 == 11 else 0, extra=extra)
            members.append(name)
            if name == self.test_members[1]:
                self.write(f"{name}/tests/it.rs", f"#[test]\nfn integration() {{\n    assert_eq!({name}::value(), {name}::value());\n}}\n", m)
        for b, tops in (("b0", members[-6:-3]), ("b1", members[-3:])):
            deps = sorted(tops + ["m_edit"])
            self.write(f"{b}/Cargo.toml", f'[package]\nname = "{b}"\nversion = "0.1.0"\nedition = "2021"\npublish = false\n\n[dependencies]\n' + _toml_deps(deps, self.vendor) + "\n", m)
            expr = " ^ ".join(f"{d}::value()" for d in tops)
            self.write(f"{b}/src/main.rs", f"fn main() {{\n    println!(\"{{}} {{}}\", {expr}, m_edit::EDIT);\n}}\n", m)
        all_members = ["members/m_edit"] + [f"members/{x}" for x in members] + ["members/b0", "members/b1"]
        ws = "[workspace]\nresolver = \"2\"\nmembers = [\n" + "".join(f'    "{x}",\n' for x in all_members) + "]\n\n[profile.release]\nopt-level = 1\n"
        self.write("Cargo.toml", ws)

    def create(self):
        """The repo at self.root with N_COMMITS commits; returns (head, head~5) commit ids."""
        self.generate_vendor()
        git = lambda *a: subprocess.run(["git", "-C", str(self.root), *a], check=True, capture_output=True, text=True).stdout.strip()
        self.root.mkdir(parents=True, exist_ok=True)
        git("init", "-q")
        git("config", "user.name", "soak")
        git("config", "user.email", "soak@example.invalid")
        (self.root / ".gitignore").write_text("target*\n")
        for k in range(self.N_COMMITS):
            self.generate_members(k)
            git("add", "-A")
            git("commit", "-q", "-m", f"soak fixture commit {k}")
        return git("rev-parse", "HEAD"), git("rev-parse", "HEAD~5")


class CoreWorkload:
    """--core: a read-only copy of a real checkout."""

    def __init__(self, src, root):
        self.src, self.root = Path(src), Path(root)

    def create(self):
        self.root.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["rsync", "-a", "--exclude", "target*", f"{self.src}/", f"{self.root}/"], check=True)
        git = lambda *a: subprocess.run(["git", "-C", str(self.root), *a], check=True, capture_output=True, text=True).stdout.strip()
        meta = json.loads(subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1", "--offline"],
                                         cwd=self.root, capture_output=True, text=True, check=True).stdout)
        rng = random.Random(1515)
        libs = [p for p in meta["packages"] if any("lib" in t["kind"] for t in p["targets"])]
        bins = [(p, t) for p in meta["packages"] for t in p["targets"] if "bin" in t["kind"]]
        self.test_members = [p["name"] for p in rng.sample(libs, min(3, len(libs)))]
        self.bins = sorted({p["name"] for p, _ in rng.sample(bins, min(2, len(bins)))})
        # The edit file at edit 0 is each commit's own file, as a fresh worktree of that commit
        # has it: never the checkout's working copy (it may have changed since HEAD~5, or have
        # uncommitted changes), or one state (commit, edit) would be two trees.
        cands = list(libs or meta["packages"][:1])
        rng.shuffle(cands)
        self.edit_base = None
        for pkg in cands:
            t = next((t for t in pkg["targets"] if "lib" in t["kind"] or "bin" in t["kind"]), None)
            if t is None:
                continue
            rel = os.path.relpath(t["src_path"], self.root)
            bases = {label: self.committed(label, rel) for label in ("HEAD", "HEAD~5")}
            if None not in bases.values():
                self.edit_file, self.edit_base = rel, bases
                break
        if self.edit_base is None:
            raise SystemExit("soak --core: no lib or bin source file exists at both HEAD and HEAD~5")
        return git("rev-parse", "HEAD"), git("rev-parse", "HEAD~5")

    def committed(self, rev, rel):
        """File `rel` (relative to the checkout) as commit `rev` has it, or None."""
        r = subprocess.run(["git", "-C", str(self.root), "show", f"{rev}:./{rel}"], capture_output=True)
        if r.returncode != 0:
            return None
        try:
            return r.stdout.decode()
        except UnicodeDecodeError:
            return None

    def edit_text(self, bit, commit):
        """The edit file of `commit` (a label: HEAD or HEAD~5) at edit `bit`."""
        return self.edit_base[commit] + ("\n// mmrc soak edit\n" if bit else "")


# ---------------------------------------------------------------------------------------------
# The soak
# ---------------------------------------------------------------------------------------------

# Retries of a run chaos killed; the last is spared agent kills (invariant 1).
RETRIES = 3
COMMANDS = [("check", 30), ("build", 25), ("test", 25), ("clippy", 10), ("release", 10)]
SHIM_C = r'''
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
/* Counts invocations of the real compiler for the soak test, then execs it unchanged. */
int main(int argc, char **argv) {
    const char *log = getenv("SOAK_SHIM_LOG");
    if (log && *log) {
        const char *krate = "-";
        int info = 0;
        for (int i = 1; i < argc; i++) {
            if (!strcmp(argv[i], "--crate-name") && i + 1 < argc) krate = argv[i + 1];
            if (!strcmp(argv[i], "-vV") || !strcmp(argv[i], "-V") || !strcmp(argv[i], "--version")
                || !strncmp(argv[i], "--print", 7)) info = 1;
        }
        if (!strcmp(krate, "___")) info = 1;
        struct timespec ts;
        clock_gettime(CLOCK_REALTIME, &ts);
        char line[512];
        int n = snprintf(line, sizeof line, "%lld.%03ld %d %d %s %s %d\n", (long long)ts.tv_sec,
                         ts.tv_nsec / 1000000, (int)getpid(), (int)getppid(), KIND, krate, info);
        int fd = open(log, O_WRONLY | O_APPEND | O_CREAT, 0644);
        if (fd >= 0) { if (n > 0) write(fd, line, (size_t)n); close(fd); }
    }
    execv(REAL, argv);
    perror("soak shim: execv");
    return 127;
}
'''


def log(msg):
    print(f"[{time.strftime('%H:%M:%S')}] soak: {msg}", file=sys.stderr, flush=True)


class RWLock:
    """Many runs or one edit, per worktree (an edit waits for running builds)."""

    def __init__(self):
        self.c = threading.Condition()
        self.readers = 0
        self.writer = False
        self.waiting_writers = 0

    def read(self):
        lock = self

        class Ctx:
            def __enter__(self_):
                with lock.c:
                    while lock.writer or lock.waiting_writers:
                        lock.c.wait()
                    lock.readers += 1

            def __exit__(self_, *a):
                with lock.c:
                    lock.readers -= 1
                    lock.c.notify_all()
        return Ctx()

    def write(self):
        lock = self

        class Ctx:
            def __enter__(self_):
                with lock.c:
                    lock.waiting_writers += 1
                    while lock.writer or lock.readers:
                        lock.c.wait()
                    lock.waiting_writers -= 1
                    lock.writer = True

            def __exit__(self_, *a):
                with lock.c:
                    lock.writer = False
                    lock.c.notify_all()
        return Ctx()


class Worktree:
    def __init__(self, name, path, commit, workload):
        self.name, self.path, self.commit, self.workload = name, Path(path), commit, workload
        self.edit = 0
        self.lock = RWLock()

    def toggle_edit(self):
        """Flip the edit, atomically: written aside and renamed, so a full disk (a balloon)
        leaves the worktree in its old state, which this returns False for."""
        with self.lock.write():
            f = self.path / self.workload.edit_file
            tmp = f.with_name(f.name + ".soak-tmp")
            try:
                tmp.write_text(self.workload.edit_text(self.edit ^ 1, self.commit))
                os.replace(tmp, f)
            except OSError:
                try:
                    os.unlink(tmp)
                except FileNotFoundError:
                    pass
                return False
            self.edit ^= 1
            return True


class CsvSink:
    """Appends rows to a CSV as they come (so a crash keeps what was measured)."""

    def __init__(self, path, cols, rows):
        self.f = open(path, "w", newline="")
        self.w = csv.DictWriter(self.f, fieldnames=cols, extrasaction="ignore")
        self.w.writeheader()
        self.rows = rows
        self.lock = threading.Lock()

    def add(self, row):
        with self.lock:
            self.rows.append({k: ("" if v is None else str(v)) for k, v in row.items()})
            self.w.writerow(row)
            self.f.flush()

    def close(self):
        self.f.close()


class Soak:
    def __init__(self, args, agents):
        self.a = args
        self.n_agents = agents
        self.quick = args.quick
        self.duration = args.duration * 60
        self.scale = args.chaos_scale
        self.t_start = time.time()
        stamp = time.strftime("%Y%m%d-%H%M%S")
        self.run_dir = Path(args.work).resolve() / f"run-{stamp}-n{agents}"
        self.data_dir = self.run_dir / "data"
        self.logs = self.run_dir / "logs"
        for d in (self.data_dir, self.logs):
            d.mkdir(parents=True, exist_ok=True)
        self.mnt = self.run_dir / "mnt"
        self.image = self.run_dir / "soak.sparseimage"
        self.home = self.run_dir / "home"
        self.bin_dir = self.home / ".mmrc" / "bin"
        self.rf = self.bin_dir / "mmrc"
        self.shim_dir = self.run_dir / "shim"
        self.tc_bin = self.run_dir / "tc" / "bin"
        self.shim_log = self.data_dir / "shim.log"
        self.oracle_shim_log = self.data_dir / "oracle-shim.log"
        self.data = Data()
        self.stopping = threading.Event()
        self.agents_done = threading.Event()
        self.lock = threading.Lock()
        self.active = {}  # run_id -> run state
        self.snapshot = {}
        self.kids = {}
        self.stops = []  # active chaos stops
        self.balloon_windows = []
        self.balloon_busy = False
        self.unmanaged_logged = 0
        self.flock_hung_pids = set()
        self.cargo_runs = 0
        self.lifetimes = []
        self.current = None
        self.skew = False
        self.wrappers_killed = 0
        # (its last counter poll, the kill) per daemon chaos SIGKILLed: its counts in between are lost.
        self.daemon_kill_windows = []
        self.limbo = {}
        self.cpu_seen = {}
        self.ev_offsets = {}
        self.attached = False
        # Every process the harness started itself (daemons, memory_pressure), as
        # Popen objects: teardown signals only those not yet reaped, whose PIDs are still theirs.
        self.started = []

    # ---- setup -----------------------------------------------------------------------------

    def sh(self, *argv, **kw):
        kw.setdefault("check", True)
        kw.setdefault("capture_output", True)
        kw.setdefault("text", True)
        return subprocess.run(list(map(str, argv)), **kw)

    def setup(self):
        a = self.a
        if sys.platform != "darwin":
            raise SystemExit("soak: macOS only for now (hdiutil, libproc); Linux comes with the M3 soak")
        sysroot = Path(a.toolchain_sysroot or self.sh("rustc", "--print", "sysroot").stdout.strip())
        self.sysroot = sysroot
        self.real_rustc = sysroot / "bin" / "rustc"
        self.real_cargo = sysroot / "bin" / "cargo"
        for p in (self.real_rustc, self.real_cargo, sysroot / "bin" / "clippy-driver", sysroot / "bin" / "cargo-clippy"):
            if not p.exists():
                raise SystemExit(f"soak: {p} is missing (the toolchain needs cargo, rustc and clippy)")
        # The image: target dirs, the store and the state dir.
        log(f"creating the {a.image_size} sparse image")
        self.sh("hdiutil", "create", "-size", a.image_size, "-type", "SPARSE", "-fs", "APFS",
                "-volname", "rfsoak", self.image.with_suffix(""))
        self.mnt.mkdir(parents=True, exist_ok=True)
        self.sh("hdiutil", "attach", "-nobrowse", "-noautoopen", "-mountpoint", self.mnt, self.image)
        self.attached = True
        self.state = self.mnt / "state"
        self.socket = self.state / "daemon.sock"
        self.config = self.run_dir / "config.toml"
        self.cargo_home = self.mnt / "cargo-home"
        self.targets = self.mnt / "targets"
        for d in (self.state, self.cargo_home, self.targets, self.bin_dir, self.shim_dir, self.tc_bin):
            d.mkdir(parents=True, exist_ok=True)
        os.chmod(self.state, 0o700)
        self.balloon_ok = self.check_balloon()
        self.reserve = self.mnt / "soak-reserve"
        self.make_reserve()
        self.probe_crate = self.mnt / "probe-crate"
        (self.probe_crate / "src").mkdir(parents=True, exist_ok=True)
        (self.probe_crate / "Cargo.toml").write_text(
            '[package]\nname = "soak_probe"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n')
        (self.probe_crate / "src" / "lib.rs").write_text("pub fn probe() -> u32 { 1 }\n")
        # mmrc, laid out as `mmrc setup` does under HOME.
        src = Path(a.mmrc).resolve()
        shutil.copy2(src, self.rf)
        self.mm_src = src
        for link in ("cargo", "mmrc-rustdoc"):
            (self.bin_dir / link).symlink_to("mmrc")
        self.build = self.sh(self.rf, "--version", check=False).stdout.strip()
        # The counting shims: RUSTC, and clippy-driver beside a copy of cargo-clippy (which finds
        # its driver next to itself and its libraries at ../lib).
        csrc = self.shim_dir / "shim.c"
        csrc.write_text(SHIM_C)
        self.shim_rustc = self.shim_dir / "rustc"
        self.shim_clippy = self.tc_bin / "clippy-driver"
        for out, kind, real in ((self.shim_rustc, "rustc", self.real_rustc),
                                (self.shim_clippy, "clippy", sysroot / "bin" / "clippy-driver")):
            self.sh("cc", "-O2", "-o", out, f'-DKIND="{kind}"', f'-DREAL="{real}"', csrc)
        shutil.copy2(sysroot / "bin" / "cargo-clippy", self.tc_bin / "cargo-clippy")
        (self.tc_bin.parent / "lib").symlink_to(sysroot / "lib")
        self.cores = a.cores or os.cpu_count()
        # Config, CARGO_HOME (what setup writes), HOME.
        cfg = [f"cores = {self.cores}", 'log = "info"']
        self.config.write_text("\n".join(cfg) + "\n")
        self.cargo_home.mkdir(exist_ok=True)
        if a.cargo_home_seed:
            for sub in ("registry", "git"):
                s = Path(a.cargo_home_seed) / sub
                if s.is_dir():
                    log(f"seeding CARGO_HOME/{sub} from {s} (read only)")
                    self.sh("rsync", "-a", f"{s}/", f"{self.cargo_home / sub}/")
        (self.cargo_home / "config.toml").write_text(
            f'[build]\nrustc-wrapper = "{self.rf}"\njobs = {max(2, self.cores // 2)}\n\n'
            "[profile.dev]\nincremental = false\n")
        # The workload.
        wt_root = self.mnt / "wt"
        if a.core:
            self.workload = CoreWorkload(a.core, wt_root / "repo")
        else:
            self.workload = Synthetic(wt_root / "repo", self.mnt / "vendor")
        log("creating the workspace")
        head, old = self.workload.create()
        self.commits = {"HEAD": head, "HEAD~5": old}
        n_wt = a.worktrees or (4 if self.quick else (24 if a.core else 8))
        self.worktrees = []
        for k in range(n_wt):
            label = "HEAD" if k % 2 == 0 else "HEAD~5"
            path = wt_root / f"wt-{k:02d}"
            self.sh("git", "-C", self.workload.root, "worktree", "add", "-q", "--detach", path, self.commits[label])
            self.worktrees.append(Worktree(f"wt-{k:02d}", path, label, self.workload))
        self.write_params()

    BALLOON_HOST_MARGIN = 20 << 30

    def check_balloon(self):
        """A balloon must never fill the host disk. Either it takes the image's free space
        without writing data (the sparse image's file doesn't grow; verified with 2 GiB), or the
        host volume keeps BALLOON_HOST_MARGIN free even once the image file reaches its full
        size (a sparse image never grows past the size it was created with)."""
        before = self.image.stat().st_size
        p = self.mnt / "balloon-probe"
        try:
            self.preallocate(p, 2 << 30)
        except OSError as e:
            log(f"no balloons: preallocation failed ({e})")
            return False
        grew = self.image.stat().st_size - before
        os.unlink(p)
        if grew <= 256 << 20:
            return True
        st = os.statvfs(self.mnt)
        image_bytes = st.f_blocks * st.f_frsize
        host_free = free_bytes(self.image.parent) or 0
        growth = max(0, image_bytes - self.image.stat().st_size)
        if host_free - growth >= self.BALLOON_HOST_MARGIN:
            log(f"balloons write data into the image (2 GiB grew it by {grew >> 20} MiB), but the host keeps "
                f"{(host_free - growth) >> 30} GiB free even with the image full")
            return True
        log(f"no balloons: preallocating grows the image file, and the host has {host_free >> 30} GiB free "
            f"for up to {growth >> 30} GiB of growth (needs a {self.BALLOON_HOST_MARGIN >> 30} GiB margin); "
            "use a smaller --image-size")
        return False

    @staticmethod
    def preallocate(path, size):
        fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
        try:
            # fstore_t {u32 flags; i32 posmode; off_t offset; off_t length; off_t bytesalloc}
            # F_ALLOCATEALL, F_PEOFPOSMODE; F_PREALLOCATE = 42.
            st = struct.pack("<Iiqqq", 4, 3, 0, size, 0)
            fcntl.fcntl(fd, 42, st)
            os.ftruncate(fd, size)
        finally:
            os.close(fd)

    def write_params(self):
        self.data.params = {
            "cores": self.cores, "cap": self.cores, "maxprocperuid": sysctl_int("kern.maxprocperuid"),
            "physical": sysctl_int("hw.memsize"), "leader_stall": 120, "drain_max": 120,
            "agent_timeout": float(self.a.agent_timeout), "agents": self.n_agents,
            "duration_s": self.duration, "chaos_scale": self.scale,
            "workload": "core copy" if self.a.core else "synthetic 300-crate graph",
            "mmrc_build": self.build, "run_start": self.t_start,
        }
        p = self.data.params
        p["reserve"] = max(4 << 30, int(p["physical"] * 0.08))

    # ---- environments ----------------------------------------------------------------------

    def base_env(self):
        env = {k: os.environ[k] for k in ("USER", "LOGNAME", "TMPDIR", "LANG") if k in os.environ}
        env.update({"HOME": str(self.home), "CARGO_HOME": str(self.cargo_home),
                    "MMRC_DIR": str(self.state), "MMRC_SOCKET": str(self.socket),
                    "MMRC_CONFIG": str(self.config)})
        return env

    def daemon_env(self, skew=False):
        env = self.base_env()
        env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin"
        env["MMRC_LOG"] = "info"
        if skew:
            env["MMRC_TEST_PROTOCOL"] = str(self.protocol + 1)
        return env

    def agent_env(self, target):
        env = self.base_env()
        env.update({
            "PATH": f"{self.bin_dir}:{self.tc_bin}:{self.sysroot / 'bin'}:/usr/bin:/bin:/usr/sbin:/sbin",
            "CARGO_TARGET_DIR": str(target), "RUSTC": str(self.shim_rustc),
            "SOAK_SHIM_LOG": str(self.shim_log), "CARGO_TERM_COLOR": "never",
        })
        return env

    def oracle_env(self, target):
        env = self.agent_env(target)
        env["PATH"] = f"{self.tc_bin}:{self.sysroot / 'bin'}:/usr/bin:/bin:/usr/sbin:/sbin"
        env["RUSTC_WRAPPER"] = ""
        env["SOAK_SHIM_LOG"] = str(self.oracle_shim_log)
        return env

    # ---- the daemon, supervised as a socket-activating service manager would --------------

    def bind(self):
        try:
            os.unlink(self.socket)
        except FileNotFoundError:
            pass
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.bind(str(self.socket))
        s.listen(1024)
        self.listener = s
        self.listener_ino = os.stat(self.socket).st_ino

    def socket_is_ours(self):
        try:
            return os.stat(self.socket).st_ino == self.listener_ino
        except FileNotFoundError:
            return False

    def rebind(self):
        """The daemon removes its socket's path when it exits gracefully (its fds came from
        MMRC_LISTEN_FD, as from an autostart), where launchd's socket would survive. So
        the harness binds again, which needs a directory entry on the image: under a balloon
        that is ENOSPC, so it frees its 64 MiB reserve and retries until it works."""
        warned = False
        while True:
            try:
                self.listener.close()
                self.bind()
                return
            except OSError as e:
                if e.errno != errno.ENOSPC or self.final_stop:
                    raise
                if not warned:
                    log("rebinding the daemon socket: the image is full; freeing the reserve and retrying")
                    warned = True
                try:
                    os.unlink(self.reserve)
                except FileNotFoundError:
                    time.sleep(0.5)

    def make_reserve(self):
        try:
            if not self.reserve.exists():
                self.preallocate(self.reserve, 64 << 20)
        except OSError:
            try:
                os.unlink(self.reserve)
            except FileNotFoundError:
                pass

    def start_daemon(self):
        if not self.socket_is_ours():
            self.rebind()
        env = self.daemon_env(self.skew)
        lfd, kfd = self.listener.fileno(), self.lock_fd
        env["MMRC_LISTEN_FD"], env["MMRC_LOCK_FD"] = str(lfd), str(kfd)
        out = open(self.logs / "daemon.log", "ab")
        p = subprocess.Popen([str(self.rf), "daemon"], env=env, stdin=subprocess.DEVNULL, stdout=out,
                             stderr=out, pass_fds=(lfd, kfd), start_new_session=True, cwd="/")
        out.close()
        self.started.append(p)
        self.current = {"proc": p, "pid": p.pid, "start": time.time(), "skew": self.skew,
                        "stats": {}, "end": None}
        self.lifetimes.append(self.current)

    def supervise(self):
        while not self.final_stop:
            with self.lock:
                cur = self.current
                ended = cur and cur["end"] is None and cur["proc"].poll() is not None
                if ended:
                    cur["end"] = time.time()
                    self.bank(cur)
            if ended and not self.final_stop:
                time.sleep(0.3)
                while not self.final_stop:
                    try:
                        self.start_daemon()
                        break
                    except Exception as e:  # a service manager keeps trying
                        log(f"supervisor: starting the daemon failed ({e!r}); retrying in 1 s")
                        time.sleep(1)
            time.sleep(0.1)

    def bank(self, life):
        """The counters of a daemon that ended: its last poll, or its saved stats.json if that
        is newer (a SIGTERMed daemon saves on exit)."""
        p = self.state / "stats.json"
        try:
            if p.stat().st_mtime >= life["start"]:
                saved = json.loads(p.read_text())
                for k, val in saved.items():
                    if isinstance(val, (int, float)) and val >= life["stats"].get(k, 0):
                        life["stats"][k] = val
                    elif isinstance(val, dict):
                        life["stats"][k] = val
        except (OSError, ValueError):
            pass

    def mm_cli(self, *args, timeout=3):
        env = self.base_env()
        env["PATH"] = "/usr/bin:/bin"
        t = time.time()
        try:
            r = subprocess.run([str(self.rf), *args], env=env, capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            return None, (time.time() - t) * 1000
        ms = (time.time() - t) * 1000
        if r.returncode != 0:
            return None, ms
        try:
            return json.loads(r.stdout), ms
        except ValueError:
            return None, ms

    # ---- sampling --------------------------------------------------------------------------

    def classify(self, p):
        a0 = p.argv[0] if p.argv else ""
        if a0 in (str(self.shim_rustc), str(self.shim_clippy)):
            info = any(x in ("-vV", "-V", "--version") or x.startswith("--print") for x in p.argv) or "___" in p.argv
            return "rustc_info" if info else "rustc"
        if a0 == str(self.rf) and len(p.argv) > 1 and p.argv[1] in (str(self.shim_rustc), str(self.shim_clippy)):
            return "wrapper"
        b = p.base
        if b == "cargo":
            return "cargo"
        if b in ("cc", "clang", "c++", "clang++", "gcc", "g++"):
            return "clang"
        if b in ("ld", "ld64", "ld-classic", "ld64.lld"):
            return "ld"
        return "other"

    def sample_loop(self):
        sink = CsvSink(self.data_dir / "samples.csv", SCHEMAS["samples.csv"], self.data.rows["samples.csv"])
        soak_pids = set()
        next_flock = 0.0
        while not self.sampler_stop.is_set():
            t = time.time()
            try:
                self.sample_once(sink, soak_pids, t, t >= next_flock)
            except Exception as e:  # a sampler must outlive anything odd it sees
                log(f"sampler: {e!r}")
            if t >= next_flock:
                next_flock = t + 5
            time.sleep(max(0.0, 1.0 - (time.time() - t)))
        sink.close()

    def sample_once(self, sink, soak_pids, t, check_flock):
        procs = ps_snapshot()
        kids = children_map(procs)
        with self.lock:
            roots = [r["pid"] for r in self.active.values()]
            self.snapshot, self.kids = procs, kids
        dpid = self.current["pid"] if self.current and self.current["end"] is None else 0
        for root in roots + ([dpid] if dpid else []):
            soak_pids |= descendants(kids, root) | {root}
        soak_pids &= set(procs)
        counts = dict.fromkeys(("rustc", "rustc_info", "wrapper", "cargo", "clang", "ld"), 0)
        rss = stopped_rss = 0
        rustc_pids, wrappers = [], []
        kinds = {pid: self.classify(p) for pid, p in procs.items()}
        for pid, p in procs.items():
            kind = kinds[pid]
            # A C compile is one job: the `cc`/`clang` driver and the `clang -cc1` it forks
            # count once (the driver).
            if kind == "clang" and kinds.get(p.ppid) == "clang":
                continue
            if kind in ("rustc", "rustc_info", "wrapper") or (pid in soak_pids and kind in counts):
                counts[kind] = counts.get(kind, 0) + 1
            if kind == "rustc":
                rustc_pids.append(pid)
            if kind == "wrapper":
                wrappers.append(p)
            if kind in ("rustc", "ld") and (pid in soak_pids or kind == "rustc"):
                rss += p.rss
            if kind == "rustc" and "T" in p.stat:
                stopped_rss += p.rss + sum(procs[c].rss for c in descendants(kids, pid) if c in procs)
        unmanaged = self.count_unmanaged(rustc_pids)
        status, status_ms = self.mm_cli("status", "--json")
        polled = time.time()
        stats, _ = self.mm_cli("stats") if status else (None, 0)
        if status and self.current and status.get("pid") == self.current["pid"] and stats:
            self.current["stats"] = stats
            self.current["polled"] = polled  # counts after this are lost if it is SIGKILLed
            self.protocol = status.get("protocol", getattr(self, "protocol", 0))
        threads = fds = socks = drss = 0
        if dpid:
            ti = task_info(dpid)
            if ti:
                threads, drss = ti
            fds, socks = fd_info(dpid)
        builds = (status or {}).get("builds", [])
        self.record_waits(t, builds)
        limbo = self.track_limbo(t, wrappers, kids, builds, status is not None)
        stalled = self.stalled_follow(t, builds)
        if check_flock:
            self.check_flock_hang(t, procs, kids, soak_pids)
        st = status or {}
        free = free_bytes(self.mnt)
        store_disk, store_tmp = store_usage(str(self.state / "store"), free)
        total = st.get("slots_total", 0)
        in_use = st.get("slots_in_use", 0)
        compiles = sum(self.compiles_of(l["stats"]) for l in self.lifetimes)
        sink.add({
            "t": f"{t:.3f}", "rustc": counts["rustc"], "unmanaged": unmanaged, "clang": counts["clang"],
            "ld": counts["ld"], "wrappers": counts["wrapper"], "cargo": counts["cargo"],
            "user_procs": len(procs), "rss_rustc_ld": rss, "stopped_rss": stopped_rss,
            "swap_used": swap_used(), "pressure": sysctl_int("kern.memorystatus_vm_pressure_level"),
            "daemon_pid": dpid, "daemon_threads": threads, "daemon_fds": fds,
            "daemon_conns": max(0, socks - 1), "daemon_rss": drss, "status_ok": int(status is not None),
            "status_ms": f"{status_ms:.1f}", "slots_total": total, "slots_in_use": in_use,
            "slots_stopped": st.get("slots_stopped", 0), "waiting": st.get("waiting", 0),
            "flights": len(st.get("flights", [])), "fifo_avail": max(0, total - in_use) if status else "",
            "free_disk": free, "store_bytes": st.get("store_bytes", ""),
            "compiles_total": compiles, "limbo_max_s": f"{limbo:.1f}", "stalled_follow_max_s": f"{stalled:.1f}",
            "flock_hung": len(self.flock_hung_pids),
            "store_disk_bytes": store_disk, "store_tmp_bytes": store_tmp,
        })
        self.read_wrapper_events()

    def record_waits(self, t, builds):
        """Each build's longest request wait, by the run it belongs to (its target dir)."""
        if not builds:
            return
        with self.lock:
            runs = {st["target"]: rid for rid, st in self.active.items() if st.get("target")}
        for b in builds:
            wait = b.get("oldest_wait_secs", 0) or 0
            td = b.get("target_dir", "")
            rid = runs.get(os.path.realpath(td)) if td else None
            if wait >= 1 and rid:
                self.waits_sink.add({"t": f"{t:.3f}", "run_id": rid, "wait_s": wait})

    @staticmethod
    def compiles_of(stats):
        return sum(int(stats.get(k, 0) or 0) for k in ("local_cached", "local_uncached", "passthrough", "follower_reruns"))

    def count_unmanaged(self, pids):
        if not pids:
            return 0
        out = subprocess.run(["ps", "-E", "-ww", "-o", "pid=,command=", "-p", ",".join(map(str, pids))],
                             capture_output=True, text=True, errors="replace").stdout
        marker = f"fifo:{self.state}"
        # `(rustc)`: ps could no longer read its arguments: it exited (a zombie) since the
        # snapshot, and is no longer running at all.
        lines = [line for line in out.splitlines()
                 if line.strip() and marker not in line and not line.split(None, 1)[-1].startswith("(")]
        # Evidence for whoever reads the report: the first unmanaged rustc seen, with the
        # jobserver variables they had.
        if lines and self.unmanaged_logged < 40:
            with open(self.logs / "unmanaged-ps.txt", "a") as f:
                for line in lines[: 40 - self.unmanaged_logged]:
                    words = line.split()
                    flags = [w for w in words if "MAKEFLAGS" in w or w.startswith("--jobserver")]
                    f.write(f"{time.time():.3f} {' '.join(words[:4])} ... {len(words)} words; {flags}\n")
                    self.unmanaged_logged += 1
        return len(lines)

    def track_limbo(self, t, wrappers, kids, builds, status_ok):
        """The longest a live wrapper has been neither visible in the daemon's builds nor running
        rustc (a child) in a row, not counting the seconds it was itself stopped (chaos's
        SIGSTOP): a stopped wrapper can neither be admitted nor fall back. A stop pauses the clock;
        it does not reset it."""
        seen = {}
        for b in builds:
            names = set(b.get("running", [])) | set(b.get("queued", []))
            names |= {f[0] for f in b.get("following", [])} | {r[0] for r in b.get("remote", [])}
            seen.setdefault(b.get("target_dir", ""), set()).update(names)
        alive = set()
        worst = 0.0
        for w in wrappers:
            alive.add(w.pid)
            crate = w.arg_after("--crate-name") or ""
            out_dir = w.arg_after("--out-dir") or ""
            matched = bool(kids.get(w.pid))
            if status_ok and not matched:
                for td, names in seen.items():
                    if td and out_dir.startswith(td) and any(n == crate or n.startswith(crate + " ") for n in names):
                        matched = True
                        break
            if matched:
                self.limbo.pop(w.pid, None)
                continue
            # [unadmitted seconds so far, when last sampled]; the second since the last sample
            # counts unless it is stopped now.
            entry = self.limbo.setdefault(w.pid, [0.0, t])
            if "T" not in w.stat:
                entry[0] += t - entry[1]
            entry[1] = t
            worst = max(worst, entry[0])
        for pid in list(self.limbo):
            if pid not in alive:
                del self.limbo[pid]
        return worst

    def stalled_follow(self, t, builds):
        worst = 0.0
        with self.lock:
            stops = [s for s in self.stops if s["crate"]]
        for s in stops:
            for b in builds:
                for crate, _leader in b.get("following", []):
                    if crate == s["crate"]:
                        worst = max(worst, min(t - s["t"], float(b.get("oldest_wait_secs", 0))))
        return worst

    def check_flock_hang(self, t, procs, kids, soak_pids):
        """A cargo with no children, no CPU progress for 60 s and an open lock file
        `.package-cache-mutate` sleeps in cargo's own flock."""
        for pid in soak_pids:
            p = procs.get(pid)
            if not p or p.base != "cargo" or pid in self.flock_hung_pids:
                continue
            last = self.cpu_seen.get(pid)
            if last is None or p.cpu != last[0]:
                self.cpu_seen[pid] = (p.cpu, t)
                continue
            if kids.get(pid) or t - last[1] < 60:
                continue
            out = subprocess.run(["lsof", "-p", str(pid), "-Fn"], capture_output=True, text=True).stdout
            if ".package-cache-mutate" in out:
                self.flock_hung_pids.add(pid)
                log(f"cargo {pid} sleeps in its own .package-cache-mutate flock")
        for pid in list(self.cpu_seen):
            if pid not in procs:
                del self.cpu_seen[pid]

    def read_wrapper_events(self):
        d = self.state / "wrapper-events"
        if not d.is_dir():
            return
        for f in sorted(d.iterdir()):
            off = self.ev_offsets.get(f.name, 0)
            try:
                with open(f, "rb") as fh:
                    fh.seek(off)
                    chunk = fh.read()
            except OSError:
                continue
            end = chunk.rfind(b"\n") + 1
            self.ev_offsets[f.name] = off + end
            for line in chunk[:end].splitlines():
                try:
                    ev = json.loads(line)
                except ValueError:
                    continue
                e = ev.get("ev")
                if isinstance(e, dict) and "Fallback" in e:
                    kind, reason = "fallback", re.sub(r"(?<!^)(?=[A-Z])", "_", e["Fallback"]).lower()
                elif isinstance(e, dict):
                    kind, reason = next(iter(e)).lower(), ""
                else:
                    kind, reason = str(e).lower(), ""
                self.wevents.add({"t": ev.get("t", 0) / 1000, "kind": kind, "reason": reason})

    # ---- chaos -----------------------------------------------------------------------------

    PERIODS = {"agent_kill": 20, "stop": 120, "daemon_kill": 300, "daemon_term": 420,
               "daemon_replace": 900, "skew": 3600, "balloon": 600, "memory": 1200}

    def schedule(self):
        rng = random.Random(self.a.seed)
        kinds = ["agent_kill", "stop", "daemon_kill", "daemon_term", "daemon_replace", "skew"]
        if self.balloon_ok:
            kinds.append("balloon")
        if self.a.memory_chaos:
            kinds.append("memory")
        events = []
        for k in kinds:
            rate = self.scale / self.PERIODS[k]
            t, mine = 0.0, []
            while True:
                t += rng.expovariate(rate)
                if t >= self.duration:
                    break
                mine.append(t)
            if not mine and self.quick:
                mine.append(rng.uniform(0.1, 0.8) * self.duration)  # --quick: every kind at least once
            events += [(x, k) for x in mine]
        return sorted(events)

    def chaos_row(self, kind, target, detail="", until=None):
        t = time.time()
        self.chaos.add({"t": f"{t:.3f}", "kind": kind, "target": target, "detail": detail,
                        "until": f"{until if until is not None else t:.3f}"})

    def chaos_loop(self):
        rng = random.Random(self.a.seed + 1)
        for at, kind in self.schedule():
            while time.time() < self.t0 + at:
                if self.stopping.wait(0.2):
                    return
            try:
                getattr(self, f"chaos_{kind}")(rng)
            except Exception as e:
                log(f"chaos {kind}: {e!r}")

    def run_procs(self, run):
        procs, kids = self.snapshot, self.kids
        pids = descendants(kids, run["pid"]) | {run["pid"]}
        return [procs[p] for p in pids if p in procs]

    def chaos_agent_kill(self, rng):
        with self.lock:
            runs = [r for r in self.active.values() if not r["immune"]]
        if not runs:
            return
        run = rng.choice(runs)
        procs = self.run_procs(run)
        by = {k: [p for p in procs if self.classify(p) == k] for k in ("cargo", "wrapper", "rustc")}
        mode = rng.choice(["group", "cargo", "wrapper", "rustc"])
        if mode != "group" and not by[mode]:
            mode = "group"
        # A run that is already ending is left alone: macOS answers EPERM for a group whose
        # processes are all exiting (zombies), ESRCH once they are gone. Only a kill that
        # landed marks the run killed (which excuses its failure).
        if mode == "group":
            n = len(by["wrapper"])
            try:
                os.killpg(run["pid"], signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                return
            run["killed"] = True
            self.wrappers_killed += n
            self.chaos_row("agent_kill", run["run_id"], f"group wrappers={n}")
            return
        victim = rng.choice(by[mode])
        if not same_process(victim):
            return
        try:
            os.kill(victim.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            return
        run["killed"] = True
        if mode == "wrapper":
            self.wrappers_killed += 1
        self.chaos_row("agent_kill", run["run_id"], f"{mode} pid {victim.pid} wrappers={int(mode == 'wrapper')}")

    def chaos_stop(self, rng):
        with self.lock:
            runs = list(self.active.values())
        cands = []
        for run in runs:
            cands += [(run, p) for p in self.run_procs(run) if self.classify(p) in ("cargo", "wrapper")]
        if not cands:
            return
        run, p = rng.choice(cands)
        dur = rng.uniform(30, 300)
        # The snapshot is up to 1 s old: stop only the process it saw, not whatever has its PID.
        if not same_process(p):
            return
        try:
            os.kill(p.pid, signal.SIGSTOP)
        except (ProcessLookupError, PermissionError):
            return
        run["stopped"] = True
        kind = self.classify(p)
        crate = p.arg_after("--crate-name") if kind == "wrapper" else None
        entry = {"pid": p.pid, "t": time.time(), "crate": crate}
        with self.lock:
            self.stops.append(entry)
        self.chaos_row("stop", f"pid {p.pid}", f"{kind} {crate or ''} {dur:.0f} s", time.time() + dur)

        def resume():
            if self.stopping.wait(dur):
                pass
            try:
                os.kill(p.pid, signal.SIGCONT)
            except (ProcessLookupError, PermissionError):
                pass
            with self.lock:
                if entry in self.stops:
                    self.stops.remove(entry)
        threading.Thread(target=resume, daemon=True).start()

    def daemon_signal(self, sig):
        cur = self.current
        if cur and cur["end"] is None:
            try:
                os.kill(cur["pid"], sig)
            except ProcessLookupError:
                pass
            return cur["pid"]
        return None

    def chaos_daemon_kill(self, rng):
        cur = self.current
        pid = self.daemon_signal(signal.SIGKILL)
        if pid is None:
            return  # between daemons: nothing to kill
        since = cur.get("polled", cur["start"]) if cur and cur["pid"] == pid else 0.0
        self.daemon_kill_windows.append((since, time.time()))
        self.chaos_row("daemon_kill", f"pid {pid}")

    def chaos_daemon_term(self, rng):
        pid = self.daemon_signal(signal.SIGTERM)
        if pid is not None:
            self.chaos_row("daemon_term", f"pid {pid}")

    def chaos_daemon_replace(self, rng):
        new = self.rf.with_name("mmrc.new")
        shutil.copy2(self.mm_src, new)
        os.replace(new, self.rf)
        self.chaos_row("daemon_replace", str(self.rf), "binary replaced (new inode)")

    def chaos_skew(self, rng):
        if self.skew or not getattr(self, "protocol", 0):
            return
        until = time.time() + 120
        self.chaos_row("skew", "daemon", f"protocol {self.protocol + 1} for 120 s", until)

        def run():
            self.skew = True
            self.daemon_signal(signal.SIGTERM)  # the supervisor starts the skewed one
            self.stopping.wait(120)
            self.skew = False
            self.daemon_signal(signal.SIGTERM)
        threading.Thread(target=run, daemon=True).start()

    def chaos_balloon(self, rng):
        """Takes the image to 200 MB free for 3 min, on a thread of its own (filling tens of GiB
        takes a while, and other chaos keeps its schedule), probing plain cargo meanwhile."""
        if self.balloon_busy:
            return
        self.balloon_busy = True
        threading.Thread(target=self.balloon_run, daemon=True).start()

    def balloon_run(self):
        try:
            # The window opens as the inflation starts: the image fills during it.
            t0 = time.time()
            window = [t0, float("inf")]  # open until the balloon is really gone
            self.balloon_windows.append(window)
            paths = self.inflate(200 << 20)
            if not paths:
                self.balloon_windows.remove(window)
                return
            counts = {"ok": 0, "enospc": 0}
            k = 0
            full_at = time.time()
            while not self.stopping.is_set() and time.time() < full_at + 180:
                tp = time.time()
                res = self.balloon_probe(k)
                counts[res] = counts.get(res, 0) + 1
                self.chaos_row_at("balloon_probe", "image", f"result={res}", tp, time.time())
                k += 1
                self.stopping.wait(5)
            for path in paths:
                try:
                    os.unlink(path)
                except FileNotFoundError:
                    pass
            window[1] = time.time()
            self.make_reserve()
            other = sum(n for r, n in counts.items() if r not in ("ok", "enospc"))
            self.chaos_row_at("balloon", "image", f"probes ok {counts['ok']}, enospc {counts['enospc']}, other {other}; "
                              f"free={(free_bytes(self.mnt) or 0) >> 20} MiB after", t0, window[1])
        finally:
            self.balloon_busy = False

    def inflate(self, leave):
        """Fill the image until about `leave` bytes are free, in pieces: one allocation of
        nearly all the free space fails with ENOSPC on APFS, so the pieces halve down to 16 MiB
        whenever one doesn't fit. Returns the balloon files."""
        paths, chunk, n = [], 4 << 30, 0
        while chunk >= 16 << 20:
            free = free_bytes(self.mnt) or 0
            if free - leave < 16 << 20:
                break
            size = min(chunk, free - leave)
            path = self.mnt / f"balloon-{n}"
            try:
                self.preallocate(path, size)
            except OSError as e:
                try:
                    os.unlink(path)
                except FileNotFoundError:
                    pass
                if e.errno != errno.ENOSPC:
                    raise
                chunk //= 2
                continue
            paths.append(path)
            n += 1
        return paths

    def chaos_row_at(self, kind, target, detail, t, until):
        self.chaos.add({"t": f"{t:.3f}", "kind": kind, "target": target, "detail": detail, "until": f"{until:.3f}"})

    def balloon_probe(self, k):
        """Plain cargo (no mmrc) at this moment of the balloon: `cargo check` of a one-file
        crate into a fresh target dir, the step that fails first on a full disk (creating the
        target dir and writing outputs). Returns ok, enospc, fail or timeout."""
        target = self.targets / f"probe-{k}"
        env = self.oracle_env(target)
        env.pop("SOAK_SHIM_LOG", None)
        env["RUSTC"] = str(self.real_rustc)
        try:
            r = subprocess.run([str(self.real_cargo), "check", "--offline"], cwd=self.probe_crate, env=env,
                               capture_output=True, text=True, timeout=60)
            if r.returncode == 0:
                res = "ok"
            else:
                res = "enospc" if ("No space left" in r.stderr or "os error 28" in r.stderr) else "fail"
        except subprocess.TimeoutExpired:
            res = "timeout"
        shutil.rmtree(target, ignore_errors=True)
        return res

    def chaos_memory(self, rng):
        p = subprocess.Popen(["memory_pressure", "-S", "-l", "warn"], stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, start_new_session=True)
        self.started.append(p)
        self.chaos_row("memory", "memory_pressure", "warn for 120 s", time.time() + 120)

        def end():
            self.stopping.wait(120)
            p.terminate()
        threading.Thread(target=end, daemon=True).start()

    # ---- agents ----------------------------------------------------------------------------

    def cmd_args(self, cmd, js):
        kind, _, arg = cmd.partition(":")
        argv = {"check": ["check"], "build": ["build"], "clippy": ["clippy"],
                "test": ["test", "-p", arg], "release": ["build", "--release", "-p", arg]}[kind]
        if js:
            argv.append("--message-format=json")
        return argv

    def pick_cmd(self, rng):
        kind = rng.choices([c for c, _ in COMMANDS], [w for _, w in COMMANDS])[0]
        if kind == "test":
            return f"test:{rng.choice(self.workload.test_members)}"
        if kind == "release":
            return f"release:{rng.choice(self.workload.bins)}"
        return kind

    def agent(self, k):
        """One agent: runs until the soak's time is up. A harness error in one step is logged
        (logs/agent-errors.txt) and the agent goes on, so the run keeps its N agents."""
        rng = random.Random(self.a.seed * 1000 + k)
        used = {}
        state = {"n": 0}
        while time.time() < self.t0 + self.duration and not self.stopping.is_set():
            try:
                self.agent_step(k, rng, used, state)
            except Exception:  # the harness's own failure, not mmrc's: keep the agent alive
                with open(self.logs / "agent-errors.txt", "a") as f:
                    f.write(f"{time.time():.3f} agent {k}\n{traceback.format_exc()}\n")
                log(f"agent {k}: harness error (logs/agent-errors.txt)")
                time.sleep(1)

    def agent_step(self, k, rng, used, state):
        n = state["n"]
        wt = rng.choice(self.worktrees)
        mine = used.setdefault(wt.name, [])
        new = not mine or rng.random() < 0.5
        if new:
            target = self.targets / f"a{k:03d}-{n:04d}"
            mine.append(target)
        else:
            target = rng.choice(mine)
        n += 1
        state["n"] = n
        cmd = self.pick_cmd(rng)
        js = cmd.split(":")[0] in ("check", "build", "clippy", "release") and rng.random() < 0.25
        if rng.random() < 0.3:
            wt.toggle_edit()
        with wt.lock.read():
            run_id = f"a{k:03d}-{n:04d}"
            r = self.run_cargo(run_id, k, wt, target, new, cmd, js)
            # Retried until an attempt survives chaos (invariant 1 judges that one); the last
            # allowed attempt is never chosen for an agent kill, so none goes unverified.
            for n in range(1, RETRIES + 1):
                if r["killed"] != "1":
                    break
                suffix = "" if n == 1 else str(n)
                r = self.run_cargo(f"{run_id}-retry{suffix}", k, wt, target, False, cmd, js,
                                   retry_of=r["run_id"], immune=n == RETRIES)

    def run_cargo(self, run_id, agent, wt, target, new, cmd, js, retry_of="", oracle=False, env=None,
                  immune=False):
        argv = [str(self.real_cargo) if oracle else "cargo"] + self.cmd_args(cmd, js)
        env = env or (self.oracle_env(target) if oracle else self.agent_env(target))
        start = time.time()
        p = subprocess.Popen(argv, cwd=wt.path, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, start_new_session=True)
        state = {"pid": p.pid, "run_id": run_id, "killed": False, "stopped": False,
                 "target": os.path.realpath(target), "immune": immune}
        if not oracle:
            with self.lock:
                self.active[run_id] = state
                self.cargo_runs += 1
        out, err = [], []

        def reader(stream, sink):
            for line in iter(stream.readline, b""):
                sink.append((time.time(), line.decode("utf-8", "replace").rstrip("\n")))
        ts = [threading.Thread(target=reader, args=(p.stdout, out), daemon=True),
              threading.Thread(target=reader, args=(p.stderr, err), daemon=True)]
        for t in ts:
            t.start()
        timeout = False
        try:
            p.wait(timeout=self.a.agent_timeout if not oracle else 7200)
        except subprocess.TimeoutExpired:
            timeout = True
            with self.lock:
                procs = self.run_procs(state)
            self.wrappers_killed += sum(1 for x in procs if self.classify(x) == "wrapper")
            # EPERM: macOS's answer for a group whose processes are all exiting (zombies).
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
            p.wait()
        for t in ts:
            t.join(timeout=30)
        end = time.time()
        if not oracle:
            with self.lock:
                self.active.pop(run_id, None)
                pids = descendants(self.kids, p.pid) | {p.pid}
        result = self.result_of(cmd, p.returncode, out, err, target) if p.returncode == 0 else ""
        # Under --message-format=json rustc's errors are in stdout's records.
        enospc, enospc_by = enospc_of([l for _, l in err + out])
        json_pure = 1
        if js:
            for _, l in out:
                try:
                    json.loads(l)
                except ValueError:
                    json_pure = 0
                    break
        row = {"run_id": run_id, "agent": agent, "wt": wt.name, "commit": wt.commit, "edit": wt.edit,
               "cmd": cmd, "json": int(js), "target_new": int(new), "start": f"{start:.3f}", "end": f"{end:.3f}",
               "wall": f"{end - start:.2f}", "exit": p.returncode, "killed": int(state["killed"]),
               "stopped": int(state["stopped"]), "timeout": int(timeout), "retry_of": retry_of, "result": result,
               "enospc": int(enospc), "enospc_by": enospc_by, "balloon": int(any(a <= end and b >= start for a, b in self.balloon_windows)),
               "flock_hung": 0 if oracle else int(bool(pids & self.flock_hung_pids)), "json_pure": json_pure}
        if oracle:
            return row
        for t, l in err:
            if l.startswith("mmrc: "):
                self.notices.add({"run_id": run_id, "t": f"{t:.3f}", "line": l})
        (self.logs / "runs").mkdir(exist_ok=True)
        if p.returncode != 0 and not state["killed"]:
            (self.logs / "runs" / f"{run_id}.stderr").write_text("\n".join(l for _, l in err))
            if out:
                (self.logs / "runs" / f"{run_id}.stdout").write_text("\n".join(l for _, l in out))
        self.runs_sink.add(row)
        return {k: str(v) for k, v in row.items()}

    def result_of(self, cmd, code, out, err, target):
        """What a successful run produced, comparable across target dirs: each bin's output
        (build), the test results (test), the diagnostics' headlines (check, clippy)."""
        kind, _, arg = cmd.partition(":")
        h = hashlib.sha256()
        if kind in ("check", "clippy"):
            # Rendered diagnostics: on stderr, or under --message-format=json in stdout's
            # compiler-message records (whose `rendered` starts with the same headline).
            lines = [l for _, l in err]
            for _, l in out:
                try:
                    rec = json.loads(l)
                except ValueError:
                    continue
                if isinstance(rec, dict) and rec.get("reason") == "compiler-message":
                    lines.append(((rec.get("message") or {}).get("rendered") or "").split("\n", 1)[0])
            heads = set()
            for l in lines:
                m = re.match(r"^(warning|error)(\[[^\]]+\])?: (.+)$", l)
                if m and "generated" not in l and not l.startswith("mmrc"):
                    heads.add(l)
            for l in sorted(heads):
                h.update(l.encode() + b"\n")
        elif kind == "test":
            res = sorted(l for _, l in out if re.match(r"^test .+ \.\.\. (ok|FAILED|ignored)", l))
            for l in res:
                h.update(l.encode() + b"\n")
        else:
            profile = "release" if kind == "release" else "debug"
            bins = [arg] if kind == "release" else self.workload.bins
            for b in bins:
                exe = Path(target) / profile / b
                if isinstance(self.workload, CoreWorkload):
                    h.update(f"{b}:{exe.exists()}\n".encode())
                    continue
                try:
                    r = subprocess.run([str(exe)], capture_output=True, text=True, timeout=60)
                    h.update(f"{b}:{r.returncode}:{r.stdout}".encode())
                except (OSError, subprocess.TimeoutExpired) as e:
                    h.update(f"{b}:error:{type(e).__name__}".encode())
        return h.hexdigest()

    # ---- the oracle (plain cargo, after the soak) --------------------------------------------

    def run_oracle(self):
        states = {}
        for r in self.data.runs:
            states.setdefault((r["commit"], r["edit"]), set()).add(r["cmd"])
        order = {"check": 0, "clippy": 1, "build": 2, "test": 3, "release": 4}
        sink = CsvSink(self.data_dir / "oracle.csv", SCHEMAS["oracle.csv"], self.data.rows["oracle.csv"])
        for (commit, edit), cmds in sorted(states.items()):
            path = self.mnt / "wt" / f"oracle-{commit.replace('~', '_')}-{edit}"
            if not path.exists():
                self.sh("git", "-C", self.workload.root, "worktree", "add", "-q", "--detach", path, self.commits[commit])
            wt = Worktree(path.name, path, commit, self.workload)
            (path / self.workload.edit_file).write_text(self.workload.edit_text(int(edit), commit))
            wt.edit = int(edit)
            target = self.mnt / "oracle-target" / path.name
            for cmd in sorted(cmds, key=lambda c: (order[c.split(":")[0]], c)):
                before = self.count_shim(self.oracle_shim_log)
                row = self.run_cargo(f"oracle-{path.name}-{cmd}", -1, wt, target, False, cmd, False, oracle=True)
                units = self.count_shim(self.oracle_shim_log) - before
                log(f"oracle {commit}/edit {edit} {cmd}: exit {row['exit']} in {float(row['wall']):.0f} s, {units} units")
                sink.add({"commit": commit, "edit": edit, "cmd": cmd, "exit": row["exit"],
                          "result": row["result"], "wall": row["wall"], "units": units})
        sink.close()

    @staticmethod
    def shim_lines(path):
        try:
            text = Path(path).read_text()
        except OSError:
            return []
        out = []
        for line in text.splitlines():
            f = line.split()
            if len(f) == 6:
                out.append((float(f[0]), f[3], f[4], f[5] == "1"))
        return out

    def count_shim(self, path):
        return sum(1 for _, _, _, info in self.shim_lines(path) if not info)

    # ---- quiesce and accounting ------------------------------------------------------------

    def quiesce(self):
        log("quiesce: waiting 2 min after the last agent")
        time.sleep(120)
        best = None
        status = None
        for _ in range(3):
            st, ms = self.mm_cli("status", "--json")
            if st:
                status = st
                best = ms if best is None else min(best, ms)
        procs = ps_snapshot()
        orphans = sum(1 for p in procs.values() if self.classify(p) in ("rustc", "rustc_info"))
        now = time.time()
        targets = list(self.targets.iterdir()) if self.targets.is_dir() else []
        found = dead_leftovers(targets + [self.state / "stamps"], self.state / "store" / "tmp")
        last_start = max((l["start"] for l in self.lifetimes), default=now)
        cur = self.current
        daemon = cur["pid"] if cur and cur["end"] is None else None
        q = {"status_ok": status is not None, "slots_in_use": (status or {}).get("slots_in_use", -1),
             "fifo_avail": fifo_tokens(self.state, daemon) if daemon else None,
             "status_ms": best if best is not None else 1e9, "orphan_rustc": orphans,
             "stale_leftovers": stale_leftovers(found, now, last_start), "dead_leftovers": len(found)}
        self.data.params["quiesce_t"] = time.time()
        self.data.summary["quiesce"] = q
        log(f"quiesce: {q}")

    def accounting(self):
        lines = self.shim_lines(self.shim_log)
        seen = sum(1 for _, _, _, info in lines if not info)
        # Counts a SIGKILLed daemon made after its last poll are lost. The window runs from that
        # poll (or 1.5 s before the kill, if earlier: a poll racing the kill may have read the
        # saved counters instead) to 1 s after it (a wrapper admitted just before the kill
        # starts its rustc just after).
        windows = [(min(polled, kill - 1.5), kill + 1.0) for polled, kill in self.daemon_kill_windows]
        near_kills = sum(1 for t, _, _, info in lines if not info and any(a <= t <= b for a, b in windows))
        tot = {}
        reasons = {"passthrough_reasons": 0, "fallback_reasons": 0}
        for l in self.lifetimes:
            s = l["stats"]
            for k in ("local_cached", "local_uncached", "passthrough", "follower_reruns", "remote_compiles",
                      "requests", "hits", "follows", "remote_hits", "remote_fallbacks"):
                tot[k] = tot.get(k, 0) + int(s.get(k, 0) or 0)
            for r in reasons:
                reasons[r] += sum((s.get(r) or {}).values())
        wf = [e for e in self.data.wevents if e["kind"] == "fallback"]
        a = {
            "rustc_invocations": seen,
            "daemon_compiles": sum(tot.get(k, 0) for k in ("local_cached", "local_uncached", "passthrough", "follower_reruns")),
            "wrapper_fallbacks": len(wf),
            "passthrough": tot.get("passthrough", 0), "passthrough_reasons": reasons["passthrough_reasons"],
            "remote_fallbacks": tot.get("remote_fallbacks", 0), "fallback_reasons": reasons["fallback_reasons"],
            "wrapper_fallback_reasons": sum(1 for e in wf if e["reason"]),
            "wrappers_killed": self.wrappers_killed, "invocations_near_daemon_kills": near_kills,
            "daemon_lifetimes": len(self.lifetimes),
        }
        self.data.summary["accounting"] = a
        self.data.summary["counters"] = tot
        self.data.summary["unverified"] = len(unverified(self.data))
        self.data.summary["flock_hangs"] = {
            "count": len(self.flock_hung_pids), "cargo_runs": self.cargo_runs,
            "rate": len(self.flock_hung_pids) / max(1, self.cargo_runs)}

    # ---- the whole run ---------------------------------------------------------------------

    def run(self):
        self.final_stop = False
        try:
            self.setup()
            d = self.data
            self.runs_sink = CsvSink(self.data_dir / "runs.csv", SCHEMAS["runs.csv"], d.rows["runs.csv"])
            self.chaos = CsvSink(self.data_dir / "chaos.csv", SCHEMAS["chaos.csv"], d.rows["chaos.csv"])
            self.notices = CsvSink(self.data_dir / "notices.csv", SCHEMAS["notices.csv"], d.rows["notices.csv"])
            self.wevents = CsvSink(self.data_dir / "wevents.csv", SCHEMAS["wevents.csv"], d.rows["wevents.csv"])
            self.waits_sink = CsvSink(self.data_dir / "waits.csv", SCHEMAS["waits.csv"], d.rows["waits.csv"])
            self.lock_file = open(self.state / "daemon.lock", "a+")
            fcntl.flock(self.lock_file, fcntl.LOCK_EX)
            self.lock_fd = self.lock_file.fileno()
            self.bind()
            self.start_daemon()
            for _ in range(100):
                st, _ = self.mm_cli("status", "--json")
                if st:
                    if st.get("config_error"):
                        raise SystemExit(f"soak: the daemon refuses its config: {st['config_error']}")
                    self.protocol = st["protocol"]
                    break
                time.sleep(0.1)
            else:
                raise SystemExit("soak: the daemon never answered status (see logs/daemon.log)")
            threading.Thread(target=self.supervise, daemon=True).start()
            self.sampler_stop = threading.Event()
            sampler = threading.Thread(target=self.sample_loop, daemon=True)
            sampler.start()
            self.t0 = time.time()
            log(f"{self.n_agents} agents for {self.duration / 60:.0f} min, chaos x{self.scale}, "
                f"{len(self.worktrees)} worktrees, cores {self.cores}; run dir {self.run_dir}")
            chaos = threading.Thread(target=self.chaos_loop, daemon=True)
            chaos.start()
            agents = [threading.Thread(target=self.agent, args=(k,), daemon=True) for k in range(self.n_agents)]
            for t in agents:
                t.start()
            time.sleep(self.duration)
            log("the soak's time is up: no new runs; waiting for the running ones")
            for t in agents:
                t.join()
            self.stopping.set()  # chaos ends: stops resumed, balloon removed, skew over
            time.sleep(2)
            self.quiesce()
            self.sampler_stop.set()
            sampler.join()
            self.final_stop = True
            self.daemon_signal(signal.SIGTERM)
            cur = self.current
            try:
                cur["proc"].wait(timeout=180)
            except subprocess.TimeoutExpired:
                cur["proc"].kill()
                cur["proc"].wait()
            with self.lock:
                if cur["end"] is None:
                    cur["end"] = time.time()
                    self.bank(cur)
            self.read_wrapper_events()
            errs = self.logs / "agent-errors.txt"
            if errs.exists():
                log(f"harness errors in agents: {errs.read_text().count(' agent ')} (see {errs})")
            log("oracle: plain cargo for every (state, command) the agents ran")
            self.run_oracle()
            self.accounting()
            for s in (self.runs_sink, self.chaos, self.notices, self.wevents, self.waits_sink):
                s.close()
            write_data(d, self.data_dir)
            results = check_all(load_data(self.data_dir))
            text, verdict = report(load_data(self.data_dir), results)
            (self.run_dir / "report.md").write_text(text)
            print(text)
            log(f"verdict: {verdict}; report {self.run_dir / 'report.md'}")
            return 0 if verdict.startswith("PASS") else 1
        finally:
            self.teardown()

    def kill_started(self):
        """SIGCONT, then SIGKILL, each process the harness started that is still running. Only
        an unreaped child: once `poll()` has reaped one (the supervisor does, for every daemon
        that ended), its PID is free and may be any process's by now."""
        for p in list(self.started):
            if p.poll() is not None:
                continue
            try:
                p.send_signal(signal.SIGCONT)
                p.kill()
                p.wait(timeout=5)
            except (ProcessLookupError, PermissionError, subprocess.TimeoutExpired):
                pass

    def left_behind(self, p):
        """A process the run left running: one whose program is under the run dir (mmrc, the
        shims, build scripts, test binaries), or the toolchain, a C compiler or linker, or
        the mmrc the run was given, working on the run's files. Not a process that only
        names the run dir in its arguments (`tail -f <run>/logs/daemon.log`, an editor on the
        report)."""
        if p.pid == os.getpid() or not p.argv:
            return False
        run = str(self.run_dir)
        if p.cmd.startswith(run + "/"):
            return True
        if run not in p.cmd:
            return False
        progs = [str(x) for x in (getattr(self, "mm_src", None), getattr(self, "sysroot", None)) if x]
        return any(p.cmd == x or p.cmd.startswith(x + " ") or p.cmd.startswith(x + "/") for x in progs) \
            or p.base in LEFT_BEHIND_TOOLS

    def kill_left_behind(self, procs):
        for p in procs.values():
            if self.left_behind(p):
                try:
                    os.kill(p.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass

    def teardown(self):
        # A second signal must not cut the cleanup short (SIGKILL still can).
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            signal.signal(sig, signal.SIG_IGN)
        self.stopping.set()
        self.final_stop = True
        with self.lock:
            runs = list(self.active.values())
            stops = list(self.stops)
        for s in stops:
            try:
                os.kill(s["pid"], signal.SIGCONT)
            except (ProcessLookupError, PermissionError):
                pass
        for r in runs:
            try:
                os.killpg(r["pid"], signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        self.kill_started()
        # Anything still running one of our binaries (an orphaned rustc).
        self.kill_left_behind(ps_snapshot())
        if self.attached:
            # The daemon's own records outlive the image: logs, janitor and wrapper events.
            keep = self.logs / "state"
            for name in ("logs", "wrapper-events", "janitor.jsonl", "stats.json", "drain.until"):
                src = self.state / name
                try:
                    if src.is_dir():
                        shutil.copytree(src, keep / name, dirs_exist_ok=True)
                    elif src.exists():
                        keep.mkdir(parents=True, exist_ok=True)
                        shutil.copy2(src, keep / name)
                except OSError as e:
                    log(f"keeping {name}: {e}")
        if self.attached and not self.a.keep_image:
            time.sleep(1)
            r = subprocess.run(["hdiutil", "detach", str(self.mnt)], capture_output=True, text=True)
            if r.returncode != 0:
                time.sleep(3)
                subprocess.run(["hdiutil", "detach", "-force", str(self.mnt)], capture_output=True, text=True)
            try:
                self.image.unlink()
            except FileNotFoundError:
                pass
            log("image detached and deleted")


def build_mmrc():
    """`cargo build --release --features test-hooks` of this checkout (the hooks give the
    protocol skew; they are inert otherwise)."""
    repo = Path(__file__).resolve().parent.parent
    r = subprocess.run(["cargo", "build", "--release", "--features", "test-hooks", "--message-format=json"],
                       cwd=repo, capture_output=True, text=True)
    if r.returncode != 0:
        sys.stderr.write(r.stderr)
        raise SystemExit("soak: building mmrc failed")
    for line in r.stdout.splitlines():
        try:
            m = json.loads(line)
        except ValueError:
            continue
        if m.get("reason") == "compiler-artifact" and m.get("executable") and m["target"]["name"] == "mmrc":
            return m["executable"]
    raise SystemExit("soak: cargo built no mmrc executable")


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--self-test", action="store_true", help="check the invariant checkers on synthetic data")
    ap.add_argument("--analyze", metavar="RUN_DIR", help="check and report an earlier run again")
    ap.add_argument("--quick", action="store_true", help="N=8, 10 min, the synthetic graph, chaos x4")
    ap.add_argument("--work", help="scratch dir for the run (image, state, logs, results); required for a run")
    ap.add_argument("--mmrc", help="the mmrc binary (default: build this checkout, release, test-hooks)")
    ap.add_argument("-N", "--agents", type=int, default=150)
    ap.add_argument("--sweep", help="comma-separated agent counts, one soak each (e.g. 25,50,100,150,300)")
    ap.add_argument("--duration", type=float, default=60.0, help="minutes of agent activity (default 60)")
    ap.add_argument("--chaos-scale", type=float, default=1.0, help="multiply every chaos rate")
    ap.add_argument("--core", help="a real checkout to copy (read only) instead of the synthetic graph")
    ap.add_argument("--cargo-home-seed", help="with --core: a CARGO_HOME whose registry and git dirs are copied")
    ap.add_argument("--worktrees", type=int, help="worktrees (default 24 with --core, 8 synthetic, 4 quick)")
    ap.add_argument("--cores", type=int, help="the daemon's cores (default: the CPU count)")
    ap.add_argument("--image-size", default="120g", help="sparse image size (default 120g)")
    ap.add_argument("--toolchain-sysroot", help="the toolchain to use (default: `rustc --print sysroot`)")
    ap.add_argument("--memory-chaos", action="store_true", help="memory_pressure -l warn for 2 min every 20 min")
    ap.add_argument("--agent-timeout", type=float, default=600.0, help="seconds before an agent kills its cargo")
    ap.add_argument("--seed", type=int, default=15)
    ap.add_argument("--keep-image", action="store_true", help="leave the image attached afterwards")
    a = ap.parse_args()
    # A git command or hook that runs this script sets `GIT_DIR` and the like, which win over the
    # `-C` of every git run here.
    for k in [k for k in os.environ if k.startswith("GIT_")]:
        del os.environ[k]
    if a.self_test:
        return self_test()
    if a.analyze:
        return analyze(a.analyze)
    if not a.work:
        ap.error("--work DIR is required for a run (a scratch dir; nothing has a default path)")
    if a.quick:
        a.agents, a.duration, a.chaos_scale, a.core = 8, 10.0, 4.0, None
        a.sweep = None
    if a.core and not a.cargo_home_seed:
        ap.error("--core needs --cargo-home-seed (the registry to copy; nothing defaults to yours)")
    if not a.mmrc:
        a.mmrc = build_mmrc()
    Path(a.work).mkdir(parents=True, exist_ok=True)
    counts = [int(x) for x in a.sweep.split(",")] if a.sweep else [a.agents]
    stop_on_signals()
    worst = 0
    try:
        for n in counts:
            worst = max(worst, Soak(a, n).run())
    except KeyboardInterrupt as e:
        log(f"stopped ({e or 'interrupt'}); cleaned up")
        return 130
    return worst


def stop_on_signals():
    """SIGTERM and SIGHUP (a `kill`, a closed ssh session, a CI timeout) end a run as Ctrl-C does:
    the exception unwinds into `Soak.run`'s `finally`, whose teardown resumes stopped
    processes, kills the run's processes and detaches and deletes the image."""
    def stop(signum, _frame):
        raise KeyboardInterrupt(signal.Signals(signum).name)
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, stop)


if __name__ == "__main__":
    sys.exit(main())
