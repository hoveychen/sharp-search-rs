"""Runs the original project's tests/bots.py (unchanged) against this server's fetch.

bots.py calls fetch.fetch(url); this module stands in for fetch.py and runs
`sharp-search fetch <url>`, which prints the page as JSON or exits with the error message.
"""

import json
import subprocess
import sys
import types

BINARY = "/app/sharp-search"


def fetch(url):
    done = subprocess.run([BINARY, "fetch", *sys.argv[1:], url], capture_output=True, timeout=120)
    if done.returncode != 0:
        raise Exception(done.stderr.decode(errors="replace").strip())
    return json.loads(done.stdout)


sys.modules["fetch"] = types.SimpleNamespace(fetch=fetch)

import bots  # noqa: E402

if __name__ == "__main__":
    bots.main()
