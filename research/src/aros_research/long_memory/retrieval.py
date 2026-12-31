"""Task-directed original-history readings for the existing context compiler."""
from __future__ import annotations

import re

import json

from aros_research.ttcs._runs import digest, encode, transaction


# Natural task text is not FTS syntax. Common connective words should not make
# an unrelated recent Step relevant merely because it contains "the" or "what".
STOP_WORDS = frozenset("""a an and are as at be been but by can could did do does
for from had has have how i in into is it its may of on or our please should that
the their then there these they this those to was we were what when where which
who why will with would you your""".split())


CJK = r"[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\u3040-\u30ff\uac00-\ud7a3]"

# JSON escapes control characters. Literal brackets in measurements and arrays
# must remain distinguishable from search highlights until we locate the passage.
START, END, GAP = "\x01", "\x02", "\x03"
HIGHLIGHTS = str.maketrans({START: "[", END: "]", GAP: "..."})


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
                collect(word_hits(db, session_id, _query(words[start:start + 64]), limit, excluded,
                                  markers=(START, END)))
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
                    snippet({table},1,?,?,?,32) AS excerpt,NULL AS pair
                    FROM {table} JOIN long_memory_raw r ON r.rowid={table}.rowid
                    JOIN long_memory_sources s ON s.version_id=r.version_id AND s.session_id=r.session_id
                    WHERE {table} MATCH ? AND r.session_id=?
                        AND s.source_key NOT IN (SELECT value FROM json_each(?))
                    ORDER BY rank,r.rowid LIMIT ?""",
                    (START, END, GAP, _query(values[start:start + 64]), session_id, excluded, limit)).fetchall())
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


def _candidates(service, session_id, terms, limit, excluded, retained):
    heads = _hits(service, session_id, terms, limit, encode(sorted(excluded)))
    offered = set()
    empty = digest([])
    for hit in heads:
        shown = bool(retained) and digest(hit["coverage"]["source"]) in retained
        if shown and hit["coverage"].get("human_inputs_sha256") in (None, empty):
            continue
        if not shown:
            offered.add(hit["ref"]["version_id"])
        yield hit, shown
    if len(heads) == limit and len(offered) < limit:
        for hit in _hits(service, session_id, terms, limit, encode(sorted(excluded | retained))):
            if hit["ref"]["version_id"] not in offered:
                yield hit, False


def _human_match(record, terms, archived):
    from aros_research.human_identity import message_author
    for row in reversed(record.get("human_inputs", [])):
        if message_author(row) != "human" or row.get("recipient") is not None or row.get("kind") == "original_goal":
            continue
        if archived is not None:
            original = archived.get(row["id"])
            if not original or original.get("session_id") != row["session_id"] or original["content"] != row.get("content"):
                continue
        for block in reversed(row.get("content", [])):
            if not isinstance(block, dict) or block.get("type") != "text" or not block.get("text"):
                continue
            words = {word for group in task_terms(block["text"]) for word in group}
            anchor = max((word for group in terms for word in group if word in words), key=len, default=None)
            if not anchor:
                # An indexed substring can name part of a parameter or file.
                # Check the author's text, not JSON keys or the rest of the Step.
                folded = block["text"].casefold()
                anchor = max((word for word in terms[1] if word in folded), key=len, default=None)
            if anchor:
                matches = re.finditer(re.escape(anchor), block["text"], re.IGNORECASE)
                if match := max(matches, key=re.Match.start, default=None):
                    return row, block, match


def _human_excerpt(record, hit, item, fits, extend):
    row, block, match = hit
    text, message, part = encode(record), encode(row), encode(block)
    start = text.index(message, text.index('"human_inputs":')) + message.index(part)
    start += part.index('"text":') + len('"text":')
    item["actor"] = "human"
    if row.get("human_user_id"):
        item["human_user_id"] = row["human_user_id"]
    # The range addresses the saved JSON, including escapes before the hit.
    position = start + len(encode(match.string[:match.start()])) - 1
    return _source_range(text, position, position + len(match[0]), item, fits,
                         bounds=(start + 1, start + len(encode(match.string)) - 1), extend=extend)


def _search_excerpt(record, hit, item, fits):
    snippet = hit["excerpt"]
    if snippet is not None:
        marked = {**item, "complete": False, "excerpt": snippet.translate(HIGHLIGHTS), "excerpt_kind": "fts_snippet"}
        # A word limit can include an entire unsegmented passage. Locate the
        # indexed fragment before shrinking it, even when the term repeats.
        fragment = snippet.strip(GAP)
        before, _, rest = fragment.partition(START)
        anchor = rest.partition(END)[0]
        if GAP in snippet and fits(marked):
            return marked
        text = encode(record)
        offset = text.find(fragment.replace(START, "").replace(END, ""))
        if not anchor:
            return marked if fits(marked) else None
        if offset < 0:
            # ts_headline may omit long words and concatenate unrelated
            # fragments. Never assign that rendering a range in the original.
            start = text.find(anchor)
            if start < 0 or text.find(anchor, start + 1) >= 0:
                return marked if fits(marked) else None
        else:
            start = offset + len(before)
            if not before and offset:
                # A headline beginning at the match can hide its qualifier
                # (sample label, sign or negation) immediately to the left.
                marked["excerpt"] = text[max(0, offset - 48):offset] + marked["excerpt"]
            if fits(marked):
                return marked
    else:
        text = encode(record)
        anchor = hit["pair"]
        start = text.index(anchor)
    return _source_range(text, start, start + len(anchor), item, fits)


def _source_range(text, start, end, item, fits, *, bounds=None, extend=None):
    first, last = bounds or (max(0, start - 120), min(len(text), max(end, start + 160)))
    byte_start = len(text[:start].encode("utf-8"))

    def span(left, right):
        excerpt = text[left:right]
        offset = byte_start - len(text[left:start].encode("utf-8"))
        return {**item, "complete": False, "excerpt_kind": "source_range",
                "excerpt": excerpt, "character_range": [left, right],
                "byte_range": [offset, offset + len(excerpt.encode("utf-8"))]}

    def window(radius):
        return span(max(first, start - radius), min(last, end + radius))

    if bounds:
        whole = span(first, last)
        if fits(whole):
            return whole
    low, high = 0, 160
    best = window(high)
    if fits(best):
        left, right = best["character_range"]
        if extend and first < left and right < last:
            # A condition may precede or follow the match. Finish the
            # nearer end of this message if it fits alongside the other hits.
            extend(span(first, right) if left - first <= last - right else span(left, last))
        return best
    if bounds is None:
        # Character offsets identify the same saved source. Keep the full
        # match in preference to optional byte offsets if only one fits.
        del best["byte_range"]
        if fits(best):
            return best
    if not fits(window(0)):
        return None
    while low < high:
        radius = (low + high + 1) // 2
        if fits(window(radius)):
            low = radius
        else:
            high = radius - 1
    return window(low)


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
    retained, archived = set(), None
    excluded = {digest(source) for source in exclude_sources}
    if history_state is None:
        published = service.context(session_id)
    else:
        from .revisions import context
        published = context(service, session_id, for_main=True, inherited=bool(history_state.get("inherited_context")))
        from aros_research.context.history_selection import archived_inputs, select_history
        if history_state["id"] != session_id:
            raise ValueError("History selection belongs to another Session")
        # All Mains retain the same Step sources; actor filtering only changes
        # inherited conversation. Use this exact published version for both views.
        selection = select_history({**history_state, "published_memory": published}, actor="SessionSpirit")
        retained = {digest(item["source"]) for item in selection.checkpoint["retained"]}
        archived = archived_inputs(history_state, "SessionSpirit")
        if not archived:
            excluded.update(retained)
            retained.clear()
    terms = task_terms(task)
    result = {"schema": "research-history-retrieval.v1", "session_id": session_id,
              "query": {"method": "literal_words_and_substrings", "term_count": sum(map(len, terms))},
              "items": [], "max_tokens": max_tokens,
              "token_measure": "estimated" if service.count else "utf8_byte_estimate"}

    items = result["items"]
    extensions = []

    def fits(item):
        return service._tokens(encode({**result, "items": [*items, item]})) <= max_tokens

    def extend(candidate):
        if fits(candidate):
            extensions.append((len(items), candidate))

    if service._tokens(encode(result)) > max_tokens:
        return {"published_memory": published, "retrieved_history": result}
    hits = _candidates(service, session_id, terms, min(100, limit * 4), excluded, retained)
    for hit, already_shown in hits:
        source = service.read_source(session_id, hit["ref"])
        item = {"ref": source["ref"], "source": source["coverage"]["source"],
                "step_id": source["coverage"]["step_id"], "ordinal": source["coverage"]["ordinal"],
                "complete": True, "record": source["record"]}
        if already_shown or not fits(item):
            # Use the matching passage, not an arbitrary prefix or another lossy
            # model summary. This is explicitly an excerpt, never full coverage.
            item = {key: value for key, value in item.items() if key != "record"}
            match = _human_match(source["record"], terms, archived)
            if match:
                if archived is not None:
                    item["human_message_id"] = match[0]["id"]
                item = _human_excerpt(source["record"], match, item, fits, extend)
            elif already_shown:
                continue
            else:
                item = _search_excerpt(source["record"], hit, item, fits)
        if item:
            items.append(item)
            if len(items) == limit:
                break
    for index, candidate in extensions:
        expanded = [*items[:index], candidate, *items[index + 1:]]
        if service._tokens(encode({**result, "items": expanded})) <= max_tokens:
            items[index] = candidate
    return {"published_memory": published, "retrieved_history": result}
