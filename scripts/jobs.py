#!/usr/bin/env python3
"""Registry of detached/background jobs: no stale jobs (decided 2026-10-30).

  jobs.py register --owner LANE --purpose TEXT --pid PID --deadline <iso|+3h|+90m|unix> [--cmd TEXT] [--pgid PGID]
                 [--kind hung-gpu]   hung-gpu: the wineserver of a GPU environment a timed-out test left
                                 (d3d-wine-tests.py); listed (HUNG-GPU, never OVERDUE or ORPHAN) and never
                                 signalled by reap: a TERM mid-GPU-work wedges the GPU. The owner
                                 ends it deliberately (env_destroy) once gpu_unit_free or block_verdict says
                                 the GPU is free
  jobs.py heartbeat OWNER        a lane is active (register does this too; call it now and then)
  jobs.py finish OWNER           the owner is finished: its live jobs show ORPHAN
                                 (`finish --owner OWNER` works too)
  jobs.py list [--all] [--prune] [--json] [--stale-h H] [--dead-h H]
                                 DEAD jobs of finished lanes are hidden (a count is shown) and DEAD
                                 records seen dead for more than --dead-h hours (default 6) are
                                 deleted; --all shows every record and deletes nothing (unless --prune)
  jobs.py prune [--dead-h H] [--keep N]   delete the records of jobs DEAD for more than H hours (default 24;
                                 a record never stamped dead_since counts from its registration), appending
                                 each to ~/.vmmate/jobs/archive.jsonl, which keeps the last N (default 50)
                                 records (list's own auto-prune archives the same way)
  jobs.py reap --owner LANE [--overdue-only]   SIGTERM that owner's live registered jobs (no SIGKILL: a
                                 GPU process must end by itself; with-lock.sh handles TERM). Used by the
                                 owning lane at hand-back, or with explicit operator approval.
  jobs.py --selftest

Files: ~/.vmmate/jobs/<owner>-<pid>.json, ~/.vmmate/jobs/lanes/<owner> (heartbeat),
lanes/<owner>.finished. HOME decides the directory. A job is the registered pid, matched by its start
time (a reused pid is not the job). `list` also shows which host-lock ticket (gpu-tests/heavy-build)
the job or one of its descendants waits on (with the slots it wants when more than 1), and the lock
slots it holds ("heavy-build slot 0+1": lock-lib.sh slots). Flags: OVERDUE (alive past its
deadline), ORPHAN (alive, owner lane finished or no heartbeat for --stale-h hours, default 6), DEAD.
"""
import argparse
import datetime
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import homeguard  # noqa: E402,F401  (never a second, empty ~/.vmmate)


def jobs_dir():
    return os.path.join(os.path.expanduser("~"), ".vmmate", "jobs")


def lanes_dir():
    return os.path.join(jobs_dir(), "lanes")


def locks_dir():
    return os.path.join(os.path.expanduser("~"), ".vmmate", "locks")


def safe(s):
    return re.sub(r"[^A-Za-z0-9._-]", "_", s) or "_"


def pid_start(pid):
    r = subprocess.run(["ps", "-o", "lstart=", "-p", str(pid)], capture_output=True, text=True,
                       env=dict(os.environ, LC_ALL="C", TZ="UTC0"))
    return " ".join(r.stdout.split())


def alive(pid, start):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    now = pid_start(pid)
    return not now or not start or now == start


def parse_deadline(s, now=None):
    now = time.time() if now is None else now
    s = s.strip()
    m = re.fullmatch(r"\+?(\d+)([smhd]?)", s)
    if m and (s.startswith("+") or m.group(2)):
        return now + int(m.group(1)) * {"": 1, "s": 1, "m": 60, "h": 3600, "d": 86400}[m.group(2)]
    if re.fullmatch(r"\d{9,}", s):
        return float(s)
    return datetime.datetime.fromisoformat(s).timestamp()  # naive = local time


def fmt_age(sec):
    sec = int(sec)
    sign = "-" if sec < 0 else ""
    sec = abs(sec)
    if sec >= 3600:
        return f"{sign}{sec // 3600}h{sec % 3600 // 60:02d}m"
    return f"{sign}{sec // 60}m{sec % 60:02d}s"


