CARGO_TARGET_DIR ?= target
export CARGO_TARGET_DIR
BINARY := $(abspath $(CARGO_TARGET_DIR)/release/sharp-search)
CHALLENGE := $(abspath $(CARGO_TARGET_DIR)/release/challenge)
TEST_CHALLENGE := $(or $(SHARP_SEARCH_CHALLENGE),$(CHALLENGE))

.PHONY: build challenge native test check bots

build:
	cargo build --locked --release

# The bot-check solver, compiled by Deno for this machine next to the server. Without it, fetch
# can't get past JavaScript bot checks.
challenge:
	mkdir -p "$(dir $(CHALLENGE))"
	cd challenge && deno install --frozen && deno compile --frozen --no-prompt \
		--allow-env=WS_NO_BUFFER_UTIL,WS_NO_UTF_8_VALIDATE --output "$(CHALLENGE)" challenge.mjs

# The server and the solver, side by side.
native: build challenge

# Offline tests. The solver tests run when the solver is built.
test:
	@if [ -x "$(TEST_CHALLENGE)" ]; then \
		SHARP_SEARCH_CHALLENGE="$(TEST_CHALLENGE)" cargo test --locked; \
	else \
		echo "No solver at $(TEST_CHALLENGE) (make challenge); skipping the solver tests."; \
		cargo test --locked -- --skip test_solves_bot_check --skip test_memory_is_limited \
			--skip test_time_is_limited --skip test_no_file_or_network_access_after_escaping_vm \
			--skip test_bot_check; \
	fi

check: build
	./tests/check.sh "$(BINARY)"

bots: build
	SHARP_SEARCH_BINARY="$(BINARY)" python3 tests/bots_rs.py
