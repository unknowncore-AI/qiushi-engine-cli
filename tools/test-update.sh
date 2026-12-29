#!/usr/bin/env bash
set -euo pipefail

source "$(dirname "$0")/../install.sh"
"${PYTHON:-python3}" - "$bundle" "$release" <<'PY'
import json
from pathlib import Path
import sys
import tomllib

root = Path(sys.argv[1])
versions = {
    "install.sh": sys.argv[2],
    "package.json": json.loads((root / "package.json").read_bytes())["version"],
    "crates/cli": tomllib.loads((root / "crates/cli/Cargo.toml").read_text())["package"]["version"],
}
if len(set(versions.values())) != 1:
    sys.exit("Inconsistent CLI versions: " + ", ".join(f"{k}={v}" for k, v in versions.items()))
PY

native=$(mktemp)
trap 'rm -f "$native"' EXIT
release=1.0.0-preview.9
url="v$release"
# The newer preview was published before the user reinstalled the older one.
feed='[
    {"draft":false,"tag_name":"v1.0.0-preview.9","assets":[
        {"state":"uploaded","name":"qiushi-engine-cli-linux-x64.tgz","created_at":"2024-01-03T00:00:00Z","browser_download_url":"v1.0.0-preview.9"}]},
    {"draft":false,"tag_name":"v1.0.0-preview.10","assets":[
        {"state":"uploaded","name":"qiushi-engine-cli-linux-x64.tgz","created_at":"2024-01-02T00:00:00Z","browser_download_url":"v1.0.0-preview.10"}]}
]'
expect_update() {
    local actual
    actual=$(select_update python3 <<<"$feed")
    [[ $actual == "$1" ]]
}
expect_update v1.0.0-preview.10
release=1.0.0-preview.10
url="v$release"
expect_update ""
# A newer file under the same tag still replaces an old installation.
touch -d 2024-01-01T00:00:00Z "$native"
expect_update "$url"
release=1.0.0
expect_update ""

# Optional release test with an unpacked Linux distribution. The installed
# version selects wheels before the new install script takes its place.
if (( $# )); then
    (
        cd "$1"
        sandbox=$(mktemp -d)
        trap 'rm -rf "$sandbox"' EXIT
        for installer in 22 23; do
            env="$sandbox/$installer"
            uv venv --quiet --relocatable --python "${PYTHON:->=3.11,<3.15}" "$env"
            selected=(wheels/aros_protocol-*.whl wheels/aros_extensions-*.whl)
            if (( installer == 23 )); then selected+=(wheels/aros_sdk-*.whl); fi
            worker=(wheels/aros_research-*.whl)
            uv pip install --quiet --python "$env/bin/python" "${selected[@]}" \
                "${worker[0]}[tokenization,knowledge,knowledge-pdf,knowledge-epub]"
            "$env/bin/python" -I -c 'from aros_sdk import ArosClient'
            "$env/bin/aros-fetch" --help >/dev/null
        done
        # Install the actual bundle from a path with URL punctuation.
        source_dir="$sandbox/study #1 50%"
        prefix_dir="$sandbox/installation #2"
        mkdir "$source_dir"
        cp install.sh "$source_dir/"
        ln -s "$PWD"/{bin,wheels,tokenizer-cache} "$source_dir/"
        PREFIX="$prefix_dir" bash "$source_dir/install.sh" --local
        "$prefix_dir/bin/qiushi" --version
        "$prefix_dir/share/origo-cli/venv/bin/python" -I -c 'from aros_sdk import ArosClient'
    )
fi
