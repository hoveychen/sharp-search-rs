# sharp-search-rs

[![CI](https://github.com/hoveychen/sharp-search-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/hoveychen/sharp-search-rs/actions/workflows/ci.yml)

A Rust port of [sharp-search](https://github.com/Belluxx/sharp-search) by **Belluxx**: a minimal MCP
server that searches the web and fetches pages, passes bot checks, and needs no browser and no API
keys.

The original project is MIT licensed, Copyright (c) 2026 Belluxx. This port keeps that copyright
notice (see [LICENSE](LICENSE); the original license text is also kept verbatim in
[LICENSE.upstream](LICENSE.upstream)). The bot-check solver (`challenge/`) and the bot benchmark
(`tests/bots.py`) come from the original project.

It is not affiliated with or endorsed by the original author.

## What is the same

The same two tools (`search`, `fetch`) with the same names, descriptions, arguments and output, so
it is a drop-in replacement:

- **search** queries the default general engines directly from Rust and combines their results.
- **fetch** requests the page with Safari's TLS and HTTP/2 fingerprint and returns it as Markdown,
  split into chunks of 40,000 characters (later chunks are served from a small cache).
- **Bot checks**: challenge scripts run in [happy-dom](https://github.com/capricorn86/happy-dom),
  compiled by Deno into a binary that runs as a separate process with no file, process or network
  access plus a time and memory limit. No untrusted JavaScript ever runs inside the Rust process.
- **Fallbacks**: if a site blocks the Safari request, it is fetched again as the link previews of
  Slack and iMessage (`--no-fallbacks` turns that off).
- **Transports**: MCP over stdio (default) or streamable HTTP on port 8080 (`--http`).
- **SSRF protection**: fetch only connects to public IPs. The address is checked after DNS
  resolution and the connection is pinned to the checked IP, and every redirect hop is checked
  again, so it can't reach localhost or your LAN.

## What is different

- The server runs as a local Rust executable. Search and ordinary fetches require neither Docker,
  Python, nor a local SearXNG service. The TLS fingerprint comes from
  [wreq](https://github.com/0x676e67/wreq) (BoringSSL).
- `sharp-search fetch <url>` prints one fetch as JSON, which is handy for debugging and is what the
  bot benchmark uses.

## Install

Prebuilt executables for Linux (x86_64, arm64), macOS (Apple Silicon, Intel) and Windows (x86_64)
are attached to each [release](https://github.com/hoveychen/sharp-search-rs/releases), with the
bot-check solver next to the server. One command downloads the latest release, checks its SHA-256,
installs both executables, and registers the MCP server with Claude Code and Codex if they are
installed. Run it again to update.

macOS and Linux (installs to `~/.local/bin`):

```sh
curl -fsSL https://github.com/hoveychen/sharp-search-rs/releases/latest/download/install.sh | sh
```

Windows PowerShell (installs to `%LOCALAPPDATA%\Programs\sharp-search` and adds it to your PATH):

```powershell
irm https://github.com/hoveychen/sharp-search-rs/releases/latest/download/install.ps1 | iex
```

Neither needs a prompt answered, so an agent can run them as is. Options, as environment variables:
`SHARP_SEARCH_VERSION=v0.1.0` installs that release, `SHARP_SEARCH_DIR` picks the directory, and
`SHARP_SEARCH_NO_MCP=1` skips the MCP registration. New Claude Code and Codex sessions get the
`search` and `fetch` tools.

Releases are built by [.github/workflows/release.yml](.github/workflows/release.yml) when a `v*`
tag is pushed. On Windows the solver has the same 400 MB memory limit as on macOS, measured as
the process's private bytes.

## Build from source

Build prerequisites are Rust 1.90 or later, a C/C++ toolchain, CMake, Clang/libclang, Perl, Git
and [Deno](https://deno.com) (for the bot-check solver).

```sh
make native   # target/release/sharp-search, and the solver next to it as target/release/challenge
```

When installing the executable elsewhere, copy `challenge` next to it. The server looks for the
solver there (or at `$SHARP_SEARCH_CHALLENGE`). Without it, fetch still works but can't get past
JavaScript bot checks. On Linux the solver's
memory is capped with `RLIMIT_DATA`; macOS doesn't support that limit, so there the server kills
the solver once its memory footprint passes 400 MB.

Claude Code:

```sh
claude mcp add -s user sharp-search -- "$PWD/target/release/sharp-search"
```

Codex:

```sh
codex mcp add sharp-search -- "$PWD/target/release/sharp-search"
```

### HTTP

Run `./target/release/sharp-search --http` to serve `/mcp` on port 8080. The HTTP transport
has no authentication. Restrict access to the port at the network level.

## Tests

```sh
make test    # offline, with the solver cases when the solver is built (make challenge)
make check   # live MCP checks for stdio and HTTP
make bots    # Python test harness for pages that use bot detection
```

### Live search comparison

The baseline is the Rust server before the native search port, running the pinned SearXNG
image `2026.11.23-a7163d091`. Its resolved `general` engine list after applying this repository's
settings was Wikipedia, currency, Wikidata, DuckDuckGo, Google CSE, Lingva, Yahoo, DictZone and
MyMemory Translated. Google web and Bing web were disabled in the pinned defaults.

To regenerate the comparison, use an existing `sharp-search-rs:searxng-baseline` tag or build
the baseline from its historical source:

```sh
git archive 1dffdb5 | docker build --load -t sharp-search-rs:searxng-baseline -
cargo build --release --locked
python3 tests/search_smoke.py
```

The smoke test calls both servers through MCP with `limit: 20`, counts numbered result URLs,
and reports the number of shared URLs. Jaccard is the shared count divided by the number of
distinct URLs across both outputs. Answers and infoboxes have no numbered URLs. A run can
vary with upstream timeouts, bot checks and ranking. The smoke test fails if either backend
returns no URLs across the entire batch.

Measured on 2026-12-05 on the same Apple Silicon Mac and network. The Docker time for the
first query includes the SearXNG subprocess startup. The Rust executable was a release build.

| Query | Docker URLs | Rust URLs | Shared URLs | Jaccard | Docker s | Rust s |
|---|---:|---:|---:|---:|---:|---:|
| Rust programming language | 7 | 20 | 4 | 17% | 5.06 | 3.00 |
| Python programming language | 20 | 20 | 11 | 38% | 2.04 | 2.01 |
| Eiffel Tower | 20 | 20 | 14 | 54% | 1.49 | 3.00 |
| site:docs.rs serde | 20 | 20 | 14 | 54% | 3.02 | 3.00 |
| 10 usd to eur | 20 | 20 | 13 | 48% | 0.92 | 1.61 |

### Historical baseline against the original

Run on the same machine and network, the two images back to back (the original image built from
the upstream repository at the time of the port):

| Test | Original (Python) | This port (Rust) |
|---|--:|--:|
| `make test` (offline unit tests) | 34/34 | 34/34 |
| `make check` (end to end, both transports) | 13/13 | 13/13 |
| `make bots`, round 1 | 39/61 | 39/61 |
| `make bots`, round 2 | 39/61 | 39/61 |

In round 2 both failed on exactly the same sites; in round 1 they differed on one site each, which
is the usual run-to-run noise of live sites. The fingerprint seen by
[tls.peet.ws](https://tls.peet.ws/api/all) is identical: the same JA3, JA4 and PeetPrint, the same
HTTP/2 Akamai fingerprint, and the same request headers in the same order.

## Known differences

- **TLS library**: curl_cffi (curl-impersonate) is replaced by wreq's Safari 26 profile with the
  header values of curl_cffi's Safari 27 target. The fingerprints match today; if either library
  updates its Safari profile, they can drift apart.
- **Error messages** for failed connections are worded differently (for example `unexpected EOF`
  instead of curl's `SSL_connect: Connection closed abruptly`).
- The Rust search backend covers the nine engines above, their shortcuts, and the general, web
  and translation categories. The SearXNG plugin system and other engine shortcuts are outside
  this backend. `!!` shortcuts are rejected before issuing requests.
- Parser fixtures run offline via `make test`, alongside the existing MCP, fetch and SSRF
  tests. Engine parsers may need updates when upstream response formats change.
