"""Run concurrent four-step studies against a temporary local Qiushi service.

    python research/benchmarks/scripted_studies.py --cli target/debug/origo --sessions 4 --clients 2

Run from a source checkout with the Research Python environment. The CLI looks
for aros-host and aros-universe beside it or on PATH. ORIGO_HOST_BINARY and
ORIGO_UNIVERSE_BINARY can point to separate builds. No saved account is used.

Alternates RK4 convergence and angular sampling. Each has its own loopback model
and expected final answer. Times exclude service and model setup. The temporary
workspace and studies are removed on exit, including after Ctrl+C.
"""
from contextlib import ExitStack
from http.server import ThreadingHTTPServer
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread

import live_studies

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "examples"))
import convergence
from angular_scan import scan
from scripted import Endpoint


def workloads():
    means = [scan(grid, offset)[1] for grid, offset in [(10, 0), (10, 5), (5, 0), (1, 0)]]
    return [
        ("rk4", convergence.GOAL, convergence.steps),
        ("angular", "Measure the mean of sin²(18θ) over a revolution and check for grid aliasing.", [
            "The intensity repeats every 10 degrees. Compare two grid origins.",
            f"At 10 degree spacing the means at offsets 0 and 5 are {means[0]:.5f} and {means[1]:.5f}.",
            f"At 5 and 1 degree spacing the means are {means[2]:.5f} and {means[3]:.5f}.",
            f"The resolved mean {means[3]:.5f} agrees with the integral of (1 − cos(36θ))/2 averaged over a turn.",
        ]),
    ]


def main():
    args = live_studies.arguments(__doc__, scripted=True)
    scripts = workloads()[:args.sessions]
    with TemporaryDirectory() as home, ExitStack() as stack:
        workspace = Path(home) / "Lab"
        workspace.mkdir()
        env = {k: os.environ[k] for k in ("PATH", "LANG", "SYSTEMROOT", "ORIGO_HOST_BINARY", "ORIGO_UNIVERSE_BINARY")
               if k in os.environ}
        env.update(HOME=home, TMPDIR=home, ORIGO_DATA_DIR=str(Path(home) / "data"),
                   ORIGO_RESEARCH_ROOT=str(ROOT), ORIGO_PYTHON=sys.executable, PYTHONDONTWRITEBYTECODE="1")

        def cli(*command, **kwargs):
            subprocess.run([args.cli, *command], env=env, text=True, check=True,
                           stdout=subprocess.DEVNULL, **kwargs)

        servers = []
        for name, goal, steps in scripts:
            server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Endpoint))
            server.model, server.goal, server.steps = name, goal, steps
            Thread(target=server.serve_forever, daemon=True).start()
            stack.callback(server.shutdown)
            servers.append(server)
        stack.callback(cli, "service", "down")
        cli("service", "up", "--workspace", workspace, "--port", "0", "--research-port", "0",
            "--external-access", "none")
        for server in servers:
            cli("models", "connect", "custom", "--connection", server.model, "--model", server.model,
                "--base-url", f"http://127.0.0.1:{server.server_port}/v1", "--key-stdin", input="local\n")
        return live_studies.run(args, env=env, scripts=scripts)


if __name__ == "__main__":
    raise SystemExit(main())
