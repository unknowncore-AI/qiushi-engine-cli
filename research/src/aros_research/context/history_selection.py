"""Published memory + uncovered gaps + complete recent Meta-Trace records.

Selection is pure: publication, history retrieval and capacity recovery belong
to their existing owners. No token clipping, model call or inferred coverage.
Native tool evidence is selected separately by step_events, never folded into
Meta-Trace publication coverage or its digest.
"""
from __future__ import annotations

from collections.abc import Mapping
from copy import deepcopy
from dataclasses import dataclass
from hashlib import sha256
import json

from aros_research.human_identity import attributed


def _json(value) -> str:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)


STEP_FIELDS = ("id", "ordinal", "role", "phase", "meta_trace", "artifacts")
STEP_REFERENCES = ("loop_id", "run_id", "source_refs", "trace_ref")
LEGACY_FIELDS = ("coverage", "source_record", "relay")
MAIN_ACTORS = ("human", "Agent1", "Agent2", "Agent3", "Agent4", "SessionSpirit")


def history_step_record(step: Mapping) -> dict:
    """Authored Meta-Trace or the actual incomplete legacy record, never guessed.

    Use this projection at publication and consumption. Native tool bodies and
    checkpoints are excluded. Imported status/relay/source rows are historical
    evidence; current execution status is not part of the content digest.
    """
    return deepcopy(_step_fields(step))


def _step_fields(step):
    from aros_research.loop_compat import metadata
    step = metadata(step)
    record = {name: step[name] for name in STEP_FIELDS}
    if type(record["ordinal"]) is not int or record["ordinal"] <= 0:
        raise ValueError("Historical Step ordinal must be positive")
    if not record["id"] or not isinstance(record["artifacts"], list):
        raise ValueError("Historical Step identity and artifact array are required")
    record.update({name: step[name] for name in STEP_REFERENCES if name in step})
    if any(name in step for name in LEGACY_FIELDS):
        record.update({name: step[name] for name in (*LEGACY_FIELDS, "status") if name in step})
    return record


def history_step_digest(step: Mapping) -> str:
    """SHA-256 of the canonical UTF-8 projection used for coverage matching.

Provenance is matched separately. Optional source references are part of the
projection, so adding or changing one requires updated publication coverage.
"""
    # Only the outer keys change. Serialize the original bodies in place.
    record = _step_fields(step)
    # v1 coverage identifies the original research projection. A program field
    # rename must not invalidate published memory or reintroduce covered Steps.
    if "loop_id" in record:
        record["cycle_id"] = record.pop("loop_id")
    return sha256(_json(record).encode("utf-8")).hexdigest()


@dataclass(frozen=True)
class HistoryPolicy:
    recent_full_steps: int = 2
    max_chars: int | None = None

    def __post_init__(self):
        if type(self.recent_full_steps) is not int or self.recent_full_steps < 1:
            raise ValueError("Keep at least the most recent complete Step")
        if self.max_chars is not None and (type(self.max_chars) is not int or self.max_chars < 1):
            raise ValueError("History max_chars must be positive or unspecified")


@dataclass(frozen=True)
class HistorySelection:
    payload: dict
    checkpoint: dict
    artifacts: list

    def additional_readings(self, items, session, actor):
        retained = {_json(item["source"]) for item in self.checkpoint["retained"]}
        archived = None
        for item in items:
            if message_id := item.get("human_message_id"):
                if archived is None:
                    archived = archived_inputs(session, actor)
                if message_id in archived and item["source"]["session_id"] == session["id"]:
                    yield item
            elif _json(item["source"]) not in retained:
                yield item

    def render(self, *, tools=None) -> str:
        if not self.payload:
            return ""
        from .history_view import history
        return ("Research history: published memory, uncovered/recent Steps, and inherited context. "
                "Retain unresolved conditions in incomplete records; expand source references when needed.\n"
                + _json(history(self.payload, tools=tools)))


class HistoryCapacityError(ValueError):
    """The exact required selection remains available; no record was discarded."""

    def __init__(self, selection: HistorySelection, max_chars: int):
        self.selection = selection
        self.required_chars = selection.checkpoint["required_chars"]
        self.max_chars = max_chars
        super().__init__(f"Required research history uses {self.required_chars} characters; "
                         f"allocation is {max_chars}. Publish missing coverage or increase the "
                         "history allocation; no required material was removed.")


