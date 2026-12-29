#!/usr/bin/env bash
set -eu

source "$(dirname "$0")/../install.sh"
cd "$bundle"
python=${PYTHON:-python3}
bash tools/test-update.sh
name="$archive"
[[ $(uname -m) == x86_64 && $(uname -s) == Linux ]] || { echo "Build this package on Linux x86-64." >&2; exit 1; }
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
package="$stage/package"
mkdir -p "$package"/{bin,wheels,notices/hayagriva,tools}

cargo build --release --locked --bins
native="${CARGO_TARGET_DIR:-target}/release"
install -m 755 "$native"/{origo,aros-host,aros-execution-supervisor,aros-universe} "$package/bin/"
cp README.md install.sh package.json "$package/"
mkdir -p "$package"/sdk/python/{aros_sdk,tests}
mkdir -p "$package/examples"
cp examples/*.{md,png,py} "$package/examples/"
cp sdk/README.md "$package/sdk/"
cp sdk/python/{fetch.py,pyproject.toml} "$package/sdk/python/"
cp sdk/python/aros_sdk/*.py "$package/sdk/python/aros_sdk/"
cp sdk/python/tests/*.py "$package/sdk/python/tests/"
cp tools/qiushi "$package/tools/"
cp universe/vendor/hayagriva/{LICENSE-APACHE,LICENSE-MIT,NOTICE} "$package/notices/hayagriva/"
# Installers through preview.22 request only three wheels. Put the SDK in
# Research for this bundle. Preview.23 also expects the SDK distribution.
mkdir -p "$stage/research/src" "$stage/sdk"
cp -R research/src/aros_research "$package/sdk/python/aros_sdk" "$stage/research/src/"
"$python" - "$stage" <<'PYTHON'
import json
from pathlib import Path
import sys
import tomllib

stage = Path(sys.argv[1])
sdk = tomllib.loads(Path("sdk/python/pyproject.toml").read_text())["project"]
research = Path("research/pyproject.toml").read_text()
version = tomllib.loads(research)["project"]["version"]
scripts = "\n".join(f"{name} = {json.dumps(target)}" for name, target in sdk["scripts"].items())
marker = "[project.scripts]"
(stage / "research/pyproject.toml").write_text(research.replace(marker, f"{marker}\n{scripts}", 1))
(stage / "sdk/pyproject.toml").write_text(f"""[build-system]
requires = ["setuptools>=68"]
build-backend = "setuptools.build_meta"

[project]
name = "{sdk['name']}"
version = "{sdk['version']}"
dependencies = ["aros-research=={version}"]

[tool.setuptools]
packages = []
""")
PYTHON
"$python" -m pip wheel --disable-pip-version-check --quiet --no-deps --wheel-dir "$package/wheels" \
    ./protocol/generated/python ./extensions "$stage/research" "$stage/sdk"
stage_tokenizer "$python" "$package/tokenizer-cache"
mkdir -p dist
tar -C "$stage" -czf "dist/$name" package
printf '%s\n' "dist/$name"
