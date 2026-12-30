# Building Thufur

Use Docker to build the firmware and [rustup](https://rustup.rs) to install the [Rust toolchain and targets](rust-toolchain.toml). The app build also needs `jq` and [cargo-about](https://github.com/EmbarkStudios/cargo-about).

Run `make` to list the targets. See [tests/README.md](tests/README.md) for the test suites and guest programs.

## macOS

Use an Apple Silicon Mac with Xcode 27 or later. Homebrew provides `jq` and `cargo-about`.

```sh
make deps
make firmware
make build-macos-adhoc
```

The ad hoc build doesn't need a developer account, though bridged networking, USB devices and the microphone are unavailable in it. `make build-macos` requires the maintainer's signing team, and `make build-macos-cli` builds only the `thufur` command.

Run `make check` to test the workspace and graphics device on Metal, or `make check-targets` to check Linux and Windows targets.

## Linux

Install the [Ubuntu 24.04 build dependencies](script/linux/Dockerfile) or your distribution's equivalents with GTK 4.14 and libadwaita 1.5 or later. On x86-64, Docker must be able to run ARM64 images for the firmware build.

```sh
cargo fetch --locked
make firmware
make install-linux
```

The app installs under `~/.local`. Run `make check-vulkan` to test the graphics device on Vulkan.

## Windows

Build on [macOS](#macos) with the [Enterprise WDK files](src/driver/README.md). Run `make deps` and `make firmware` before building the app.

- `make build-windows` builds the app, the `thufur` command and an unsigned MSIX package containing both.
- `make driver` builds the drivers and the [guest test programs](tests/README.md).

The app requires Windows App Runtime 2.6.4 or later. Windows 10 also requires package registration.

To test a local build, copy `.build/windows/arm64` or `.build/windows/x64` to a Windows machine with Developer Mode enabled. Run this command in PowerShell from the copied directory.

```powershell
Add-AppxPackage -Register .\AppxManifest.xml
```

Open Thufur from Start. Keep the directory in place while the package is registered.
