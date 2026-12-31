# SPDX-License-Identifier: Apache-2.0

CARGO ?= cargo
FUZZ_SECONDS ?= 60

.PHONY: all lint check fuzz perf

all: lint check fuzz perf

lint:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --all-targets -- -D warnings

check:
	$(CARGO) test -- --skip tests::fuzz

fuzz:
	@corpus=$$(mktemp -d) || exit 1; \
	mkdir -p "$$corpus/from_str" "$$corpus/from_reader" || exit 1; \
	if $(CARGO) fuzz run from_str "$$corpus/from_str" fuzz/seeds \
		-- -max_total_time=$(FUZZ_SECONDS) -timeout=10 -rss_limit_mb=2048 && \
	$(CARGO) fuzz run from_reader "$$corpus/from_reader" fuzz/seeds \
		-- -max_total_time=$(FUZZ_SECONDS) -timeout=10 -rss_limit_mb=2048; then \
		rm -rf "$$corpus"; \
	else \
		status=$$?; \
		echo "fuzz failed; corpus kept at $$corpus" >&2; \
		exit $$status; \
	fi

perf:
	$(CARGO) bench --bench performance
