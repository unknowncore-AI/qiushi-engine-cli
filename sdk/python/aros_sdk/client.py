"""High-level Research and Host client built directly on HttpHarnessClient."""
from __future__ import annotations

from dataclasses import dataclass
from http.client import HTTPException
import json
import os
import sys
from pathlib import Path
from typing import Any, Iterator
from urllib.parse import quote, urlencode
import uuid

from aros_research.client import HarnessError, HttpHarnessClient, LocalHostRefused, sse_events
from aros_research.results import ResearchResults


@dataclass(frozen=True)
class LocalServiceConfig:
    data_dir: Path
    workspace: Path
    host_url: str
    research_url: str
    instance_id: str | None = None


def _state_dirs(explicit: str | Path | None) -> set[Path]:
    if explicit is not None:
        roots = {Path(explicit).expanduser()}
    else:
        roots = {Path(os.environ[key]).expanduser()
                 for key in ("AROS_DATA_DIR", "ORIGO_DATA_DIR", "QIUSHI_DATA_DIR") if os.getenv(key)}
        if not roots:
            roots = _default_dirs()

    candidates = set()
    for root in roots:
        association = root / "research-home.json"
        if association.is_file():
            record = json.loads(association.read_text(encoding="utf-8"))
            root = Path(record["home"])
            relative = record.get("data_dir")
            if record["format_version"] != 1 or not root.is_absolute():
                raise ValueError(f"Invalid research home in {association}")
            if relative:
                if Path(relative) not in (Path(".aros/state"), Path("Research/System/state")):
                    raise ValueError(f"Unknown state layout in {association}")
                candidates.add(root / relative)
                continue
        if (root / "service/config.json").is_file() or (root / ".control-state-relocation.json").is_file():
            candidates.add(root)
        else:
            state = root / ".aros/state"
            candidates.add(state if state.is_dir() else root / "Research/System/state")
    return candidates


def _default_dirs() -> set[Path]:
    runtime = os.getenv("AROS_RUNTIME_HOME")
    if runtime:
        return {Path(runtime).expanduser()}
    home = Path.home()
    xdg = Path(os.environ.get("XDG_STATE_HOME", ""))
    state = xdg if xdg.is_absolute() else home / ".local/state"
    paths = {state / "origo-cli"}
    if sys.platform in ("win32", "darwin"):
        parent = Path(os.environ["LOCALAPPDATA"]) if sys.platform == "win32" else home / "Library/Application Support"
        for name in ("AgenticResearchOS", "AgenticResearchOSLicensed"):
            paths.update((parent / name, parent / name / "Runtime"))
    else:
        data = Path(os.environ.get("XDG_DATA_HOME", ""))
        runtime_root = data if data.is_absolute() else home / ".local/share"
        for name in ("agentic-research-os", "agentic-research-os-licensed"):
            paths.update((state / name, runtime_root / name))
    return paths


def _service_root(directory: Path) -> Path:
    marker = ".control-state-relocation.json"
    directory = directory.resolve()
    if not (directory / marker).is_file():
        return directory
    record = json.loads((directory / marker).read_text(encoding="utf-8"))
    target = Path(record["destination"])
    if not target.is_absolute() or directory not in (target, Path(record["source"])):
        raise ValueError(f"Unrelated relocation record at {directory}")
    saved = json.loads((target / marker).read_text(encoding="utf-8"))
    if (not saved["complete"] or any(saved[k] != record[k] for k in ("source", "destination", "instance_id", "workspace"))
            or not (directory / "service").samefile(target / "service")):
        raise ValueError(f"Incomplete service relocation at {directory}")
    return target


