#!/bin/sh
# Installs sharp-search and its bot-check solver from the GitHub release, then registers the MCP
# server with Claude Code and Codex when they are installed. Safe to run again to update.
#
#   curl -fsSL https://github.com/hoveychen/sharp-search-rs/releases/latest/download/install.sh | sh
#
# SHARP_SEARCH_VERSION   a tag such as v0.1.0 (default: the latest release)
# SHARP_SEARCH_DIR       where to put the executables (default: ~/.local/bin)
# SHARP_SEARCH_NO_MCP=1  don't register the MCP server
set -eu

repo=hoveychen/sharp-search-rs
dir=${SHARP_SEARCH_DIR:-$HOME/.local/bin}
version=${SHARP_SEARCH_VERSION:-}

fail() { echo "sharp-search install: $*" >&2; exit 1; }

case "$(uname -s)" in
  Linux) os=unknown-linux-gnu ;;
  Darwin) os=apple-darwin ;;
  *) fail "unsupported OS $(uname -s); on Windows use install.ps1" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) fail "unsupported CPU $(uname -m)" ;;
esac
# A shell running under Rosetta reports x86_64 on Apple Silicon.
if [ "$os" = apple-darwin ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = 1 ]; then
  arch=aarch64
fi
target=$arch-$os

if [ -n "$version" ]; then
  base=https://github.com/$repo/releases/download/$version
else
  base=https://github.com/$repo/releases/latest/download
fi
name=sharp-search-$target

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "Downloading $name.tar.gz from $base"
curl -fsSL "$base/$name.tar.gz" -o "$tmp/$name.tar.gz" || fail "download failed: $base/$name.tar.gz"
curl -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS" || fail "download failed: $base/SHA256SUMS"

expected=$(grep " $name.tar.gz\$" "$tmp/SHA256SUMS" | cut -d' ' -f1)
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$tmp/$name.tar.gz" | cut -d' ' -f1)
else
  actual=$(shasum -a 256 "$tmp/$name.tar.gz" | cut -d' ' -f1)
fi
[ -n "$expected" ] && [ "$expected" = "$actual" ] || fail "checksum mismatch for $name.tar.gz"

tar xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$dir"
for file in sharp-search challenge; do
  # Remove first: overwriting a running executable in place gets it killed on macOS.
  rm -f "$dir/$file"
  cp "$tmp/$name/$file" "$dir/$file"
  chmod 755 "$dir/$file"
done
echo "Installed $dir/sharp-search and $dir/challenge"

if [ "${SHARP_SEARCH_NO_MCP:-}" != 1 ]; then
  if command -v claude >/dev/null 2>&1; then
    claude mcp remove -s user sharp-search >/dev/null 2>&1 || true
    claude mcp add -s user sharp-search -- "$dir/sharp-search" >/dev/null \
      && echo "Registered with Claude Code (user scope); new sessions get search and fetch"
  fi
  if command -v codex >/dev/null 2>&1; then
    codex mcp remove sharp-search >/dev/null 2>&1 || true
    codex mcp add sharp-search -- "$dir/sharp-search" >/dev/null \
      && echo "Registered with Codex"
  fi
fi

case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "Note: $dir is not on PATH (the MCP registration uses the full path, so it still works)" ;;
esac
