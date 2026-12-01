# AirJedi top-level Makefile
# Delegates to macos/ for application bundle targets

.PHONY: app install run icons clean build-agent-blaze run-agent-blaze

BLAZE ?= blaze

app:
	$(MAKE) -C macos app

install:
	$(MAKE) -C macos install

run:
	$(MAKE) -C macos run

icons:
	$(MAKE) -C macos icons

clean:
	$(MAKE) -C macos clean

# Native-architecture, debug-profile iteration for the headless agent. The
# desktop app and all packaging/release builds remain on Cargo.
build-agent-blaze:
	"$(BLAZE)" build --locked -p airjedi-agent

run-agent-blaze:
	"$(BLAZE)" run --locked -p airjedi-agent
