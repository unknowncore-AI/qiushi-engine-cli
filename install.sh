#!/usr/bin/env bash
set -euo pipefail

release=0.1.0-preview.35
archive=qiushi-engine-cli-linux-x64.tgz
url="https://github.com/unknowncore-AI/qiushi-engine-cli/releases/download/v$release/$archive"
bundle=${BASH_SOURCE[0]:-}
if [[ -n $bundle ]]; then bundle=$(dirname "$(readlink -f "$bundle")"); fi
if [[ ${BASH_SOURCE[0]:-} == "$0" && ${1:-} == --update ]]; then
    prefix=$(dirname "$(dirname "$bundle")")
else
    prefix=${PREFIX:-"$HOME/.local"}
fi
[[ $prefix = /* ]] || prefix="$PWD/$prefix"
root="$prefix/share/origo-cli"
entry="$prefix/bin/qiushi"
native="$root/bin/origo"
tokenizer_cache=${TIKTOKEN_CACHE_DIR:-${DATA_GYM_CACHE_DIR:-}}
if [[ -n $tokenizer_cache && $tokenizer_cache != /* ]]; then tokenizer_cache="$PWD/$tokenizer_cache"; fi

stage_tokenizer() {
    local python=$1 destination=$2 cache
    # Only carry tiktoken's o200k_base file, never a user's entire cache.
    local key=fb374d419588a4632f3f557e76b4b70aebbca790
    local prepared=$tokenizer_cache
    if [[ -z $prepared ]]; then
        prepared=$("$python" -c 'import tempfile; print(tempfile.gettempdir())')/data-gym-cache
    fi
    mkdir -p "$destination"
    for cache in tokenizer-cache "$prepared" "${3:-}"; do
        if [[ -n $cache && -f $cache/$key ]]; then
            cp "$cache/$key" "$destination/"
            break
        fi
    done
    TIKTOKEN_CACHE_DIR="$destination" "$python" -c 'import tiktoken; tiktoken.get_encoding("o200k_base")'
}

select_update() {
    "$1" -c '
import datetime, json, os, re, sys

def version(tag):
    match = re.fullmatch(r"v?([0-9]+)\.([0-9]+)\.([0-9]+)(?:-preview\.([0-9]+))?", tag)
    if match:
        major, minor, patch, preview = match.groups()
        return int(major), int(minor), int(patch), preview is None, int(preview or 0)

current, url, installed = sys.argv[1:]
packages = []
for release in json.load(sys.stdin):
    number = version(release["tag_name"])
    if release["draft"] or number is None:
        continue
    for asset in release["assets"]:
        if asset["state"] == "uploaded" and re.fullmatch(r"qiushi-engine-cli-linux-x64(?:-.*)?\.tgz", asset["name"]):
            packages.append((number, asset))
if not packages:
    sys.exit("No Linux x86-64 package is published.")
latest, package = max(packages, key=lambda item: (item[0], item[1]["created_at"]))
local = version(current)
# Only a replacement under the same tag needs the installation timestamp.
if latest > local:
    print(package["browser_download_url"])
elif latest == local:
    published = datetime.datetime.fromisoformat(package["created_at"]).timestamp()
    renamed = package["browser_download_url"] != url and any(
        number == local and asset["browser_download_url"] == url for number, asset in packages)
    if renamed or published > os.path.getmtime(installed):
        print(package["browser_download_url"])
' "$release" "$url" "$native"
}

install_origo() (
    mode=${1:-download}
    platform=$(uname -m)
    if [[ $(uname -s) != Linux || ( $platform != x86_64 && $mode != --from-source ) ]]; then
        echo 'The prebuilt release is for Linux x86-64. See the source build instructions.' >&2
        exit 1
    fi
    if [[ $mode != --npm && -e $entry && ! $entry -ef $native ]]; then
        echo "$entry already exists. Set PREFIX to use another directory." >&2
        exit 1
    fi
    mkdir -p "$prefix/share"
    # Several scripts can start the first local session at the same time.
    exec 8>>"$prefix/share/.origo-install.lock"
    flock 8
    if [[ $mode == --npm && $# == 1 && -x $native && -f $root/install.sh && ! $bundle/bin/origo -nt $native ]]; then
        exit 0
    fi
    stage=$(mktemp -d "$prefix/share/.origo-XXXXXXXX")
    trap 'rm -rf "$stage"' EXIT
    if [[ -d $root ]]; then
        [[ -f $native ]] || { echo "Installation directory in use: $root" >&2; exit 1; }
        exec 9>>"$root/.use.lock"
        flock -n 9 || { echo 'Qiushi Engine CLI is running. Finish active work and run qiushi service down before updating.' >&2; exit 1; }
    fi

    case "$mode" in
        --from-source)
            cd "$bundle"
            cargo build --release --locked --bins
            binaries="${CARGO_TARGET_DIR:-target}/release"
            packages=(./protocol/generated/python ./extensions ./sdk/python ./research)
            ;;
        --npm|download|--local)
            if [[ -n $bundle && -d $bundle/wheels && $# == 1 ]]; then
                cd "$bundle"
            else
                echo "Downloading Qiushi Engine CLI" >&2
                curl -fsSL "${2:-$url}" | tar -xz -C "$stage"
                cd "$stage/package"
            fi
            binaries=bin
            packages=(wheels/*.whl)
            ;;
        *) echo 'Usage: ./install.sh [--from-source]' >&2; exit 1 ;;
    esac

    next="$stage/runtime"
    mkdir -p "$next/bin"
    install -m 755 install.sh "$next/install.sh"
    for tool in origo aros-host aros-execution-supervisor aros-universe; do
        install -m 755 "$binaries/$tool" "$next/bin/$tool"
    done
    if [[ $mode == --npm ]]; then
        "$next/bin/origo" --version >/dev/null
    else
        "$next/bin/origo" --version
    fi
    "$next/bin/aros-host" --help >/dev/null
    if ! command -v uv >/dev/null; then
        curl -fsSL "https://github.com/astral-sh/uv/releases/latest/download/uv-$platform-unknown-linux-musl.tar.gz" |
            tar -xz -C "$stage" --strip-components=1 "uv-$platform-unknown-linux-musl/uv"
        export PATH="$stage:$PATH"
    fi
    uv venv --quiet --relocatable --python "${PYTHON:->=3.11,<3.15}" "$next/venv"
    python="$next/venv/bin/python"
    # uv interprets a literal # in a local package path as a URL fragment.
    # Give it the same files through a temporary path outside the install tree.
    if [[ $PWD == *'#'* || $(pwd -P) == *'#'* ]]; then
        alias_dir=$(mktemp -d /tmp/qiushi-XXXXXXXX)
        trap 'rm -rf "$stage" "$alias_dir"' EXIT
        ln -s "$PWD" "$alias_dir/source"
        for i in "${!packages[@]}"; do
            packages[$i]="$alias_dir/source/${packages[$i]}"
        done
    fi
    uv pip install --quiet --python "$python" "${packages[@]}" \
        "aros-research[tokenization,knowledge,knowledge-pdf,knowledge-epub]"
    stage_tokenizer "$python" "$next/python/tokenizer-cache" "$root/python/tokenizer-cache"

    if [[ -d $root ]]; then mv "$root" "$stage/previous"; fi
    if ! mv "$next" "$root"; then
        if [[ -d $stage/previous ]]; then mv "$stage/previous" "$root"; fi
        exit 1
    fi
    if [[ $mode != --npm ]]; then
        mkdir -p "$prefix/bin"
        ln -sfn "$native" "$entry"
        printf 'Start with %s\n' "$entry"
    fi
)

if [[ -z ${BASH_SOURCE[0]:-} ]]; then
    install_origo "${1:-download}"
elif [[ ${BASH_SOURCE[0]} == "$0" ]]; then
    if [[ ${1:-} == --update ]]; then
        mode=--npm
        if [[ $entry -ef $native || $prefix/bin/origo -ef $native ]]; then mode=download; fi
        latest=$(curl -fsSL https://api.github.com/repos/unknowncore-AI/qiushi-engine-cli/releases |
            select_update "$bundle/venv/bin/python")
        if [[ -z $latest ]]; then
            echo "Qiushi Engine CLI $release is up to date."
        else
            install_origo "$mode" "$latest"
            echo "Qiushi Engine CLI updated."
        fi
    elif [[ $# == 0 && -d $bundle/wheels ]]; then
        install_origo --local
    else
        install_origo "$@"
    fi
fi
