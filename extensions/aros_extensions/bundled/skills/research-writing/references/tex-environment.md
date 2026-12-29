# TeX environment and manuscript build

Use `job` with `action: "environments"` to select an existing TeX version on the
executor that owns the manuscript. Reuse that reference for subsequent builds.
The Skill includes templates; the TeX compiler, fonts and bibliography programs
belong to the selected environment.

If no registered version is suitable, check the relevant entries in the local
software catalog or a known TeX installation. Reuse its actual compiler paths
when it supports the manuscript's engine, packages and fonts. For repeated use,
prepare a `toolchain` with the actual absolute root and relative executable paths,
omit `preset`, and register the returned `environment_file`. Keep font and
configuration caches in the environment's writable scope; this route does not
modify the external installation. A missing package calls for resolving that
dependency, not automatically downloading another complete TeX distribution.

When no suitable installation can serve the manuscript, send
`environment-request.example.json` to `job`. The `research-tex` preset downloads
a fixed TinyTeX release for the execution host and installs the packages and
fonts used by the bundled English/Chinese templates.
It supplies LuaLaTeX, XeLaTeX, pdfLaTeX, latexmk and BibTeX. Windows uses the
distribution's own Perl; Linux and macOS need Perl on the execution host.
No installation or download runs at application startup.

The software is shared under `System/software/research-tex/`; downloaded archives
and Python wheels use `System/cache/environments/`. `cache_dir` may select another
workspace cache. Each environment destination contains its own versioned manifest,
not another TeX installation. Identical completed preset requests reuse that
destination. A changed request needs a new version and destination. Installation
records retain the release and actual package versions; running work keeps its
selected version. Existing completed installations also work with `no_index: true`.

Collect the preparation job and pass its returned `environment_file` to the
existing `environment_register` action, then use the template's engine.
The preset supplies writable `TEXMFVAR` and `TEXMFCACHE` directories. For a
separate TeX installation with font cache errors, check write access to those
directories on the machine running the build.

Build through `shell` or `job.start`, with the returned `environment_ref`, the
manuscript directory as `cwd`, and this argument array:

```json
["latexmk", "-lualatex", "-interaction=nonstopmode", "-halt-on-error", "-outdir=build", "main.tex"]
```

Use the actual entry file and the selected template's engine. latexmk handles
citations and additional passes; a failed build retains its log and source for a
targeted correction. Preview the PDF with the existing PDF/image reader. Deliver
the PDF together with `.tex`, `.bib` and the figures needed to rebuild it. Keep
compiler caches and intermediate files outside the delivered source set.

For a project without a build command, read `scripts/build_manuscript.py` from
this Skill and use its returned `file_path` as the script path. For example,
with that file copied to the working directory:

```sh
python build_manuscript.py manuscript/main.tex --output ../deliverables/report.pdf
```

Use the Session's actual delivery path. A failed build leaves an older PDF in
place. Check the build result and read the revised passage in the new output.
Run it with an absolute `--latexmk` from the prepared installation, or with that
TeX environment selected and a Python interpreter available on the executor.
`--engine xelatex` selects XeLaTeX; `--build-dir` selects the retained intermediate
directory. The runner never installs packages or rewrites manuscript sources.
