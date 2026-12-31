"""Run concurrent science studies through the configured Qiushi CLI.

    python3 research/benchmarks/live_studies.py --sessions 1
    python3 research/benchmarks/live_studies.py --sessions 12 --max-steps 16 > studies.jsonl

Each invocation starts new research loops, using the saved model and real quota.
Ctrl+C detaches the readers. Studies remain available via qiushi status ID.
Times measure when CLI events arrive. A gap between messages or committed steps
can include useful work. Only last_step_queue_ms measures reported model queuing.
Output counts refer to declared publications. Assess their contents in the study.
"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import json
from math import ceil
from statistics import median
from subprocess import PIPE, Popen
from threading import Lock
from time import monotonic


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


def study(index, args):
    topic, goal = objective(index)
    command = [args.cli, "run", goal, "--jsonl", "--max-steps", str(args.max_steps)]
    if args.connection:
        command.extend(["--connection", args.connection])
    if args.max_total_tokens:
        command.extend(["--max-total-tokens", str(args.max_total_tokens)])

    start = last = monotonic()
    gap = 0
    first = None
    steps = 0
    session = {"case": index + 1, "topic": topic}
    result = {}
    with Popen(command, stdout=PIPE) as cli:
        for line in cli.stdout:
            row = json.loads(line)
            now = monotonic()
            if row["type"] == "session":
                session["id"] = row["id"]
                emit("session", **session, created_s=round(now - start, 3))
            elif row["type"] == "event":
                event = row["event"]
                data = event["data"]
                if event["kind"] == "message":
                    if data["actor"] == "human" or data["kind"] not in ("response", "communication"):
                        continue
                    if first is None:
                        first = round(now - start, 3)
                        emit("first_message", **session, actor=data["actor"], elapsed_s=first)
                elif event["kind"] == "step_committed":
                    steps += 1
                    emit("step", **session, committed=steps, elapsed_s=round(now - start, 3))
                else:
                    continue
                gap = max(gap, now - last)
                last = now
            elif row["type"] == "result":
                result = row

    end = monotonic()
    outputs = result.get("outputs") or {}
    report = dict(
        **session,
        outcome=result.get("outcome", "stream_lost" if "id" in session else "start_failed"),
        exit_code=cli.returncode, first_message_s=first, committed=steps,
        elapsed_s=round(end - start, 3), max_gap_s=round(max(gap, end - last), 3),
        last_step_queue_ms=result.get("step_model_queue_ms"), waiting_reason=result.get("waiting_reason"),
        error_code=(result.get("error") or {}).get("code"),
        known_tokens=(result.get("budget") or {}).get("known_tokens_used"),
        answer=bool(result.get("answer")), files=len(outputs.get("files", [])),
        artifacts=len(outputs.get("artifacts", [])), results_directory=result.get("results_directory"),
    )
    emit("result", **report)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--cli", default="qiushi")
    parser.add_argument("--connection", help="Saved model connection")
    parser.add_argument("--sessions", type=int, default=1)
    parser.add_argument("--max-steps", type=int, default=8, help="Per study")
    parser.add_argument("--max-total-tokens", type=int, help="Per-study token budget")
    args = parser.parse_args()
    if min(args.sessions, args.max_steps) < 1 or (args.max_total_tokens is not None and args.max_total_tokens < 1):
        parser.error("Sessions, steps and token budgets must be positive")

    start = monotonic()
    with ThreadPoolExecutor(max_workers=args.sessions) as pool:
        rows = list(pool.map(lambda i: study(i, args), range(args.sessions)))
    elapsed = monotonic() - start
    messages = sorted(r["first_message_s"] for r in rows if r["first_message_s"] is not None)
    completed = [r for r in rows if r["outcome"] == "completed" and not r["exit_code"]]
    delivered = sum(bool(r["answer"] or r["files"] or r["artifacts"]) for r in completed)
    emit("summary", sessions=len(rows), outcomes=Counter(r["outcome"] for r in rows),
         elapsed_s=round(elapsed, 3), completed_with_output=delivered, first_messages=len(messages),
         committed_steps_per_min=round(60 * sum(r["committed"] for r in rows) / elapsed, 3),
         first_message_median_s=median(messages) if messages else None,
         first_message_p95_s=messages[ceil(.95 * len(messages)) - 1] if messages else None,
         max_gap_s=max(r["max_gap_s"] for r in rows))
    return int(delivered != args.sessions)


if __name__ == "__main__":
    raise SystemExit(main())
