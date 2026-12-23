# sysXinit (Rust) — build/install rules.
#
# This file is a *convenience wrapper*, nothing more: the project is a plain
# cargo workspace and the normal way to build it is
#
#     cargo build            # all three binaries, debug   -> target/debug/
#     cargo build --release  # all three binaries, release -> target/release/
#
# It exists only because packaging/scripts around the old C++ SystemTuxD call
# `make` and `make install` with PREFIX/SBINDIR/BINDIR/DESTDIR, and those keep
# working unchanged.
#
#   make            cargo build --release
#   make debug      cargo build
#   make test       cargo test --workspace
#   make install    install into $(DESTDIR)$(SBINDIR) and $(DESTDIR)$(BINDIR)
#   make smoke      run the init as a real PID 1 in a throw-away namespace
#   make bench      boot-time comparison (legacy vs staged vs parallel)

CARGO    ?= cargo
PROFILE  ?= release

ifeq ($(PROFILE),release)
CARGO_BUILD = $(CARGO) build --release
TARGET      = target/release
else ifeq ($(PROFILE),dev)
CARGO_BUILD = $(CARGO) build
TARGET      = target/debug
else
CARGO_BUILD = $(CARGO) build --profile $(PROFILE)
TARGET      = target/$(PROFILE)
endif

PREFIX   ?= /usr
SBINDIR  ?= $(PREFIX)/sbin
BINDIR   ?= $(PREFIX)/bin
DESTDIR  ?=

INIT_BIN  = $(TARGET)/sysxinit
TOOL_BINS = $(TARGET)/initctl $(TARGET)/sysxinit-shutdown
ALL_BINS  = $(INIT_BIN) $(TOOL_BINS)

.PHONY: all build release debug test smoke bench fmt lint clean install uninstall help
.PHONY: systemd2rc systemd2rc-test

all: build

build:
	$(CARGO_BUILD)
	@echo "built: $(ALL_BINS)"

release:
	$(MAKE) PROFILE=release build

debug:
	$(MAKE) PROFILE=dev build

test:
	$(CARGO) test --workspace

fmt:
	$(CARGO) fmt --all

lint:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

smoke:
	$(CARGO) build
	./scripts/pidns-smoke.sh target/debug/sysxinit

# systemd → rc.d 转换器（Python，独立于 cargo workspace）
systemd2rc-test:
	python3 -m unittest discover -s tools/systemd2rc/tests -v

systemd2rc:
	python3 tools/systemd2rc/systemd2rc.py --dry-run

bench:
	$(CARGO) build --release
	./scripts/bench-boot.sh 9 target/release/sysxinit

# Install: exactly like the C++ makefile — never touches /usr/bin for the init.
install: build
	install -d $(DESTDIR)$(SBINDIR)
	install -d $(DESTDIR)$(BINDIR)
	install -m 755 $(INIT_BIN) $(DESTDIR)$(SBINDIR)/
	install -m 755 $(TOOL_BINS) $(DESTDIR)$(BINDIR)/

uninstall:
	rm -f $(DESTDIR)$(SBINDIR)/sysxinit
	rm -f $(DESTDIR)$(BINDIR)/initctl
	rm -f $(DESTDIR)$(BINDIR)/sysxinit-shutdown

clean:
	$(CARGO) clean

help:
	@awk 'NR>2 && /^#/ { sub(/^# ?/, ""); print; next } NR>2 { exit }' Makefile
