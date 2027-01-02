<p align="center"><strong>From AI-assisted research to AI-led scientific discovery.</strong></p>

<p align="center">
  <img src="examples/cloaking.png" alt="Qiushi Engine CLI. An interactive calculation shows rays bending around a six-wavelength cylinder. Two shells give the same scattering width with different material requirements." width="100%">
</p>

<p align="center">
  <a href="#install">Install</a> &nbsp;·&nbsp;
  <a href="#explore-the-cloak">Cloaking study</a> &nbsp;·&nbsp;
  <a href="#start-a-study">First study</a> &nbsp;·&nbsp;
  <a href="#local-runtime">Storage and access</a> &nbsp;·&nbsp;
  <a href="#run-from-a-script">Automation</a> &nbsp;·&nbsp;
  <a href="#research-and-press">Research</a> &nbsp;·&nbsp;
  <a href="https://github.com/unknowncore-AI/qiushi-engine-cli/releases">Releases</a>
</p>

**Give Qiushi Engine CLI a research objective, directly or through another agent.** It leads the investigation, develops hypotheses, designs and runs experiments, and decides what to try next as the evidence changes.

## Install

```bash
npm install -g https://github.com/unknowncore-AI/qiushi-engine-cli/releases/download/v0.1.0-preview.42/qiushi-engine-cli-linux-x64.tgz
qiushi
```

Choose a model when prompted, or run `qiushi demo` to explore the example above without an API key. The first local session sets up Python. To connect to an existing service, run `qiushi --host URL`.

