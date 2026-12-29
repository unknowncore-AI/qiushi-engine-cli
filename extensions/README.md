# Complete extension packages

Complete Desktop and CLI/Web releases include `aros_extensions` and its bundled
packages. Users do not install Python or this package separately. For source
development, install it with `python -m pip install ./extensions` from the
repository root, or add that directory to `PYTHONPATH`. It requires Python 3.11+
and PyYAML 6.0+ for safe Skill frontmatter parsing. The package owns files and installation revisions;
the shared Harness and execution services run tools and external agents.

## External sources

The product presents research **Environments** alongside **Skills**, **MCP** and
**Plugins**. Complete environments reuse plugin packages. MCP service controls
and research-source accounts retain their existing runtime and source owners;
these views do not create separate installations or connection stores.

The product's **Discover** view searches installed capabilities, bundled packages,
public repositories, subscribed team marketplaces and the official MCP Registry.
**Add from link** accepts a repository or package subdirectory, a marketplace
index, a complete release archive (`.zip`, `.tar.gz`, `.tgz`), or a remote MCP endpoint. Catalogs are subscribed once; selecting a package
imports its complete files through `ExtensionStore`. MCP connections use the same
runtime activation and OAuth/credential-reference controls as installed packages.

Default public sources include OpenAI, Hugging Face and Anthropic Skills, Claude's
official plugin directory, SeedEnv, IOP, Optics-Photonics-AI-Lab, and the MCP Registry.
Users can add their own sources.
GitHub discovery reads a page of published metadata without downloading the whole
repository; installation fetches the selected complete package. Switching between
categories preserves the current query and results.

### Research software

