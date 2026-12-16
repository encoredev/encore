"""Measure exact SDK section retrieval for one CLI build. Usage: eval.py <binary> <results.json> [--holdout]"""

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path


def evaluate(exe, home):
    data = []
    holdout = "--holdout" in sys.argv
    cases = (
        Path(__file__)
        .with_name("holdout.tsv" if holdout else "queries.tsv")
        .read_text()
        .splitlines()
    )
    for line in cases:
        if not line or line.startswith("#"):
            continue
        *language, query, targets = line.split("\t")
        for lang in language or ("py", "go", "ts", "rs"):
            args = [exe, "docs", "search", query, "--lang", lang, "--json"]
            answer = subprocess.check_output(args, cwd=home, timeout=30, text=True)
            result = json.loads(answer)
            if (
                "ENCORE_DOCS_EVAL_INDEX" in os.environ
                and result["source"] != "evaluation"
            ):
                raise RuntimeError("Expected the evaluation index.")
            ids = [r["docs_get"]["section"] for r in result["results"]]
            expected = [lang + "/" + t for t in targets.split("|")]
            rank = next((i + 1 for i, t in enumerate(ids) if t in expected), 0)
            data.append(
                {
                    "query": query,
                    "lang": lang,
                    "rank": rank,
                    "ids": ids,
                    "source": result["source"],
                    "bytes": len(answer.encode()),
                }
            )
    return data


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="encore-docs-eval-") as home:
        os.environ.update(HOME=home, ENCORE_HOME=home, DISABLE_ENCORE_TELEMETRY="1")
        rows = evaluate(str(Path(sys.argv[1]).resolve()), home)
    with open(sys.argv[2], "x") as f:
        json.dump(rows, f, indent=2)
    print(
        "Queries:",
        len(rows),
        "Top 1:",
        sum(r["rank"] == 1 for r in rows),
        "Top 3:",
        sum(0 < r["rank"] <= 3 for r in rows),
    )
