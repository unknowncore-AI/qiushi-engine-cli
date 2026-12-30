# Research SDK

Use the Python environment of a running installation, or install the local protocol, extensions, research and SDK packages in one environment. The SDK sends commands to the same service as the CLI. Starting a loop uses that service's model configuration.

```python
from aros_sdk import ArosClient

client = ArosClient.from_local()
page = client.list_sessions(limit=20)
while True:
    for study in page["items"]:
        print(study["id"], study["status"])
    if not page.get("next_cursor"):
        break
    page = client.list_sessions(cursor=page["next_cursor"], limit=20)
```

If you have multiple installations, pass the intended state directory to `ArosClient.from_local(data_dir)`. For a remote service, construct `ArosClient(host_url, bearer_token=token)`. The client obtains the workspace from the Host and uses the signed-in identity on an account server.

## Start a study

Configure a default model in the product first, or pass its model configuration to `create_session`. Use a different command ID for each new action. Reuse the same ID and arguments if you need to recover a lost response.

```python
from uuid import uuid4

request_id = str(uuid4())
study = client.create_session(
    "Estimate uncertainty in the measured decay rate.",
    command_id=request_id,
)
session_id = study["id"]
client.discuss(session_id)
```

Use `client.send_message(session_id, text)` for follow-ups. To start research directly, use `client.start_loop(session_id)` in place of `discuss`. To replay a resume after an interruption, pass the same command ID and the original `expected_domain_revision` on each attempt.

## Retrieve the files from one publication

A study can finish with text, files, both or neither. Check the publication you need and the return value of the download. Use a new destination each time. If some transfers fail, the successful files remain in that directory.

### Step files

A completed step can publish files without attaching them to a message. In the terminal, use `/outputs` for the latest completed step or `/outputs 2` for step 2. The SDK reads the same record.

```python
record = client.results.step(session_id)
failures = client.download_step(session_id, "./step-files", step=record["ordinal"], tree=True)
if failures:
    raise SystemExit(f"{failures} step files could not be downloaded")
```

To fetch a specific step from the shell, run

```sh
aros-fetch "$HOST_URL" "$SESSION_ID" --step 2 ./step-files --tree
```

If you omit `step`, `download_step` selects the latest completed step. When it has no files, the SDK raises `ValueError` before creating the destination. A service that knows of an earlier publication can suggest a step number. Pass that number explicitly to download its files.

Only the files declared by that step are included. A link from a report to another file does not add the linked file to the download. For a complete project, use a project archive when one was provided.

### Inspect a saved directory

If the author listed a path that cannot be opened, copy the file’s `snapshot_id` from its step record. List the capture from its own root. For example, `workspace/deliverables` and `deliverables` can be different directories. Verify the file you need before downloading it. The SDK leaves the recorded path unchanged.

The same approach works for a linked file omitted from the list. A link to `figures/profile.png` in `deliverables/report.md` points to `deliverables/figures/profile.png` inside that snapshot. Run the following commands against the service that owns the study.

```sh
qiushi files list . --snapshot-id "$SNAPSHOT_ID"
mkdir -p ./recovered/figures
qiushi files download --snapshot-id "$SNAPSHOT_ID" deliverables/report.md ./recovered/report.md
qiushi files download --snapshot-id "$SNAPSHOT_ID" deliverables/figures/profile.png ./recovered/figures/profile.png
```

This works only if the original snapshot contains the figure. A file at the same path in the live study may have changed.

### Message attachments

Use the full ID of the message that actually carries the files. In `session wait --json`, `publication_message_id` identifies the closing message when available. If a later reply shares files, look for `latest_publication.message_id` or find the message in the conversation history. Fetch that reply separately. It leaves the earlier step and its attachments intact.

```python
failures = client.download_publication(session_id, message_id, "./reply-files", tree=True)
if failures:
    raise SystemExit(f"{failures} message files could not be downloaded")
```

A snapshot preserves a saved version. A current file can change after publication. The command below returns a nonzero status on download failure. Use `--tree` to preserve relative links.

```sh
aros-fetch "$HOST_URL" "$SESSION_ID" "$MESSAGE_ID" ./project --tree
```