def heartbeat(owner):
    os.makedirs(lanes_dir(), exist_ok=True)
    fin = os.path.join(lanes_dir(), safe(owner) + ".finished")
    if os.path.exists(fin):  # a lane that registers again is active again
        os.unlink(fin)
    with open(os.path.join(lanes_dir(), safe(owner)), "w") as f:
        f.write(str(int(time.time())) + "\n")
    return 0


def cmd_register(a):
    pid = int(a.pid)
    start = pid_start(pid)
    if not start:  # gone, or ps failed: a record without a start time could match a reused pid later
        print(f"jobs: pid {pid} has no process start time (not running?): not registered", file=sys.stderr)
        return 1
    os.makedirs(jobs_dir(), exist_ok=True)
    rec = {"owner": a.owner, "purpose": a.purpose, "pid": pid, "start": start,
           "registered": time.time(), "deadline": parse_deadline(a.deadline), "cmd": a.cmd or ""}
    if a.pgid:  # the job's process group / session (queue-runner jobs): reap signals the whole group
        rec["pgid"] = a.pgid
    if a.kind != "job":
        rec["kind"] = a.kind
    path = os.path.join(jobs_dir(), f"{safe(a.owner)}-{pid}.json")
    fd, tmp = tempfile.mkstemp(dir=jobs_dir(), prefix=".tmp.")
    with os.fdopen(fd, "w") as f:
        json.dump(rec, f)
    os.replace(tmp, path)
    heartbeat(a.owner)
    print(path)
    return 0


def load_jobs():
    out = []
    try:
        names = sorted(os.listdir(jobs_dir()))
    except OSError:
        return out
    for n in names:
        if n.endswith(".json") and not n.startswith("."):
            try:
                with open(os.path.join(jobs_dir(), n)) as f:
                    j = json.load(f)
                j["_file"] = os.path.join(jobs_dir(), n)
                out.append(j)
            except (OSError, ValueError):
                pass
    return out


def process_table():
    r = subprocess.run(["ps", "-A", "-o", "pid=,ppid="], capture_output=True, text=True)
    kids = {}
    for line in r.stdout.splitlines():
        p = line.split()
        if len(p) == 2 and p[0].isdigit() and p[1].isdigit():
            kids.setdefault(int(p[1]), []).append(int(p[0]))
    return kids


def descendants(pid, kids):
    seen, todo = {pid}, [pid]
    while todo:
        for c in kids.get(todo.pop(), []):
            if c not in seen:
                seen.add(c)
                todo.append(c)
    return seen


def ticket_epoch(t):
    m = re.match(r"0?(\d{10})\.", t)
    return int(m.group(1)) if m else time.time()


def lock_state(pids):
    """(waits_on, holds): lock names where a ticket / the holder pid is one of `pids`."""
    waits, holds, held = [], [], {}
    try:
        entries = sorted(os.listdir(locks_dir()))
    except OSError:
        return waits, holds
    for n in entries:
        p = os.path.join(locks_dir(), n)
        if n.startswith(".") and n.endswith(".queue") and os.path.isdir(p):
            name = n[1:-len(".queue")]
            for t in sorted(os.listdir(p)):
                if t.startswith("."):
                    continue
                try:
                    with open(os.path.join(p, t)) as f:
                        lines = f.read(4096).split("\n")
                except OSError:
                    continue
                tp = lines[0].strip()
                need = lines[2].strip() if len(lines) > 2 else ""  # slots wanted (lock-lib.sh), none = 1
                if tp.isdigit() and int(tp) in pids:
                    want = f"{need} slots, " if need.isdigit() and int(need) > 1 else ""
                    waits.append(f"{name} ({want}queued {fmt_age(time.time() - ticket_epoch(t))})")
        elif os.path.isdir(p):
            # a lock is <name> (slot 0) or <name>.s<i> (slot i, lock-lib.sh "slots"); anything else
            # with a dot is a leftover (.new.<pid>, .takeover...)
            m = re.fullmatch(r"([^.]+)(?:\.s([1-9]))?", n)
            if not m:
                continue
            try:
                with open(os.path.join(p, "pid")) as f:
                    hp = f.read().strip()
            except OSError:
                continue
            if hp.isdigit() and int(hp) in pids:
                held.setdefault(m.group(1), []).append(m.group(2) or "0")
    for name, slots in held.items():
        holds.append(f"{name} slot {'+'.join(sorted(slots))}")
    return waits, holds


