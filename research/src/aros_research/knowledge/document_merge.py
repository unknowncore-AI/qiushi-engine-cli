"""Three-way document edits, preserving independently changed paragraphs."""
from difflib import SequenceMatcher


class MergeConflict(ValueError):
    pass


def value(base, current, incoming):
    if incoming == base or incoming == current:
        return current
    if current == base:
        return incoming
    raise MergeConflict("The same document field changed in both revisions")


def _line_keys(lines):
    return [line.replace("\r\n", "\n") for line in lines]


def _with_endings(lines, previous, default):
    for index, line in enumerate(lines):
        ending = default
        if len(previous) == len(lines) and previous[index].endswith("\n"):
            ending = "\r\n" if previous[index].endswith("\r\n") else "\n"
        if ending and line.endswith("\n"):
            lines[index] = line.removesuffix("\n").removesuffix("\r") + ending
    return lines


def text(base, current, incoming):
    if incoming == base or incoming == current:
        return current
    if current == base:
        return incoming
    retained = base.splitlines(keepends=True)
    original = _line_keys(retained)

    def edits(body, *, local):
        lines = body.splitlines(keepends=True)
        keys = _line_keys(lines)
        changes = []
        for tag, a, b, c, d in SequenceMatcher(None, original, keys, autojunk=False).get_opcodes():
            if tag == "equal":
                if local:
                    retained[a:b] = lines[c:d]
                continue
            if tag == "replace" and b - a == d - c:
                changes.extend((a + index, a + index + 1, [line])
                               for index, line in enumerate(lines[c:d]) if keys[c + index] != original[a + index])
            else:
                changes.append((a, b, lines[c:d]))
        return changes

    changes = edits(current, local=True)
    newline_count = current.count("\n")
    crlf_count = current.count("\r\n")
    default = None
    if newline_count and crlf_count in (0, newline_count):
        default = "\r\n" if crlf_count else "\n"
    for start, end, replacement in edits(incoming, local=False):
        for other_start, other_end, other in changes:
            if start == other_start and end == other_end and _line_keys(replacement) == _line_keys(other):
                break
            overlap = max(start, other_start) < min(end, other_end)
            same_insert = start == end == other_start == other_end
            inside = (start == end and other_start < start < other_end
                      or other_start == other_end and start < other_start < end)
            if overlap or same_insert or inside:
                raise MergeConflict("The same document passage changed in both revisions")
        else:
            changes.append((start, end, _with_endings(replacement, retained[start:end], default)))
    merged, offset = [], 0
    for start, end, replacement in sorted(changes, key=lambda item: (item[0], item[1])):
        merged.extend(retained[offset:start])
        merged.extend(replacement)
        offset = end
    merged.extend(retained[offset:])
    return "".join(merged)


def metadata(base, current, incoming):
    missing = object()
    result = {}
    for key in base.keys() | current.keys() | incoming.keys():
        merged = value(base.get(key, missing), current.get(key, missing), incoming.get(key, missing))
        if merged is not missing:
            result[key] = merged
    return result
