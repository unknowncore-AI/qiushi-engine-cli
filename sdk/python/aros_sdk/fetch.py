"""Fetch files declared by a message or a completed research step, keeping each result or error separate."""
import argparse
import os
from http.client import HTTPException
from pathlib import Path, PurePosixPath, PureWindowsPath
from tempfile import TemporaryDirectory
from shutil import copyfileobj

from aros_research.client import HarnessError, HttpHarnessClient
from aros_research.results import ResearchResults


def download(results, file, target):
    with TemporaryDirectory(dir=target.parent) as scratch:
        partial = Path(scratch) / "data"
        with results.open_file(file) as source, partial.open("wb") as output:
            copyfileobj(source, output)
            size = source.headers.get("Content-Length")
            if source.status != 200 or (size is not None and output.tell() != int(size)):
                raise OSError("Incomplete download")
        try:
            if os.name == "nt":
                partial.rename(target)
            else:
                os.link(partial, target)
        except FileExistsError:
            raise FileExistsError(f"Download destination already exists: {target}") from None


def fetch(results, session_id, message_id, destination, *, tree=False):
    return download_files(results, results.message(session_id, message_id), destination, tree=tree)


def _workspace_relative_path(value):
    """Interpret recorded workspace paths independently of the client OS."""
    if not isinstance(value, str) or not value:
        raise ValueError("Expected a workspace-relative filename")
    normalized = value.replace("\\", "/")
    path = PurePosixPath(normalized)
    # A drive in a later component can also reset the download directory on Windows.
    if (path.is_absolute() or not path.name or ".." in path.parts or "\0" in normalized or "://" in normalized
            or any(PureWindowsPath(part).drive for part in path.parts)):
        raise ValueError("Expected a workspace-relative filename")
    return Path(*path.parts)


def download_files(results, publication, destination, *, tree=False, latest_step=False):
    outputs = publication.get("outputs") or {}
    files = outputs.get("files", [])
    errors = outputs.get("file_errors", [])
    if not files and not errors:
        message = "The publication declares no files"
        if latest_step:
            previous = (publication.get("trace") or {}).get("previous_files_step")
            if type(previous) is int and 0 < previous < publication["ordinal"]:
                message += f". Pass step={previous} to download the earlier files."
        raise ValueError(message)
    for error in errors:
        index = error.get("artifact_index")
        prefix = f"artifacts[{index}] " if index is not None else ""
        print(f"{prefix}{error['path']}: {error['code']} in snapshot")
    failures = len(errors)
    if not files:
        return failures
    destination.mkdir(parents=True)
    for position, file in enumerate(files, 1):
        try:
            path = _workspace_relative_path(file["path"])
            if tree:
                target = destination / path
                target.parent.mkdir(parents=True, exist_ok=True)
                if target.exists():
                    raise FileExistsError("Multiple declarations use this path. Use the indexed download instead.")
            else:
                # Older publications have no artifact indices. Keep both copies
                # of a repeated basename without inventing a declaration number.
                index = file.get("artifact_index")
                prefix = index if type(index) is int and index >= 0 else f"file-{position}"
                target = destination / f"{prefix}-{path.name}"
            download(results, file, target)
        except (HarnessError, HTTPException, OSError, ValueError) as error:
            failures += 1
            print(f"{file['path']}: {error}")
        else:
            print(f"{file['mode']} {target}")
    return failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host_url")
    parser.add_argument("session_id")
    parser.add_argument("message_id", nargs="?", help="Full message ID, unless using --step")
    parser.add_argument("--step", type=int, help="Use the files declared by this completed step")
    parser.add_argument("destination", type=Path, help="New directory for this publication")
    parser.add_argument("--tree", action="store_true", help="Preserve workspace-relative paths for project files")
    args = parser.parse_args()
    if (args.message_id is None) == (args.step is None):
        parser.error("Supply either a message ID or --step NUMBER")
    host = HttpHarnessClient(args.host_url, bearer_token=os.getenv("QIUSHI_TOKEN", ""))
    try:
        results = ResearchResults(host)
        if args.step is None:
            failures = fetch(results, args.session_id, args.message_id, args.destination, tree=args.tree)
        else:
            record = results.step(args.session_id, args.step, files_only=True)
            failures = download_files(results, record, args.destination, tree=args.tree)
    except (HarnessError, HTTPException, OSError, LookupError, ValueError) as error:
        parser.exit(1, f"{error}\n")
    if failures:
        parser.exit(1, f"{failures} file(s) could not be downloaded.\n")


if __name__ == "__main__":
    main()
