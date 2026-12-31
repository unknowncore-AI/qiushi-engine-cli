"""Research reading views; complete immutable captures remain expandable."""
from copy import deepcopy
import json

from aros_research.capture_format import SCHEMA as CAPTURE_SCHEMA, restore
from aros_research.source_tools import can_read_ref, read_call
from aros_research.ttcs._runs import encode


SCHEMA = "research-learning-view.v1"


def _reader(tools):
    """Only omit native inputs when this Run can read exact capture fields."""
    knowledge = None
    for tool in tools:
        schema = tool.get("input_schema", {})
        fields = schema.get("properties", {})
        if can_read_ref(tool) and "pointer" in fields:
            return read_call([tool])
        if tool.get("name") == "knowledge" and "read" in fields.get("action", {}).get("enum", ["read"]):
            if schema.get("additionalProperties") is not False or {"action", "ref", "pointer"} <= fields.keys():
                knowledge = read_call([tool])
    return knowledge


def can_expand(tools):
    return _reader(tools) is not None


def reading_view(material, *, expandable=True):
    if expandable and "scope" in (ref := material["ref"]):
        material = {**material, "scope": ref["scope"],
                    "ref": {key: value for key, value in ref.items() if key != "scope"}}
    try:
        source = json.loads(material["text"])
    except (ValueError, TypeError):
        return material
    if not isinstance(source, dict) or source.get("schema") not in {"research-step-capture.v1", "research-step-capture.v2", CAPTURE_SCHEMA}:
        return material
    if not expandable:
        original = restore(source)
        return material if original is source else {**material, "text": encode(original)}
    step, session = source.get("step"), source.get("session_snapshot")
    if not isinstance(step, dict) or not isinstance(session, dict):
        return material
    expanded = []
    if "checkpoint" in step:
        expanded.append({"pointer": "/step/checkpoint", "purpose": "Original Step context and environment"})
    runs = []
    for index, run in enumerate(session.get("runs", [])):
        if not isinstance(run, dict):
            return material
        pointer = f"/session_snapshot/runs/{index}"
        runs.append({**{key: value for key, value in run.items() if key not in {"spec", "snapshot"}},
                     "source_pointer": pointer})
        expanded.append({"pointer": pointer, "purpose": "Complete native model/tool record", "run_id": run.get("id")})
    view = {**{key: value for key, value in source.items() if key not in {"schema", "step", "session_snapshot", "encoding"}},
            "schema": SCHEMA, "source_schema": source["schema"],
            "step": {key: value for key, value in step.items() if key != "checkpoint"},
            "session_snapshot": {**{key: value for key, value in session.items() if key != "runs"}, "runs": runs},
            "expand": expanded}
    return {**material, "text": encode(view), "view": SCHEMA,
            "source_bytes": len(material["text"].encode("utf-8"))}


def prepare(context, tools):
    """Select authored research records without re-injecting prior model inputs."""
    reader = _reader(tools)
    selected = deepcopy(context)
    selected["source_materials"] = [reading_view(item, expandable=bool(reader)) for item in context["source_materials"]]
    if not reader:
        return selected
    selected["source_reading"] = (
        "Research learning views retain the full Meta-Trace, goals, human dialogue and results. "
        "Prior input checkpoints and native Run records remain in each original ref. "
        f"Use {reader} with the exact ref and set pointer to an entry's pointer in expand. "
        "Follow next_offset to continue reading the selected field. "
        "Reading a view does not mean every original tool record has been examined."
    )
    return selected