The Linux x86-64 package requires glibc 2.35 or later, OpenSSL 3, Bash, `curl`, `tar` and `flock`. You can also [build from source](#build-from-source).

<details>
<summary>Install without Node.js</summary>

The Bash installer places `qiushi` in `~/.local/bin`.

```bash
dir=$(mktemp -d)
curl -fsSL https://github.com/unknowncore-AI/qiushi-engine-cli/releases/download/v0.1.0-preview.42/qiushi-engine-cli-linux-x64.tgz | tar -xz -C "$dir"
"$dir/package/install.sh"
```

</details>

## Explore the cloak

**Can two cloaks scatter exactly the same amount of light yet require very different materials?** Run the calculation in your terminal.

```bash
qiushi demo
```

The conducting cylinder is six wavelengths across. In this ideal two-dimensional model, both shells reduce its scattering width from **12.841λ to 0.656λ**. The power map cuts peak azimuthal permeability by a factor of ten, but it pushes the electric permittivity ten times closer to zero at the inner wall.

Press **Space** to change the shell while keeping the same ray or field sample selected. Use **1–4** to switch between rays, total field, scattered field and angular scattering. **↑ ↓** move through samples, **[ ]** select a column, **g** opens the full research objective and **q** exits. If curves appear blank or subscripts are missing, press **b** to switch to simple plot characters. Press **b** again to restore the finer dot pattern.

The [numerical solver](examples/cloaking.py) runs locally. See the [derivation and assumptions](examples/cloaking-notes.md) for the ideal material model and the limits of the calculation.

## Start a study

**Discover a new physical principle for cloaking objects larger than five wavelengths.** The [full objective](examples/cloaking.md) calls for a survey, a derivation, numerical predictions, a two-column manuscript with supplemental material and a self-contained Chinese report. The calculation above gives the investigation a starting point.

Save the objective and the computed data to a new directory, then start autonomous research with a connected model.

```bash
qiushi demo --save study
qiushi --goal-file study/cloaking.md --briefing study/baseline
```

You can edit the brief before launch and add your LaTeX templates with `--briefing ./templates`. For your own study, run `qiushi` and paste the objective. **Alt+Enter** adds a line and **Enter** submits. Use `/goal-file goal.md` to read a file into the editor.

On a personal Host, **Workspace** shows where research files live. **Launch** shows the directory where you started the terminal command. For example, `--briefing ./templates` reads from Launch and copies the templates into the study in Workspace.

| How you start | What happens first |
| --- | --- |
| `qiushi` or `qiushi --goal-file goal.md` in a terminal | **Step 0 · Spirit** reads your objective and materials. You can discuss the problem while Spirit prepares the study and starts the research loop. |
| [`qiushi run`](#run-from-a-script), `--wait` or noninteractive input | **Step 1 · Direct** starts the first Core step. There is no preparation step to replay. |

Type `/` for commands, use ↑ and ↓ to choose, **Tab** to complete and **Esc** to return to the draft. From the shell, `qiushi -h` gives a short guide and `qiushi --help` lists every command.

Press **F6** or use `/trace` to inspect saved calls without leaving your draft. Select a call with **↑ ↓** and press **Enter** for its output or error. **← →** page through calls, **r** refreshes and **Esc** goes back. Use `/tool N` to read a specific call by number. Inspection never runs a tool again.

When the objective changes, **F2** shows where the current text first differs from the original. Use `/goal` to read both in full. In the full terminal workspace, `/revise` opens the current objective for editing. **Enter** saves, **Alt+Enter** inserts a line and **Esc** discards the edit. Editing does not send a chat message to the selected agent or resume a paused study. If another client changes the objective first, the terminal shows your unapplied text so you can reconcile the two.

### Use existing research material

Keep shared datasets and code in place. Reference each location the service can read, or copy local files into the session.

```bash
qiushi --goal-file goal.md \
  --reference workspace:///Knowledge/materials/optics \
  --reference /srv/optics/measurements \
  --briefing ./templates
```

| Material | How to include it |
| --- | --- |
| Shared directories and prior sessions | Pass a `workspace:///` URI to `--reference`. Run `qiushi capabilities` to list shared directories. |
| Server path, URL or connected service | Use `--reference` to attach the location to the opening message. Older services include it in the goal. |
| Knowledge and Universe | Use `--sources-file` for selected objects at their exact versions, including excerpt locations when available. |
| Files on this computer | Use `--briefing PATH` to copy a file or a directory’s contents before the study starts. The saved goal links to the copies. |

With `--host`, a path in a reference belongs to the execution machine. A reference transfers no bytes. In the editor, **Ctrl+O** adds material and `/remove N` drops a numbered attachment.

<details>
<summary>Combine source selections, folders and working instructions</summary>

```bash
qiushi knowledge query "scattering cancellation" --json > sources.json
qiushi --goal-file goal.md --instructions-file methods.md \
  --sources-file sources.json --briefing ./templates
```

Only the selected results are attached. Selections can also come from `qiushi universe find` or an array of `{ref, scope}` records. Repeat `--sources-file` to combine selections. Use `--sources-file -` to read from a pipe when the goal comes from a file or argument.

Repeat `--briefing` to copy files from several locations. Directories contribute their contents, preserving subdirectories. Each destination must be unique.

</details>

## Return to a study

```bash
qiushi status
qiushi sessions
qiushi resume
qiushi resume --pick
```

`status` and `resume` use the newest unarchived session. To find an earlier study, press **Ctrl+R** on the welcome screen or run `qiushi resume --pick`. Search by title, objective or ID, then press **Enter**. **Tab** loads older sessions. For a known ID, use `qiushi resume --session ID`.

`/exit` detaches from the session. Use `/pause` and `/resume` to control the research itself. Reconnecting to a paused study leaves it paused. When the prompt says **send & resume**, sending a message also requests continuation after delivery.

| In the session | Action |
| --- | --- |
| `/new` · `/switch` | Start another study or open the study picker. The previous session keeps its state. |
| `/to ` | Select Spirit, a Core agent or the default route with ↑ ↓ and Enter |
| `/trace` · `/tool N` | List saved calls across runs and inspect one outcome, including after reconnecting |
| **F6** | Inspect saved tool calls, arguments and results |
| **F5** · `/activity` | Expand or fold completed calls and file lists |
| **F2** · **F3** · **F4** | Open Trajectory, Files or Results |
| **0** in Trajectory | Revisit Spirit’s preparation when available. **Home** returns to the top of the trajectory. |
| **F1** or **Tab** · **Esc** | Find any view or return to the conversation |
| **←** **→** | Move between conversation, trajectory, observer, progress, files and results when the input is empty |
| **F7** · **F8** | Ask Copilot in a separate conversation or read research progress |
| **Ctrl+N** in Projects or Sessions | Create a project or start a study in the selected scope |
| **↑** **↓** · **Enter** | Select a directory or read a text file |
| **Backspace** · **r** | Go up a directory or refresh the view |
| **PgUp** · **PgDn** · **End** | Page through the conversation or return to live updates |
| **Ctrl+O** | Open commands without clearing the draft |

Open a result directly with `qiushi chat --session "$ID" --result scattering.csv`. Paths are relative to the study’s results directory.

In Files and Results, use PgDn at the bottom of a page to continue reading a large text file. PgUp at the top goes back. The terminal fetches up to 64 KiB per page and remembers byte offsets. If the file changes, press r to read it again from the beginning.

**Files** and **Results** plot complete CSV and TSV tables up to 64 KiB. For curves, put increasing x values in the first column and a series in each remaining column. For a field map, put `y/x` in the first cell and evenly spaced coordinates along the top and left edges. Leave masked cells empty. Press **[ ]** to select a series and **p** to see the data at the selected point. Press **b** for curves in fonts without Braille characters.

For CSV and TSV files, t switches between a table and the original text. Use [ and ] to scroll across columns. When a plot is available, p switches between the plot and its data. A truncated preview skips the last incomplete record in the table. Open the text to see the entire preview.

New trace folders use names like `Step_2` and `Spirit_3`. Open `Turn_1.md` to read a turn, F6 for tool details and F8 for progress. The current summary stays in `memory/Progress.md`. The service keeps earlier progress and the original inputs. Existing files stay at their old paths.

Chat shows the study ID and goal at the top. The bottom line keeps the current step and agent in view when space allows. Use /goal for the full objective and F2 for decisions, steps and exact usage. A plus sign marks a partial count. A dash means the service did not report that value.

Scroll with the wheel or PgUp and PgDn. At the top, scrolling further loads earlier messages. End returns to live updates. Complete paragraphs, code blocks and tables take shape as the reply arrives. Your own input stays literal.

A running call (›) updates in place. F5 expands groups of successful calls (✓) from the same run. Failures (!) and waits (…) stay visible. In F6, select a call and press Enter for its summary or I for the original arguments and result. Use ← and → for pages when available.

Press F1 or Tab, filter views in English or Chinese and press Enter. Esc takes you back. Each study keeps its main draft, recipient and Copilot draft while this client stays open.

Use F7 to ask Copilot a question separately from the main conversation. Ctrl+T stops only the current Copilot reply. You can type the next question while Copilot is sending. If delivery is uncertain, Ctrl+P in Observer switches between the unconfirmed question and the new draft. Retry the original unchanged to reuse its request ID. F8 shows the saved progress report. Press Enter there to ask a follow-up in Observer.

In Results, press s for files listed by committed steps. Use [ and ] to change steps, then Enter to open a file. For a snapshot, c switches between the saved version and the file at its current location. A missing snapshot stays missing even if the folder contains a file with the same name. Esc returns to the list, then to the folder.

On the welcome screen, use Ctrl+G for projects or Ctrl+R for recent studies. You can filter the list while it loads or press Esc to return to your draft. In a session, open Projects or Sessions from F1. Select a project before starting a study there. In All projects, Ctrl+N starts a study without a project. Creating projects and studies is available in personal workspaces.

In Chat and Copilot, ↑ and ↓ move between draft lines. At the first or last line they recall a previous input or restore your draft. Click the conversation to scroll it with ↑ and ↓. Click the editor, type or press Esc to resume editing.

Home and End move within the current line. Ctrl+Home and Ctrl+End move across the whole draft. Ctrl+W deletes the previous word. Ctrl+U and Ctrl+K delete up to the start or end of the line.

Open Knowledge or Extensions with F1. In Knowledge, prefix a search with `?` to find a passage. In personal studies you can also inspect Environments and Schedules. These views are read-only. At the last row press PgDn for more results. At the first row PgUp returns to the previous selection. Schedule filters apply to the displayed page, so you can continue even when it has no matches.

<details>
<summary>Inspect progress and answer questions</summary>

| What you need | Commands |
| --- | --- |
| Original and current objectives | `/goal` |
| Activity, steps and limits | `/study`, `/status`, `/steps 5`, `/budget` |
| Questions awaiting your input | `/decisions`, `/answer ID text` |
| Study files and deliverables | `/files`, `/results` |
| Read the saved progress overview and next steps | `/progress` |
| Files declared by the latest completed step or step 2 | `/outputs`, `/outputs 2` |
| Preview the first file listed for step 2, using the published snapshot when available | `/outputs 2 1` |
| Read the current file at the same session path, where available | `/outputs 2 1 current` |
| Outstanding calculations and execution IDs | `/jobs` |
| Earlier messages | `/history` |

Questions keep their numbers within a session. When a single question is open, type `/answer` and press **Tab** to fill in its number. A required decision pauses the study until you reply. Optional questions leave it running.

In chat, type `/choose 2` to answer a group one part at a time. Enter a displayed number, or comma-separated numbers when multiple choices are allowed. Add a note with `2: use ten samples` or give your own answer with `0: use the previous settings`. For parts without options, type your text directly. Use `/back` to revise an answer and `/send` to submit the reviewed group. **Esc** or `/cancel` inside the form discards the unsent answers and returns to your draft.

Reply from another terminal with `qiushi session answer 2 "use milliseconds" --session "$ID"`. Full question IDs from earlier versions still work.

For a group of questions, get the question IDs and option values from `qiushi session show "$ID" --json`. Send one entry per question. Use an option's value when present, even when two options share a label. A text-only entry is valid.

```sh
qiushi session answer 2 --session "$ID" --answers-file - <<'JSON'
[
  {"question_id":"detector","selected_options":["ir"],"text":"Use a two-second exposure."},
  {"question_id":"keep","selected_options":["raw","filtered"]}
]
JSON
```

Use a file path instead of `-` to read the array from disk. Plain-text answers stay plain text, including when they contain JSON.

In Chat and Copilot, ↑ and ↓ move within a multiline draft. At its first or last line they recall earlier messages or restore the draft. Ctrl+P and Ctrl+N include commands in Chat. Click the conversation to scroll with ↑ and ↓. Click the prompt, press Esc or start typing to edit again. The wheel and PgUp/PgDn work without changing the draft. End returns to the latest message. In Chat, start with `//` to send a literal leading slash. F5 expands grouped tools and long file lists. Type `/` for common commands, keep typing to filter and press Tab to complete. Use `/help` for the full list. For native terminal selection and scrollback, use `qiushi chat --session ID --inline`.

</details>

Use `qiushi exec show ID` to inspect a command listed by `/jobs`. To stop only that calculation, request `qiushi exec cancel ID` and check its final status. In the terminal UI, `/cancel` applies to the whole study.

To remove a token limit, use `qiushi session budget ID --max-total-tokens none`. The same command accepts `--max-steps none` for the study and `--loop-max-steps none` for an unfinished loop. Omitted limits stay unchanged.

## Run from a script

An agent can submit a research objective on standard input and follow the study as a stream of JSON events.

For an OpenAI-compatible endpoint, set `BASE_URL`, `MODEL` and `MODEL_API_KEY` in your environment. Save the connection once.

```bash
qiushi models connect custom --connection lab \
  --base-url "$BASE_URL" --model "$MODEL" --key-env MODEL_API_KEY
```

Saving a model connection leaves existing configuration waits in place.
For a blocked reply, `qiushi session wait "$SESSION_ID" --json` reports the
`run_id` and the `configuration_incomplete` error. If this is still the
current reply, open the session with `chat_command` and enter the
`retry_command` (`/retry`) after correcting the configuration. This retries
the selected reply only. Other sessions sharing the connection stay waiting.

If you have several connections, add `--connection lab`. Choose one command per study.

| Output | Command |
| --- | --- |
| Live event stream | `qiushi run - --jsonl < goal.md` |
| Closing text | `qiushi --goal-file goal.md --print > conclusion.md` |
| Outcome, last step, budget, answer, attached outputs and results directory | `qiushi run --goal-file goal.md --wait --json` |

`--jsonl` writes a session record with its `id`, one record per event and a final result. Save the last processed `event.seq`. After a disconnect, continue from that point without starting a second study.

```bash
qiushi session wait "$ID" --jsonl --after "$SEQ"
```

If a read fails while following a study, the command exits with a nonzero status. With `--jsonl` or `--json`, stderr carries a single `read_error` JSON object with the session `id`, `code`, `message`, `http_status` when available, and a `resume` command. Only `run` can confirm `start_accepted: true`. `session wait` leaves it null. For JSON Lines, `after` is the last event written, or the starting cursor if no event was written. Use your last processed sequence if it differs. An open chat reconnects automatically from its saved position.

To download a result as published, use `snapshot_id` and `snapshot_path` from the **same** entry in the final record's `outputs.files`. Set `SNAPSHOT_ID` and `SNAPSHOT_PATH` to those values.

```bash
qiushi files download --snapshot-id "$SNAPSHOT_ID" "$SNAPSHOT_PATH" result.csv
```

`files list`, `files read` and `files url` also accept `--snapshot-id`. Paths inside a snapshot start at its captured directory. Without a snapshot pair, use `path` without the flag to read the current workspace file, which may have changed.

The [Python SDK](sdk/README.md) reads publications by message ID and downloads their declared files, including replies from the initial discussion before any research step. Use `qiushi session history "$ID" --json` to find the original message.

<details>
<summary>Session state, budgets and shared projects</summary>

The CLI prints a continuation command if the connection drops. When there are no newer events, the result record still describes the current state.

`--print` and `--wait --json` follow scheduled report writing through completion. The JSON summary separates required `pending_decisions` from optional `open_inquiries`. Use `qiushi status "$ID" --json` to see why a study paused and `qiushi session budget "$ID" --max-steps N` to change its step limit.

When a message stops the current research loop, `session wait --json` reports `"outcome": "stopped"`, the stopping message ID and a null `answer`. It keeps any delivered files. The command exits with a nonzero status and `--print` leaves standard output empty. A subsequent loop can finish normally.

`session wait --json` reports the working directory in `working_directory` and the session’s delivery folder in `results_directory`. Either can be empty. Use `/files` to browse the session, `/outputs` to see files listed by a step, and `/history` for message attachments. A filename in a progress message alone does not publish a file.

A completed loop can end with a message, files alone, or neither. Plain `session wait` marks the closing publication in the conversation and shows it separately if it has scrolled out of view. In JSON and the final JSONL record, `publication_message_id` identifies the selected message when available. Its attachments stay with it. If it is a text reply and the step published a separate dataset, use `/outputs` for the dataset. An `unresolved_publication` means the referenced message could not be confirmed.

Use `--print` only to extract closing text. Without that text it exits nonzero and leaves standard output empty. Check `outcome` in the JSON summary before deciding to retry.

If the selected step lists no files, `/outputs` can point to the nearest earlier step that did. For instance, enter `/outputs 3` to list Step 3 and `/outputs 3 1` to preview its first file. When the study finishes without a closing answer or outputs, `session wait --json` can return `previous_files_step`. The files stay with the original step. Older services omit this hint.

When a step saves files, the service checks each declared path inside the snapshot. A missing entry, a directory or an unreadable file appears separately in `/outputs`. The remaining files keep their own download links. File numbers start at 1. For example, if the first declaration failed, `/outputs 1 1` can open the second declaration from Step 1. Files marked **current** are read from the live workspace. Older snapshots keep their original records.

In JSON, `outputs.files` and `outputs.file_errors` refer to the original `artifacts` list by zero-based `artifact_index`. A history client reading the messages endpoint can request `file_errors=1` to include these errors. Older services may omit them.

If `session wait --json` reports `needs_attention` with `error.code=handoff_error`, inspect `error.message`, `error.details.step_id` and `run_id`. Open the same session with the supplied `chat_command` and enter `/retry-step` to retry the handoff. The committed step stays in place. A new handoff can call the model and use tools again.

If the final step has no published answer, `session wait --json` keeps `answer` null. When available, `last_communication` gives the latest public update from that step’s Core or latest Spirit review, with its original message number. This can describe work in progress. Only a published answer goes to `--print`. If there is only an update, the error includes a command to read it from history. A handoff that explicitly attaches files to a prior message returns that message as the answer with its own files.

If the latest public message shares files outside a research step, `session wait --json` includes its `latest_publication.message_id` and `latest_publication.outputs`. Use that message ID to retrieve the files. This leaves the last completed answer and its own outputs together. A discussion can share files before research starts.

`--max-total-tokens` counts usage across runs in the same budget group. If earlier runs used 80,000 tokens, `qiushi session budget "$ID" --max-total-tokens 100000` leaves 20,000. Requests wait when their estimated input alone exceeds the remaining balance. Reply length and provider accounting can still take usage over the limit. The token budget cannot enforce a hard spending cap.

For a shared project, pass `--project-owner OWNER --shared-project PROJECT --model-file model.json`. The model configuration belongs to the project owner.

</details>

## Local runtime

Run `qiushi service status` to see **Data** and the workspace before starting work. With no instance recorded, the workspace shown is a default, not evidence of an earlier study. Check the selected directory and reconnect any detached storage before resuming. In a fresh installation, choose a different disk or restrict outside file access **before** the first study. Local research commands start the service on demand.

```text
Terminal on the client                         Research service
  --goal-file / --instructions-file  ──text──▶   Host and research worker
  --briefing                         ──copy──▶     ├─ Workspace  Sessions, Knowledge, System
  --reference                        ──path──▶     ├─ Data       settings, records, execution state
                                                    └─ Backend    runs programs where the data is accessible
```

Changing directories affects relative filenames you supply to the CLI. It does not select a different study or load a local AGENTS.md. Use `qiushi resume --session ID` to choose a study. Pass methods explicitly with `--instructions-file`. Session methods live in `trace/AGENTS.md` and apply to newly assembled contexts. Send a message to correct work already underway.

### Choose storage

The installed executable and Python environment stay in the installation prefix. Data defaults to `$XDG_STATE_HOME/origo-cli` when `XDG_STATE_HOME` is absolute, otherwise `~/.local/state/origo-cli`. New installations store files in `Research/` inside Data, or in `workspace/` on case-insensitive volumes to keep them separate from the service's `research/` directory. Upgrades keep existing storage and explicit paths. Run `qiushi service status` to find the active location.

```text
Research/
├── Knowledge/
├── Sessions/<id>/
│   ├── workspace/{briefing,resources,notes,scripts,data,figures,plans,drafts}/
│   ├── deliverables/
│   ├── trace/
│   ├── memory/
│   └── scaling/
├── System/
└── Universe/
```

F3 or `/files` opens the study root. `/files scripts` lists the scripts in the working directory. F4 opens the deliverables folder. Use `/outputs` to list the latest completed step’s files, even if the closing message had no attachments. Use `/outputs 2` for step 2 or `/history` for files attached to messages, including preparation before step 1. A snapshot path belongs to the snapshot ID above it. Current files can change.

To read a text result in chat, list its step with `/outputs 2` and enter `/outputs 2 1` for file 1. A **snapshot** shows the saved version. Where the path is available, use `/outputs 2 1 current` to open the current file separately. A **current** entry reads the live file. The preview shows up to 64 KiB of UTF-8 text. A missing snapshot returns an error even if a file still exists at the original path.

Opening an older study fills in missing standard work folders. If a file already uses one of those names, it stays in place. Move it to another name if you want the folder created the next time you open the study. A custom working directory keeps its own layout.

New studies use `trace/Step_0/` for preparation, `trace/Step_1/` onward for research and `trace/Activity/` for work outside a step. Older studies keep their existing paths, including `trace/Step-000001/` and `trace/Session/`.

Saving or revising a goal before work or discussion begins does not start an automatic Progress request. The first discussion or research activity can use the original goal and the revisions. Once work has started, changes can trigger new progress updates even when a research step is no longer running.

The study can show `idle` before its last trace files appear. If the service stops with exports pending, it resumes them on restart.

For a **new** service on a mounted data disk, substitute a writable directory on that disk. Use the same absolute `ORIGO_DATA_DIR` in every terminal that should attach to it.

```bash
export ORIGO_DATA_DIR="/mnt/lab/qiushi/state"
qiushi service access-support --workspace "/mnt/lab/qiushi/research" --json
qiushi service up --workspace "/mnt/lab/qiushi/research" --external-access read
qiushi service status
```

- `--data-dir` overrides `ORIGO_DATA_DIR` for one invocation. A relative override follows your terminal directory. Use the original absolute path to reopen data created by an older relative setting.
- The first start binds the workspace to its data directory. Later starts reuse it. For a second independent service, choose a separate pair. To resume the original, reconnect both locations.
- Before an offline backup, let independent jobs finish and stop the service. Keep Data and the whole Workspace together, including `System/`. The installed CLI remembers workspace identities under `$PREFIX/share/.origo-workspaces`. After upgrading, run `qiushi service status` with the original storage connected. If the disk is missing or the identity differs, reconnect it before restarting.

### Choose access and compute

`qiushi service access-support --json` reports supported filesystem modes and the saved choice. On a new personal service the default is `read_write`. Later starts retain the saved mode. To change it, finish any independent jobs, stop the service and use `qiushi service up --external-access MODE`.

| Mode | Local programs using a dataset outside the workspace |
| --- | --- |
| `none` | No general access to the dataset. Required system files and selected software remain available. Import selected inputs with `--briefing`. |
| `read` | Read data allowed by the service account. Write analysis outputs in the workspace. |
| `read_write` | Use the service account’s existing read and write permissions. Changes can affect the original dataset. |

These modes govern local filesystem access. A task can have a narrower write scope. Network settings, remote account permissions and container mounts are separate. A workspace URI names a file within the connected workspace. A reference gives its location without granting access or copying a large dataset.

```bash
qiushi exec backends
qiushi exec resources
qiushi --host "$SERVICE_URL" exec backends
```

The first two commands show execution locations and local pool capacity, reservations and queues. A reservation describes what the scheduler sets aside. Use the reported enforcement mode to interpret it. Only a configured backend can run a job on another machine or inside a container. Check that it can see the selected data. Installing a container engine or adding a disk alone does not register a backend.

To use an existing research service, set `SERVICE_URL` to its address and pass `--host "$SERVICE_URL"` as above, or set `ORIGO_HOST`. Client files still originate in this terminal. `service` and `update` manage the local installation. Run them on the machine that owns it without a Host override.

For a current file, paste its `workspace:///` link directly into `qiushi files download PATH DESTINATION` or use the workspace-relative path. Read commands decode links once and leave plain filenames unchanged. Use the published `snapshot_path` with `--snapshot-id` for a saved version. Write commands take a plain workspace-relative path. The source of an upload and the destination of a download are local to this computer. The local program access setting does not change which files these commands address.

### Update

Run `qiushi update` to check for published Linux packages, including updates within this preview. If the service is running, let active work finish and run `qiushi service down` before installing. Sessions and model connections stay in the data directory.

First start after an update can upgrade the research database. With the service stopped, back up the data directory, the full workspace and any external PostgreSQL database together. To go back to an older CLI, restore the matching pre-update backup.

To move service data without moving the workspace, stop the service and run `qiushi service relocate-state --destination ABSOLUTE_PATH`. Choose a new directory on the same filesystem outside both the workspace and the original data directory. Keep the links at the old location. Existing references, including the PostgreSQL catalog, use them. If interrupted, repeat the command with the same destination.

If an earlier installer reports that an older version is current after a reinstall, repeat the [install command](#install) once with the latest package. Starting with preview.12, updates compare published versions first. Reinstalling an older archive no longer hides a newer release. Existing installations keep the `origo` command. Both commands use the same workspace.

For a custom installation, use the same prefix as before, for example `PREFIX=/path/to/prefix qiushi update`. If an older installer reports a missing wheel and the path contains `#`, repeat the [install command](#install) using the new package and the original prefix. You can keep the same workspace and filenames.

### How a study runs

The CLI sends the objective and material references to the research service. The service persists the study before scheduling a discussion or starting a research loop. You can close the terminal and resume the same study later.

| Source | Responsibility |
| --- | --- |
| [crates/cli](crates/cli) | Terminal, scripts and the local service lifecycle |
| [sdk](sdk) and [the Python client](research/src/aros_research/results.py) | Read published messages and retrieve their files from an existing service |
| [research/src/aros_research](research/src/aros_research) | Spirit, the research loop, delegation, progress, memory and knowledge |
| [crates/host](crates/host) and [crates/harness](crates/harness) | HTTP requests, model turns, tool calls and recovery |
| [crates/execution](crates/execution) and [crates/storage](crates/storage) | Files and processes on the selected backend, SQLite and PostgreSQL access |
| [universe](universe) and [extensions](extensions) | Retained research materials and installed research tools |
| [protocol/schema.json](protocol/schema.json) | Shared data definitions. [The generator](tools/generate_protocol.py) generates Rust and Python bindings. Run `python3 tools/generate_protocol.py --check` to check them without rewriting files. |

For example, a model can read the current workbook by path or use a saved reference to check the version it saw in an earlier step. To inspect a worksheet from the terminal, run `qiushi files document PATH --sheet 'Trial 2' --json` with a path relative to the service workspace. Continue with `qiushi files document --cursor CURSOR --json` to read the next page of that same version.

### Build from source

Install a current stable Rust toolchain, a C compiler, `pkg-config` and OpenSSL development headers. From the repository root, run

```bash
./install.sh --from-source
~/.local/bin/qiushi
```

Research installs `tiktoken` by default. To reuse an existing `o200k_base` vocabulary during a source build, set `TIKTOKEN_CACHE_DIR` to its cache directory before running the installer. Without a prepared vocabulary, the installer downloads it once. The Linux package already includes it.

For noninteractive use, `qiushi demo --goal` prints the Markdown research objective and `qiushi demo --json` returns the computed values.

The Harness tests run real background jobs. On Linux, build the supervisor in the same checkout and point the tests at that executable.

```sh
cargo build --locked -p aros-execution --bin aros-execution-supervisor
supervisor_dir=$(cd "${CARGO_TARGET_DIR:-target}/debug" && pwd)
AROS_EXECUTION_SUPERVISOR="$supervisor_dir/aros-execution-supervisor" \
  cargo test --locked -p aros-harness --lib
```

## Reporting a problem

In a [GitHub issue](https://github.com/unknowncore-AI/qiushi-engine-cli/issues), include the CLI version, operating system, how you started the study and what you expected to see. A short example with synthetic data is often enough. For file problems, note whether you opened a saved snapshot or the current path. Remove keys, private paths, research data and identifying details from anything you share.

## Research and press

### Preprints

**Experimental optics** · [End-to-end autonomous scientific discovery on a real optical platform](https://arxiv.org/abs/2604.27092)<br>
Qiushi Engine proposed a bilinear optical interaction and tested it on a free-space optical bench. The study follows the system from an open question to a physical measurement.

**Discrete geometry** · [Large-Scale Autonomous Discovery of Kissing Number Constructions](https://arxiv.org/abs/2609.35051)<br>
How many identical spheres can touch a central sphere of the same size? Qiushi Engine found new sphere arrangements that raised the known lower bounds in 19 different dimensions, ranging from 25 to 55.

### In the press

- [South China Morning Post](https://www.scmp.com/news/china/science/article/3361370/chinese-ai-agent-outperforms-anthropics-claude-code-autonomous-research) · What ResearchClawBench measures in autonomous research · 21 July 2026
- [People’s Daily](https://www.peopleapp.com/column/30052672791-500007600599) · How Qiushi Engine pursued an open question on an optical bench · 16 July 2026