**Environments → Discover** includes EnvFoundry's [**SeedEnv**](https://github.com/EnvFoundry/SeedEnv),
[**IOP**](https://github.com/EnvFoundry/IOP), and
[**Optics-Photonics-AI-Lab**](https://github.com/EnvFoundry/Optics-Photonics-AI-Lab) by default, retaining existing source names and
subscriptions. Their catalogue cards are local;
browsing does not download or execute the software. Opening a card resolves the
publisher's current stable release, or an exact source revision for SeedEnv.
**Install and connect** downloads the selected
complete package, installs its Skills and MCP together, and activates the existing
MCP runtime. The same source operations serve Desktop, Web, CLI and Agent tools.

| Package | Installation and execution |
| --- | --- |
| SeedEnv | Export its complete plugin from the selected source using its own exporter. Scientific Basics and Scientific Writing are independently selectable; catalogue browsing and manuscript template copying do not install research software. |
| IOP | Deploy its published Windows/macOS/Linux x86_64 or ARM64 distribution, including Python and offline dependencies; alternatively reuse an existing interpreter, connect to a running IOP service, or use a laboratory over SSH. |
| Optics-Photonics-AI-Lab | Install its complete ResearchOS release, scientific catalogue, Skills and MCP implementation. Bind existing scientific software or prepare a solver through `prepare_environment` when needed. It does not require IOP. |

For Web or remote clients, “this host” is the research service's execution host,
not the browser's computer. IOP SSH mode requires a configured OpenSSH connection
and IOP installed on the remote host; it does not silently deploy onto that host.
Choose `existing` to reuse an IOP interpreter and laboratory data directory in
the same execution environment. Choose `remote` for a running service reachable
from that environment: provide its service origin and an `IOP_TOKEN` credential
reference (`env:NAME` or `connection:ID`). Its optional `iop_python` selects an
installed client; leaving it empty prepares the client runtime without creating
a laboratory. Updates retain the endpoint, client interpreter and credential
reference. A host-only loopback service needs a reachable service connection;
sharing its files with a container does not share its loopback network.
Managed deployments use `System/software/iop/<version>-<platform>`
and `System/state/iop/<package>` inside Research; Optics stores mutable scientific
state in `System/state/optics-photonics/<package>`. Environment packages and their contained
Skills and MCP services remain together under `System/env/<package>`.
SeedEnv's mutable software and preparation state use `System/software/seedenv`,
separate from its replaceable plugin. Updates preserve a configured `SEEDENV_HOME`.
The first-use setup and the installed environment page share SeedEnv's module
catalogue. Scientific Basics and Scientific Writing are recommended starting
points; users can change the selection, take only templates, or skip preparation.
The installed package supplies its guides and templates, including writing
examples, without maintaining a second product copy.

Preparation runs through the assigned execution backend. Compatible registered
environments are offered to SeedEnv for reuse; newly prepared interpreters and
toolchains enter the same environment registry used by research jobs. Results
distinguish software ready to use from registrations that still need attention.
Closing the page does not stop preparation. Reopening shows the original job,
and retrying its command identity does not repeat installation. Cancellation
uses that job's existing execution control.

`/v1/research/seedenv` exposes installed catalogue metadata, `plan` and `prepare`
requests, and results by `execution_id`. The Native Host owns execution and
registration completion, including recovery after restart. Preparation uses the
installed package revision and the user's persistent software directory;
the same registered environment can serve later Sessions in that research space.
The CLI uses the same requests:

```sh
aros exec environments seedenv catalog
aros exec environments seedenv plan scientific-python writing
aros exec environments seedenv prepare scientific-python writing --command-id prepare-science
aros exec environments seedenv status EXECUTION_ID
aros exec cancel EXECUTION_ID
```

Scientific tools can have separate environments,
native dependencies or commercial licences; installing the connector does not
install every solver or operate attached instruments.

An inspected release or source revision remains fixed for that installation; reopening its catalogue
card checks for the latest source. Old repository links and imported release packages
are recognized as the same environment. Updates use the selected installation's
current revision, preserve user edits and keep prior Run selections. Versioned
IOP runtimes are installed side by side; existing experiments and laboratory data
are not stopped or removed. Upgrading a connector retains its selected laboratory.
New managed laboratories request an available port; existing laboratory configuration
is preserved. Removing the plugin removes its connection, not the
independent laboratory service or scientific data.

Direct release links also work through **Add from link**, including GitHub
`releases/download/<tag>/<asset>` and `releases/latest/download/<asset>`. Use
the default IOP card for Runtime deployment: its generic Connect archive is a
connector generator, not a ready-to-install plugin.

```sh
aros session extensions search papers --kind skill
aros session extensions add https://github.com/huggingface/skills/tree/main/skills/huggingface-papers
aros session extensions add https://github.com/anthropics/skills
aros session extensions add https://learn.microsoft.com/api/mcp --activate
aros session extensions sources list
```

`aros_extensions.sources.ExtensionSources(store)` owns subscriptions, cached
metadata and selected source versions in the existing extension store. The
Research API, Agent `extensions` tool and CLI use its `source_search`,
`source_inspect`, `source_list`, `source_add`, `source_remove` and `source_install`
actions. Discovery returns bounded metadata; a Run still selects a complete
package version when it first reads a method. Removing a subscription leaves
installed packages and historical Run selections intact.

Standard Skills, portable plugin Skill/MCP contributions and MCP Registry
packages are usable through these paths. Host-specific hooks and UI contributions
are identified separately in the package detail. Repository catalogs search
published names and descriptions; Registry remote search follows its name search
API. Search results do not load every package body or tool definition into context.
Published display names, icons, publisher names and homepages are optional metadata;
missing artwork is represented by a category icon rather than an invented logo.

### Research environments

A research environment remains one ordinary `plugin` package. Its optional
`environment` declaration groups existing execution environment versions and
resource references. Skills and MCP services use the package's normal
declarations; they are not copied into a second registry.

Independent packages live at `System/skills/<name>`, `System/mcp/<name>` and
`System/plugins/<name>`. The registry, original version archives and Run selections
stay at `System/state/extensions`. Offline workspace preparation moves legacy
working directories and updates their installed location without changing content
or revision. Managed compatibility links retain old native script paths; fresh
workspaces create only the new locations. Migration locations and managed link
targets are recorded in the existing `.workspace-layout-v2` receipt. User edits,
untracked packages and external laboratory data retain their ownership.

```json
{
  "name": "optical-research",
  "display_name": "Optical research laboratory",
  "environment": {
    "execution_environments": [{"id": "optics", "version": "2", "backend_id": "laboratory"}],
    "resources": [
      {"kind": "data", "path": "workspace:///Knowledge/data/measurements"},
      {"kind": "knowledge", "ref": {"origin": "universe", "object_id": "methods", "version_id": "v2"},
       "scope": {"user_id": "researcher", "workspace_id": "laboratory"}}
    ]
  }
}
```

Resources keep their original ownership and location. They can carry a title,
description, workspace/node path, remote URI, or exact object reference and scope.
IOP projects its configured laboratory data home; SSH homes retain the remote
host as an `ssh://` URI. Optics-Photonics-AI-Lab projects the actual `OPTICS_HOME`.
These references do not imply that data was copied, an instrument was connected,
or a solver was installed. Old laboratory packages are recognized from their
retained publisher/source identity without modifying their manifests.

`discover`, `catalog` and `source_search` accept an optional `environment` boolean.
Filtering precedes pagination; omission keeps the original package view. An
environment can contain only resource/execution references, with no invented
Skill or MCP service. Installation, versions, updates and removal continue through
the same package owner.

For an actual research task, use the installed composition as follows:

1. Install or update the selected complete package through **Environments** or
   the existing extension API. Read its declared resource links and execution
   environment references; installing the package does not prepare every solver.
2. Find its methods with `extensions` action `catalog`, `kind="skill"` and relevant
   research keywords. Read the selected result's exact `ref.kind`, `ref.name` and
   `entrypoint` with action `read`. The first read retains that complete package
   version for the Run; scripts and references remain inside the same package.
3. If the package declares MCP services, enable them through its existing service
   controls. The Agent uses `mcp` actions `servers` and `discover` to find the
   relevant capability, `describe` for that capability's complete schema, then
   `request` to call it. A reference-only environment has no MCP service to enable.
4. For a local or remote calculation, match the composition's execution reference
   against the existing execution environment catalogue by `id`, `version` and
   optional `backend_id`. Pass the chosen `environment_ref` and `backend_id` to
   the normal execution tool. Missing software uses the existing preparation and
   registration flow; the environment's name alone does not select an interpreter.
5. Read Knowledge resources through the existing exact-version reader, retaining
   `origin`, `object_id`, `version_id` and the resource's scope. Read workspace data
   through file tools, and remote data through its declared connection. These
   operations do not copy originals or substitute a mutable latest version.

For example, an IOP measurement uses the installed laboratory Skill, the connected
IOP service's actual instrument catalogue, and the configured laboratory data
home. An optical simulation can use the Optics-Photonics-AI-Lab method and software
catalogue, then a separately prepared solver environment. Their results return
through the ordinary tool/job receipts and research files.

Installed package views expose `has_mcp_services` when the current manifest
determines whether it contributes services. `false` leaves installation, resource
reading, updates and removal available without offering a meaningless MCP
activation. It is package metadata, not another runtime state.

```python
from aros_extensions import ExtensionStore

store = ExtensionStore(user_extension_root)
receipt = store.install(
    selected_source_directory, kind="skill", name="method",
    operation_id="stable-installation-id", expected_revision=None,
)
# After an interruption, complete previously authorized installations:
store.recover()
store.close()
```

The product opens
`ExtensionStore(workspace / "System/state/extensions", working_root=workspace)`.
Metadata, journals and immutable versions stay in `root`; new working trees use
`working_root`. Omission preserves the standalone store layout. A separate
working root is the store's containing user/project workspace, not an arbitrary
host directory. New internal receipts mark `working_copy_base="workspace"`;
unmarked receipts retain their original store-relative path. Reads, replay,
recovery and upgrades preserve that location, including old prepared journals.

`kind` is `skill`, `mcp` or `plugin`. Local sources are explicitly selected directories,
not host/user home scans. All regular files, empty directories and permission
bits are retained, including scripts, references, schemas and templates. A Skill
requires `SKILL.md`; MCP requires `MCP.md`, `manifest.json` or `server.py`; a plugin
requires `plugin.json` or `manifest.json`. JSON manifests must be objects and
their optional name must match the installation name.

`validate_package(source, *, kind, name)` returns a complete manifest and digest
without executing package content. Symlinks, special files, obvious credential
paths and private keys are rejected, not silently omitted. Credential conventions
apply only to the package-root `manifest.json` and `plugin.json`: their top-level
credential fields and explicit `connection`, `connections`, `mcpServers` sections
must use environment references such as `${PROVIDER_KEY}` or
`{"env":"PROVIDER_KEY"}`. Other manifest metadata and arbitrary resource JSON are
not interpreted as credentials; token samples, algorithm data and test vectors
are retained byte-for-byte, even when fields are named `token` or `secret`.
Private-key and credential-path checks still apply to every file. These checks do
not claim to detect all secrets in arbitrary prose or binary files; explicit
source selection and the caller's asset boundary remain necessary. No host
credentials are read.

`install(source, *, kind, name, operation_id, expected_revision=None)` returns
the installed revision, whole-tree digest, file manifest, working path and
historical snapshot path. Updates require the previous receipt's revision and
an unchanged installed tree. User modifications, stale revisions and untracked
existing packages produce `PackageConflict` and preserve the user's files.
Repeated commands return their original receipt, without reinstalling over
later user edits. Upgrades use a new operation ID.

`adopt(*, kind, name, operation_id, expected_revision=None)` registers one
explicitly selected existing `System/skills/<name>`, `System/mcp/<name>`,
`System/plugins/<name>` or `System/env/<name>`
package in place. It captures
the complete validated tree into the same `.versions/` history and installation
catalog; it does not rename, replace or edit working files. No other directories
or configuration are imported. The existing credential/link checks apply to the
whole selected package; rejected files remain untouched, not silently omitted.
For an already registered package, use its current `expected_revision`, or call
`checkpoint(*, kind, name, operation_id, expected_revision)` explicitly.
Both preserve an older installation's recorded working location. MCP/plugin
execution registration is not part of either operation: activate the returned
revision through the existing MCP owner to use captured edits for future calls.
In-flight Tasks retain their previous archive and executable. A regular edit
already appears in live catalog/content reads without a checkpoint. Checkpoint
publishes an installed version; a Run can retain its selected content without
publishing it or changing the working copy.

The prepared archive is the command's fixed source cut. Recovery and replay use
that archive, even if the user continues editing afterwards; they do not capture
those later edits or change a Run's fixed revision. Use a new command to capture
further work. Reads outside a Run retain their existing live-edit meaning.
The Research adapter exposes the same two functions with `workspace_root` and
`command_id` in place of `operation_id`; the Main `extensions` tool accepts
`action="adopt"` or `action="checkpoint"` with `kind`, `name` and the revision.

`current(kind, name)` reads the latest receipt; `history(kind, name)` returns
receipts oldest first. `.versions/` contains separate full package snapshots;
edits to the installed working tree do not change those snapshots. Version
directories are repository-owned and should not be edited directly.

The installer records a durable preparation journal before a directory switch.
An interrupted switch is resumed by `recover(*, kind=None, name=None)` or the
next installation of that package. The portable two-rename switch can have a
brief missing-target interval; it is recoverable, not a claim of cross-platform
atomic directory exchange. It records a receipt only after the complete new
tree is visible. A pre-switch conflict discards preparation without changing the
working package. Package execution/registration and environment dependencies
remain with A's capability interface and the product/platform integration.

## Discovery and content reads

The same store provides JSON-serializable content operations:

```python
store.catalog(*, kind=None, offset=0, limit=20, query=None) -> dict
store.discover(*, kind=None, offset=0, limit=20) -> dict
store.list_files(kind, name, *, revision=None, path="", offset=0, limit=100, run_id=None) -> dict
store.read(kind, name, path, *, revision=None, offset=0, limit=65536,
           expected_token=None, run_id=None) -> dict
```

`ExtensionStore(root, read_only=True)` opens an existing catalog in SQLite
read-only mode, without directory initialization, schema DDL or journal-mode
changes. Use the default writable constructor for installation/recovery.
The service uses `create_working=False` when retaining a Run selection: only its
archive/metadata owner needs writes, including for a Run with an empty write scope.

The first actual Skill or plugin `read` for a trusted `run_id` fixes the complete
package, including scripts, references, templates, binary assets and contained
Skills. Uncheckpointed working edits are captured in `.versions`; an existing
archive with the same digest is reused. The choice is durable in `operations`
and survives concurrent first readers, lost replies and restart. It never updates
`installed`, the working tree or executable registrations. Catalog/discover do
not create a selection, and an unbound directory listing does not capture a tree.
Content preparation and archive verification run outside SQLite write
transactions. A process-safe package lock coordinates first readers of that
package; independent packages can prepare concurrently. Only publishing the
prepared operation and its binding takes short database write transactions.

Later implicit reads and directory listings use that Run's selected package.
An explicit `revision` always reads that archive without changing an existing
default. Responses retain `ref` for the actual bytes, add `run_ref` for the
default, and expose `current_ref` (the mutable working view) and
`current_base_revision` (the current installed head, or null after uninstall).
These fields do not assert that unscanned working files match an archive.
The returned archive token controls continuation; original live-preview tokens
are retained with the selection so a lost first reply can be retried safely.
New Runs see current edits when they first read. To use a newly published version
inside an existing Run, read its explicit revision and follow the returned ref.

`catalog` returns a lightweight index of installed packages and their capabilities,
not entrypoint bodies or executable tool schemas. Items include `ref`,
`base_revision`, `package_path`, `description`, `display_name`, `entrypoint`,
`token`, `capability_kind`, `capability_name`, `content_status` and `metadata_status`.
The installed name in `ref` is
the callable identity; a different frontmatter name is only `display_name`.
Missing descriptions stay null, never a guessed summary of the body. Skills use
`SKILL.md` frontmatter, parsed as YAML with folded/quoted values preserved. MCP
prefers `manifest.json`, then `MCP.md`, then `server.py`; plugins use `plugin.json`
or `manifest.json`. JSON contributes name/description and declared Skill locations,
not connection configuration. Scripts are not interpreted or executed.

`catalog(kind="skill")` includes independent Skills and Skills contained in
installed plugins. The plugin stays intact: a contained method has
`capability_kind="skill"`, `ref.kind="plugin"`, the plugin's installed name and
baseline revision, and an exact package-relative `entrypoint`. For example:

```json
{
  "capability_kind": "skill",
  "capability_name": "analysis",
  "ref": {"kind": "plugin", "name": "lab", "revision": null},
  "entrypoint": "skills/analysis/SKILL.md"
}
```

Read it with the returned `ref`, `entrypoint` and `token`; there is no separate
`skill/lab:analysis` installation or archive. Supporting files remain relative
to the plugin package. `catalog(kind="plugin")` continues to list plugin packages;
omitting `kind` includes packages followed by their contained methods. `discover`
retains its package-level behavior for installation and management interfaces.

Plugins expose `skills/<name>/SKILL.md` by convention. A plugin's selected root
`plugin.json` or `manifest.json` can also declare `skills` as a relative path,
an array of relative paths or objects with `path` or `entrypoint`, or a map from
names to those declarations. A declared path selects a Markdown file, a directory
containing `SKILL.md`, or a collection whose immediate child directories contain
`SKILL.md`. Leading `./` and trailing directory separators are accepted. Example:

```json
{"name":"lab","skills":["./skills/analysis",{"entrypoint":"methods/proof.md"},"reviews"]}
```

Declarations and conventional discovery are combined and deduplicated by the
package-relative entrypoint. The method's `capability_name` is derived from that
path and uses the full entrypoint when short names collide inside a plugin;
the exact package ref and entrypoint remain its identity. Frontmatter supplies
its optional display name and description.
An imported marketplace entry that selects specific Skills from the repository
root uses `"skill_discovery":"declared"` in its normalized manifest. Its catalog
loads only those declarations while retaining all original package resources.
No contained methods are copied into `System/skills/`, and catalog reads do not create new
installation records. New or edited methods in a working plugin appear on the
next catalog read; immutable package versions retain their original contents.

The index reads at most 64 KiB of entrypoint metadata and stops at the Markdown
frontmatter terminator. Plugin discovery lists only the conventional or explicitly
declared directories and their immediate children; it never walks package trees,
the whole research space, or support files.
`metadata_status` distinguishes `available`, `missing`, `invalid`, `too_large`
and `unavailable`; malformed/oversized metadata does not remove an installed
package or prevent its ordinary full content reads. Descriptions longer than
1024 characters and display names longer than 256 characters are projected with
`description_truncated` / `display_name_truncated`; originals remain unchanged.
`content_status="readable"` describes file access, not execution readiness.
Invalid or unavailable plugin declarations produce bounded catalog `issues`
while other methods remain discoverable. Conventional methods can still be found
when a manifest is malformed. Links and paths outside the package never supply
Skill metadata.

The index reflects current user edits: `ref.revision=null`, and `base_revision`
is the original installation baseline, not the version of the displayed summary.
Read the indexed entry using `read(**item["ref"], path=item["entrypoint"],
expected_token=item["token"])`; a concurrent edit produces a conflict. To select
the immutable original instead, explicitly pass `revision=base_revision` without
the working-copy token. Catalog reads do not snapshot or overwrite user edits.

Catalog pages are ordered by installed `(kind,name)`, with the package entry
before its methods sorted by entrypoint, and at most 100 entries per page with
no total catalog limit. Optional `query` matches all whitespace-separated terms,
case-insensitively, against installed names, method names, entrypoints, display
names and full parsed
descriptions **before** result pagination or display truncation. Search examines
entrypoint metadata across the selected installed packages, not only the first
page, and not Markdown bodies. `next_offset` continues the filtered results.
Untracked directories and other workspaces are not searched.

`discover` pages installed packages ordered by `(kind, name)`, optionally filtered
by kind. Each item contains `ref={kind,name,revision:null}`, `base_revision`,
`package_path`, `entrypoints`, `content_status` and `preview`. A readable preview
is a normal `read` result limited to 2048 bytes from the first entrypoint. Skill
frontmatter stays raw text; discovery does not attempt partial YAML parsing.
MCP/plugin manifests and scripts are not interpreted or run. Missing or pending
packages return `content_status="unavailable"` with an error, without suppressing
other packages. `readable` only describes content, never execution readiness.
Discovery reads the installation catalog and bounded entrypoints, not every
script, attachment or model asset. Untracked directories are not auto-imported.

`revision=None` reads the working package, including user edits and added files.
Its `base_revision` identifies the installation baseline, **not** a claim that
the working bytes still match that revision. Set `revision` to an installation
receipt's revision to read its complete historical snapshot. Revision lookup is
bound to `(kind,name)`; a revision is not a free filesystem path. Directory
listing returns actual immediate children with package-relative paths, kinds,
sizes and modes, so scripts, references, templates and nested resources remain
reachable. It does not replace a full package with its entrypoint text.

`read` returns `ref`, `base_revision`, `package_path`, file `path`, byte `offset`,
`size_bytes`, `token`, `next_offset`, exact `data_base64` and optional UTF-8 `text`.
Reads are bounded to 1 MiB; the default is 64 KiB. Valid UTF-8 pages end at a
complete codepoint when possible. Binary pages, offsets inside a codepoint, or
limits too short for a codepoint use `text=null`; base64 remains lossless.
Continue using the returned byte `next_offset` and `expected_token=token`.
The token detects file/revision changes without hashing a whole file per page;
it is an opaque stat-based continuation identity, not a persistent content hash.
An edit raises `PackageConflict` rather than concatenating mismatched pages.
`next_offset=null` ends every type of page. Catalog/directory offset pagination
is a live view, not a snapshot across concurrent installations or file additions.

The `extensions` model tool uses the same catalog and content owners. Model file
reads default to 8 KiB and return at most 32 KiB per page, including when a frozen
caller requests a larger page. Continue with `next_offset`; selected immutable
packages need only their exact ref and offset. Mutable unselected reads also
return a token for `expected_token`. Ordinary model reads omit installation
heads and duplicate paths; `discover` retains `base_revision` for explicit
package management. Reads and previews omit `data_base64` when `text` is a
string, including empty text. Binary and incomplete UTF-8 pages retain their
bytes. Store and product API responses keep their original fields and limits.

Paths are relative POSIX paths inside the selected package. Traversal, links,
special files and private credential/control paths are rejected. Missing or
unreadable content raises `PackageError`; changed/pending installations raise
`PackageConflict` (a `PackageError`). Reads never recover, install or rewrite
packages. An installer, not a content read, completes its pending journal.
On descriptor-capable platforms, each path component is opened relative to its
parent without following links, including during concurrent directory swaps.
Windows stdlib lacks that directory-handle API: reparse paths are rejected, but
host filesystem isolation must cover concurrent replacements on that platform.

## Product integration

The installed Research package exposes extension content through the Session API
and the existing `extensions` model tool. Product installation owns package
changes; Rust `aros-mcp` activates an exact installed MCP/plugin revision and owns
live connection/tool receipts. Shell/job execute selected scripts in their actual
workspace and environment. A readable Skill alone does not install dependencies
or advertise an active connector. All products use these same owners.

### Workspace adapter

`aros_research.extensions` binds the content API to one explicit, authorized
workspace. It never infers a workspace from an ID, searches parents or scans
other users. Its public functions are:

```python
extension_root(workspace_root) -> Path
extension_action(workspace_root, arguments) -> dict
install(workspace_root, source_path, *, kind, name, command_id,
        expected_revision=None) -> dict
discover(workspace_root, *, kind=None, offset=0, limit=20) -> dict
list_files(workspace_root, kind, name, *, revision=None, path="",
           offset=0, limit=100) -> dict
read(workspace_root, kind, name, path, *, revision=None, offset=0,
     limit=65536, expected_token=None) -> dict
handle_extension_call(workspace_root, call, *, run_id=None) -> ToolResult
```

The Main/support adapter supplies the Run identity from the actual RunSpec;
model arguments and the public content API cannot choose another Run's binding.
The product supplies the account or shared project's selected workspace after
resolving access at the Host. The workspace directory must exist. This adapter
does not choose user or project identity. New and migrated registry state lives
in `System/state/extensions/`. New working packages live at `System/skills/<name>`,
`System/mcp/<name>`, `System/plugins/<name>` and `System/env/<name>`; complete historical snapshots remain under
`System/state/extensions/.versions/<revision>`. Reads do not initialize a missing
store. Online requests continue using an existing legacy `Extensions` registry;
they do not move live state. CLI preparation/upgrade calls `migrate_workspace_store`
while the service is stopped. It relocates the single registry, journals,
archives and any legacy store-relative working packages together, preserving
receipt identities. A relative symlink or Windows junction keeps old `Extensions`
paths attached to that same store. Working package trees move into System once;
managed compatibility links retain their old native references.
Only this exact compatibility redirect is accepted; conflicting registries or
other symlink destinations are rejected with their contents preserved. New
installations do not create duplicate collection directories inside the metadata
store. The application still owns authorization of the explicit
workspace root, including deliberate access to shared material.

The adapter returns the actual `store_root` (`System/state/extensions` after
migration, or `Extensions` for an unmigrated online store), `relative_to="workspace"`, and
the actual `package_path` of the selected working copy or historical version.
It also adds `workspace_path` to readable file/directory entries and reads.
All these visible paths are relative to the workspace, with no host paths.
For example, `System/skills/method/scripts/check.py` is relative to the user
research root. Shell/job callers use the execution host's native root or a path
relative to the actual cwd, and pass Session input/output paths explicitly.
Prefer the discovered selected package path instead of reconstructing it.
The read/list `path` parameter remains package-relative, and results identify it
with `path_relative_to="package"`; directory entries use `relative_to="package"`
for their `path`. The underlying `aros_extensions.ExtensionStore` marks new
working views with `package_path_base="workspace"`; absent markers and version
views remain store-relative. The adapter removes this internal marker.
Historical paths select the historical package, not current edits.

Main and support agents find methods with `catalog(kind=skill, query=...)`, then
read the returned package ref and entrypoint. Independent `analysis` and plugin
method `lab:analysis` remain distinct. The first Skill/plugin read fixes the
complete package for that Run; later implicit reads and listings use that version
even after working-copy edits. `skill_context` remains an explicit discovery
helper, rather than a catalog injected into every new model context. Existing
saved contexts and historical package snapshots are not rewritten by discovery.

`aros_research.extensions` supplies the read-only content adapter. The actual
Main tool is assembled in `aros_research.extension_actions`: it adds bundled
catalog discovery, installation, activation, disable/unregister and uninstall to
the same `extensions` tool. Content reads use the adapter; package changes use
`ExtensionStore`; execution activation calls the Host's MCP registry.

The Research API and CLI use these same owners. Direct adapter installation
resolves relative `source_path` from the workspace; the Main tool resolves it
from the Run's research directory, with `workspace:///` for shared packages.
Selected sources must remain inside that workspace. The existing
`ExtensionStore.install` owns package validation, capture, revision checks,
recoverable installation and user-edit preservation; this adapter adds no installer
or execution mechanism. `command_id` maps directly to its `operation_id`. Replaying
an unchanged command returns the prior receipt even after the source was removed.

The installation receipt retains the revision, digest, complete file manifest and
timestamps. Its `path`/`package_path` and `version_path` are workspace-relative;
`files_relative_to="package"` identifies manifest
entry paths. Upgrades require `expected_revision`. A stale revision or modified
working package raises `PackageConflict` without overwriting user changes.


## Bundled scientific and writing packages

The release includes twelve standalone Skills, three MCP packages and two plugins under
`aros_extensions/bundled/`. Each user's Research service prepares five lightweight
starter methods before its workers start: `research-communication` for explaining
findings with their evidence and conditions, and `research-artifacts` for readable,
interactive local deliverables; and `research-operations` for using existing
execution environments and continuing jobs; `research-writing` for argument, structure and author voice; and `method-development` for retaining reusable methods and resources. Their short metadata enters the existing Skill
catalog; complete instructions and optional resources are read only when needed.
The artifacts method includes a dependency-free CSV explorer generator with series/range
controls, original cell text and explicit missing-value gaps. Its optional
`--discussion-prompt` action carries the current selection into the owning
conversation draft on a user click; the human edits and sends it normally. The same
selection remains available as text in an independently opened HTML file. A bilingual sampling explorer also connects parameter changes, curves, formulas and explanations without external dependencies.

Existing installations can update through Extensions → Bundled extensions → Update from bundled package, or the existing `install-bundle` CLI/API using the current `base_revision`. Startup leaves existing copies unchanged. New Run reads select the updated package; Runs that already read it retain that version.

Preparation uses ordinary package receipts. It preserves edited or user-owned
packages and does not reinstall a package the user removed. The same startup also prepares and activates `research-sources` (MCP) and
`research-library` and `research-data` (plugins), using the native registry and
selected research Python.
The source connector reads its endpoints from the single user-owned
`System/connections/research-sources.json`; absent configuration is initialized with
public Crossref and arXiv endpoints, without credentials. Existing configuration
is preserved. Initialization and tool discovery make no external requests.

The library plugin keeps its MCP server, rendering resources and contained Skill
in one complete package. It transforms structured records into reusable citation
and reading outputs through existing tools. Its files are not copied into `MCP`.
The data plugin reads CSV/TSV rows and SQLite datasets through its declared local
tools and carries its analysis method in the same package.
A disabled/unregistered connector stays disabled; removed packages stay removed.
Only a still-current original default installation is eligible for missing or
failed startup activation. Runtime state and errors remain in the native registry.
The optional `github` MCP package connects to the official hosted endpoint using a user-configured `GITHUB_TOKEN` or an existing connection reference. Installing it does not connect an account. Other bundled choices remain opt-in. Ordinary install operations do not activate
MCP; startup activation of these selected defaults is explicit. No Skill body is
put into every model request. The catalog's `requirements` field lists external
dependencies; a remote client need not carry scientific binaries.
Release-owned package IDs select content, never arbitrary host paths. Installation
continues through `ExtensionStore` with complete archives, user-edit protection,
revision checks and durable command receipts. Moving the product venv does not
change the logical installation source identity. Interpreter-generated bytecode
caches are excluded; source, scripts, templates, references and binary sample
assets are preserved. Renamed catalog IDs retain their old IDs as installation
aliases: new installs use the capability name, while existing installations,
frozen Run reads and retried commands retain their original package identities.

```sh
python -m aros_extensions bundled
python -m aros_extensions install-bundle browser-playwright \
  --workspace /your/workspace --command-id choose-browser-tools
```

The standalone command and product adapter return the same workspace-relative
`ExtensionInstallReceipt`, including `installed_at_ns`, `package_path`,
`version_path` and `files_relative_to`:

| Session endpoint | Operation |
| --- | --- |
| GET `/v1/research/sessions/{id}/extensions?action=bundled` | `{format:1,items:[{bundle_id,kind,name,version,title,description,requirements}]}` |
| POST same path | `{action:"install_bundle",bundle_id,command_id,expected_revision?}` → existing installation receipt |

`expected_revision` is the previous receipt's revision string; omit it or use
null for a first installation. Select the same package's current revision when
upgrading, and use a new command ID. Retrying the same command returns its prior
receipt and does not overwrite subsequent edits. Catalogue reads do not install
packages, run code, activate MCP or fetch dependencies.

| Bundle ID | Included capability | Task dependency |
| --- | --- | --- |
| `research-communication` | Explain findings, comparisons and handoffs from actual evidence | None; prepared for each user by default |
| `research-artifacts` | Interactive HTML/SVG methods and offline numeric CSV explorer | Included research Python for the optional generator; prepared by default |
| `research-operations` | Cross-platform execution, environment reuse and reusable methods | Built-in file, shell and job tools; task dependencies selected as needed |
| `research-writing` | Writing method for reports, papers, books and slides; English/Chinese TeX sources, bibliography assets and reference PDFs; PPTX builder, HTML/Beamer slide starters and page rendering | TeX engine, fonts and bibliography tools; python-pptx and LibreOffice for slides |
| `browser-playwright` | Browser preparation, page reading, locator actions and screenshots | Playwright, matching Chromium and OS browser libraries |
| `scientific-python` | Scientific method/library guidance and environment selection | Scientific libraries selected for the task |
| `math-physics` | Exact, symbolic, numerical, graph and SAT/SMT methods; Arb example | Relevant solver, compiler or computer algebra system |
| `lean-proof` | Lean/Mathlib probing, compilation and axiom reports | Lean, Lake and the selected Mathlib project |
| `research-release` | Repository scaffold, reproducibility templates and publication scripts | Git, configured account, Python and Bash for the selected scripts |
| `research-sources` (MCP) | DOI metadata and scholarly search through public Crossref/arXiv connections | Included research Python; network only for source requests |
| `research-library` (plugin) | Complete MCP transformer and contained Skill for source tables, citations and interactive HTML | Included research Python; local transformation |
| `research-data` (plugin) | CSV/TSV rows and SQLite queries with a contained analysis method | Included research Python; selected local datasets |
| `wolfram` (MCP) | Stdio server, `.wl` runner and symbolic examples | Python command on the MCP Host PATH and a separately installed, licensed Wolfram engine |

Installed Skills supply methods and scripts that the Agent reads and runs through
`shell`/`job` in the selected environment. MCP and plugin activation currently
executes the package's declared `mcpServers` contributions through the Rust MCP
runtime. Arbitrary plugin UI, Hook and Workflow execution is not provided by
this package manager. Installation, readable content and a running connector
are separate states shown by the existing content and runtime APIs.

The migrated packages preserve the source baseline v08 `f54993cb`,
`system/engine-v08/ai_scientist/config/templates`. The slide builder, starters
and page rendering now live in `research-writing/slides`; the former separate
presentation package and its report scripts are in the Git history. The old
application's test suite is not copied. Current writing assets are retained; superseded paper/report backups
remain in the baseline Git history. The old `qiushi-session-group`, Harness and
Codex launch templates belonged to the previous control runtime: their consumers
are the new Group/Agent Loop APIs, not duplicate bundled scheduling scripts.
Host status files, commercial binaries, credentials and deployment-specific
paths are excluded.

Use `environment-request.example.json` from the browser package, or
`research-writing/slides/environment-request.example.json` for slides, with the
product's environment preparation action. Fill the actual execution ID,
destination and selected interpreter as required by that interface. After the
Python environment is prepared, its interpreter runs
`browser-playwright/scripts/prepare_browser.py` to install and launch its matching
Chromium. This separate explicit step writes `browser-runtime.json`; it does not
run sudo or install OS libraries.
An explicitly selected existing browser is supported for local capture checks.
See the [Playwright browser documentation](https://playwright.dev/python/docs/browsers)
and the bundled Wolfram guide's official command references.

The installed-wheel check covers the supplied complete package trees,
hidden repository template assets, original installation replay, real local
Chromium interaction/screenshot/text and editable PPTX construction
without external model calls. `research/tests/test_bundled_extensions.py` exercises actual
Research API install/read/replay/user edits without starting a worker or model.
`crates/mcp/tests/bundled_wolfram.rs` activates the real packaged stdio server and
checks discovery/status, error propagation and retained archive integrity.
No Wolfram engine calculation, browser-profile access,
remote website, native PowerPoint or Windows/macOS execution is claimed by these
checks. To repeat the installed-wheel check in a prepared environment:

```sh
python -m pip wheel --no-deps --wheel-dir /tmp/aros-wheels ./extensions
python -m pip install /tmp/aros-wheels/aros_extensions-0.1.0-py3-none-any.whl
python extensions/tests/bundled_release.py
```

Use `AROS_BROWSER_EXECUTABLE` only when deliberately selecting a local Chromium.

`test_default_research_skills.py` checks per-user discovery, exact on-demand reads,
user edits/removal across preparation, and the installed CSV generator with
original data and missing values. The starter package was also read over the
actual Research service using a built wheel; its generated HTML was exercised
in Chromium at desktop and narrow widths without network or model calls.

