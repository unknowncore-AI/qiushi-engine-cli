"""Task-directed original-history readings for the existing context compiler."""
from __future__ import annotations

import json
import re

from aros_research.human_identity import message_author
from aros_research.ttcs._runs import digest, encode, transaction
from .model_view import reference


# Natural task text is not FTS syntax. Common connective words should not make
# an unrelated recent Step relevant merely because it contains "the" or "what".
STOP_WORDS = frozenset("""a an and are as at be been but by can could did do does
for from had has have how i in into is it its may of on or our please should that
the their then there these they this those to was we were what when where which
who why will with would you your""".split())


CJK = r"[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\u3040-\u30ff\uac00-\ud7a3]"


def task_terms(task):
    words, substrings, pairs = {}, {}, {}
    for part in re.split(f"({CJK}+)", task):
        if re.fullmatch(CJK + "+", part):
            # Search overlapping exact substrings, not an entire unsegmented
            # sentence. Two-character concepts need the vocabulary index below.
            for index in range(len(part) - 2):
                substrings[part[index:index + 3]] = None
            for index in range(len(part) - 1):
                pairs[part[index:index + 2]] = None
        else:
            for word in re.findall(r"\w+(?:[-.]\w+)*", part.casefold()):
                if word in STOP_WORDS or len(word) < 2:
                    continue
                words[word] = None
                if len(word) >= 3:
                    substrings[word] = None
    return list(words), list(substrings), list(pairs)


def _query(terms):
    return " OR ".join('"' + term.replace('"', '""') + '"' for term in terms)


def _hits(service, session_id, terms, limit, excluded):
    words, substrings, pairs = terms
    ranked = {}

    def collect(rows):
        for position, row in enumerate(rows):
            ref = json.loads(row["ref"])
            key = ref["version_id"]
            if key not in ranked:
                ranked[key] = {"ref": ref, "coverage": json.loads(row["coverage"]),
                               "excerpt": row["excerpt"], "pair": row["pair"], "score": 0}
            # Combine bounded rank lists without comparing incompatible BM25
            # scales or favouring recent ordinals over relevant older sources.
            ranked[key]["score"] += 1 / (60 + position)

    with transaction(service.path) as db:
        excluded_sources = ("SELECT jsonb_array_elements_text(CAST(:excluded AS JSONB))"
                            if db.dialect == "postgresql" else "SELECT value FROM json_each(:excluded)")
        if db.execute(f"""SELECT 1 FROM long_memory_sources s JOIN long_memory_raw r
                ON r.version_id=s.version_id AND r.session_id=s.session_id
                WHERE s.session_id=:session AND s.source_key NOT IN ({excluded_sources}) LIMIT 1""",
                {"session": session_id, "excluded": excluded}).fetchone() is None:
            return []
        if db.dialect == "postgresql":
            from .postgres import substring_hit_groups, word_hits
            for start in range(0, len(words), 64):
                collect(word_hits(db, session_id, _query(words[start:start + 64]), limit, excluded))
            for values in (substrings, pairs):
                groups = [values[start:start + 64] for start in range(0, len(values), 64)]
                for rows in substring_hit_groups(db, session_id, groups, limit, excluded):
                    collect(rows)
            return sorted(ranked.values(), key=lambda hit: -hit["score"])[:limit]
        for table, values in (("long_memory_search", words), ("long_memory_substrings", substrings)):
            # Query all terms in bounded expressions, not only the longest or
            # first English words of a mixed-language human task.
            for start in range(0, len(values), 64):
                collect(db.execute(f"""SELECT r.ref,r.coverage,
                    snippet({table},1,'[',']','...',32) AS excerpt,NULL AS pair
                    FROM {table} JOIN long_memory_raw r ON r.rowid={table}.rowid
                    JOIN long_memory_sources s ON s.version_id=r.version_id AND s.session_id=r.session_id
                    WHERE {table} MATCH ? AND r.session_id=?
                        AND s.source_key NOT IN (SELECT value FROM json_each(?))
                    ORDER BY rank,r.rowid LIMIT ?""",
                    (_query(values[start:start + 64]), session_id, excluded, limit)).fetchall())
        for start in range(0, len(pairs), 64):
            # trigram MATCH cannot tokenize a two-character query. Its indexed
            # vocabulary range finds the trigrams beginning with this exact pair
            # and their document IDs, without LIKE scans of original bodies.
            group = pairs[start:start + 64]
            parameters = [value for pair in group for value in (pair, pair[:-1] + chr(ord(pair[-1]) + 1))]
            values = ",".join("(?,?)" for _ in group)
            collect(db.execute(f"""WITH pairs(term,upper) AS (VALUES {values})
                SELECT r.ref,r.coverage,NULL AS excerpt,MIN(p.term) AS pair
                FROM pairs p JOIN long_memory_substring_terms v ON v.term>=p.term AND v.term<p.upper
                JOIN long_memory_raw r ON r.rowid=v.doc
                JOIN long_memory_sources s ON s.version_id=r.version_id AND s.session_id=r.session_id
                WHERE r.session_id=? AND s.source_key NOT IN (SELECT value FROM json_each(?))
                GROUP BY r.rowid
                ORDER BY COUNT(DISTINCT p.term) DESC,COUNT(*) DESC,r.rowid LIMIT ?""",
                (*parameters, session_id, excluded, limit)).fetchall())
    return sorted(ranked.values(), key=lambda hit: -hit["score"])[:limit]