def discover_local_service(data_dir: str | Path | None = None) -> LocalServiceConfig:
    """Resolve one local installation without starting a service or switching data directories."""
    roots = {_service_root(directory) for directory in _state_dirs(data_dir)}
    found = [root for root in roots if (root / "service/config.json").is_file()]
    if not found:
        raise FileNotFoundError("No local service configuration found. Pass data_dir or a Host URL.")
    if len(found) != 1:
        raise ValueError("Multiple local services found. Pass data_dir explicitly.")
    root, = found
    cfg = json.loads((root / "service/config.json").read_text(encoding="utf-8"))
    owner = cfg.get("data_dir")
    if owner is not None and not root.samefile(owner):
        raise ValueError(f"Service configuration at {root} belongs to a different data directory: {owner}")
    return LocalServiceConfig(
        data_dir=root,
        workspace=Path(cfg["workspace"]),
        host_url=f"http://127.0.0.1:{int(cfg['host_port'])}",
        research_url=f"http://127.0.0.1:{int(cfg['research_port'])}",
        instance_id=cfg.get("instance_id"),
    )


def _cmd(command_id: str | None) -> str:
    return command_id or f"sdk-{uuid.uuid4().hex}"


class ArosClient:
    """Unified programmatic interface to a running Agentic Research OS Host."""

    def __init__(
        self,
        host_url: str = "http://127.0.0.1:8780",
        *,
        bearer_token: str | None = None,
        timeout: float = 30.0,
        local_config: LocalServiceConfig | None = None,
    ):
        token = (
            os.environ.get("AROS_HARNESS_TOKEN") or os.environ.get("QIUSHI_TOKEN")
            if bearer_token is None
            else bearer_token
        )
        self.host = HttpHarnessClient(host_url, timeout=timeout, bearer_token=token)
        self.results = ResearchResults(self.host)
        self.local_config = local_config

    @classmethod
    def from_local(
        cls,
        data_dir: str | Path | None = None,
        *,
        bearer_token: str | None = None,
        timeout: float = 30.0,
    ) -> "ArosClient":
        cfg = discover_local_service(data_dir)
        client = cls(cfg.host_url, bearer_token=bearer_token or "", timeout=timeout, local_config=cfg)
        status = client.health()
        if cfg.instance_id and cfg.instance_id != status.get("instance_id"):
            raise RuntimeError(f"The Host port no longer belongs to {cfg.data_dir}")
        if status["status"] != "ready":
            raise RuntimeError(f"Local Host is {status['status']}")
        return client

    def health(self) -> dict[str, Any]:
        return self.host._json("/health")

    def capabilities(self) -> dict[str, Any]:
        return self.host.capabilities()

    def list_sessions(self, *, cursor: str | None = None, limit: int = 50) -> dict[str, Any]:
        """Return items and the opaque next_cursor for the next page."""
        query: dict[str, Any] = {"limit": limit, "page": 1}
        if cursor is not None:
            query["cursor"] = cursor
        return self.host._json("/v1/research/sessions?" + urlencode(query))

    def get_session(self, session_id: str) -> dict[str, Any]:
        return self.host._json("/v1/research/sessions/" + quote(session_id, safe=""))

    def create_session(
        self,
        goal: str,
        *,
        mode: str = "discovery",
        scope: dict[str, str] | None = None,
        model: dict[str, Any] | None = None,
        max_steps: int | None = None,
        max_total_tokens: int | None = None,
        working_directory: str | None = None,
        draft: bool = False,
        command_id: str | None = None,
    ) -> dict[str, Any]:
        capabilities = self.capabilities()
        if capabilities["workspace_mode"] == "account":
            user = self.host._json("/auth/session")["user"]
            identity = {"user_id": user["id"], "workspace_id": user["workspace_id"]}
            if scope and any(scope.get(k, v) != v for k, v in identity.items()):
                raise ValueError("Scope does not match the signed-in account and workspace")
        else:
            identity = {"user_id": "local", "workspace_id": "default"}
        payload: dict[str, Any] = {
            "scope": {**identity, **(scope or {})},
            "workspace_root": capabilities["workspace_root"],
            "goal": goal,
            "mode": mode,
            "draft": draft,
            "command_id": _cmd(command_id),
        }
        if model is not None:
            payload["model"] = model
        if max_steps is not None:
            payload["max_steps"] = max_steps
        if max_total_tokens is not None:
            payload["max_total_tokens"] = max_total_tokens
        if working_directory is not None:
            payload["working_directory"] = working_directory
        try:
            return self.host._json("/v1/research/sessions", payload)
        except (HarnessError, OSError, HTTPException, json.JSONDecodeError, UnicodeDecodeError) as error:
            # The Session may already exist, even if the response never arrived.
            error.command_id = payload["command_id"]
            details = error.error.get("details") if isinstance(error, HarnessError) else None
            if (not isinstance(error, HarnessError) or error.status >= 500 or
                    isinstance(details, dict) and details.get("command_id") == error.command_id):
                error.add_note(f"To retry, use the same input and command_id={error.command_id!r}.")
            raise

    def discuss(
        self, session_id: str, task: str = "", *, command_id: str | None = None,
    ) -> dict[str, Any]:
        """Open the same discussion with Session Spirit as an interactive launch."""
        return self.host._json(
            "/v1/research/sessions/" + quote(session_id, safe="") + "/spirit",
            {"task": task, "command_id": _cmd(command_id)},
        )

    def start_loop(
        self,
        session_id: str,
        *,
        goal: str | None = None,
        mode: str | None = None,
        max_steps: int | None = None,
        delivery: bool = False,
        command_id: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"delivery": delivery, "command_id": _cmd(command_id)}
        if goal is not None:
            payload["goal"] = goal
        if mode is not None:
            payload["mode"] = mode
        if max_steps is not None:
            payload["max_steps"] = max_steps
        return self.host._json(
            "/v1/research/sessions/" + quote(session_id, safe="") + "/loops",
            payload,
        )

    def send_message(
        self,
        session_id: str,
        text: str,
        *,
        recipient: str | None = None,
        sources: list[dict[str, Any]] | None = None,
        command_id: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"text": text, "command_id": _cmd(command_id)}
        if recipient is not None:
            payload["recipient"] = recipient
        if sources is not None:
            payload["sources"] = sources
        return self.host._json(
            "/v1/research/sessions/" + quote(session_id, safe="") + "/messages",
            payload,
        )

    def control_session(
        self,
        session_id: str,
        action: str,
        *,
        command_id: str | None = None,
        **extra: Any,
    ) -> dict[str, Any]:
        if action not in {"pause", "resume", "cancel", "retry"}:
            raise ValueError("Unsupported session control action: " + action)
        if action == "resume" and command_id is None and "expected_domain_revision" not in extra:
            state = self.get_session(session_id).get("execution_control", {})
            if state is None:
                raise RuntimeError("Execution status unavailable. Check the session before resuming.")
            if state.get("interruption") is not None:
                extra["expected_domain_revision"] = state["revision"]
        payload = {"action": action, "command_id": _cmd(command_id), **extra}
        return self.host._json(
            "/v1/research/sessions/" + quote(session_id, safe="") + "/control",
            payload,
        )

    def trajectory(self, session_id: str, *, since: str | None = None) -> dict[str, Any]:
        query = "?" + urlencode({"since": since}) if since is not None else ""
        return self.host._json("/v1/research/sessions/" + quote(session_id, safe="") + "/trajectory" + query)

    def stream_run_events(
        self,
        run_id: str,
        *,
        after: int = 0,
        follow: bool = True,
        timeout: float | None = None,
    ) -> Iterator[dict[str, Any]]:
        query = urlencode({"after": after, "follow": str(follow).lower()})
        path = "/v1/runs/" + quote(run_id, safe="") + "/events?" + query
        with self.host._open(path, stream=True, timeout=timeout) as stream:
            yield from sse_events(stream)

    def download_step(
        self,
        session_id: str,
        destination: str | Path,
        *,
        step: int | None = None,
        tree: bool = False,
    ) -> int:
        """Download the step's available files. Count both snapshot and transfer failures."""
        from .fetch import download_files

        latest = step is None
        record = self.results.step(session_id, step, previous_files=latest, files_only=True)
        return download_files(self.results, record, Path(destination), tree=tree, latest_step=latest)

    def download_publication(
        self,
        session_id: str,
        message_id: str,
        destination: str | Path,
        *,
        tree: bool = False,
    ) -> int:
        from .fetch import fetch

        return fetch(self.results, session_id, message_id, Path(destination), tree=tree)


__all__ = [
    "ArosClient",
    "HarnessError",
    "LocalHostRefused",
    "LocalServiceConfig",
    "discover_local_service",
]