def _source(session_id, step_id, snapshot_id=None) -> dict:
    source = {"session_id": session_id, "step_id": step_id}
    if snapshot_id is not None:
        source["snapshot_id"] = snapshot_id
    return source


def archived_inputs(session, actor):
    """Broadcast inputs in working memory, absent from the current conversation."""
    from .conversation import is_conversation_input, select_conversation
    from aros_research.spirit.memory import published_context

    memory = session.get("spirit_memory")
    if not session.get("conversation") or not memory or memory.get("session_id") != session["id"]:
        return {}
    published = published_context(memory)
    if not published or not published.get("source_cut"):
        return {}
    visible = {row["id"] for row in select_conversation(session, actor, published)}
    return {row["id"]: row for row in session["conversation"]
            if row["id"] not in visible and row.get("recipient") is None and attributed(row)["actor"] == "human"
            and row["kind"] != "original_goal" and is_conversation_input(session, actor, row)}


def history_step_is_complete(record):
    from .meta_trace import is_meta_trace, research_relay

    trace = record.get("meta_trace")
    relay = research_relay(trace) if isinstance(trace, dict) else None
    return (record.get("status") in (None, "completed", "committed")
            and is_meta_trace(trace)
            and isinstance(trace.get("Deep-Reasoning"), str) and bool(trace["Deep-Reasoning"].strip())
            and isinstance(relay, dict)
            and all(isinstance(relay.get(name), str) and relay[name].strip() for name in ("tx_task", "rx_task")))


def _record_session(step, default):
    return (step.get("source") or {}).get("session_id") or step.get("source_session_id") or default


def _records(steps, session_id, snapshot_id=None, *, inherited=False) -> list[dict]:
    records = []
    for step in steps:
        if step.get("meta_trace") is None and not inherited:
            continue
        record = history_step_record(step)
        if "status" in step:
            record["status"] = step["status"]
        source_session = _record_session(step, session_id) if inherited else session_id
        # history.py flattens ancestors with source_session_id, not a shared
        # ordinal space. A newer fork snapshot is not an ancestor's snapshot.
        source = step.get("source") if inherited else None
        source_snapshot = step.get("source_snapshot_id")
        if source_snapshot is None and source_session == session_id:
            source_snapshot = snapshot_id
        record["source"] = deepcopy(source or _source(source_session, step["id"], source_snapshot))
        if not isinstance(record["source"], dict) or not record["source"].get("session_id"):
            raise ValueError("Historical Step source must identify its Session")
        if record["source"].get("step_id") != record["id"]:
            raise ValueError("Historical source Step does not match its record")
        records.append(record)
    return records if inherited else sorted(records, key=lambda row: row["ordinal"])


