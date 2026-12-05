# The bot-check solver, from the original project: happy-dom compiled by Deno into a binary that
# runs with no permissions except two env vars.
FROM --platform=$BUILDPLATFORM denoland/deno:2.9.8 AS challenge
ARG TARGETARCH
WORKDIR /build
COPY challenge/package.json challenge/deno.lock challenge/challenge.mjs ./
RUN case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-gnu ;; \
      arm64) target=aarch64-unknown-linux-gnu ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && deno install --frozen \
 && deno compile --frozen --no-prompt --target "$target" --allow-env=WS_NO_BUFFER_UTIL,WS_NO_UTF_8_VALIDATE --output challenge challenge.mjs

# The server, as a static musl binary. BoringSSL, which gives it a browser's TLS fingerprint, needs
# cmake, a C++ compiler, libclang for its bindings and git for its patches.
FROM rust:1.90-alpine AS build
RUN for i in 1 2 3 4 5; do apk add --no-cache musl-dev g++ make cmake perl clang-dev linux-headers && break; sleep 5; done \
 && apk info -e musl-dev g++ make cmake perl clang-dev linux-headers >/dev/null
# btls-sys applies its BoringSSL patches with git.
RUN apk add --no-cache git
# Build scripts must load libclang at runtime, which a static musl executable can't do. With an
# explicit --target, cargo compiles host artifacts (build scripts, proc macros) without --target,
# so this wrapper links only those dynamically; the server itself stays static.
RUN printf '%s\n' '#!/bin/sh' 'case " $* " in *" --target "*) exec "$@" ;; esac' 'exec "$@" -C target-feature=-crt-static' > /usr/local/bin/host-dynamic \
 && chmod +x /usr/local/bin/host-dynamic
ENV RUSTC_WRAPPER=/usr/local/bin/host-dynamic
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY tests tests
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,id=sharp-search-rs-target,target=/build/target \
    target="$(uname -m)-unknown-linux-musl" \
 && cargo build --release --locked --target "$target" \
 && cargo test --release --locked --target "$target" --lib --test offline --no-run --message-format=json > /tmp/test-artifacts.json \
 && mkdir -p /out \
 && cp "target/$target/release/sharp-search" /out/ \
 && cp "$(sed -n 's|.*"executable":"\([^"]*/offline-[^"]*\)".*|\1|p' /tmp/test-artifacts.json)" /out/offline-tests \
 && cp "$(sed -n 's|.*"executable":"\([^"]*/sharp_search-[^"]*\)".*|\1|p' /tmp/test-artifacts.json)" /out/search-tests

FROM searxng/searxng:2026.11.23-a7163d091 AS runtime
LABEL org.opencontainers.image.source="https://github.com/hoveychen/sharp-search-rs"
COPY --from=challenge /build/challenge /app/challenge
COPY --chown=searxng:searxng searxng/settings.yml /etc/searxng/settings.yml
COPY --from=build /out/sharp-search /app/sharp-search
USER searxng

# Offline tests (make test): the runtime image plus the test binary.
FROM runtime AS test
COPY --from=build /out/offline-tests /out/search-tests /app/
ENV SHARP_SEARCH_CHALLENGE=/app/challenge
ENTRYPOINT ["/bin/sh", "-c", "/app/search-tests \"$@\" && exec /app/offline-tests \"$@\"", "tests"]

FROM runtime
ENTRYPOINT ["/app/sharp-search"]
