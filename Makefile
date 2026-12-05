IMAGE := sharp-search-rs
PYTHON := /usr/local/searxng/.venv/bin/python

.PHONY: build native test check bots

build:
	docker build --load -t $(IMAGE) .

# The server and the bot-check solver for this machine, side by side in target/release. Needs Deno.
native:
	cargo build --release --locked
	cd challenge && deno install --frozen && deno compile --frozen --no-prompt --allow-env=WS_NO_BUFFER_UTIL,WS_NO_UTF_8_VALIDATE --output ../target/release/challenge challenge.mjs

# Offline tests, inside the image with networking disabled.
test:
	docker build --load --target test -t $(IMAGE)-test .
	docker run --rm --network none $(IMAGE)-test --test-threads 4

# End-to-end tests of both transports against the live web (the original project's check.sh).
check: build
	./tests/check.sh $(IMAGE)

# Fetches pages behind bot detection on the live web, and prints the failures and a score.
bots: build
	docker run --rm -v "$(CURDIR)/tests/bots.py:/app/bots.py:ro" -v "$(CURDIR)/tests/bots_rs.py:/app/bots_rs.py:ro" -w /app --entrypoint $(PYTHON) $(IMAGE) bots_rs.py
