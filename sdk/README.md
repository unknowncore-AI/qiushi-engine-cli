# Python SDK for published results

Read the conversation and download files from a running research service. The SDK uses the same Host client as the research worker. It does not start an agent or open the service database.

Run `qiushi service status --json` and use the `host_url` for the service that owns the study. The Python interpreter in a default Linux install is `$HOME/.local/share/origo-cli/venv/bin/python`. For a custom installation, substitute your prefix for `$HOME/.local`.

## Locate the publication

Save the session ID and the full message ID together. A conversation can contain several reports with the same filename. The author of a message and the Run that published its files can also differ.

```python
import os
from aros_research.client import HttpHarnessClient
from aros_research.results import ResearchResults

host = HttpHarnessClient(os.environ["HOST_URL"], bearer_token=os.getenv("QIUSHI_TOKEN", ""))
results = ResearchResults(host)
session = os.environ["SESSION_ID"]
for message in results.messages(session):
    outputs = message.get("outputs") or {}
    for file in outputs.get("files", []):
        print(message["seq"], message["id"], file["artifact_index"], file["mode"], file["path"])
```

The iterator reads pages in chronological order. To resume, pass the last processed sequence number as `after`. For a known ID, `message` retrieves that message directly. A missing ID raises `LookupError`. A message without a file declaration can still have links in its text. Open those links explicitly with `qiushi files download`.

## Read one file

```python
message = results.message(session, os.environ["MESSAGE_ID"])
outputs = message["outputs"]
file = outputs["files"][0]
declaration = outputs["artifacts"][file["artifact_index"]]
with results.open_file(file) as stream:
    first_bytes = stream.read(1024)
```

A snapshot uses the recorded `snapshot_id` and `snapshot_path`. A missing snapshot raises an error. A current file uses its live path and may have changed since publication.

## Download every file declared by one message

From a source checkout or the unpacked release, run the [download example](python/fetch.py). Point it at a trusted Host. For authenticated connections, supply a token for that Host through `QIUSHI_TOKEN`.

```sh
"${PREFIX:-$HOME/.local}/share/origo-cli/venv/bin/python" sdk/python/fetch.py \
    "$HOST_URL" "$SESSION_ID" "$MESSAGE_ID" ./publication
```

Choose a new output directory. The example prefixes each file with its original artifact index, so matching names from different folders stay separate. It keeps completed downloads and reports individual failures with a nonzero exit status.

### Keep a multi-file project usable

Add `--tree` when a manuscript, script or notebook refers to its other files by name.

```sh
"${PREFIX:-$HOME/.local}/share/origo-cli/venv/bin/python" sdk/python/fetch.py \
    "$HOST_URL" "$SESSION_ID" "$MESSAGE_ID" ./project --tree
```

A file published at `Sessions/S1/workspace/paper/main.tex` will appear at `./project/Sessions/S1/workspace/paper/main.tex` alongside its declared dependencies. Only files in the message are downloaded. If two versions use the same path, the command keeps the first file, reports the conflict and exits with an error. Use the indexed download in a new directory to retrieve both versions.
