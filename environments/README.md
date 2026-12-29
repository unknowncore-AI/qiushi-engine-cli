# Product and research environment recipes

Desktop releases include the Rust backend, Python interpreter, Research and
Extensions packages, Web resources and offline application dependencies. Install
one Desktop package and open it; first launch prepares and starts the local
research service. No separate Runtime download or system Python installation is
required. Standalone CLI/Web archives carry the same backend components.

`catalog.json` describes three usage profiles. Scientific tools depend on the
selected executor and task; they are prepared separately from the application's
own environment. The catalog does not report what is installed on a particular
computer or import a development host's environment or keys.

| Profile | Installed where | Required at runtime |
| --- | --- | --- |
| Remote client | User's device | Browser, target Desktop prerequisites, or CLI binary; no Python scientific stack |
| Local research | Host that owns the workspace | Complete Desktop installer or CLI/Web archive, including Python and application dependencies |
| Optional scientific Python | Executor used by a project | A selected immutable Python base and compatible project extensions |

HTML, PDF, DOCX, XLSX, PPTX and EPUB parsing dependencies are included in complete
releases. Git, Tesseract and its OCR languages, browser engines, TeX, scientific
libraries and licensed tools are selected when a task needs them. Bundled Skills
describe and use these tools; a Skill package does not install every dependency.

## Building and maintaining the product environment

Build Web/Desktop with the root `package-lock.json`; Node is a build dependency.
Build the Host, CLI and execution supervisor with
`cargo build --locked --release -p aros-host -p aros-cli` and
`cargo build --locked --release --bin aros-execution-supervisor`.
Keep `aros-execution-supervisor` (`.exe` on Windows) beside the Host/server;
managed Runtime installation records its absolute path for the common CLI.
Desktop prerequisites and bundled builds are described in
[the Desktop guide](../apps/desktop/README.md). Linux x86_64, Windows x86_64 and
macOS ARM64/x86_64 installation and native execution results are recorded against
their actual package revisions in the release manifest. These results do not
establish CUDA, Metal, MPI or other scientific capabilities on a user's executor.

The `research/pyproject.toml` package requires Python 3.11+. The release installer
uses its bundled interpreter and wheels to prepare a versioned product venv;
source developers can prepare that environment themselves. Scientific packages
use the task environment below. Updating Desktop prepares the selected backend
for its next start; an already running service retains its current version and
research state until restarted.

## Shared scientific base and project extension

Build the base once per interpreter/platform/ABI at its final location using a
project-approved dependency lock with exact versions and hashes. For example,
after creating that new base venv:

```sh
"$AROS_BASE_PYTHON" -m pip install --require-hashes -r "$AROS_BASE_LOCK"
```

Record the lock, interpreter build and base version, then make the installation
read-only through the deployment's filesystem ownership or mount mechanism.
Existing versions stay in place while tasks reference them. The product does
not silently upgrade this base. Large data, models and work files live outside
the environment and are separately versioned.

Create a new extension using the actual base interpreter, a readable copy of
the lock used to build it, and its version ID:

```sh
python3 environments/create_extension.py \
  --base-python "$AROS_BASE_PYTHON" \
  --base-lock "$AROS_BASE_LOCK" \
  --base-id "$AROS_BASE_VERSION" \
  --destination "$AROS_PROJECT_EXTENSION"
```

The script creates a venv at the final destination and adds the selected base's
site-packages after project packages. A venv made from another venv does not
automatically inherit its packages; `--system-site-packages` alone does not
solve that. The script preserves the original base executable path instead of
resolving its symlink to a different interpreter.

Use the emitted extension interpreter for `python -m ...` and compatible package
installs. `bin/python` is used on POSIX, `Scripts/python.exe` on Windows. The
extension's `aros-environment.json` records the declared base ID, lock digest,
interpreter version, platform and ABI. It records the supplied build lock; it
does not certify that an externally modified base still matches that lock.
The helper installs no scientific package, changes no shared base permissions,
and refuses existing destinations or destinations inside the base. A failed
creation leaves its new directory for inspection; use a fresh destination when
retrying.

