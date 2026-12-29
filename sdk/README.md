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

Use the full message ID. A snapshot identifies a saved version, while a current file can change after publication. If a file cannot be retrieved, the command reports the failed item and returns a nonzero status. Other retrieved files remain available. Use a new destination and `--tree` for projects with relative links.

```sh
aros-fetch "$HOST_URL" "$SESSION_ID" "$MESSAGE_ID" ./project --tree
```
