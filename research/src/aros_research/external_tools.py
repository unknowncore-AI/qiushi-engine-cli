"""Research tool delivery uses Harness call identities and domain-owned state."""
from __future__ import annotations

from collections.abc import Callable
from contextlib import nullcontext
from hashlib import sha256
from http.client import HTTPException
import json
import logging
from typing import TYPE_CHECKING, Any
from urllib.error import URLError

from aros_research.source_tools import is_source_call
from .harness import RunGateway
from .client import HarnessError
from .continuation_errors import category
from .knowledge import UniverseError
from .storage.config import local_path
from .storage.locks import OperationBusy, operation_lock

if TYPE_CHECKING:
    from aros_protocol import RunControlState, RunSnapshot, ToolCall, ToolResult

LOG = logging.getLogger(__name__)


def pending_tools(snapshot: RunSnapshot) -> list[ToolCall]:
    external = set(snapshot["spec"].get("external_tools", []))
    completed = {
        message["tool_call_id"]
        for message in snapshot["messages"]
        if message["role"] == "tool" and message.get("tool_call_id")
    }
    return [
        call
        for message in snapshot["messages"]
        if message["role"] == "assistant"
        for call in message.get("tool_calls", [])
        if call["name"] in external and call["tool_call_id"] not in completed
        and (call["name"] != "read" or is_source_call(call))
    ]


ToolHandler = Callable[[dict[str, Any], dict[str, Any]], dict[str, Any] | None]


def _main_run(snapshot):
    domain = snapshot["spec"].get("domain") or {}
    return bool(domain.get("session_id")) and domain.get("kind") in ("research_step", "spirit", "standalone")


def _read_only(call):
    args = call.get("arguments")
    if not isinstance(args, dict):
        return False
    name, action = call["name"], args.get("action")
    if name == "extensions":
        return action in ("catalog", "discover")
    if name == "session":
        return action == "read"
    if is_source_call(call) or (name == "knowledge" and action == "read"):
        ref = args.get("ref")
        return isinstance(ref, dict) and ref.get("kind") in ("native_observation", "session_spirit_memory", "long_memory_raw")
    return False


def can_advance_tools(state: RunControlState | RunSnapshot) -> bool:
    return (
        (state["status"] in {"ready", "running"}
         or (state["status"] == "waiting" and state.get("waiting_reason") in {
             "external_tools", "human", "mcp_input", "mcp_reconnect", "uncertain_tool"}))
        and state.get("domain_status") not in {"paused", "cancelled"}
        and state.get("interruption") is None
    )


def _argument_error(call, error):
    name = call["name"]
    if isinstance(error, KeyError) and name in {"knowledge", "ttcs"}:
        args = call["arguments"]
        for field, hint in (
            ("task_id", f"Use the task_id returned by {name} in this Session."),
            ("run_id", "Use a run_id belonging to the selected task."),
            ("pointer", "Check which fields exist in this version of the record."),
        ):
            if args.get(field) and error.args == (args[field],):
                return {"error": "not_found", "message": f"{name} could not find this {field}. {hint}"}
    return {"error": str(error)}


