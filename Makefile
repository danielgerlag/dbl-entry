.PHONY: build build-release build-ui build-all test test-all lint fmt fmt-check \
       check tla tla-trace run run-release run-ui demo docker docker-run bench clean help

DBLENTRY_PORT ?= 3001
TLA_VERSION ?= v1.8.0
TLA_CACHE_DIR ?= $(or $(TMPDIR),/tmp)/dblentry-tla

# Default target
help: ## Show available targets
	@echo Available targets:
	@echo   build          Build the Rust backend (debug)
	@echo   build-release  Build the Rust backend (release)
	@echo   build-ui       Build the web UI for production
	@echo   build-all      Build both backend and UI
	@echo   test           Run Rust tests
	@echo   test-all       Run all tests including Postgres
	@echo   tla            Run TLC model checker on specs/tla/*.tla
	@echo   tla-trace      Emit Rust execution traces and validate them with TLC
	@echo   lint           Run clippy linter
	@echo   fmt            Format Rust code
	@echo   fmt-check      Check Rust code formatting
	@echo   check          Run fmt-check + lint + test
	@echo   run            Run dblentry server (debug)
	@echo   run-release    Run dblentry server (release)
	@echo   run-ui         Start the Vite dev server
	@echo   demo           Build and run backend + UI (Unix only; use make.ps1 on Windows)
	@echo   docker         Build Docker image
	@echo   docker-run     Build and run Docker container
	@echo   bench          Run benchmarks
	@echo   clean          Remove build artifacts

# ---------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------

build:
	cargo build

build-release:
	cargo build --release

build-ui:
	cd ui && npm install && npm run build

build-all: build build-ui

# ---------------------------------------------------------------------------
# Test & Lint
# ---------------------------------------------------------------------------

test:
	cargo test

test-all:
	cargo test -- --include-ignored

lint:
	cargo clippy --all-targets -- -D warnings

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

check: fmt-check lint test

tla:
	@set -e; \
	mkdir -p "$(TLA_CACHE_DIR)"; \
	if [ ! -f "$(TLA_CACHE_DIR)/tla2tools.jar" ]; then \
		curl -fsSL -o "$(TLA_CACHE_DIR)/tla2tools.jar" \
			"https://github.com/tlaplus/tlaplus/releases/download/$(TLA_VERSION)/tla2tools.jar"; \
	fi; \
	for spec in TransactionIsolation CrashSafeIdempotency; do \
		echo "=== Checking $$spec.tla ==="; \
		if command -v java >/dev/null 2>&1; then \
			java -XX:+UseParallelGC -cp "$(TLA_CACHE_DIR)/tla2tools.jar" tlc2.TLC \
				-workers auto -deadlock -metadir "$(TLA_CACHE_DIR)/meta-$$spec" \
				-config "specs/tla/$$spec.cfg" "specs/tla/$$spec.tla"; \
		else \
			docker run --rm \
				-v "$(TLA_CACHE_DIR):/tla:ro" \
				-v "$(CURDIR)/specs/tla:/specs:ro" \
				eclipse-temurin:21-jre-alpine \
				java -XX:+UseParallelGC -cp /tla/tla2tools.jar tlc2.TLC \
				-workers auto -deadlock -metadir "/tmp/meta-$$spec" \
				-config "/specs/$$spec.cfg" "/specs/$$spec.tla"; \
		fi; \
	done

tla-trace:
	@set -e; \
	mkdir -p "$(TLA_CACHE_DIR)/traces"; \
	if [ ! -f "$(TLA_CACHE_DIR)/tla2tools.jar" ]; then \
		curl -fsSL -o "$(TLA_CACHE_DIR)/tla2tools.jar" \
			"https://github.com/tlaplus/tlaplus/releases/download/$(TLA_VERSION)/tla2tools.jar"; \
	fi
	DBLENTRY_TRACE_DIR="$(TLA_CACHE_DIR)/traces" cargo test --test protocol_verification test_emit_tla_traces_ -- --nocapture
	@set -e; \
	for backend in memory sqlite; do \
		bdir="$(TLA_CACHE_DIR)/traces/$$backend"; \
		cp specs/tla/*.tla specs/tla/*.cfg "$$bdir/"; \
		for spec in TransactionIsolationTrace CrashSafeIdempotencyTrace; do \
			echo "=== Validating $$backend trace against $$spec.tla ==="; \
			if command -v java >/dev/null 2>&1; then \
				java -XX:+UseParallelGC -cp "$(TLA_CACHE_DIR)/tla2tools.jar" tlc2.TLC \
					-workers auto -deadlock -metadir "$(TLA_CACHE_DIR)/meta-$$backend-$$spec" \
					-config "$$bdir/$$spec.cfg" "$$bdir/$$spec.tla"; \
			else \
				docker run --rm \
					-v "$(TLA_CACHE_DIR):/tla:ro" \
					-v "$$bdir:/work:ro" \
					eclipse-temurin:21-jre-alpine \
					java -XX:+UseParallelGC -cp /tla/tla2tools.jar tlc2.TLC \
					-workers auto -deadlock -metadir "/tmp/meta-$$backend-$$spec" \
					-config "/work/$$spec.cfg" "/work/$$spec.tla"; \
			fi; \
		done; \
	done

# ---------------------------------------------------------------------------
# Run
# ---------------------------------------------------------------------------

run:
	cargo run -- --port $(DBLENTRY_PORT)

run-release:
	cargo run --release -- --port $(DBLENTRY_PORT)

run-ui:
	cd ui && npm run dev

# ---------------------------------------------------------------------------
# Demo (Unix only — use ./make.ps1 demo on Windows)
# ---------------------------------------------------------------------------

demo: build build-ui
	@echo ""
	@echo "============================================"
	@echo "  Starting DblEntry demo"
	@echo "  Backend: http://localhost:$(DBLENTRY_PORT)"
	@echo "  UI:      http://localhost:5173"
	@echo "  Press Ctrl+C to stop"
	@echo "============================================"
	@echo ""
	@trap 'kill 0' EXIT; \
		cargo run -- --port $(DBLENTRY_PORT) & \
		sleep 2 && cd ui && npm run dev & \
		wait

# ---------------------------------------------------------------------------
# Docker
# ---------------------------------------------------------------------------

docker:
	docker build -t dblentry:latest .

docker-run: docker
	docker run --rm -p $(DBLENTRY_PORT):3000 dblentry:latest

# ---------------------------------------------------------------------------
# Bench & Clean
# ---------------------------------------------------------------------------

bench:
	cargo bench

clean:
	cargo clean
