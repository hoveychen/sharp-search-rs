#!/usr/bin/env python3
"""Compare the first page of live MCP search from the old Docker image and native Rust."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import re
import select
import subprocess
import sys
import time

QUERIES = (
    "Rust programming language",
    "Python programming language",
    "Eiffel Tower",
    "site:docs.rs serde",
    "10 usd to eur",
)
HITS = re.compile(r"^\d+\. [^\n]+\n   (https?://\S+)$", re.MULTILINE)


def search(command, queries):
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
        responses = []
        try:
            def request(request_id, method, params):
                message = {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}
                process.stdin.write(json.dumps(message).encode() + b"\n")
                process.stdin.flush()
                if not select.select([process.stdout], [], [], 45)[0]:
                    raise RuntimeError(f"{command[0]} timed out on {method}")
                line = process.stdout.readline()
                if not line:
                    raise RuntimeError(f"{command[0]} closed the MCP connection")
                reply = json.loads(line)
                if reply.get("id") != request_id or "error" in reply:
                    raise RuntimeError(f"Unexpected MCP reply: {reply}")
                return reply["result"]

            request(0, "initialize", {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "search-smoke", "version": "1"},
            })
            process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
            for index, query in enumerate(queries, 1):
                started = time.monotonic()
                result = request(index, "tools/call", {
                    "name": "search",
                    "arguments": {"query": query, "limit": 20},
                })
                text = result["content"][0]["text"]
                if result.get("isError"):
                    raise RuntimeError(f"{query}: {text}")
                hits = HITS.findall(text)
                responses.append((hits, time.monotonic() - started, text.splitlines()[0]))
        finally:
            process.stdin.close()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
    return responses


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-image", default="sharp-search-rs:searxng-baseline")
    parser.add_argument("--native", default="./target/release/sharp-search")
    parser.add_argument("queries", nargs="*")
    args = parser.parse_args()
    queries = args.queries or QUERIES

    with ThreadPoolExecutor(max_workers=2) as pool:
        old = pool.submit(search, ["docker", "run", "--pull=never", "--rm", "-i", args.baseline_image], queries)
        new = pool.submit(search, [args.native], queries)
        old, new = old.result(), new.result()

    print("| Query | Docker URLs | Rust URLs | Shared URLs | Jaccard | Docker s | Rust s |")
    print("|---|---:|---:|---:|---:|---:|---:|")
    for query, (before, old_time, _), (after, new_time, _) in zip(queries, old, new):
        left, right = set(before), set(after)
        union = left | right
        shared = len(left & right)
        similarity = f"{shared / len(union):.0%}" if union else "—"
        print(f"| {query.replace('|', '&#124;')} | {len(before)} | {len(after)} | {shared} | {similarity} | {old_time:.2f} | {new_time:.2f} |")

    for label, responses in (("Docker", old), ("Rust", new)):
        for query, (hits, _, first_line) in zip(queries, responses):
            if not hits:
                print(f"{label} {query!r}: {first_line}", file=sys.stderr)
        if not any(hits for hits, _, _ in responses):
            raise SystemExit(f"{label} returned zero URLs across all queries")


if __name__ == "__main__":
    main()