class ExternalTools:
    def __init__(self, gateway: RunGateway, handlers: dict[str, ToolHandler], *, state_path=None):
        self.gateway = gateway
        self.handlers = dict(handlers)
        self.state_path = state_path

    def _ownership(self, run_id, call_id):
        if self.state_path is None:
            return nullcontext(lambda: None)
        key = json.dumps([run_id, call_id], ensure_ascii=True, separators=(",", ":"))
        path = local_path(self.state_path).with_suffix(".tool-calls") / sha256(key.encode()).hexdigest()
        return operation_lock(self.state_path, path, "research-tool-call", key, blocking=False)

    def advance(self, snapshot: RunSnapshot, *, admitted_calls: list[ToolCall] | None = None,
                observations=None) -> list[str]:
        if not can_advance_tools(snapshot):
            return []
        candidates = {call["tool_call_id"] for call in pending_tools(snapshot)}
        if not candidates:
            return []
        delivered = []
        failure = None
        run_id = snapshot["spec"]["run_id"]
        calls = self.gateway.pending_tools(run_id) if admitted_calls is None else admitted_calls
        for call in calls:
            if call["tool_call_id"] not in candidates:
                continue
            owned = False
            try:
                with self._ownership(run_id, call["tool_call_id"]) as check:
                    owned = True
                    if self.state_path is not None:
                        call = next((pending for pending in self.gateway.pending_tools(run_id)
                                     if pending["tool_call_id"] == call["tool_call_id"]), None)
                        if call is None:
                            continue
                    if observations is not None and call["tool_call_id"] in observations.held_calls():
                        continue
                    state = self.gateway.state(run_id)
                    if not can_advance_tools(state):
                        break
                    try:
                        if self._call(snapshot, call, check):
                            delivered.append(call["tool_call_id"])
                    except Exception as error:
                        check()
                        if observations is not None and observations.record(state, call, error):
                            continue
                        if failure is None:
                            failure = error
            except OperationBusy:
                if owned:
                    raise
                continue
        if failure is not None:
            raise failure
        return delivered

    def _call(self, snapshot: RunSnapshot, call: ToolCall, check: Callable[[], None]) -> bool:
        run_id = snapshot["spec"]["run_id"]
        args = call.get("arguments")
        handler = self.handlers.get(call["name"])
        check()
        try:
            if not isinstance(args, dict) or "_invalid_json_arguments" in args:
                result = {"tool_call_id": call["tool_call_id"], "is_error": True,
                          "content": [{"type": "text", "text": json.dumps({
                              "error": "invalid_arguments",
                              "message": ("tool arguments were not valid JSON; pass one JSON object matching "
                                          "the tool schema (e.g. {} when all fields are optional)")})}]}
            elif handler is None:
                result = {"tool_call_id": call["tool_call_id"], "is_error": True,
                          "content": [{"type": "text", "text": json.dumps({
                              "error": "tool_unavailable",
                              "message": f"Tool '{call['name']}' is unavailable in the current research service."})}]}
            else:
                result = handler(snapshot, call)
        except UniverseError as exc:
            action = call["arguments"].get("action")
            read_timeout = (exc.code == "timeout" and (is_source_call(call)
                or (call["name"] == "knowledge" and action in {"find", "query", "read", "history", "related", "entries"})))
            if exc.code not in {"not_found", "invalid_request", "conflict"} and not read_timeout:
                raise
            detail = {"error": exc.code, "message": str(exc)}
            if read_timeout:
                lookup = call["name"] == "knowledge" and action in {"find", "query"}
                detail["message"] = "Knowledge lookup timed out." if lookup else "Source read timed out."
                detail["next_action"] = ("Read a known source ref or use a more specific query." if lookup
                                         else "Retry this read or continue with another saved source.")
            result = {"tool_call_id": call["tool_call_id"], "is_error": True,
                      "content": [{"type": "text", "text": json.dumps(detail)}]}
        except (ValueError, KeyError) as exc:
            if _main_run(snapshot) and category(exc) == "contract":
                raise
            result = {"tool_call_id": call["tool_call_id"], "is_error": True,
                      "content": [{"type": "text", "text": json.dumps(_argument_error(call, exc))}]}
        except (AttributeError, NameError, TypeError, IndexError, ArithmeticError):
            if not _main_run(snapshot) or not _read_only(call):
                raise
            LOG.exception("Read %s (%s) failed for Run %s", call["tool_call_id"], call["name"], run_id)
            result = {"tool_call_id": call["tool_call_id"], "is_error": True,
                      "content": [{"type": "text", "text": json.dumps({
                          "error": "internal_error", "message": "This read failed. Continue with other available sources."})}]}
        if result is not None:
            if result["tool_call_id"] != call["tool_call_id"]:
                raise ValueError("Research result belongs to another tool call")
            check()
            try:
                deliver = getattr(self.gateway, "deliver_tool_result", self.gateway.tool_result)
                deliver(run_id, result, f"research-result:{run_id}:{call['tool_call_id']}")
            except (HarnessError, URLError, TimeoutError, ConnectionError, HTTPException) as error:
                if not (isinstance(error, HarnessError) and error.status == 409) and category(error) != "network":
                    raise
                try:
                    current = self.gateway.get(run_id)
                except (HarnessError, URLError, TimeoutError, ConnectionError, HTTPException) as confirmation_error:
                    raise error from confirmation_error
                if current["spec"]["run_id"] != run_id or not any(
                        message.get("role") == "tool" and message.get("tool_call_id") == call["tool_call_id"]
                        for message in current["messages"]):
                    raise
        return result is not None
