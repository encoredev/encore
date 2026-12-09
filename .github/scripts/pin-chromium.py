#!/usr/bin/env python3
"""Pins browser/chromium in components.toml to a Chrome for Testing release.

    python3 -I .github/scripts/pin-chromium.py            # the current Stable
    python3 -I .github/scripts/pin-chromium.py 157.0.8103.50

Downloads chrome-headless-shell for each platform Encore is released for into
a temporary directory (nothing in it is run), and prints the [browser.chromium]
table with each archive's SHA-256 and size, to replace the one in
components.toml.
"""

import hashlib
import json
import sys
import tempfile
import urllib.request
from pathlib import Path

INDEX = "https://googlechromelabs.github.io/chrome-for-testing/known-good-versions-with-downloads.json"
LATEST = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json"

# Encore's platform names, and Chrome for Testing's.
PLATFORMS = {
    "darwin-arm64": "mac-arm64",
    "darwin-amd64": "mac-x64",
    "linux-arm64": "linux-arm64",
    "linux-amd64": "linux64",
    "windows-amd64": "win64",
}


def fetch_json(url):
    with urllib.request.urlopen(url) as response:
        return json.load(response)


def downloads(version):
    if version is None:
        stable = fetch_json(LATEST)["channels"]["Stable"]
        return stable["version"], stable["downloads"]["chrome-headless-shell"]
    for entry in fetch_json(INDEX)["versions"]:
        if entry["version"] == version:
            return version, entry["downloads"].get("chrome-headless-shell", [])
    sys.exit(f"Chrome for Testing has no version {version}")


def main():
    version, available = downloads(sys.argv[1] if len(sys.argv) > 1 else None)
    urls = {d["platform"]: d["url"] for d in available}
    lines = [
        "[browser.chromium]",
        "# Chrome for Testing's chrome-headless-shell, downloaded from Google.",
        "# Re-pin with: python3 -I .github/scripts/pin-chromium.py",
        f'version = "{version}"',
        'description = "a headless Chromium (Chrome for Testing\'s chrome-headless-shell), '
        'for screenshots and browser tests"',
        "",
        "[browser.chromium.artifacts]",
    ]
    with tempfile.TemporaryDirectory() as tmp:
        for ours, theirs in PLATFORMS.items():
            url = urls.get(theirs)
            if url is None:
                print(f"# no chrome-headless-shell for {theirs}", file=sys.stderr)
                continue
            path = Path(tmp) / f"{theirs}.zip"
            print(f"downloading {url}", file=sys.stderr)
            urllib.request.urlretrieve(url, path)
            data = path.read_bytes()
            lines.append(
                f'{ours} = {{ sha256 = "{hashlib.sha256(data).hexdigest()}", size = {len(data)}, '
                f'format = "zip", strip = "chrome-headless-shell-{theirs}", url = "{url}" }}'
            )
    print("\n".join(lines))


if __name__ == "__main__":
    main()