def _main_reading(service, session_id):
    """Only a completed Sparse publication can replace original Steps for Main."""
    with transaction(service.path) as db:
        row = db.execute("""SELECT j.publication_request,j.publication_ref
            FROM long_memory_sessions s JOIN long_memory_jobs j
              ON j.session_id=s.session_id AND j.job_id=s.sparse_job
            WHERE s.session_id=:session AND j.status='published'""", {"session": session_id}).fetchone()
        bundle = None
        if row:
            bundle = json.loads(json.loads(row["publication_request"])["text"])
            bundle.pop("dense", None)  # Keep dense_ref, including in frozen Main checkpoints.
            bundle["ref"] = json.loads(row["publication_ref"])

        # Edits can target either layer. Keep the latest version of each changed
        # module until Sparse has incorporated it, without extending coverage.
        cutoff = (bundle or {}).get("authored_revision", 0)
        changes = {}
        for edit in db.execute("""SELECT revision,ref,
                    CASE WHEN revision=:cutoff THEN modules ELSE request END AS payload
                FROM long_memory_revisions WHERE session_id=:session AND status='published'
                  AND revision>=:cutoff ORDER BY revision DESC""", {"session": session_id, "cutoff": cutoff}):
            if edit["revision"] == cutoff:
                # The cumulative module names keep superseded parent edits hidden
                # after the child has incorporated the correction into Sparse.
                if not bundle.get("applied_edits"):
                    bundle["incorporated_modules"] = sorted(json.loads(edit["payload"]))
                break
            request = json.loads(edit["payload"])
            ref = json.loads(edit["ref"])
            if bundle is None:
                bundle = {"session_id": session_id, "ref": ref, "coverage": []}
            for name, text in request["modules"].items():
                changes.setdefault(name, {"text": text, "source": request["source"], "ref": ref})
        if changes:
            bundle["corrections"] = changes
        return bundle


def _passage(item, text, start, end, fits):
    excerpt = text[start:end]
    first = len(text[:start].encode("utf-8"))
    item.update(complete=False, excerpt=excerpt, excerpt_kind="source_range", character_range=[start, end],
                byte_range=[first, first + len(excerpt.encode("utf-8"))])
    if fits(item):
        return item
    del item["byte_range"]
    return item if fits(item) else None


def _human_match(row, pattern):
    if (message_author(row) != "human" or row.get("recipient") is not None
            or row.get("kind") == "original_goal"):
        return None
    # Prefer a specific match, then the later mention over a repeated heading.
    return max((match for block in row.get("content", ()) if block.get("type") == "text"
                for match in pattern.finditer(block["text"])),
               key=lambda m: (len(m.group()), m.start()), default=None)


def _archived(state, pattern, limit):
    from aros_research.spirit.memory import published_context
    memory = published_context(state.get("spirit_memory"))
    if not memory or memory["session_id"] != state["id"]:
        return {}
    through = (memory["source_cut"] or {}).get("through_message", 0)
    visible = set(state.get("pending_human_message_ids", ()))
    rows = state.get("conversation", ())
    # The latest broadcast is kept verbatim for every Main. A later directed
    # message can change which broadcast each recipient still sees.
    latest = next((row for row in reversed(rows) if message_author(row) == "human"), None)
    if latest and latest.get("recipient") is None:
        visible.add(latest["id"])
    matches = {}
    for row in reversed(rows):
        if (row["id"] in visible or row.get("seq", through + 1) > through
                or row.get("session_id") != state["id"]):
            continue
        match = _human_match(row, pattern)
        if match:
            matches[row["id"]] = (row, match)
            if len(matches) == limit:
                break
    return matches