def _inherited(context, actor):
    if not context:
        return [], None
    origin = context["origin"]
    legacy = origin.get("format") == "qiushi-v08"
    required = ("session_id", "archive") if legacy else ("session_id", "step_id", "snapshot_id")
    if any(not origin.get(name) for name in required):
        raise ValueError("Inherited history needs its actual source Session and archive or fork snapshot")
    steps = context.get("steps", [])
    if not legacy:
        local = [step for step in steps if _record_session(step, origin["session_id"]) == origin["session_id"]]
        boundary = next((step for step in local if step["id"] == origin["step_id"]), None)
        if boundary is None or not history_step_is_complete(boundary):
            raise ValueError("Inherited fork history must include the complete selected source Step")
        if any(step["ordinal"] > boundary["ordinal"] for step in local):
            raise ValueError("Inherited history contains Steps after the selected snapshot boundary")
    conversation = []
    for row in context.get("conversation", []):
        sender = row.get("actor")
        group_record = ((row.get("kind") == "group_updated" and sender == "research_group") or
                        (row.get("kind") == "group_exchange" and isinstance(sender, str) and "/" in sender
                         and sender.rsplit("/", 1)[-1] in (*MAIN_ACTORS, "research_group")))
        mode_notice = sender == "runtime" and row.get("kind") == "mode_revision"
        if sender not in MAIN_ACTORS and not group_record and not mode_notice:
            raise ValueError("Inherited conversation contains an unsupported author or message kind")
        if row.get("recipient") not in (None, actor):
            continue
        row = attributed(row)
        message = {key: deepcopy(row[key]) for key in
                   ("id", "actor", "kind", "content", "in_reply_to", "recipient", "step_id", "run_id", "seq",
                    "created_at", "session_id", "source_session_id", "source_record", "source_run_id",
                    "source_message_id", "human_user_id") if key in row}
        if row["actor"] == "human" and row.get("sources"):
            sources = row["sources"]
            if isinstance(sources, str):
                sources = json.loads(sources)
            if sources:
                message["sources"] = deepcopy(sources)
        conversation.append(message)
    view = {"kind": "legacy_import" if legacy else "historical_fork", "origin": deepcopy(origin),
            "goal_versions": deepcopy(context.get("goal_versions", [])),
            "conversation": conversation, "spirit_memory": deepcopy(context.get("spirit_memory"))}
    for name in ("memories", "legacy_pending_decisions", "legacy_origin"):
        if name in context:
            view[name] = deepcopy(context[name])
    if legacy or context.get("legacy_origin"):
        view["continuation"] = (
            "Imported Dense/Sparse, relay-only records and unfinished work retain their actual coverage. "
            "They do not attest complete modern Step coverage or historical file snapshots of the imported Steps. The archive "
            "is an imported user research file, readable with file tools or a read-only database reader "
            "through shell; it is not this product's private control database. Review old pending "
            "human questions in the current conversation without treating them as answered or replaying actions.")
    return _records(steps, origin["session_id"], origin.get("snapshot_id"), inherited=True), view


def _has_content(value):
    if isinstance(value, str):
        return bool(value.strip())
    if isinstance(value, Mapping):
        return any(_has_content(item) for item in value.values())
    if isinstance(value, list):
        return any(_has_content(item) for item in value)
    return False


def visible_publication(memory):
    if any(key in memory for key in ("applied_edits", "incorporated_modules", "pending_edits", "corrections")):
        from aros_research.long_memory.sources import publication_edits
        memory = dict(memory)
        pending = memory.pop("pending_edits", None)
        corrections = memory.pop("corrections", {})
        memory.pop("applied_edits", None)
        memory.pop("incorporated_modules", None)
        if pending:
            corrections = publication_edits({"session_id": memory["session_id"], "pending_edits": pending,
                                             "sparse": memory.get("sparse", {})})
            memory["authored_ref"] = pending["ref"]
        if corrections:
            memory["sparse"] = {**memory.get("sparse", {}), **{k: e["text"] for k, e in corrections.items()}}
            memory["correction_sources"] = {k: e["source"]["kind"] for k, e in corrections.items()
                                            if e.get("source", {}).get("kind")}
    dense, sparse = memory.get("dense"), memory.get("sparse")
    if not isinstance(dense, Mapping) or not isinstance(sparse, Mapping):
        return memory
    uncovered = {name: text for name, text in dense.items() if not _has_content(sparse.get(name))}
    return {**memory, "dense": uncovered}


def inherited_records(context):
    """All frozen inherited originals, independent of model-visible selection."""
    return _inherited(context, "SessionSpirit")[0]


