#!/usr/bin/env python3
"""Keep existing build commands working after the move to protocol/."""

from pathlib import Path
import sys

if sys.flags.isolated:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from generate_protocol import main


if __name__ == "__main__":
    raise SystemExit(main())
