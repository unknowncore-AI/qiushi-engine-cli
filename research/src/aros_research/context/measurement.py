"""Planning estimates only; provider usage remains the authority for billing."""
from functools import lru_cache
import json
import os
from pathlib import Path
import re
import sys
import warnings


_O200K_CACHE_FILE = "fb374d419588a4632f3f557e76b4b70aebbca790"


def _use_runtime_vocabulary():
    """Honor a prepared cache, including when the installed interpreter runs directly."""
    prefix = Path(sys.prefix)
    if prefix.name != "environment":
        return
    root = prefix.parent
    cache = root / "python" / "tokenizer-cache"
    configured = os.environ.get("TIKTOKEN_CACHE_DIR", os.environ.get("DATA_GYM_CACHE_DIR"))
    if configured == str(cache) or not (root / "runtime.json").is_file() or not cache.is_dir():
        return
    manifest = root / "manifest.json"
    if not manifest.is_file():
        return
    metadata = json.loads(manifest.read_text(encoding="utf-8"))
    vocabulary = metadata.get("python_runtime", {}).get("tokenizer", {})
    if metadata.get("product") != "agentic-research-os" or vocabulary.get("encoding") != "o200k_base":
        return
    filename = vocabulary["file"]
    if (cache / filename).is_file() and not (configured and (Path(configured) / filename).is_file()):
        os.environ["TIKTOKEN_CACHE_DIR"] = str(cache)


@lru_cache(maxsize=1)
def _encoding():
    try:
        import tiktoken
    except ModuleNotFoundError as error:
        if error.name != "tiktoken":
            raise
        warnings.warn("Research is missing tiktoken. UTF-8 byte estimates can exclude recent "
                      "history. Install the Research dependencies in this interpreter.", RuntimeWarning)
        return None
    try:
        return _load_vocabulary(tiktoken)
    except OSError:
        warnings.warn("The o200k vocabulary is unavailable. Check the tokenizer cache. "
                      "History will use a rough estimate until restart.", RuntimeWarning)
        return None


def _load_vocabulary(tiktoken):
    prefix = Path(sys.prefix)
    if prefix.name == "environment":
        _use_runtime_vocabulary()
        return tiktoken.get_encoding("o200k_base")
    cache = prefix.parent / "python" / "tokenizer-cache"
    if prefix.name != "venv" or not cache.is_dir() or not any(
            (prefix.parent / "bin" / name).is_file() for name in ("origo", "origo.exe")):
        return tiktoken.get_encoding("o200k_base")
    configured = os.environ.get("TIKTOKEN_CACHE_DIR")
    legacy = os.environ.get("DATA_GYM_CACHE_DIR")
    selected = configured or legacy
    if not selected or (not (Path(selected) / _O200K_CACHE_FILE).is_file() and (cache / _O200K_CACHE_FILE).is_file()):
        selected = str(cache)
    if selected == (legacy if configured is None else configured):
        return tiktoken.get_encoding("o200k_base")
    os.environ["TIKTOKEN_CACHE_DIR"] = selected
    try:
        return tiktoken.get_encoding("o200k_base")
    finally:
        if configured is None:
            os.environ.pop("TIKTOKEN_CACHE_DIR", None)
        else:
            os.environ["TIKTOKEN_CACHE_DIR"] = configured

def text_size(text):
    encoding = _encoding()
    return len(encoding.encode_ordinary(text)) if encoding else len(text.encode("utf-8"))


def summary_counter():
    return text_size if _encoding() is not None else None


_PROSE_GROUP, _DIGIT_GROUP = 4, 3


@lru_cache(maxsize=1)
def _token_widths(encoding):
    if encoding is None:
        return _PROSE_GROUP, _DIGIT_GROUP
    tokens = encoding.token_byte_values()
    return max(map(len, tokens)), max(len(t) - len(t.translate(None, b"0123456789")) for t in tokens)


def history_exceeds(text, budget):
    """Reject only impossible fits. JSON escaping cannot remove characters or ASCII digits."""
    if len(text) <= budget:
        return False
    width, digits = _token_widths(_encoding())
    if len(text) > width * budget:
        return True
    return len(text) > digits * budget and sum(map(text.count, "0123456789")) > digits * budget


def history_size(text):
    """Estimate optional history only. Byte limits and summary counts stay independent."""
    if _encoding() is not None:
        return text_size(text)
    # Estimate ordinary prose in runs. Count capitals and punctuation separately
    # so mixed-case IDs and formulae do not receive the prose discount. Digits
    # group in threes. Keep extra space for multibyte scripts.
    size = len(text.encode("utf-8"))
    for match in re.finditer(r"[a-z ]+|[0-9]+|[^\x00-\x7f]+", text):
        width = match.end() - match.start()
        first = text[match.start()]
        size -= width
        if first.isascii():
            group = _DIGIT_GROUP if first.isdigit() else _PROSE_GROUP
            size += (width + group - 1) // group
    return size


def measure(value, *, for_history=False):
    native = False

    def content_view(block):
        nonlocal native
        kind = block.get("type")
        if isinstance(kind, str) and kind in {"image", "audio", "file", "native"}:
            native = True
            return {"type": kind, "capacity": "unknown",
                    **({"transcript": block["transcript"]} if "transcript" in block else {})}
        return block

    view = {**value, "messages": [
        {**{key: item for key, item in message.items() if key not in {"content", "message_id"}},
         "content": [content_view(block) for block in message.get("content", [])]}
        for message in value.get("messages", [])]}
    text = json.dumps(view, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    if for_history and _encoding() is None:
        tokens, method = history_size(text), "history_estimate"
    else:
        tokens, method = text_size(text), "estimated" if _encoding() else "utf8_byte_estimate"
    return {"tokens": tokens, "measure": method,
            "text_bytes": len(text.encode("utf-8")), "native_tokens": None if native else 0}


def needs_initial_refresh(spec, *, messages=None, measurement=None):
    from .capacity import input_limit
    finalization = spec.get("finalization") or {}
    policy = None if finalization.get("close_at_working_target") else spec.get("context_policy")
    limit, _ = input_limit(spec["model"], policy)
    if limit is None:
        return False
    if measurement is None:
        measurement = measure({"messages": spec["messages"] if messages is None else messages,
                               "tools": spec.get("tools", [])})
    return measurement.get("tokens") is not None and measurement["tokens"] >= limit
