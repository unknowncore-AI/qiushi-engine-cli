"""CLI entry point for downloading files declared by a published research message."""
from pathlib import Path
import sys

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from aros_sdk.fetch import download, fetch, main

if __name__ == "__main__":
    main()
