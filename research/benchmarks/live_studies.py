"""Run concurrent science studies through the configured Qiushi CLI.

    python3 research/benchmarks/live_studies.py --sessions 1
    python3 research/benchmarks/live_studies.py --sessions 12 --clients 4 --max-steps 16 > studies.jsonl
    python3 research/benchmarks/live_studies.py --sessions 8 --require-files

Each invocation starts new research loops, using the saved model and real quota.
No step or token limits are added unless requested. Provider charges may vary.
For an isolated run without quota, use scripted_studies.py instead.
Ctrl+C detaches readers and skips queued cases. Save stdout as JSONL. Each
launch record gives the command ID before invoking the CLI. For an interrupted
reader, follow its result record with qiushi session wait ID --jsonl --after N,
using the Session ID and after cursor. If creation was never confirmed, check
that command before retrying. Starting a new batch makes new identities.
Per-study times start at launch. Batch time includes all waves of clients.
Times measure when CLI events arrive. A gap between messages or committed steps
can include useful work. Only last_step_queue_ms measures reported model queuing.
An output is closing text or a file binding. Missing files and unresolved
publications fail the batch even if some other output arrives. Earlier
publications are reported separately.
With --require-files, every completed study must have a file on its closing
publication. The same CLI streams each bound file in full to the null device.
Batch time includes transfers. Study times stop at the end of the event stream.
A current link is checked at read time. Only a snapshot identifies a saved
version. Successful transfer says nothing about the scientific content.
"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
from math import ceil
import signal
from statistics import median
from subprocess import DEVNULL, PIPE, Popen
from threading import Lock
from time import monotonic
from uuid import uuid4


def objective(index):
    sweep, case = divmod(index, 3)
    topic, question = [
        ("superconductivity",
         "For an unscreened thin superconducting ring, derive the Little–Parks transition "
         f"line from linearized Ginzburg–Landau theory at R/ξ₀ = {4 + sweep}. Compare a "
         "1D winding model with a finite-width annulus having insulating boundaries. "
         "When does finite width change the oscillation amplitude by 5%?"),
        ("optics",
         f"A symmetric air–slab–air Fabry–Pérot cavity has real index {1.7 + sweep * .05:.3f}. "
         "Near the tenth resonance, determine when finite illumination angle biases the "
         "linewidth inferred at normal incidence. Compare TE and TM angular averages "
         "for a uniformly filled circular pupil and quantify the small-aperture limit."),
        ("topology",
         "For the two-band Hamiltonian d·σ with d=(sin kx, sin ky, m+cos kx+cos ky), "
         f"set m = -2 ± {0.1 / (sweep + 1):.6g}. Determine the occupied-band Chern number "
         "on each side. Compare shifted meshes near the closing gap and explain how a "
         "discretized invariant can converge to an incorrect integer."),
    ][case]
    return topic, question + (
        " Derive a prediction, test it numerically and quantify convergence. "
        "Publish a concise conclusion with the computed data and reproducible code."
    )


output = Lock()


def emit(kind, **fields):
    with output:
        print(json.dumps({"type": kind, **fields}), flush=True)


def publication(row):
    if not isinstance(row["outcome"], str):
        raise ValueError("missing study outcome")
    outputs = row.get("outputs") or {}
    return dict(
        outcome=row["outcome"], last_step_queue_ms=row.get("step_model_queue_ms"),
        waiting_reason=row.get("waiting_reason"), error_code=(row.get("error") or {}).get("code"),
        known_tokens=(row.get("budget") or {}).get("known_tokens_used"),
        answer=bool((row.get("answer") or "").strip()), files=len(outputs.get("files") or []),
        artifacts=len(outputs.get("artifacts") or []), file_errors=len(outputs.get("file_errors") or []),
        unresolved_publication=row.get("unresolved_publication"),
        publication_message_id=row.get("publication_message_id"),
        previous_files_step=row.get("previous_files_step"), results_directory=row.get("results_directory"),
    )


def read_files(cli, files, download):
    """Use the exact bindings on the selected reply. Never substitute a working copy."""
    read = errors = 0
    for file in files:
        if download is None:
            break
        if not isinstance(file, dict):
            continue
        command = [cli, "files", "download"]
        if file.get("mode") == "snapshot":
            snapshot = file.get("snapshot_id")
            if not isinstance(snapshot, str) or not snapshot:
                continue
            command.append(f"--snapshot-id={snapshot}")
            path = file.get("snapshot_path")
        elif file.get("mode") == "current":
            path = file.get("path")
        else:
            continue
        if not isinstance(path, str) or not path:
            continue
        try:
            code = download([*command, "--", path, "-"])
        except (OSError, ValueError):
            continue
        if code == 0:
            read += 1
        elif code is not None:
            errors += 1
    return dict(files_read=read, file_read_errors=errors, files_unverified=len(files) - read - errors)


def study(index, args, stream, scripts, download=None):
    if scripts:
        topic, goal, replies = scripts[index % len(scripts)]
        connection = topic
    else:
        topic, goal = objective(index)
        if args.require_files:
            goal += " Attach the data and code as files to the final reply."
        connection = args.connection
    command_id = str(uuid4())
    command = [args.cli, "run", goal, "--command-id", command_id, "--jsonl"]
    if args.max_steps is not None:
        command.extend(["--max-steps", str(args.max_steps)])
    if connection:
        command.extend(["--connection", connection])
    if args.max_total_tokens:
        command.extend(["--max-total-tokens", str(args.max_total_tokens)])

    start = last = monotonic()
    gap = 0
    first = None
    steps = 0
    session = {"case": index + 1, "topic": topic}
    reader = {"exit_code": None, "command_id": command_id, "after": 0}
    emit("launch", **session, command_id=command_id)
    result = None
    files = []
    for line in stream(command, reader):
        try:
            row = json.loads(line)
            now = monotonic()
            if row["type"] in ("session", "result") and row.get("id"):
                if session.setdefault("id", row["id"]) != row["id"]:
                    raise ValueError("CLI switched study ID")
            if row["type"] == "session":
                emit("session", **session, created_s=round(now - start, 3))
            elif row["type"] == "event":
                event = row["event"]
                seq = event["seq"]
                if type(seq) is not int or seq <= reader["after"]:
                    raise ValueError("Event sequence did not advance")
                data = event["data"]
                kind = event["kind"]
                visible = (kind == "message" and data["actor"] != "human"
                           and data["kind"] in ("response", "communication"))
                if "reader_error" not in reader:
                    reader["after"] = seq
                if visible:
                    if first is None:
                        first = round(now - start, 3)
                        emit("first_message", **session, actor=data["actor"], elapsed_s=first)
                elif kind == "step_committed":
                    steps += 1
                    emit("step", **session, committed=steps, elapsed_s=round(now - start, 3))
                else:
                    continue
                gap = max(gap, now - last)
                last = now
            elif row["type"] == "result":
                if result is not None:
                    raise ValueError("duplicate closing result")
                if not session.get("id"):
                    raise ValueError("missing study ID")
                result = publication(row)
                if args.require_files:
                    files = (row.get("outputs") or {}).get("files") or []
                if scripts:
                    result["answer_matches"] = row.get("answer") == replies[-1]
        except (ValueError, KeyError, TypeError, AttributeError) as error:
            # Keep the session ID and progress, and still read a later closing result.
            reader["reader_error"] = f"Invalid CLI record: {error}"

    end = monotonic()
    fallback = reader.pop("fallback", "stream_lost" if "id" in session else "start_failed")
    if result is None:
        result = publication({"outcome": fallback})
    report = dict(
        **session, **reader, **result, first_message_s=first, committed=steps,
        elapsed_s=round(end - start, 3), max_gap_s=round(max(gap, end - last), 3),
    )
    if args.require_files:
        if (report["outcome"] != "completed" or report["exit_code"] != 0
                or "reader_error" in reader or report["unresolved_publication"] is not None):
            download = None
        report.update(read_files(args.cli, files, download))
    emit("result", **report)
    return report


def arguments(description, scripted=False):
    parser = argparse.ArgumentParser(description=description, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--cli", default="qiushi")
    parser.add_argument("--sessions", type=int, default=1)
    parser.add_argument("--clients", type=int, help="Maximum concurrent CLI readers (default: one per session)")
    if scripted:
        parser.set_defaults(max_steps=4, max_total_tokens=None, require_files=False)
    else:
        parser.add_argument("--connection", help="Saved model connection")
        parser.add_argument("--require-files", action="store_true",
                            help="Request attachments and stream every final file to verify it can be read")
        parser.add_argument("--max-steps", type=int, help="Optional step budget per study")
        parser.add_argument("--max-total-tokens", type=int, help="Per-study token budget")
    args = parser.parse_args()
    args.clients = args.sessions if args.clients is None else min(args.sessions, args.clients)
    if any(n is not None and n < 1 for n in (args.clients, args.max_steps, args.max_total_tokens)):
        parser.error("Sessions, clients, steps and token budgets must be positive")
    return args


def run(args, *, env=None, scripts=()):
    active = set()
    interrupted = False

    def detach(*_):
        nonlocal interrupted
        interrupted = True
        for cli in active.copy():
            cli.terminate()

    @contextmanager
    def launch(command, stdout):
        cli = Popen(command, stdout=stdout, env=env)
        active.add(cli)
        try:
            with cli:
                if interrupted:  # SIGINT during process creation
                    cli.terminate()
                yield cli
        finally:
            active.discard(cli)

    def download(command):
        if not interrupted:
            with launch(command, DEVNULL) as cli:
                return cli.wait()

    def stream(command, reader):
        if interrupted:
            reader["fallback"] = "not_started"
            return
        try:
            with launch(command, PIPE) as cli:
                yield from cli.stdout
            reader["exit_code"] = cli.returncode
            if interrupted or cli.returncode == -signal.SIGINT:
                reader["fallback"] = "detached"
        except OSError as error:
            reader["reader_error"] = str(error)

    start = monotonic()
    previous = signal.signal(signal.SIGINT, detach)
    try:
        with ThreadPoolExecutor(max_workers=args.clients) as pool:
            rows = list(pool.map(lambda i: study(i, args, stream, scripts, download), range(args.sessions)))
    finally:
        signal.signal(signal.SIGINT, previous)
    elapsed = monotonic() - start
    return summarize(rows, args, elapsed, interrupted, scripts)


def summarize(rows, args, elapsed, interrupted, scripts):
    messages = sorted(r["first_message_s"] for r in rows if r["first_message_s"] is not None)
    ids = Counter(r["id"] for r in rows if r.get("id"))
    duplicates = sum(n - 1 for n in ids.values())
    completed = [r for r in rows if r["outcome"] == "completed" and r["exit_code"] == 0
                 and "reader_error" not in r and ids[r.get("id")] == 1]
    with_files = sum(bool(r["files"]) for r in completed)
    text_only = sum(r["answer"] and not r["files"] for r in completed)
    delivered = with_files + text_only
    missing = sum(r["file_errors"] for r in rows)
    unresolved = sum(r["unresolved_publication"] is not None for r in rows)
    transfers = {}
    if args.require_files:
        transfers = {key: sum(r[key] for r in rows)
                     for key in ("files_read", "file_read_errors", "files_unverified")}
    durations = sorted(r["elapsed_s"] for r in completed)
    errors = sum("reader_error" in r for r in rows)
    mismatches = sum(not r["answer_matches"] or r["committed"] != args.max_steps
                     for r in completed if scripts)
    emit("summary", sessions=len(rows), clients=args.clients, outcomes=Counter(r["outcome"] for r in rows),
         elapsed_s=round(elapsed, 3), completed_with_output=delivered, first_messages=len(messages),
         completed_with_files=with_files, answers_without_files=text_only, files_required=args.require_files,
         duplicate_sessions=duplicates, file_errors=missing, unresolved_publications=unresolved,
         reader_errors=errors, completed_with_output_per_min=round(60 * delivered / elapsed, 3),
         completion_median_s=median(durations) if durations else None,
         completion_p95_s=durations[ceil(.95 * len(durations)) - 1] if durations else None,
         committed_steps_per_min=round(60 * sum(r["committed"] for r in rows) / elapsed, 3),
         first_message_median_s=median(messages) if messages else None,
         first_message_p95_s=messages[ceil(.95 * len(messages)) - 1] if messages else None,
         max_gap_s=max(r["max_gap_s"] for r in rows),
         **transfers, **({"script_mismatches": mismatches} if scripts else {}))
    expected = with_files if args.require_files else delivered
    failed = expected != args.sessions or errors or mismatches or missing or unresolved or duplicates
    if args.require_files and (transfers["file_read_errors"] or transfers["files_unverified"]):
        failed = True
    return 130 if interrupted else int(bool(failed))


def main():
    return run(arguments(__doc__))


if __name__ == "__main__":
    raise SystemExit(main())
