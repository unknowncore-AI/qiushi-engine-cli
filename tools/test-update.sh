#!/usr/bin/env bash
set -euo pipefail

source "$(dirname "$0")/../install.sh"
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
