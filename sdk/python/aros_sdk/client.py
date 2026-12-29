"""High-level Research and Host client built directly on HttpHarnessClient."""
from __future__ import annotations

from dataclasses import dataclass
import json
import os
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


def _candidate_state_dirs(explicit: str | Path | None = None) -> list[Path]:
    if explicit is not None:
        root = Path(explicit).expanduser()
        candidates = [root, root / ".aros" / "state", root / "Research" / "System" / "state"]
    else:
        candidates = []
        for env_key in ("AROS_DATA_DIR", "QIUSHI_DATA_DIR"):
            value = os.environ.get(env_key)
            if value:
                p = Path(value).expanduser()
                candidates.extend([p, p / ".aros" / "state"])
        xdg_state = os.environ.get("XDG_STATE_HOME")
        if xdg_state:
            candidates.extend([Path(xdg_state) / "origo-cli", Path(xdg_state) / "aros"])
        home = Path.home()
        candidates.extend([
            home / ".local" / "state" / "origo-cli",
            home / ".local" / "share" / "origo",
            home / ".local" / "share" / "aros",
            home / "Library" / "Application Support" / "Origo",
        ])
        appdata = os.environ.get("LOCALAPPDATA") or os.environ.get("APPDATA")
        if appdata:
            candidates.append(Path(appdata) / "Origo")
    expanded: list[Path] = []
    for item in candidates:
        home_file = item / "research-home.json"
        if home_file.is_file():
            try:
                record = json.loads(home_file.read_text(encoding="utf-8"))
                target_home = Path(record["home"])
                rel = record.get("data_dir") or ".aros/state"
                expanded.append(target_home / rel)
            except (KeyError, OSError, ValueError):
                pass
        expanded.append(item)
    return expanded


def discover_local_service(data_dir: str | Path | None = None) -> LocalServiceConfig:
    """Locate a configured local Host and Research service from its state directory."""
    for directory in _candidate_state_dirs(data_dir):
        reloc = directory / ".control-state-relocation.json"
        if reloc.is_file():
            try:
                dest = json.loads(reloc.read_text(encoding="utf-8")).get("destination")
                if dest:
                    directory = Path(dest)
            except (OSError, ValueError):
                pass
        cfg_path = directory / "service" / "config.json"
        if cfg_path.is_file():
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            host_port = int(cfg["host_port"])
            research_port = int(cfg["research_port"])
            return LocalServiceConfig(
                data_dir=Path(cfg.get("data_dir", directory)),
                workspace=Path(cfg["workspace"]),
                host_url=f"http://127.0.0.1:{host_port}",
                research_url=f"http://127.0.0.1:{research_port}",
            )
    raise FileNotFoundError(
        "Could not locate service/config.json; pass data_dir explicitly or provide host_url to ArosClient."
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
        return cls(cfg.host_url, bearer_token=bearer_token, timeout=timeout, local_config=cfg)

    def health(self) -> dict[str, Any]:
        return self.host._json("/v1/health")

    def capabilities(self, *, include_tools: bool = True) -> dict[str, Any]:
        return self.host.capabilities(include_tools=include_tools)

    def list_sessions(self, *, after: str | None = None, limit: int = 50) -> dict[str, Any]:
        query: dict[str, Any] = {"limit": limit}
        if after is not None:
            query["after"] = after
        return self.host._json("/v1/research/sessions?" + urlencode(query))

    def get_session(self, session_id: str) -> dict[str, Any]:
        return self.host._json("/v1/research/sessions/" + quote(session_id, safe=""))

    def create_session(
        self,
        goal: str,
        *,
        mode: str = "discovery",
        model: dict[str, Any] | None = None,
        max_steps: int | None = None,
        max_total_tokens: int | None = None,
        working_directory: str | None = None,
        draft: bool = False,
        command_id: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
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
        return self.host._json("/v1/research/sessions", payload)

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
        payload = {"action": action, "command_id": _cmd(command_id), **extra}
        return self.host._json(
            "/v1/research/sessions/" + quote(session_id, safe="") + "/control",
            payload,
        )

    def trajectory(self, session_id: str, *, after: int = 0, limit: int = 100) -> dict[str, Any]:
        query = urlencode({"after": after, "limit": limit})
        return self.host._json(
            "/v1/research/sessions/" + quote(session_id, safe="") + "/trajectory?" + query
        )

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