def lane_state(owner, stale_s):
    base = os.path.join(lanes_dir(), safe(owner))
    if os.path.exists(base + ".finished"):
        return "finished"
    try:
        age = time.time() - os.path.getmtime(base)
    except OSError:
        return "unknown"
    return "stale" if age > stale_s else "active"


def classify(j, kids, stale_s):
    al = alive(j["pid"], j.get("start", ""))
    now = time.time()
    pids = descendants(j["pid"], kids) if al else set()
    waits, holds = lock_state(pids) if al else ([], [])
    lane = lane_state(j["owner"], stale_s)
    flags = []
    if not al:
        flags.append("DEAD")
    elif j.get("kind") == "hung-gpu":
        flags.append("HUNG-GPU")  # reported only: no deadline or orphan handling may signal it
    else:
        if now > j["deadline"]:
            flags.append("OVERDUE")
        if lane in ("finished", "stale"):
            flags.append("ORPHAN")
    return {"alive": al, "waits": waits, "holds": holds, "lane": lane, "flags": flags,
            "age": now - j["registered"], "left": j["deadline"] - now}


ARCHIVE_KEEP = 50


def archive(recs, keep=ARCHIVE_KEEP):
    """Append pruned records to <jobs>/archive.jsonl and keep its last `keep` lines (a failure loses no
    record that is still in the registry: callers delete a record only after this returned)."""
    if not recs:
        return
    path = os.path.join(jobs_dir(), "archive.jsonl")
    try:
        with open(path) as f:
            lines = f.read().splitlines()
    except OSError:
        lines = []
    lines += [json.dumps({**{k: v for k, v in j.items() if k != "_file"}, "pruned": time.time()}) for j in recs]
    fd, tmp = tempfile.mkstemp(dir=jobs_dir(), prefix=".tmp.")
    with os.fdopen(fd, "w") as f:
        f.write("\n".join(lines[-keep:]) + "\n")
    os.replace(tmp, path)


def cmd_prune(a):
    now = time.time()
    gone = []
    for j in load_jobs():
        if alive(j["pid"], j.get("start", "")):
            continue
        since = j.get("dead_since") or j.get("registered") or now
        if now - since > a.dead_h * 3600:
            gone.append(j)
    try:
        archive(gone, a.keep)
    except OSError as e:
        print(f"jobs.py prune: could not write the archive ({e}); nothing deleted", file=sys.stderr)
        return 1
    n = 0
    for j in gone:
        try:
            os.unlink(j["_file"])
            n += 1
        except OSError:
            pass
    left = len(load_jobs())
    print(f"pruned {n} DEAD record(s) older than {a.dead_h:g} h (archived to {os.path.join(jobs_dir(), 'archive.jsonl')}); "
          f"{left} record(s) left")
    return 0


