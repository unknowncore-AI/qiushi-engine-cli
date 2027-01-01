"""Focused runner behavior and opt-in compilation of the complete writing templates.

AROS_TEST_TEX=1 python -m unittest discover -s extensions/tests -p test_manuscript_build.py -v
Set AROS_TEST_TEX_OUTPUT to retain the actual projects, PDFs and logs for inspection.
"""
import base64
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SKILL = Path(__file__).resolve().parents[1] / "aros_extensions/bundled/skills/research-writing"
RUNNER = SKILL / "scripts/build_manuscript.py"
SPEC = importlib.util.spec_from_file_location("build_manuscript", RUNNER)
BUILDER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(BUILDER)


class ManuscriptBuildTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.project = self.root / "source with spaces"
        self.project.mkdir()
        self.source = self.project / "main.tex"
        self.source.write_text("original source", encoding="utf-8")
        self.build = self.root / "separate build"
        self.output = self.root / "deliverables/paper.pdf"

    def compile(self, returncode=0, pdf=True, target="main", reported=None):
        def run(command, *, cwd, env, stdout, **kwargs):
            self.assertEqual(cwd, self.project)
            self.assertEqual(env["PATH"].split(os.pathsep)[0], str(Path(sys.executable).parent))
            self.assertFalse(kwargs.get("shell", False))
            self.assertIn(f"-outdir={self.build.as_posix()}", command)
            self.assertIn("-xelatex", command)
            deps = next(arg.split("=", 1)[1] for arg in command if arg.startswith("-deps-out="))
            if target:
                path = self.build / f"{target}.pdf"
                Path(deps).write_text(f"# Dependencies\n{reported or path.as_posix()} :\\\n    ./main.tex\n")
                (self.build / f"{target}.log").write_text("retained TeX log", encoding="utf-8")
            (self.build / "main.aux").write_text("intermediate", encoding="utf-8")
            if pdf and target:
                path.write_bytes(b"%PDF-test")
            stdout.write("retained compiler output\n")
            return subprocess.CompletedProcess(command, returncode)
        return run

    def build_with(self, **kwargs):
        with patch.object(BUILDER.shutil, "which", return_value=sys.executable):
            return BUILDER.build_manuscript(self.source, build_dir=self.build, output=self.output,
                                            engine="xelatex", latexmk=sys.executable, **kwargs)

    def test_success_keeps_source_and_logs_and_delivers_only_pdf(self):
        with patch.object(BUILDER.subprocess, "run", side_effect=self.compile()):
            result = self.build_with()
        self.assertEqual(result["status"], "built")
        self.assertEqual(self.source.read_text(), "original source")
        self.assertEqual(list(self.project.iterdir()), [self.source])
        self.assertEqual(list(self.output.parent.iterdir()), [self.output])
        self.assertEqual(self.output.read_bytes(), b"%PDF-test")
        self.assertEqual(Path(result["log"]).read_text(), "retained TeX log")
        self.assertIn("retained compiler output", Path(result["transcript"]).read_text())

    def test_project_relative_target_names_the_actual_job_in_the_default_build(self):
        self.build = self.project / "build"
        run = self.compile(target="proof", reported="build/proof.pdf")
        with patch.object(BUILDER.subprocess, "run", side_effect=run):
            result = self.build_with()
        self.assertEqual(result["status"], "built")
        self.assertEqual(Path(result["log"]), self.build / "proof.log")
        self.assertEqual(self.output.read_bytes(), b"%PDF-test")

        self.output.write_bytes(b"previous delivery")
        run = self.compile(target="proof", reported="archive/proof.pdf")
        with patch.object(BUILDER.subprocess, "run", side_effect=run):
            result = self.build_with()
        self.assertEqual(result["status"], "failed")
        self.assertEqual(self.output.read_bytes(), b"previous delivery")

    def test_failure_retains_diagnostics_without_republishing_stale_pdf(self):
        self.output.parent.mkdir()
        self.output.write_bytes(b"previous delivery")
        with patch.object(BUILDER.subprocess, "run", side_effect=self.compile(returncode=12)):
            result = self.build_with()
        self.assertEqual((result["status"], result["returncode"]), ("failed", 12))
        self.assertNotIn("pdf", result)
        self.assertEqual(self.output.read_bytes(), b"previous delivery")
        self.assertTrue(Path(result["log"]).is_file())
        self.assertIn("retained compiler output", Path(result["transcript"]).read_text())

    def test_success_without_pdf_is_a_failure(self):
        with patch.object(BUILDER.subprocess, "run", side_effect=self.compile(pdf=False)):
            result = self.build_with()
        self.assertEqual((result["status"], result["returncode"]), ("failed", 1))
        self.assertFalse(self.output.exists())

    def test_missing_target_does_not_republish_a_previous_pdf(self):
        with patch.object(BUILDER.subprocess, "run", side_effect=self.compile()):
            self.build_with()
        self.output.write_bytes(b"previous delivery")
        with patch.object(BUILDER.subprocess, "run", side_effect=self.compile(target=None)):
            result = self.build_with()
        self.assertEqual((result["status"], result["returncode"]), ("failed", 1))
        self.assertEqual(self.output.read_bytes(), b"previous delivery")

    def test_failed_copy_keeps_readers_on_previous_complete_pdf(self):
        self.output.parent.mkdir()
        previous = b"%PDF-previous"
        self.output.write_bytes(previous)

        def interrupted_copy(source, target):
            Path(target).write_bytes(Path(source).read_bytes()[:4])
            raise OSError("No space left")

        with patch.object(BUILDER.subprocess, "run", side_effect=self.compile()), \
             patch.object(BUILDER.shutil, "copy2", side_effect=interrupted_copy):
            with self.assertRaisesRegex(OSError, "No space left"):
                self.build_with()
        self.assertEqual(self.output.read_bytes(), previous)
        self.assertEqual(list(self.output.parent.iterdir()), [self.output])
        self.assertEqual((self.build / "main.pdf").read_bytes(), b"%PDF-test")

    def test_invalid_paths_or_missing_tool_do_not_modify_the_project(self):
        with self.assertRaisesRegex(ValueError, "separate"):
            BUILDER.build_manuscript(self.source, build_dir=self.project)
        with self.assertRaisesRegex(ValueError, ".pdf"):
            BUILDER.build_manuscript(self.source, output=self.source)
        with self.assertRaisesRegex(FileNotFoundError, "latexmk"):
            BUILDER.build_manuscript(self.source, latexmk="no-such-latexmk-for-this-test")
        self.assertFalse(self.build.exists())
        self.assertEqual(list(self.project.iterdir()), [self.source])

    def test_cli_reports_missing_source_with_nonzero_exit(self):
        result = subprocess.run([sys.executable, str(RUNNER), str(self.root / "absent.tex")],
                                capture_output=True, text=True, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("entry file not found", json.loads(result.stdout)["error"])


@unittest.skipUnless(os.environ.get("AROS_TEST_TEX") == "1", "set AROS_TEST_TEX=1 for real TeX builds")
class ManuscriptCompilationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not shutil.which("latexmk"):
            raise unittest.SkipTest("latexmk must be installed")
        retained = os.environ.get("AROS_TEST_TEX_OUTPUT")
        if retained:
            cls.root = Path(retained).resolve()
            cls.root.mkdir(parents=True, exist_ok=True)
        else:
            temporary = tempfile.TemporaryDirectory(prefix="manuscript-build-")
            cls.addClassCleanup(temporary.cleanup)
            cls.root = Path(temporary.name)

    def build(self, name, source, engine="lualatex", assets=None):
        project = self.root / name / "source with spaces"
        project.mkdir(parents=True, exist_ok=True)
        main = project / "main.tex"
        main.write_bytes(source)
        expected = {"main.tex": source, **(assets or {})}
        for name_, content in (assets or {}).items():
            path = project / name_
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
        destination = self.root / name / "deliverables/paper.pdf"
        completed = subprocess.run(
            [sys.executable, str(RUNNER), str(main), "--engine", engine,
             "--build-dir", str(self.root / name / "build with spaces"),
             "--output", str(destination)],
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
        result = json.loads(completed.stdout)
        self.assertEqual(main.read_bytes(), source)
        self.assertEqual({path.relative_to(project).as_posix(): path.read_bytes()
                          for path in project.rglob("*") if path.is_file()}, expected)
        self.assertEqual(list(destination.parent.iterdir()), [destination])
        self.assertTrue(destination.read_bytes().startswith(b"%PDF-"))
        self.assertGreater(destination.stat().st_size, 1000)
        log = Path(result["log"]).read_text(encoding="utf-8", errors="replace")
        self.assertIn("Output written on", log)
        self.assertNotIn("Missing character: There is no", log)
        self.assertNotRegex(log, r"undefined references|Citation .+ undefined|Reference .+ undefined")
        if shutil.which("pdftotext"):
            text = subprocess.run(["pdftotext", str(destination), "-"],
                                  capture_output=True, check=True).stdout.decode("utf-8")
            self.assertTrue(text.strip())
            if name.endswith("_zh"):
                self.assertRegex(text, "[\u4e00-\u9fff]")
        print(f"\n{name} ({engine}): {destination}", flush=True)
        return result

    @unittest.skipUnless(shutil.which("lualatex"), "LuaLaTeX must be installed")
    def test_complete_bundled_templates(self):
        templates = sorted((SKILL / "templates").glob("template_*.tex"))
        self.assertEqual({template.stem for template in templates},
                         {f"template_{kind}_{language}"
                          for kind in ("report", "paper", "book", "supplementary")
                          for language in ("en", "zh")})
        for template in templates:
            with self.subTest(template=template.name):
                self.build(template.stem, template.read_bytes())

    @unittest.skipUnless(shutil.which("lualatex"), "LuaLaTeX must be installed")
    def test_alternate_styles_in_both_languages(self):
        root = SKILL / "templates"
        templates = sorted(root.glob("*/*.tex"))
        chinese = {p for p in templates if p.stem.endswith("_zh")}
        self.assertEqual(len(chinese), 7)
        self.assertEqual(set(templates) - chinese,
                         {p.with_name(p.name.replace("_zh.tex", "_en.tex")) for p in chinese})
        for template in templates:
            with self.subTest(template=str(template.relative_to(root))):
                self.build(f"{template.parent.name}_{template.stem}", template.read_bytes())

    @unittest.skipUnless(shutil.which("xelatex"), "XeLaTeX must be installed")
    def test_xelatex_chinese_template(self):
        self.build("xelatex_paper_zh", (SKILL / "templates/template_paper_zh.tex").read_bytes(),
                   engine="xelatex")

    @unittest.skipUnless(shutil.which("lualatex"), "LuaLaTeX must be installed")
    def test_default_build_directory_on_repeated_compilation(self):
        project = self.root / "existing project"
        project.mkdir(parents=True, exist_ok=True)
        main = project / "main.tex"
        main.write_bytes(br"\documentclass{article}\begin{document}Current\end{document}")
        (project / ".latexmkrc").write_text("$jobname = 'proof';\n")
        for _ in range(2):
            result = BUILDER.build_manuscript(main)
            self.assertEqual(result["status"], "built", result)
            self.assertEqual(Path(result["log"]), project / "build/proof.log")
            self.assertEqual(main.with_suffix(".pdf").read_bytes(), (project / "build/proof.pdf").read_bytes())

    @unittest.skipUnless(shutil.which("lualatex"), "LuaLaTeX must be installed")
    def test_existing_project_changed_its_pdf_name(self):
        name = "revised project"
        first = br"\documentclass{article}\begin{document}Initial\end{document}"
        result = self.build(name, first, assets={".latexmkrc": b"$jobname = 'main';\n"})
        previous = Path(result["pdf"]).read_bytes()
        revised = first.replace(b"Initial", br"Revised: \jobname")
        for _ in range(2):
            result = self.build(name, revised, assets={".latexmkrc": b"$jobname = 'proof';\n"})
            build = Path(result["build_dir"])
            self.assertEqual((build / "main.pdf").read_bytes(), previous)
            self.assertEqual(Path(result["log"]), build / "proof.log")
            self.assertEqual(Path(result["pdf"]).read_bytes(), (build / "proof.pdf").read_bytes())
            self.assertNotEqual(Path(result["pdf"]).read_bytes(), previous)

    @unittest.skipUnless(shutil.which("lualatex"), "LuaLaTeX must be installed")
    def test_relative_chapters_figures_and_bibliography(self):
        source = (SKILL / "templates/template_book_en.tex").read_bytes()
        source = source.replace(b"\n\\mainmatter\n", b"\n\\mainmatter\n\\include{chapters/result}\n")
        assets = {
            "chapters/result.tex": br"""\chapter{RebuildMarker}
Cross-file input and a citation~\cite{rebuild}. See Fig.~\ref{fig:external}.
\begin{figure}[htbp]
\centering\includegraphics[width=1cm]{figures/plot.png}
\caption{External asset}\label{fig:external}
\end{figure}
""",
            "refs.bib": br"""@article{rebuild,
  author = {Example, Alice}, title = {BibliographyMarker},
  journal = {Test Journal}, year = {2026}
}
""",
            "figures/plot.png": base64.b64decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4//8/AAX+Av4N70a4AAAAAElFTkSuQmCC"),
        }
        result = self.build("relative inputs \u4e2d\u6587", source, assets=assets)
        build = Path(result["build_dir"])
        self.assertTrue((build / "chapters/result.aux").is_file())
        self.assertIn("bibliographymarker", (build / "main.bbl").read_text().lower())
        self.assertIn("BibTeX", (build / "main.blg").read_text())


if __name__ == "__main__":
    unittest.main()
