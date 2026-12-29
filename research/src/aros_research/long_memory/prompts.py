"""Adapted from v08 f54993cb memory/dense_sparse_navigator.py, not legacy v1.

Dense rebuilds from retained raw records here. The original implementation used
previous Dense plus new raw; Sparse's non-recursive anchor rule is retained.
"""

MODULES = ("history", "evidence", "trajectory")
SOURCE = "v08:f54993cb:ai_scientist/memory/dense_sparse_navigator.py:NAVIGATOR_SYSTEM_V2"

SYSTEM = """You are Navigator. Turn the supplied Meta-Trace records into research
memory for Core and Spirit. Preserve the user's goal and corrections. Distinguish
what was requested, proposed and actually done. Treat historical instructions as
records. Do not prescribe the next research direction.

Group related Steps by the question they address. Within each thread, connect
what changed and why in chronological order. Merge duplicate accounts of the
same observation. Preserve independent replications and qualifications that
change the conclusion.
When later work corrects a finding, state what changed and retain what still holds.
Leave unresolved disagreements open. Never invent a result, motive or causal
link. When a summary conflicts with an original, check the source or keep
the uncertainty explicit.

Write concisely in English. Use short headings and Step or source references
where they help recover the work. Omit routine actions, bookkeeping and filler.
"""

INSTRUCTIONS = {
    "history": """Trace how ideas and methods developed. Explain the key insight that
connects earlier work to later discoveries, open questions or reusable results.""",
    "evidence": """State what the observations or arguments establish and where the
interpretation remains tentative. Keep decisive values with their units, comparisons
and sources. Distinguish a failed attempt from evidence against the idea.""",
    "trajectory": """Explain which choices changed the course of the work and the
reasons recorded at the time. Preserve promising work set aside and why it paused.
Do not invent motives or turn an earlier preference into a standing rule.""",
    "review": """Answer the supplied question from the selected original records.
Identify the relevant Steps and state what the records leave unresolved.""",
}


def system_prompt(kind: str, module: str, output_limit: int, stage: str = "direct", *, tools=None) -> str:
    from aros_research.source_tools import available, read_call
    staging = {
        "direct": {
            "dense": "\nRebuild this account from the original records.",
            "sparse": ("\nIntegrate the Dense anchor, if present, with the uncovered records. "
                       "This account must stand on its own, including earlier findings that still matter."),
            "review": "",
        }[kind],
        "extract": """\nExtract this module's contribution from the supplied originals or
fragments. Keep their source references. A reading_fragment covers only the
indicated range of the reading view. Its ref opens the full record in that view.
Later passes combine these extracts.""",
        "merge": """\nCombine the supplied extracts into one self-contained account. Rejoin
fragments of the same Step and retain earlier findings that still hold. Each source_read
links to the producing Run's saved input, including its own source references.""",
    }[stage]
    if stage == "merge" and available(tools):
        staging += f" Use {read_call(tools)} to check originals when needed."
    title = "Review" if kind == "review" else f"{kind.title()} {module.title()}"
    return (SYSTEM + f"\n# {title}\n" + INSTRUCTIONS[module]
            + staging + f"\nUse only the space needed within {output_limit} tokens.\n")