def cmd_list(a):
    kids = process_table()
    stale_s = a.stale_h * 3600
    rows = []
    hidden = pruned = 0
    now = time.time()
    def same_record(j):
        # the file may have been rewritten since we classified it (a reused pid registered again
        # under the same owner-pid.json): touch it only while it is still the record we judged dead
        try:
            with open(j["_file"]) as f:
                cur = json.load(f)
        except (OSError, ValueError):
            return False
        return cur.get("start") == j.get("start") and cur.get("registered") == j.get("registered")

    for j in load_jobs():
        c = classify(j, kids, stale_s)
        if not c["alive"] and not a.prune:
            if not same_record(j):
                continue  # changed under us: the next list judges the new record
            # first time seen dead: stamp it (the record keeps it), so the auto-prune below can age it
            if "dead_since" not in j:
                j["dead_since"] = now
                rec = {k: v for k, v in j.items() if k != "_file"}
                try:
                    fd, tmp = tempfile.mkstemp(dir=jobs_dir(), prefix=".tmp.")
                    with os.fdopen(fd, "w") as f:
                        json.dump(rec, f)
                    os.replace(tmp, j["_file"])
                except OSError:
                    pass
            c["dead_for"] = now - j["dead_since"]
            if not a.all and c["dead_for"] > a.dead_h * 3600 and same_record(j):
                try:
                    archive([j])
                    os.unlink(j["_file"])
                    pruned += 1
                except OSError:
                    pass
                continue
            if not a.all and c["lane"] == "finished":
                hidden += 1
                continue
        if a.prune and not c["alive"]:
            try:
                os.unlink(j["_file"])
            except OSError:
                pass
            continue
        rows.append((j, c))
    if (hidden or pruned) and not a.json:
        print(f"({hidden} DEAD job(s) of finished lanes hidden, {pruned} DEAD record(s) older than {a.dead_h:g} h pruned; --all shows all)")
    if a.json:
        print(json.dumps([{**{k: v for k, v in j.items() if k != "_file"}, **c} for j, c in rows], indent=1))
        return 0
    if not rows:
        print("no registered jobs")
        return 0
    for j, c in rows:
        extra = []
        if c["waits"]:
            extra.append("waits on " + ", ".join(c["waits"]))
        if c["holds"]:
            extra.append("holds " + ",".join(c["holds"]))
        dl = "deadline in " + fmt_age(c["left"]) if c["left"] >= 0 else "deadline passed " + fmt_age(-c["left"]) + " ago"
        print(f"{j['owner']:<22} pid {j['pid']:<7} {'alive' if c['alive'] else 'dead':<5} age {fmt_age(c['age']):<8} {dl:<30} "
              f"lane {c['lane']:<8} {' '.join(c['flags']):<16} {j['purpose']}" + ("  | " + "; ".join(extra) if extra else ""))
    bad = sum(1 for _, c in rows if {"OVERDUE", "ORPHAN"} & set(c["flags"]))
    if bad:
        print(f"{bad} job(s) OVERDUE or ORPHAN: the owner stops them (jobs.py reap --owner X), or the operator does")
    hung = sum(1 for _, c in rows if "HUNG-GPU" in c["flags"])
    if hung:
        print(f"{hung} hung GPU env(s) (HUNG-GPU): never signalled by reap; the owner destroys each (env_destroy) "
              f"once gpu_unit_free or block_verdict says the GPU is free")
    return 0


def cmd_reap(a):
    kids = process_table()
    n = 0
    for j in load_jobs():
        if j["owner"] != a.owner:
            continue
        c = classify(j, kids, a.stale_h * 3600)
        if not c["alive"]:
            os.unlink(j["_file"])
            continue
        if j.get("kind") == "hung-gpu":
            print(f"pid {j['pid']} ({j['purpose']}): a hung GPU env's wineserver, not signalled: destroy the env "
                  f"once gpu_unit_free or block_verdict says the GPU is free")
            continue
        if a.overdue_only and "OVERDUE" not in c["flags"]:
            continue
        if not j.get("start") or pid_start(j["pid"]) != j["start"]:  # never signal a pid we cannot prove is the job
            print(f"pid {j['pid']}: start time missing or changed, not signalled", file=sys.stderr)
            continue
        try:
            os.kill(j["pid"], signal.SIGTERM)  # the job's own pid only; no SIGKILL (GPU work must end by itself)
            if j.get("pgid") == j["pid"]:  # a session/group leader we verified above: its group gets TERM too
                try:
                    os.killpg(j["pgid"], signal.SIGTERM)
                except OSError:
                    pass
            print(f"SIGTERM pid {j['pid']} ({j['purpose']})")
            n += 1
        except OSError as e:
            print(f"pid {j['pid']}: {e}", file=sys.stderr)
    end = time.time() + a.wait
    while time.time() < end:
        if not any(alive(j["pid"], j.get("start", "")) for j in load_jobs() if j["owner"] == a.owner):
            break
        time.sleep(0.5)
    for j in load_jobs():  # forget the ones that ended
        if j["owner"] == a.owner and not alive(j["pid"], j.get("start", "")):
            try:
                os.unlink(j["_file"])
            except OSError:
                pass
    mine = [j for j in load_jobs() if j["owner"] == a.owner]
    still = [j["pid"] for j in mine if j.get("kind") != "hung-gpu"]
    hung = [j["pid"] for j in mine if j.get("kind") == "hung-gpu"]
    print(f"reaped {n} job(s) of {a.owner}" + (f"; still registered: {still}" if still else "")
          + (f"; hung GPU envs left (never reaped): {hung}" if hung else ""))
    return 0 if not any(alive(p, "") for p in still) else 1


