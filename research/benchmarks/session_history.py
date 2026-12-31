"""Exercise the Research HTTP service over temporary SQLite histories.

Run with the research Python environment from a source checkout:
    python research/benchmarks/session_history.py --sessions 6 --steps 750 --clients 12 --rounds 8
Add --writers 2 for concurrent commits or --legacy-every 0 for fully projected records.
No provider, running installation, or saved workspace is used.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import datetime, timedelta, timezone
from http.client import HTTPConnection
import json
from math import ceil
from statistics import median
from tempfile import TemporaryDirectory
from threading import Barrier, Thread
from time import perf_counter, sleep

from aros_research.api import ResearchApplication, ResearchHTTPServer
from aros_research.core.dispatch import admit_step
from aros_research.core.store import encode
from aros_research.database import StorageConfig


ROLES = (("core", "Agent1"), ("auxiliary", "Knowledge"), ("auxiliary", "TTCS/Reader"), ("spirit", "SessionSpirit"))


def seed(service, root, steps, legacy_every):
    sid = service.create_session("Compare spectral measurements", scope={"user_id": "reader", "workspace_id": "lab"},
        workspace_root=root, model={"model": "fixture"}, tools=[], sync_instruction_files=False)["id"]
    service.start_loop(sid, include_snapshot=False)
    first = admit_step(service, sid, execution_allowed=True)
    loop = service.store.require("research_sessions", sid)["current_loop"]
    db = service.db
    with service.store.transaction(sid):
        db.execute("UPDATE research_steps SET status='committed' WHERE session_id=:id", {"id": sid})
        db.execute("UPDATE research_runs SET status='completed',consumed=1 WHERE id=:id", {"id": first})
        # Each additional Step has two delegated tasks and a Spirit review.
        start = datetime(2025, 1, 1, tzinfo=timezone.utc)
        for index in range(1, steps + 1):
            step = f"{sid}-step-{index}"
            prefix = f"{sid}-{index}-"
            stamp = (start + timedelta(seconds=index)).isoformat()
            db.execute("""INSERT INTO research_steps
                (id,session_id,loop_id,ordinal,role,phase,status,run_id,checkpoint,created_at,committed_at)
                VALUES(:id,:sid,:loop,:ordinal,'Agent1','Explore','committed',:run,'{}',:stamp,:stamp)""",
                dict(id=step, sid=sid, loop=loop, ordinal=index + 1, run=prefix + "0", stamp=stamp))
            for pos, (kind, actor) in enumerate(ROLES):
                run = prefix + str(pos)
                domain = {"id": run, "session_id": sid, "kind": "research_task"}
                title = f"Scan {index}"
                spec = {"domain": domain, "messages": [{"content": [{"text": "measure " * 2048}]},
                    {"content": [{"text": encode({"question": title})}]}]}
                compact = None if legacy_every and index % legacy_every == 0 else encode({"domain": domain, "title": title})
                snapshot = {"turn_count": 3, "stream_after_seq": 20, "created_at": stamp, "updated_at": stamp}
                db.execute("""INSERT INTO research_runs
                    (id,session_id,step_id,actor,kind,parent_run_id,spec,trace_spec,trace_snapshot,control_data,
                     usage,status,consumed,created_at)
                    VALUES(:id,:sid,:step,:actor,:kind,:parent,:spec,:compact,:snapshot,:control,
                           :usage,'completed',1,:stamp)""",
                    dict(id=run, sid=sid, step=None if pos else step, actor=actor, kind=kind, stamp=stamp,
                         parent=prefix + ("1" if pos == 2 else "0") if pos else None,
                         spec=encode(spec), compact=compact, snapshot=encode(snapshot),
                         control=encode({"spec": {"domain": domain}, "snapshot": snapshot}),
                         usage=encode({"input_tokens": 4021, "output_tokens": 533, "total_tokens": 4554})))
            service.store.save_run_context(prefix + "3", {"after_step_id": step, "purpose": "review"})
    return sid


def run(app, args):
    with app.service() as service:
        sessions = [seed(service, str(app.data_dir), args.steps, args.legacy_every) for _ in range(args.sessions)]
    barrier = Barrier(args.clients + args.writers, timeout=60)

    def read(i):
        sid = sessions[i % len(sessions)]
        times = []
        with closing(HTTPConnection(*server.server_address, timeout=120)) as client:
            barrier.wait()
            for j in range(args.rounds):
                anchor = f"{sid}-{10 + (i * 31 + j * 137) % (args.steps - 9)}"
                route = ("/runs?limit=10", f"/runs?section=knowledge&around={anchor}-1",
                         f"/runs?before={anchor}-2", "?view=workspace")[(i + j) % 4]
                start = perf_counter()
                client.request("GET", f"/v1/research/sessions/{sid}{route}")
                response = client.getresponse()
                value = json.loads(response.read())
                times.append(((i + j) % 4, perf_counter() - start))
                if response.status != 200:
                    raise RuntimeError(response.status, value)
                if route.startswith("/runs"):
                    assert len(value["items"]) == 10
                    assert all(r["session_id"] == sid for r in value["items"] + value["ancestors"])
                    if "around=" in route:
                        assert value["last_id"] == anchor + "-1"
                else:
                    assert value["id"] == sid and len(value["steps"]) == args.steps + 1
                    assert value["usage"]["known_total_tokens"] == args.steps * len(ROLES) * 4554
        return times

    def write(i):
        times = []
        with app.service() as service:
            barrier.wait()
            for j in range(args.rounds * 4):
                sid = sessions[(i + j) % len(sessions)]
                start = perf_counter()
                with service.store.transaction(sid):
                    service.store.event(sid, "history_benchmark", {"writer": i, "index": j})
                times.append(perf_counter() - start)
                sleep(0.05)
        return times

    with ResearchHTTPServer(("127.0.0.1", 0), app) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            start = perf_counter()
            with ThreadPoolExecutor(args.clients + args.writers) as pool:
                writers = [pool.submit(write, i) for i in range(args.writers)]
                reads = [t for group in pool.map(read, range(args.clients)) for t in group]
                writes = [t for job in writers for t in job.result()]
            elapsed = perf_counter() - start
        finally:
            server.shutdown()
    with app.service() as service:
        assert service.store.one("SELECT COUNT(*) AS n FROM research_events WHERE kind='history_benchmark'")["n"] == len(writes)
    print(f"{len(reads)} requests, {len(writes)} commits in {elapsed:.2f}s")
    by_route = [[] for _ in range(4)]
    for route, duration in reads:
        by_route[route].append(duration)
    groups = zip(("latest", "around", "before", "workspace"), by_route)
    for label, times in [("read", [t for _, t in reads]), *groups, ("write", writes)]:
        if times:
            p95 = sorted(times)[ceil(len(times) * 0.95) - 1]
            print(f"{label} median {median(times) * 1000:.2f} ms, p95 {p95 * 1000:.2f} ms")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for option, default in [("sessions", 6), ("steps", 750), ("clients", 12), ("rounds", 8),
                            ("writers", 0), ("legacy-every", 5)]:
        parser.add_argument("--" + option, type=int, default=default)
    args = parser.parse_args()
    if min(args.clients, args.sessions, args.rounds) < 1 or args.steps < 10 or min(args.legacy_every, args.writers) < 0:
        parser.error("Use at least 10 steps and positive session, client and round counts")
    with TemporaryDirectory() as root:
        run(ResearchApplication(root, None, storage=StorageConfig(), user_id="reader"), args)
