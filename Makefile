export MACOSX_DEPLOYMENT_TARGET = 14.0
JOBS ?= 4
CHECK_ARGS ?=
CLANG_FORMAT ?= xcrun clang-format
SHFMT ?= shfmt
SWIFT_FORMAT ?= xcrun swift-format
BACKEND = $(CURDIR)/.build/metal/libthufur_render_metal.dylib
FOUR_SAMPLES = $(CURDIR)/.build/graphics-tests/four_samples.dylib
MEMORY_TEST = .build/graphics-tests/metal_memory
MACOS_BUILD = xcodebuild -project src/app/macos/Thufur.xcodeproj -scheme Thufur \
    -derivedDataPath .build/xcode -destination 'platform=macOS,arch=arm64'
NATIVE_SOURCES = $(shell find src tests script/windows -name '*.[chm]' -o -name '*.cpp')
SHADER_SOURCES = $(shell find src tests -name '*.metal')
SHELL_SOURCES = $(shell grep -ls '^\#!/bin/sh' script/* script/windows/*)
PORTABLE_CRATES = thufur-svga thufur-shader thufur-svga-device thufur-device-host thufur-dxil thufur-config \
    thufur-vmm-protocol thufur-network thufur-guest thufur-guest-protocol \
    thufur-translator thufur-arm64 thufur-x86 thufur-vmm thufur thufur-svga-adapter thufur-mcp thufur-manager thufur-windows

.PHONY: help deps firmware \
    build-macos build-macos-adhoc build-macos-cli metal release-macos upload-macos package-macos \
    install-linux package-linux sign-linux build-windows driver tools-image \
    format check-format check check-metal check-vulkan check-vmm check-manager check-macos check-driver check-targets

help:
	@awk -F ':.*## ' '/^##@ / { printf "\n%s\n", substr($$0, 5) } \
	    /^[a-z-]+:.*## / { printf "  make %-17s %s\n", $$1, $$2 }' Makefile

##@ Setup
deps: ## Fetch the crates and build the native dependencies
	cargo fetch --locked
	script/setup-native-deps
firmware: ## Build the firmware
	script/build-firmware --jobs "$(JOBS)"
	script/build-bios --jobs "$(JOBS)"

##@ macOS
build-macos: ## Build the macOS app
	$(MACOS_BUILD) -configuration Release -allowProvisioningUpdates build
build-macos-adhoc: ## Build the macOS app with ad hoc signing
	$(MACOS_BUILD) -configuration Release CODE_SIGN_IDENTITY=- DEVELOPMENT_TEAM= \
	    CODE_SIGN_ENTITLEMENTS=Configuration/Testing.entitlements PRODUCT_BUNDLE_IDENTIFIER=moe.zhs.thufur.adhoc build
build-macos-cli: metal ## Build the thufur command for macOS
	cargo build --offline --locked --release -p thufur
	codesign --force --sign - --entitlements src/vmm/hvf.entitlements target/release/thufur
metal:
	+script/build-metal
release-macos: ## Archive and export the App Store build
	script/release export
upload-macos: ## Send the exported build to App Store Connect
	script/release upload
package-macos: ## Notarize the archived app and package it as a disk image
	script/release dmg

##@ Linux
install-linux: ## Build and install the Linux app
	script/install-linux
package-linux: ## Package the Linux app as RPM and Debian packages
	script/package-linux
sign-linux: ## Sign the Linux packages with the release key
	script/sign-linux

##@ Windows
build-windows: ## Build the app and the thufur command for Windows
	JOBS="$(JOBS)" script/build-windows
driver: ## Build the test-signed Windows drivers
	script/build-driver
tools-image: ## Make the Thufur Tools image from the driver build
	script/build-tools-image

##@ Checks
format: ## Format the sources
	$(CLANG_FORMAT) -i $(NATIVE_SOURCES)
	$(CLANG_FORMAT) --assume-filename=shader.cpp -i $(SHADER_SOURCES)
	$(SHFMT) -w $(SHELL_SOURCES)
	cargo fmt --all
	$(SWIFT_FORMAT) format -i --recursive src/app/macos/App src/app/macos/Tests
check-format: ## Check the formatting and licenses
	script/check-licenses
	$(CLANG_FORMAT) --dry-run -Werror $(NATIVE_SOURCES)
	$(CLANG_FORMAT) --assume-filename=shader.cpp --dry-run -Werror $(SHADER_SOURCES)
	$(SHFMT) -d $(SHELL_SOURCES)
	cargo fmt --all --check
	$(SWIFT_FORMAT) lint --strict --recursive src/app/macos/App src/app/macos/Tests

# Graphics checks keep their compiled pipelines out of the user's cache and
# wait for every pipeline, so no draw is left out while one builds.
check: export THUFUR_BACKEND = $(BACKEND)
check: export THUFUR_METAL_CACHE_DIR = $(CURDIR)/.build/graphics-tests/pipeline-cache
check: export THUFUR_METAL_SYNC_PIPELINES = 1
check: metal ## Test the workspace and the device on Metal
	cargo test --offline --locked --tests --workspace
	cargo test --offline --locked --tests --release -p thufur-device-host -- --include-ignored
	mkdir -p $(dir $(MEMORY_TEST))
	xcrun clang -O2 -fobjc-arc -Wall -Wextra -Werror -dynamiclib -Wl,-reexport_library,$(BACKEND) \
	    -framework Foundation -framework Metal tests/four_samples.m -o $(FOUR_SAMPLES)
	THUFUR_BACKEND=$(FOUR_SAMPLES) cargo test --offline --locked --tests --release -p thufur-device-host -- --include-ignored
	xcrun clang -O2 -fobjc-arc -Wall -Wextra -Werror \
	    -Isrc/graphics/metal/include -Isrc/graphics/svga/include \
	    -framework Foundation -framework IOSurface -framework Metal tests/metal_memory.m -o $(MEMORY_TEST)
	$(MEMORY_TEST) $(BACKEND) $(CHECK_ARGS)
check-metal: export MTL_DEBUG_LAYER = 1
check-metal: check ## Run make check under Metal validation
check-vulkan: export THUFUR_VULKAN_SYNC_PIPELINES = 1
check-vulkan: ## Test the device on Vulkan on a Linux host
	cargo test --locked --tests --release -p thufur-device-host --no-fail-fast -- --include-ignored --test-threads=1 $(CHECK_ARGS)
check-vmm: ## Test the VMM
	cargo test --offline --locked --tests -p thufur-vmm -- --include-ignored
check-manager: build-macos-cli ## Test the library, configuration and sessions
	cargo test --offline --locked --tests -p thufur-manager -- --include-ignored
check-macos: ## Test the macOS app
	$(MACOS_BUILD) -parallel-testing-enabled NO test
check-driver: ## Check the Windows drivers without packaging them
	script/build-driver --check-only
# A check links nothing, so zstd's C library needs no cross compiler.
check-targets: export RUSTFLAGS = -D warnings
check-targets: ## Check the portable crates for Linux and Windows
	for target in aarch64-unknown-linux-gnu x86_64-unknown-linux-musl aarch64-pc-windows-msvc x86_64-pc-windows-msvc; do \
	    cargo check --offline --locked --target $$target \
	        --config "target.$$target.zstd.rustc-link-lib=[\"zstd\"]" \
	        $(addprefix -p ,$(PORTABLE_CRATES)) || exit 1; \
	done
