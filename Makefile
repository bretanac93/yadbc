# Common commands. `make` lists them.
#
# On macOS the build needs `nix develop`'s toolchain and libraries, so
# commands run inside it unless you're already in that shell.

ifeq ($(shell uname),Darwin)
  ifndef IN_NIX_SHELL
    NIX := nix develop -c
  endif
endif

CARGO := $(NIX) cargo

# Disposable databases for the driver tests and the bench.
PG_PORT    := 55432
MYSQL_PORT := 53306
PG_URL     := postgres://postgres:test@127.0.0.1:$(PG_PORT)/postgres
MYSQL_URL  := mysql://root:test@127.0.0.1:$(MYSQL_PORT)
DB_ENV     := YADBC_TEST_PG=$(PG_URL) YADBC_TEST_MYSQL=$(MYSQL_URL)

ROWS ?= 1000000

.DEFAULT_GOAL := help
.PHONY: help run dev check clippy test test-db db-up db-down bench mcp clean

help: ## List the commands
	@grep -E '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F':.*## ' '{printf "  make %-9s %s\n", $$1, $$2}'

run: ## Run the app, release build
	$(CARGO) run --release --bin yadbc

dev: ## Run a debug build with the test driver (see AGENTS.md, Tests)
	$(CARGO) run --features driver --bin yadbc

check: clippy test ## Clippy and tests: run before calling work done

clippy: ## Lint the workspace (zero warnings expected)
	$(CARGO) clippy --workspace --all-targets

test: ## Tests without databases
	$(CARGO) test --workspace

test-db: db-up ## Tests against throwaway Postgres and MySQL, removed afterwards
	$(DB_ENV) $(CARGO) test --workspace; status=$$?; $(MAKE) --no-print-directory db-down; exit $$status

db-up: ## Start the throwaway Postgres and MySQL containers
	@docker run -d --rm --name yadbc-test-pg -e POSTGRES_PASSWORD=test -p 127.0.0.1:$(PG_PORT):5432 postgres:17 >/dev/null
	@docker run -d --rm --name yadbc-test-mysql -e MYSQL_ROOT_PASSWORD=test -p 127.0.0.1:$(MYSQL_PORT):3306 mysql:8.4 >/dev/null
	@printf 'Waiting for the databases'
	@until docker exec yadbc-test-pg pg_isready -q -h 127.0.0.1 -U postgres \
		&& docker exec yadbc-test-mysql mysqladmin ping -h 127.0.0.1 -ptest --silent >/dev/null 2>&1; \
		do printf .; sleep 1; done; echo ' ready'
	@echo 'For your own commands: export $(DB_ENV)'

db-down: ## Remove the throwaway databases
	@docker rm -f yadbc-test-pg yadbc-test-mysql >/dev/null 2>&1 || true

bench: ## Time a large result (ROWS=1000000); set the test URLs to include servers
	$(CARGO) run --release -p yadbc-core --example bench $(ROWS)

mcp: ## Run the MCP server over stdio
	$(CARGO) run --release --bin yadbc-mcp

clean: ## Remove build output
	$(CARGO) clean
