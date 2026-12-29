# Agentic Research OS SDK

Programmatic client libraries for driving autonomous research sessions, streaming live Run events, inspecting trajectories, and retrieving published study artifacts over the shared Host and Research HTTP APIs.

- **Python (`sdk/python`, package `aros-sdk`)**: Reuses the native `HttpHarnessClient` and `ResearchResults` transport with zero third-party HTTP dependencies. Discovers a running local service automatically via `ArosClient.from_local()` or connects to an explicit `host_url`.
- **Publication Fetch CLI (`sdk/python/fetch.py` / `aros-fetch`)**: Downloads all files declared by a published research message (supporting `--tree` to preserve multi-file manuscript and project directory structures).

## Quickstart (Python)

```python
from aros_sdk import ArosClient

client = ArosClient.from_local()  # or ArosClient("http://127.0.0.1:8780", bearer_token="...")
sessions = client.list_sessions()

study = client.create_session("Derive and numerically test finite-size scaling near the 3D Ising critical point")
client.start_loop(study["id"], mode="discovery")

for message in client.results.messages(study["id"]):
    for item in (message.get("outputs") or {}).get("files", []):
        print(message["id"], item["mode"], item["path"])
```

## Preserve multi-file project trees when downloading publications

```sh
python3 sdk/python/fetch.py "$HOST_URL" "$SESSION_ID" "$MESSAGE_ID" ./project --tree
```