def cmd_finish(a):
    os.makedirs(lanes_dir(), exist_ok=True)
    with open(os.path.join(lanes_dir(), safe(a.owner) + ".finished"), "w") as f:
        f.write(str(int(time.time())) + "\n")
    print(f"lane {a.owner} marked finished")
    return 0


def selftest():
    home = tempfile.mkdtemp()
    os.environ["HOME"] = home
    fails = []

    def check(name, cond):
        print(("ok    " if cond else "FAIL  ") + "jobs.py " + name)
        if not cond:
            fails.append(name)
    now = time.time()
    check("deadline +3h", abs(parse_deadline("+3h", now) - now - 10800) < 1)
    check("deadline +90m", abs(parse_deadline("+90m", now) - now - 5400) < 1)
    check("deadline unix", parse_deadline("1900000000") == 1900000000.0)
    check("deadline iso", abs(parse_deadline("2030-01-01T00:00:00") - datetime.datetime(2030, 1, 1).timestamp()) < 1)
    sl = subprocess.Popen(["sleep", "300"])
    # laneB's job is orphaned to init (nobody here waits on it, so its exit leaves no zombie)
    sl2_pid = int(subprocess.run(["sh", "-c", "sleep 300 </dev/null >/dev/null 2>&1 & echo $!"],
                                 capture_output=True, text=True).stdout)
    try:
        me = [sys.executable, "-I", os.path.abspath(__file__)]
        env = dict(os.environ, HOME=home)

        def run(*args):
            return subprocess.run(me + list(args), capture_output=True, text=True, env=env)
        r = run("register", "--owner", "laneA", "--purpose", "p1", "--pid", str(sl.pid), "--deadline", "+1h")
        r2 = run("register", "--owner", "laneB", "--purpose", "p2", "--pid", str(sl2_pid), "--deadline", "+1s")
        check("register writes the file", r.returncode == 0 and r2.returncode == 0
              and os.path.exists(f"{home}/.vmmate/jobs/laneA-{sl.pid}.json"))
        q = f"{home}/.vmmate/locks/.gpu-tests.queue"  # a ticket of laneA's job in a fake queue
        os.makedirs(q)
        with open(f"{q}/{int(now):010d}.000000000.{sl.pid}", "w") as f:
            f.write(f"{sl.pid}\n{pid_start(sl.pid)}\n")
        time.sleep(1.5)
        out = run("list").stdout
        check("list shows the alive job and its lock ticket", "laneA" in out and "alive" in out and "waits on gpu-tests" in out)
        hb = f"{home}/.vmmate/locks/heavy-build.s1"  # laneA's job holds heavy-build's slot 1, wants 2 slots elsewhere
        os.makedirs(hb)
        with open(f"{hb}/pid", "w") as f:
            f.write(f"{sl.pid}\n")
        q2 = f"{home}/.vmmate/locks/.heavy-build.queue"
        os.makedirs(q2)
        with open(f"{q2}/{int(now):010d}.000000001.{sl.pid}", "w") as f:
            f.write(f"{sl.pid}\n{pid_start(sl.pid)}\n2\n")
        out2 = run("list").stdout
        check("list shows a held slot and a ticket's slot count",
              "holds heavy-build slot 1" in out2 and "heavy-build (2 slots, queued" in out2)
        shutil.rmtree(hb)
        shutil.rmtree(q2)
        check("list flags OVERDUE", re.search(r"laneB.*OVERDUE", out) is not None and re.search(r"laneA.*OVERDUE", out) is None)
        run("finish", "laneA")
        out = run("list").stdout
        check("a finished lane's job is ORPHAN", re.search(r"laneA.*ORPHAN", out) is not None)
        r = run("reap", "--owner", "laneB", "--wait", "5")
        check("reap stops the owner's job only", not alive(sl2_pid, "") and sl.poll() is None and r.returncode == 0)
        p = f"{home}/.vmmate/jobs/laneA-{sl.pid}.json"  # a reused pid (changed start time) is not the job
        j = json.load(open(p))
        j["start"] = "Mon Jan  1 00:00:00 2001"
        json.dump(j, open(p, "w"))
        run("list", "--prune")
        check("a pid with another start time is dead and pruned", not os.path.exists(p) and sl.poll() is None)
        # a hung GPU env (kind hung-gpu, past its deadline) is listed, never OVERDUE, and reap leaves it
        hg = subprocess.Popen(["sleep", "300"])
        try:
            run("register", "--owner", "laneH", "--purpose", "hung GPU env x", "--pid", str(hg.pid),
                "--deadline", "+1s", "--kind", "hung-gpu")
            time.sleep(1.5)
            out = run("list").stdout
            r = run("reap", "--owner", "laneH", "--wait", "1")
            r2 = run("reap", "--owner", "laneH", "--overdue-only", "--wait", "1")
            check("reap skips a hung-gpu job (listed HUNG-GPU, never OVERDUE)",
                  re.search(r"laneH.*HUNG-GPU", out) is not None and re.search(r"laneH.*OVERDUE", out) is None
                  and hg.poll() is None and r.returncode == 0 and r2.returncode == 0 and "not signalled" in r.stdout
                  and os.path.exists(f"{home}/.vmmate/jobs/laneH-{hg.pid}.json"))
        finally:
            hg.kill()
            hg.wait()
        r = run("register", "--owner", "laneC", "--purpose", "p3", "--pid", "999999", "--deadline", "+1h")
        check("register refuses a pid without a start time", r.returncode != 0
              and not [n for n in os.listdir(f"{home}/.vmmate/jobs") if n.startswith("laneC")])
        run("register", "--owner", "we ird/x", "--purpose", "p4", "--pid", str(sl.pid), "--deadline", "+1h")
        check("owner is sanitised", os.path.exists(f"{home}/.vmmate/jobs/we_ird_x-{sl.pid}.json"))
        p4 = f"{home}/.vmmate/jobs/we_ird_x-{sl.pid}.json"
        j = json.load(open(p4))
        j["start"] = ""
        json.dump(j, open(p4, "w"))
        run("reap", "--owner", "we_ird_x", "--wait", "1")
        check("reap needs a matching start time (no signal without one)", sl.poll() is None)
        os.unlink(p4)
        # DEAD records: hidden for finished lanes (shown with --all), auto-pruned after --dead-h hours
        for lane in ("laneD", "laneE"):
            d = subprocess.Popen(["sleep", "300"])
            run("register", "--owner", lane, "--purpose", "pd", "--pid", str(d.pid), "--deadline", "+1h")
            d.kill()
            d.wait()
        r = run("finish", "--owner", "laneD")
        check("finish --owner LANE marks the lane finished", r.returncode == 0
              and os.path.exists(f"{home}/.vmmate/jobs/lanes/laneD.finished"))
        check("finish without a lane is an error", run("finish").returncode != 0)
        out = run("list").stdout
        out_all = run("list", "--all").stdout
        check("list hides a finished lane's DEAD job, --all shows it",
              "laneD" not in out and "1 DEAD job(s) of finished lanes hidden" in out
              and re.search(r"laneD .*dead", out_all) is not None and re.search(r"laneE .*DEAD", out) is not None)
        pe = [n for n in os.listdir(f"{home}/.vmmate/jobs") if n.startswith("laneE-")]
        pe = f"{home}/.vmmate/jobs/{pe[0]}" if pe else ""
        j = json.load(open(pe)) if pe else {}
        stamped = "dead_since" in j
        j["dead_since"] = time.time() - 7 * 3600
        if pe:
            json.dump(j, open(pe, "w"))
        run("list", "--all")
        kept_all = bool(pe) and os.path.exists(pe)
        out = run("list").stdout
        check("list stamps dead_since and prunes DEAD records older than 6 h (--all keeps them)",
              stamped and kept_all and not os.path.exists(pe) and "1 DEAD record(s) older than 6 h pruned" in out)
        arc = f"{home}/.vmmate/jobs/archive.jsonl"
        check("list's prune archives the record", os.path.exists(arc) and "laneE" in open(arc).read())
        # prune: a dead record registered 30 h ago goes (archived), recently dead ones (laneG, laneD) stay;
        # the archive keeps the last --keep records
        old = {"owner": "laneF", "purpose": "old", "pid": sl2_pid + 100000, "start": "x", "registered": time.time() - 30 * 3600,
               "deadline": time.time() - 29 * 3600}
        json.dump(old, open(f"{home}/.vmmate/jobs/laneF-1.json", "w"))
        json.dump(dict(old, owner="laneG", registered=time.time() - 3600), open(f"{home}/.vmmate/jobs/laneG-1.json", "w"))
        r = run("prune", "--keep", "1")
        al = open(arc).read().splitlines()
        check("prune removes DEAD > 24 h only, archives it, keeps --keep lines",
              r.returncode == 0 and not os.path.exists(f"{home}/.vmmate/jobs/laneF-1.json")
              and os.path.exists(f"{home}/.vmmate/jobs/laneG-1.json")
              and any(n.startswith("laneD-") for n in os.listdir(f"{home}/.vmmate/jobs")) and len(al) == 1 and "laneF" in al[0])
    finally:
        if alive(sl2_pid, ""):
            os.kill(sl2_pid, signal.SIGKILL)
        sl.kill()
        sl.wait()
        shutil.rmtree(home, ignore_errors=True)
    print("jobs selftest: ok" if not fails else f"jobs selftest: {len(fails)} failed")
    return 1 if fails else 0


