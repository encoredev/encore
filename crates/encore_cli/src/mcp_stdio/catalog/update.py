"""Regenerate signed-out tool schemas: python3 update.py /path/to/encoredev/platform."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

here = Path(__file__).resolve().parent
platform = Path(sys.argv[1]).resolve()
package = Path("server/api/webapi")
with tempfile.TemporaryDirectory() as work:
    overlay = Path(work) / "overlay.json"
    overlay.write_text(json.dumps({"Replace": {
        str(platform / package / "unified_catalog_test.go"): str(here / "export_test.go.in")
    }}))
    output = Path(work) / "cloud_tools.json"
    # Build just the platform package and the exporter. Its integration test
    # harness provisions PostgreSQL, which schema generation does not use.
    package_dir = platform / package
    sources = subprocess.check_output(
        ["go", "list", "-json", "."], cwd=package_dir, text=True,
    )
    subprocess.run(
        ["go", "test", "-count=1", "-overlay", str(overlay),
         *json.loads(sources)["GoFiles"], "unified_catalog_test.go"],
        cwd=package_dir, env=dict(os.environ, ENCORE_MCP_CATALOG=str(output)), check=True,
    )
    tools = json.loads(output.read_text())
    lines = [json.dumps(tool, sort_keys=True, ensure_ascii=False, separators=(",", ":")) for tool in tools]
    (here.parent / "cloud_tools.json").write_text("[\n" + ",\n".join(lines) + "\n]\n")
