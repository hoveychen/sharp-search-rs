# sharp-search-rs

[![CI](https://github.com/hoveychen/sharp-search-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/hoveychen/sharp-search-rs/actions/workflows/ci.yml)

A Rust port of [sharp-search](https://github.com/Belluxx/sharp-search) by **Belluxx**: a minimal MCP
server that searches the web and fetches pages, passes bot checks, and needs no browser and no API
keys.

The original project is MIT licensed, Copyright (c) 2026 Belluxx. This port keeps that copyright
notice (see [LICENSE](LICENSE); the original license text is also kept verbatim in
[LICENSE.upstream](LICENSE.upstream)). The bot-check solver (`challenge/`), the SearXNG settings
(`searxng/settings.yml`) and the end-to-end test scripts (`tests/check.sh`, `tests/bots.py`) are
taken unchanged from the original. All credit for the design goes to the original author; bugs in
the port are mine.

It is not affiliated with or endorsed by the original author.

## What is the same

The same two tools (`search`, `fetch`) with the same names, descriptions, arguments and output, so
it is a drop-in replacement:

- **search** asks a SearXNG instance that runs as a child process in the same container.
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

- The server is a single static Rust binary (musl) instead of Python. The TLS fingerprint comes from
  [wreq](https://github.com/0x676e67/wreq) (BoringSSL) instead of curl_cffi; see
  [Known differences](#known-differences).
- `sharp-search fetch <url>` prints one fetch as JSON, which is handy for debugging and is what the
  bot benchmark uses.

## Build

```sh
make build        # docker image sharp-search-rs
```

No image is published; build it locally.

## Install

Claude Code:

```sh
claude mcp add -s user sharp-search -- docker run -i --rm sharp-search-rs
```

Codex:

```sh
codex mcp add sharp-search -- docker run -i --rm sharp-search-rs
```

Over HTTP, bind the port to localhost only (the server has no authentication):

```sh
docker run -d --rm -p 127.0.0.1:8080:8080 sharp-search-rs --http
# MCP endpoint: http://127.0.0.1:8080/mcp
```

For extra hardening:

```sh
docker run -i --rm --read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges --memory 512m sharp-search-rs
```

## Tests

```sh
make test    # the original test.py, ported to Rust (tests/offline.rs), run with --network none
make check   # the original check.sh, unchanged: both transports against the live web
make bots    # the original bots.py, unchanged, driving the Rust fetcher: pages behind bot detection
```

### Results against the original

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
- `make test` runs the original `test.py` cases ported one to one to Rust; the one case that mocked
  Python's URL opener checks the generated search URL instead.
