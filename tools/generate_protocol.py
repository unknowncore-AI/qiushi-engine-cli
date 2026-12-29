#!/usr/bin/env python3
"""Generate all protocol bindings from the supported JSON Schema vocabulary.

Uses only the Python standard library. Unrecognized shapes fail generation so
that a new schema feature cannot silently change one language's wire format.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

from protocol_bindings import rust_bindings, script_bindings, write_outputs

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "protocol/schema.json"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="Report stale outputs without writing files.")
    args = parser.parse_args()
    schema = json.loads(SOURCE.read_text(encoding="utf-8"))
    definitions = schema["$defs"]
    outputs = {
        "crates/protocol/src/generated.rs": rust_bindings(definitions, schema_path=SOURCE.relative_to(ROOT).as_posix()),
        "protocol/generated/python/aros_protocol.py": script_bindings(definitions, "python"),
    }
    return write_outputs(ROOT, outputs, check=args.check)


if __name__ == "__main__":
    raise SystemExit(main())