def _published(memory, session_id):
    if memory is None:
        return None, {}
    if memory.get("session_id") != session_id:
        raise ValueError("Published history memory belongs to another Session")
    if memory.get("status", "published") != "published":
        raise ValueError("Only completed published memory can replace historical Steps")
    ref = memory.get("ref")
    if (not isinstance(ref, dict) or not ref.get("object_id")
            or not (ref.get("version_id") or ref.get("revision"))):
        raise ValueError("Published history memory requires an immutable object/version reference")
    if not any(_has_content(memory.get(key)) for key in ("dense", "sparse", "pending_edits", "corrections")):
        raise ValueError("Published history memory has no Dense/Sparse content")
    coverage = memory.get("coverage")
    if not isinstance(coverage, list):
        raise ValueError("Published history memory needs explicit per-Step coverage")
    covered = {}
    for item in coverage:
        step_id, ordinal, digest = item["step_id"], item["ordinal"], item["sha256"]
        if type(ordinal) is not int or ordinal <= 0 or not isinstance(digest, str) or len(digest) != 64:
            raise ValueError("Coverage needs Step identity, ordinal and SHA-256")
        source = item.get("source", _source(session_id, step_id))
        if not isinstance(source, dict) or source.get("step_id") != step_id:
            raise ValueError("Coverage source must identify the covered Step")
        key = _json(source)
        if key in covered:
            raise ValueError("Duplicate published coverage for a historical Step")
        covered[key] = {"ordinal": ordinal, "sha256": digest}
    # The full coverage manifest is frozen in the checkpoint, not repeated as
    # thousands of model-visible entries alongside the published interpretation.
    view = deepcopy({key: value for key, value in visible_publication(memory).items()
                     if key not in {"schema", "session_id", "status", "coverage", "coverage_sha256", "authored_revision"}})
    from aros_research.long_memory.model_view import reference
    for name in ("ref", "dense_ref", "authored_ref"):
        if isinstance(view.get(name), dict):
            view[name] = reference(view[name])
    return view, covered


def _frozen_publications(context):
    if not context:
        return [], {}, {}
    from aros_research.long_memory.sources import publication_edits

    saved = (context.get("checkpoint") or {}).get("history_selection") or {}
    parent = saved.get("published_memory")
    if parent and parent.get("session_id") != context["origin"]["session_id"]:
        raise ValueError("Frozen parent memory belongs to another Session")
    lineage = {}
    for entry in [*saved.get("retained", []), *saved.get("represented", [])]:
        for name in ("source", "memory_source"):
            if entry.get(name):
                lineage[_json(entry[name])] = {"ordinal": entry["ordinal"], "sha256": entry["sha256"]}
    bundles, candidates, seen = [], {}, set()
    for bundle in ([parent] if parent else []) + saved.get("inherited_publications", []):
        view, coverage = _published(bundle, bundle["session_id"])
        key = _json(bundle["ref"])
        if key in seen:
            continue
        seen.add(key)
        index = len(bundles)
        bundles.append((bundle, view, publication_edits(bundle)))
        for key, claim in coverage.items():
            source = json.loads(key)
            candidates.setdefault((source.get("session_id"), source["step_id"]), []).append((index, source, claim))
    return bundles, candidates, lineage


def _inherited_claim(source, original, claim, bundle, lineage):
    if source == original:
        return True
    base = {key: original[key] for key in ("session_id", "step_id")}
    # A parent's own publication predates the new fork's workspace snapshot;
    # the exact Step hash still fixes the authored source version.
    if source == base and original == {**base, "snapshot_id": original.get("snapshot_id")}:
        return bundle["session_id"] == base["session_id"]
    # Older fork rows may omit an ancestor snapshot qualifier. Only its saved
    # checkpoint can supply that qualifier, never an ordinal/latest alias.
    return original == base and lineage.get(_json(source)) == claim


def select_history(session: Mapping, *, actor: str, policy: HistoryPolicy | Mapping | None = None) -> HistorySelection:
    """Return the selected records and their coverage, without retaining a second copy as text."""
    return select_reading(session, actor=actor, policy=policy)[0]


