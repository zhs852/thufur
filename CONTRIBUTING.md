# Contributing to Thufur

By submitting a contribution, you accept the [Contributor License Agreement](#cla) below.

## What to contribute

Thufur takes bug fixes, compatibility fixes for guests and hosts, and corrections to its documentation and translations. It doesn't take new features as contributions for now, so start a discussion that describes what you need. For a fix of more than a few lines, open an issue first to agree on the approach.

## Use of AI

Thufur is developed largely with AI tools, and you may use them too. Say which tools and models you used and for what, test what you change, and be ready to answer questions about it. Whoever submits a change is responsible for it.

## Building and testing

Run `make` to list the targets. You need Docker, which builds the firmware, and [rustup](https://rustup.rs), which installs the toolchain and cross targets that [`rust-toolchain.toml`](rust-toolchain.toml) names.

### macOS

You also need an Apple Silicon Mac with Xcode 27 or later, and `shfmt` and [cargo-about](https://github.com/EmbarkStudios/cargo-about) from Homebrew.

Set up:

- `make deps` fetches the crates and builds the pinned native dependencies. Run it first.
- `make firmware` builds the UEFI and BIOS firmware that virtual machines, `make check-vmm` and `make check-manager` need.

Build:

- `make build-macos-adhoc` builds the app without a developer account, but bridged networking, USB devices and the microphone don't work in it. `make build-macos` needs the maintainer's signing team.
- `make build-macos-cli` builds the `thufur` command, which runs machines without the app.

Test:

- `make check` tests the workspace and the device on Metal. `make check-metal` does the same under Metal's validation, so run either one.
- `make check-vmm`, `make check-manager` and `make check-macos` test the VMM, the VM library and the app.
- `make check-targets` checks the code for Linux and Windows.

### Linux

You also need the packages that [`script/linux/Dockerfile`](script/linux/Dockerfile) installs on Ubuntu 24.04, or your distribution's equivalents with GTK 4.14 and libadwaita 1.5 or later, plus `jq` and cargo-about. The firmware builds in an ARM64 container, so Docker on x86-64 must be able to run ARM64 images.

Run `cargo fetch --locked` and `make firmware`, then `make install-linux` to build the app and install it under `~/.local`. `make check-vulkan` tests the device on Vulkan.

### Windows

The Windows builds run on macOS, with the files from the Enterprise WDK that [`src/driver/README.md`](src/driver/README.md) lists.

- `make build-windows` builds the app, which needs the Windows App Runtime 2.6.4 or later, the `thufur` command and an unsigned MSIX package with both.
- `make driver` builds the drivers and the [guest test programs](tests/README.md).

### Before sending a change

Run `make format`, `make check-format` and `cargo clippy --all-targets`, and fix every warning. The first two use Xcode's formatters, so outside macOS run `cargo fmt --all` in their place.

Add a test only when a change could regress unnoticed and no existing test covers it, and prefer extending an existing test. A change to guest behavior also needs a check on a real guest, since a passing build doesn't show compatibility.

## Commits

Use [Conventional Commits](https://www.conventionalcommits.org/): `type(scope): summary`, such as `fix(vmm): …` or `feat(app): …`, with one coherent change per commit.

## Licensing

Thufur is split by area: the VMM and the network, configuration, command-line and firmware-build components around it are Apache-2.0, and everything else is GPL-3.0-or-later. Each crate states its license in `Cargo.toml` and links to its text, and files that differ from their directory say so at the top. An Apache library must not depend on a GPL crate. [`script/check-licenses`](script/check-licenses), run by `make check-format`, checks the crates.

## CLA

This Contributor License Agreement is adapted from the Apache Software Foundation's Individual Contributor License Agreement, version 2.0. It lets Akarin, Thufur's maintainer, distribute Thufur under its open-source licenses and under other terms, including those of the Mac App Store. You keep the copyright in your contributions.

1. **Definitions.** "You" means the copyright owner, or the legal entity authorized by the copyright owner, that makes this agreement with the Maintainer. "Maintainer" means Akarin and anyone Akarin assigns this agreement to. "Contribution" means any original work of authorship, including any changes or additions to existing work, that You intentionally submit to the Maintainer for inclusion in Thufur, in any form, including commits, patches, pull requests, issues and comments, except what You conspicuously mark as "Not a Contribution".
2. **Copyright license.** You grant the Maintainer, and recipients of software the Maintainer distributes, a perpetual, worldwide, non-exclusive, no-charge, royalty-free, irrevocable copyright license to reproduce, prepare derivative works of, publicly display, publicly perform, sublicense and distribute Your Contributions and such derivative works. The Maintainer may license and distribute them under any terms, including licenses other than those Thufur uses at the time, proprietary terms, and the terms of app stores such as Apple's Mac App Store, and may relicense Thufur as a whole.
3. **Patent license.** You grant the Maintainer, and recipients of software the Maintainer distributes, a perpetual, worldwide, non-exclusive, no-charge, royalty-free, irrevocable (except as stated in this section) patent license to make, have made, use, offer to sell, sell, import and otherwise transfer the work, where the license applies only to those patent claims licensable by You that are necessarily infringed by Your Contributions alone or by their combination with the work to which You submitted them. If any entity institutes patent litigation against You or any other entity, including a cross-claim or counterclaim in a lawsuit, alleging that Your Contribution, or the work to which You contributed, constitutes direct or contributory patent infringement, then any patent licenses granted to that entity under this agreement for that Contribution or work end as of the date such litigation is filed.
4. **Authority.** You represent that You are legally entitled to grant these licenses. If Your employer has rights to intellectual property that You create, You represent that You have permission to make Contributions on its behalf, or that it has waived such rights for Your Contributions.
5. **Originality.** You represent that each of Your Contributions is Your original creation, and that Your submission includes complete details of any third-party license or other restriction, including related patents and trademarks, of which You are personally aware and which are associated with any part of Your Contributions.
6. **No other obligations.** You are not expected to provide support for Your Contributions, except to the extent You wish to. Unless required by applicable law or agreed to in writing, You provide Your Contributions on an "AS IS" basis, without warranties or conditions of any kind, either express or implied, including any warranties or conditions of title, non-infringement, merchantability or fitness for a particular purpose.
7. **Work that is not Yours.** If You wish to submit work that is not Your original creation, submit it separately from any Contribution, identifying its source and any license or other restriction, including related patents, trademarks and license agreements, of which You are personally aware, and conspicuously marking it as "Submitted on behalf of a third party: [named here]".
8. **Changes.** You agree to notify the Maintainer of any facts or circumstances of which You become aware that would make these representations inaccurate in any respect.
9. **Acceptance.** You accept this agreement, as it stands in Thufur's repository at the time, by submitting a Contribution. The account that submits it, and the author name and email of any commits in it, identify You.

Questions about this agreement go to the maintainer at i@zhs.moe.
