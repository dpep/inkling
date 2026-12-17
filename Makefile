BIN_DIR ?= $(HOME)/.claude/bin
RELEASE := $(CURDIR)/target/release
BINARIES := inkling

.PHONY: help build test check fmt lint install uninstall clean unpublish

help:
	@echo "make build      build in release mode"
	@echo "make check      fmt + clippy + tests, the pre-push gate"
	@echo "make install    build, then copy into $(BIN_DIR)"
	@echo "make uninstall  remove it"

build:
	cargo build --release

test:
	cargo test

fmt:
	cargo fmt --check

lint:
	cargo clippy --all-targets -- -D warnings

# Everything that must pass before pushing.
check: test fmt lint

# `cargo publish` builds an unpacked copy of the source here, and cargo then
# watches that copy for changes instead of src/: edits stop being compiled.
test lint build: unpublish
unpublish:
	@rm -rf $(CURDIR)/target/package

# Copy rather than symlink, so a release build on a branch doesn't go live
# behind every session's hooks. Copy-then-rename: overwriting a running
# binary in place gets it SIGKILLed on macOS (its code signature no longer
# matches the pages already mapped). Then ring the running server: it only
# notices a new build when it wakes, which can be an hour away.
install: build
	@mkdir -p $(BIN_DIR)
	@for bin in $(BINARIES); do \
		cp $(RELEASE)/$$bin $(BIN_DIR)/.$$bin.tmp && \
		mv -f $(BIN_DIR)/.$$bin.tmp $(BIN_DIR)/$$bin && \
		echo "installed $(BIN_DIR)/$$bin"; \
	done
	@$(BIN_DIR)/inkling serve --ring 2>/dev/null || true

uninstall:
	@for bin in $(BINARIES); do \
		rm -f $(BIN_DIR)/$$bin && echo "removed $(BIN_DIR)/$$bin"; \
	done

clean:
	cargo clean
