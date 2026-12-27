"""Planning estimates only; provider usage remains the authority for billing."""
from functools import lru_cache
import json
import os
from pathlib import Path
import sys
import warnings


_O200K_CACHE_FILE = "fb374d419588a4632f3f557e76b4b70aebbca790"


@lru_cache(maxsize=1)
def _encoding():
    try:
        import tiktoken
    except ModuleNotFoundError as error:
        if error.name != "tiktoken":
            raise
        warnings.warn("Install the Research dependencies in this interpreter. Without tiktoken, "
                      "UTF-8 byte estimates can exclude recent history.", RuntimeWarning)
        return None
    prefix = Path(sys.prefix)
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


def measure(value):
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
    return {"tokens": text_size(text), "measure": "estimated" if _encoding() else "utf8_byte_estimate",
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