def main():
    if "--selftest" in sys.argv:
        return selftest()
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sp = ap.add_subparsers(dest="cmd", required=True)
    r = sp.add_parser("register")
    r.add_argument("--owner", required=True)
    r.add_argument("--purpose", required=True)
    r.add_argument("--pid", required=True, type=int)
    r.add_argument("--deadline", required=True)
    r.add_argument("--cmd")
    r.add_argument("--pgid", type=int, help="the job's process group (= its session leader pid); reap TERMs it")
    r.add_argument("--kind", choices=["job", "hung-gpu"], default="job",
                   help="hung-gpu: a hung GPU env's wineserver, listed only, never signalled by reap")
    r.set_defaults(f=cmd_register)
    h = sp.add_parser("heartbeat")
    h.add_argument("owner")
    h.set_defaults(f=lambda a: heartbeat(a.owner))
    f = sp.add_parser("finish")
    f.add_argument("owner", nargs="?")
    f.add_argument("--owner", dest="owner_opt", metavar="OWNER")
    f.set_defaults(f=cmd_finish)
    ls = sp.add_parser("list")
    ls.add_argument("--all", action="store_true", help="show every record (no hiding, no auto-prune)")
    ls.add_argument("--dead-h", type=float, default=6, help="delete DEAD records seen dead longer (default 6)")
    ls.add_argument("--prune", action="store_true", help="delete the records of dead jobs")
    ls.add_argument("--json", action="store_true")
    ls.add_argument("--stale-h", type=float, default=6)
    ls.set_defaults(f=cmd_list)
    pr = sp.add_parser("prune")
    pr.add_argument("--dead-h", type=float, default=24, help="delete records DEAD longer than this (default 24)")
    pr.add_argument("--keep", type=int, default=ARCHIVE_KEEP, help="archive.jsonl keeps this many records (default 50)")
    pr.set_defaults(f=cmd_prune)
    rp = sp.add_parser("reap")
    rp.add_argument("--owner", required=True)
    rp.add_argument("--overdue-only", action="store_true")
    rp.add_argument("--wait", type=float, default=30)
    rp.add_argument("--stale-h", type=float, default=6)
    rp.set_defaults(f=cmd_reap)
    a = ap.parse_args()
    if a.cmd == "finish":
        if a.owner and a.owner_opt and a.owner != a.owner_opt:
            ap.error("finish: two different owners given")
        a.owner = a.owner or a.owner_opt
        if not a.owner:
            ap.error("finish: give the lane (finish LANE or finish --owner LANE)")
    if getattr(a, "owner", None) is not None:
        a.owner = safe(a.owner)  # [A-Za-z0-9._-] only: it names files and is matched against records
    return a.f(a)


if __name__ == "__main__":
    sys.exit(main())