def _human_passage(item, record, pattern, archived, fits):
    for row in reversed(record.get("human_inputs", ())):
        if archived is None:
            match = _human_match(row, pattern)
        else:
            current, match = archived.get(row["id"], (None, None))
            if not current or any(row.get(k) != current.get(k)
                                  for k in ("session_id", "kind", "actor", "human_user_id", "content")):
                continue
        if not match:
            continue
        text, original, body = encode(record), encode(row), encode(match.string)
        start = text.index(original) + original.index('"text":' + body) + len('"text":"')
        position = start + len(encode(match.string[:match.start()])) - 2
        end = start + len(body) - 2
        candidate = {**item, "ref": reference(item["ref"]), "actor": "human", "human_message_id": row["id"]}
        if row.get("human_user_id"):
            candidate["human_user_id"] = row["human_user_id"]
        radius = 120
        while radius:
            passage = _passage(candidate, text, max(start, position - radius),
                               min(end, position + len(match.group()) + radius), fits)
            if passage:
                return passage
            radius //= 2
    return None


def select_memory(service, session_id, *, task, limit=6, max_tokens=4096, exclude_sources=(), history_state=None):
    """Return published interpretation and separately scoped original readings.

The caller passes the current human/Step task outside its write transaction.
The history consumer renders retrieved_history beside (not as) published_memory
and freezes it in its checkpoint. Reading does not attest new Step coverage.
"""
    if not isinstance(task, str) or not task.strip():
        raise ValueError("Task-directed memory needs the actual current task text")
    if type(limit) is not int or not 1 <= limit <= 100:
        raise ValueError("History reading limit must be in 1..100")
    if type(max_tokens) is not int or max_tokens <= 0:
        raise ValueError("Original-history reading allocation must be positive")
    retained = set()
    if history_state is None:
        published = service.context(session_id)
    else:
        published = _main_reading(service, session_id)
        from aros_research.context.history_selection import select_history
        if history_state["id"] != session_id:
            raise ValueError("History selection belongs to another Session")
        # All Mains retain the same Step sources; actor filtering only changes
        # inherited conversation. Use this exact published version for both views.
        selection = select_history({**history_state, "published_memory": published}, actor="SessionSpirit")
        retained = {digest(item["source"]) for item in selection.checkpoint["retained"]}
    excluded = {digest(source) for source in exclude_sources}
    terms = task_terms(task)
    result = {"schema": "research-history-retrieval.v1", "session_id": session_id,
              "query": {"method": "literal_words_and_substrings", "term_count": sum(map(len, terms))},
              "items": [], "max_tokens": max_tokens,
              "token_measure": "estimated" if service.count else "utf8_byte_estimate"}

    def fits(candidate=None):
        items = result["items"] if candidate is None else [*result["items"], candidate]
        return service._tokens(encode({**result, "items": items})) <= max_tokens

    # The FTS current-head join excludes superseded records. Hydrate only bounded
    # ranked hits. Exclude already-rendered sources before limiting candidates,
    # so they cannot displace relevant originals absent from the current context.
    selected = {"published_memory": published, "retrieved_history": result}
    if not any(terms) or not fits():
        return selected
    bound = min(100, limit * 4)
    hits = _hits(service, session_id, terms, bound, encode(sorted(excluded | retained)))
    if not hits and not retained:
        return selected
    words = sorted(set().union(*terms), key=len, reverse=True)
    pattern = re.compile("|".join(map(re.escape, words)), re.IGNORECASE)
    archived = None
    if history_state is not None:
        archived = _archived(history_state, pattern, bound)
        if archived and retained:
            # Step coverage excludes human inputs. Use their indexed IDs so
            # already-visible Step text cannot displace other ranked originals.
            candidates = _hits(service, session_id, (list(archived), [], []), bound, encode(sorted(excluded)))
            hits = [h for h in candidates if digest(h["coverage"]["source"]) in retained] + hits
    for hit in hits:
        source = service.read_source(session_id, hit["ref"])
        fields = {"ref": source["ref"], "source": source["coverage"]["source"],
                  "step_id": source["coverage"]["step_id"], "ordinal": source["coverage"]["ordinal"]}
        visible = digest(fields["source"]) in retained
        item = {**fields, "complete": True, "record": source["record"]}
        if visible or not fits(item):
            # Use the matching passage, not an arbitrary prefix or another lossy
            # model summary. This is explicitly an excerpt, never full coverage.
            item = _human_passage(fields, source["record"], pattern, archived, fits)
            if not item and not visible:
                if hit["excerpt"] is not None:
                    item = {**fields, "complete": False, "excerpt": hit["excerpt"], "excerpt_kind": "fts_snippet"}
                    if not fits(item):
                        continue
                else:
                    text = encode(source["record"])
                    position = text.index(hit["pair"])
                    item = _passage(fields, text, max(0, position - 120), min(len(text), position + 160), fits)
        if item:
            result["items"].append(item)
            if len(result["items"]) == limit:
                break
    return selected