def select_reading(session: Mapping, *, actor: str, policy: HistoryPolicy | Mapping | None = None,
                   tools=None) -> tuple[HistorySelection, str]:
    """Select published interpretation plus every gap and the newest full Steps.

`shared_context` is intentionally not an input: user/project Dreaming does not
attest coverage of this Session's historical records. The caller supplies the
already-published bundle and frozen fork payload, without external I/O here.
"""
    if policy is None:
        policy = HistoryPolicy(**session.get("history_policy", {}))
    elif isinstance(policy, Mapping):
        policy = HistoryPolicy(**policy)
    inherited, inherited_view = _inherited(session.get("inherited_context"), actor)
    records = inherited + _records(session.get("steps", []), session["id"])
    seen = set()
    for record in records:
        key = _json(record["source"])
        if key in seen:
            raise ValueError("Duplicate historical Step source")
        seen.add(key)
    memory, covered = _published(session.get("published_memory"), session["id"])
    inherited_bundles, inherited_claims, lineage = _frozen_publications(session.get("inherited_context"))
    # Edits preceding the first Sparse publication cover no Steps. They still
    # belong to the frozen fork, and cannot suppress a single original.
    used_bundles = {i for i, (bundle, _, edits) in enumerate(inherited_bundles)
                    if edits and not bundle["coverage"]}
    visible_bundles = used_bundles.copy()
    completed = [history_step_is_complete(record) for record in records]
    recent = set([index for index, done in enumerate(completed) if done][-policy.recent_full_steps:])
    kept, represented, retained = [], [], []
    for index, record in enumerate(records):
        key = _json(record["source"])
        digest = history_step_digest(record)
        claim = covered.get(key)
        matches = claim == {"ordinal": record["ordinal"], "sha256": digest}
        identity = {"source": deepcopy(record["source"]), "step_id": record["id"],
                    "ordinal": record["ordinal"], "sha256": digest}
        complete = completed[index]
        if not matches and complete and index < len(inherited):
            expected = {"ordinal": record["ordinal"], "sha256": digest}
            source_key = (record["source"]["session_id"], record["id"])
            for bundle_index, source, inherited_claim in inherited_claims.get(source_key, []):
                bundle, _, edits = inherited_bundles[bundle_index]
                if (inherited_claim == expected
                        and _inherited_claim(source, record["source"], expected, bundle, lineage)):
                    matches = True
                    used_bundles.add(bundle_index)
                    if index not in recent or edits or (bundle.get("authored_revision") and bundle.get("authored_ref")):
                        visible_bundles.add(bundle_index)
                    identity.update(memory_ref=deepcopy(bundle["ref"]), memory_source=deepcopy(source))
                    break
        if not complete or index in recent or not matches:
            kept.append(record)
            reason = ("unfinished_or_incomplete" if not complete else "recent" if index in recent
                      else "coverage_mismatch" if claim else "uncovered")
            retained.append({**identity, "reason": reason, "covered": matches})
        else:
            represented.append(identity)
    payload = {}
    if memory is not None:
        payload["published_memory"] = memory
    if inherited_view is not None:
        payload["inherited_context"] = inherited_view
    if visible_bundles:
        from aros_research.long_memory.sources import publication_edits
        newer = set(publication_edits(session["published_memory"])) if memory else set()
        for index in sorted(visible_bundles):
            bundle, view, edits = inherited_bundles[index]
            replaced = newer.intersection(edits)
            if replaced:
                for layer in ("sparse", "dense", "correction_sources"):
                    if isinstance(view.get(layer), Mapping):
                        view[layer] = {name: text for name, text in view[layer].items() if name not in replaced}
                if not view.get("sparse") and not view.get("dense"):
                    if not bundle["coverage"]:
                        used_bundles.discard(index)
                    continue
            newer.update(edits)
            payload.setdefault("inherited_publications", []).append(view)
    if kept:
        payload["steps"] = kept
    checkpoint = {"schema": "research-history-selection.v1", "session_id": session["id"],
                  "policy": {"recent_full_steps": policy.recent_full_steps, "max_chars": policy.max_chars},
                  "published_memory": deepcopy(session.get("published_memory")),
                  "inherited_origin": deepcopy(inherited_view["origin"]) if inherited_view else None,
                  "retained": retained, "represented": represented,
                  "unmatched_coverage": [json.loads(key) for key in covered if key not in seen]}
    if used_bundles:
        checkpoint["inherited_publications"] = [deepcopy(inherited_bundles[index][0]) for index in sorted(used_bundles)]
    selection = HistorySelection(payload, checkpoint,
                                 [deepcopy(ref) for record in records for ref in record["artifacts"]])
    text = selection.render(tools=tools)
    checkpoint["required_chars"] = len(text)
    if policy.max_chars is not None and checkpoint["required_chars"] > policy.max_chars:
        raise HistoryCapacityError(selection, policy.max_chars)
    return selection, text
