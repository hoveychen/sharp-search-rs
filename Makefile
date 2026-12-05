CARGO_TARGET_DIR ?= target
export CARGO_TARGET_DIR
BINARY := $(abspath $(CARGO_TARGET_DIR)/release/sharp-search)
CHALLENGE := $(abspath $(CARGO_TARGET_DIR)/release/challenge)
TEST_CHALLENGE := $(or $(SHARP_SEARCH_CHALLENGE),$(CHALLENGE))
SYSTEM := $(shell uname -s)

.PHONY: build challenge test check bots

build:
	cargo build --locked --release

challenge:
	@test "$(SYSTEM)" = Linux || { echo "The optional challenge companion is built on Linux."; exit 1; }
	mkdir -p "$(dir $(CHALLENGE))"
	cd challenge && deno install --frozen && deno compile --frozen --no-prompt \
		--allow-env=WS_NO_BUFFER_UTIL,WS_NO_UTF_8_VALIDATE --output "$(CHALLENGE)" challenge.mjs

# Run the solver tests when a companion is installed. On macOS the current Linux
# resource limit cannot be applied, so the standard test run covers ordinary fetch.
test:
	@if [ "$(SYSTEM)" = Linux ] && [ -x "$(TEST_CHALLENGE)" ]; then \
		SHARP_SEARCH_CHALLENGE="$(TEST_CHALLENGE)" cargo test --locked; \
	else \
		cargo test --locked -- --skip test_solves_bot_check --skip test_memory_is_limited \
			--skip test_time_is_limited --skip test_no_file_or_network_access_after_escaping_vm \
			--skip test_bot_check; \
	fi

check: build
	./tests/check.sh "$(BINARY)"

bots: build
	SHARP_SEARCH_BINARY="$(BINARY)" python3 tests/bots_rs.py