Resolve extension dependencies against the selected base and retain the full
extension lock. Replacing incompatible scientific dependencies requires a new
independent environment. Product runtime changes, model training and runtime
self-modification are outside this recipe. Rebuild environments at their final
target paths; venvs and native wheels are not portable directories to copy
between platforms. Python package sharing is not OS sandboxing.

The focused Linux check creates disposable stdlib-only venvs, verifies real
cross-environment imports and project isolation, and checks refusal to modify
an existing/base environment. It downloads nothing:

```sh
python3 -m unittest discover -s environments/tests -v
```

## Installed preparation CLI

The installed research package exposes the same creation implementation:

```sh
python -m aros_research.environments --request-file private-request.json
```

Without `--request-file`, it reads one JSON object from stdin. Required fields
are `id`, `version`, `destination`, and `base_python`. Optional fields are:

```json
{
  "shared_base": {"id": "science-base-1", "lock_path": "/absolute/base.lock"},
  "requirements": ["package==1.0"],
  "requirements_files": [],
  "no_index": false,
  "find_links": []
}
```

Omitting `shared_base` creates an isolated venv, even when `base_python` belongs
to another venv. Its format-1 receipt kind is `python-environment`; only an
actual shared-base extension uses `python-project-extension`. Both retain the
source interpreter, actual Python version, implementation, ABI and platform.
Relative paths use the execution Job's working directory. Native Windows uses
`Scripts/python.exe`; interpreter symlinks are never resolved to system Python.

Dependencies are installed only in the new environment. No package stack or pip
upgrade is selected automatically. Index/auth/certificate configuration can be
passed in the Job's pip environment variables; pip config files and variables
that redirect installation outside the destination are not used. Credentials
are not copied into the receipt. Requirements files are interpreted by pip.

Success writes only the Rust `EnvironmentConfig` JSON to stdout and also saves
it as `destination/environment-config.json`. Its exact fields are `kind` (the
value `python`), `id`, `version`, `backend_id` (the value `local`), `receipt_path`,
`receipt_sha256`, `python_sha256`, `lock_path`, and `lock_sha256`. Paths are
absolute and digests hash actual file bytes. `aros-environment.json` records
provenance; `requirements.lock` is the actual effective `pip freeze --all`,
including visible shared packages and local overrides. This inventory is not
a wheel-hash lock or certification of an externally modified shared base.

Diagnostics go to stderr. Failure exits nonzero without publishing a Config;
the new directory and execution Job diagnostics remain available. Existing
destinations are never overwritten or removed. Rust owns Job lifecycle and
cancellation; the host owns registration. Python callers can use
`aros_research.environments.prepare_environment(request)` to obtain the same
definition. The module requires no new Python dependency.

The focused research test also builds/installs a research wheel into a temporary
venv and runs its installed module, using local fixture wheels only:

```sh
PYTHONPATH=research/src python3 -m unittest discover -s research/tests -p test_environments.py -v
```


## Optional browser and writing recipes

The release's included `aros-extensions` package carries the selectable
`browser-playwright` bundle and, inside the default `research-writing` bundle,
the slide tools. Their scripts, assets and `environment-request.example.json`
files are installed through the product's bundled-extension catalog. Prepare these requirements in a new scientific venv,
not the product research-service environment. Browser preparation then uses that
venv's `prepare_browser.py` to install a matching Chromium, launch a local page
and record `browser-runtime.json`. OS libraries, TeX, LibreOffice/PowerPoint and
commercial Wolfram installations remain explicitly selected external tools.
See [bundled packages](../extensions/README.md#bundled-scientific-and-writing-packages)
for the existing API/installation path and measured capability boundaries.
