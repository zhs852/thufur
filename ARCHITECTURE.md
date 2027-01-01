# Architecture

Thufur is a cross-platform app and a command line over one virtual machine monitor of its own. Hypervisor.framework, KVM and Windows Hypervisor Platform (WHP) run guests on matching hardware, and Thufur's translator runs the rest. Windows guests draw through VMware's SVGA devices or Thufur's own display driver, and the host renders with Metal on macOS and Vulkan elsewhere. Thufur Tools connect a running guest to the host's desktop.

## Source tree

| Path | Crate | Role |
| --- | --- | --- |
| `src/app/macos` | | Swift app |
| `src/app/linux` | `thufur-linux` | GTK 4 and libadwaita app |
| `src/app/windows` | `thufur-windows` | WinUI 3 app |
| `src/cli` | `thufur` | Command line, per-VM worker and shared NAT switch |
| `src/manager` | `thufur-manager` | Machine library and sessions, including worker lifecycle and saved state |
| `src/config` | `thufur-config` | Bundle layout, `config.toml` defaults and validation |
| `src/mcp` | `thufur-mcp` | Model Context Protocol server for the app and `thufur mcp` |
| `src/vmm` | `thufur-vmm` | Machines, devices, hardware backends and host services |
| `src/vmm/platform` | `thufur-platform` | Host I/O, locks, local sockets, virtualization detection and Vulkan device selection |
| `src/vmm/protocol` | `thufur-vmm-protocol` | Manager–worker control protocol |
| `src/vmm/translator` | `thufur-translator` | Guest-independent IR, optimization, code generation, translation cache and software TLB |
| `src/vmm/translator/x86` | `thufur-x86` | x86 decoding, lowering to IR, paging and system state |
| `src/vmm/translator/arm64` | `thufur-arm64` | A64 decoding, lowering to IR, address translation and exceptions |
| `src/network` | `thufur-network` | Host interface discovery and network bridging |
| `src/helper` | `thufur-helper` | Privileged USB access and bridging via TAP (polkit) or a Hyper-V switch (UAC) |
| `src/graphics/device` | `thufur-svga-device` | VMware SVGA II and SVGA3 devices with SVGA3D |
| `src/graphics/svga` | `thufur-svga` | Formats, transfers and validation shared by the device and Metal backend |
| `src/graphics/shader` | `thufur-shader` | Direct3D SM1–SM5 bytecode to Metal Shading Language and SPIR-V |
| `src/graphics/metal` | | Loadable Objective-C Metal backend |
| `src/graphics/adapter` | `thufur-svga-adapter` | SVGA device registration with the VMM |
| `src/driver/display` | `thufur-kmd`, `thufur-umd` | ARM64 and x64 WDDM kernel driver and D3D9–12 user-mode drivers |
| `src/driver/dxil` | `thufur-dxil` | SM6 DXIL to SM5.1 tokens for device validation and translation |
| `src/driver/protocol` | `thufur-driver-protocol` | Display device and driver interface |
| `src/driver/network` | `thufur-net` | vmxnet3 guest driver |
| `src/guest/protocol` | `thufur-guest-protocol` | Thufur Tools wire protocol |
| `src/guest/session` | `thufur-guest` | Host session for Thufur Tools |
| `src/guest/desktop` | `thufur-desktop` | Host clipboard, drag and drop, windows, notifications and Now Playing |
| `src/guest/agent` | `thufur-agent` | Thufur Tools agent for Windows and Linux guests |
| `src/guest/notifications` | `thufur-notifications` | Guest notification listener and background task |
| `src/firmware` | | EDK2 and SeaBIOS patches and build additions |
| `tests` | `thufur-device-host` | Device suites, guest programs and saved-format fixtures |

The app links the manager, which shares the configuration and Thufur Tools crates with `thufur`. Only `thufur` and its SVGA adapter link the VMM. No crate depends on a front end.

## Processes

The app manages one `thufur` worker per VM over the control protocol. `thufur run` starts a VM directly, windowed or headless. Each process locks its `NAME.thufur` bundle, which holds `config.toml`, disks, firmware variables, saved state and logs. The worker shares display frames with the manager through IOSurfaces on macOS, memory files on Linux and named file mappings on Windows.

By default, NAT guests share one LAN per user. `thufur switch` starts on demand, assigns addresses and forwards frames. Each worker handles routing, DHCP, DNS and port forwarding. Bridged adapters bypass the switch.

Use distinct static addresses in `10.0.2.4`–`10.0.2.14`. For port forwarding, use DHCP (`10.0.2.16`–`10.0.2.254`). The target starts at `10.0.2.15` and changes only when DHCP confirms a lease.

## Machines

| | ARM64 | x86 |
| --- | --- | --- |
| Execution | Hypervisor.framework, KVM or WHP with GICv3, else the translator with a software GIC | A 32-bit P6 or an x86-64 CPU on KVM on x86-64 Linux, WHP on x64 Windows, or the translator |
| Chipset | PCIe host bridge on a virtual board | i440FX with PIIX, or Q35 with ICH9 |
| Firmware | EDK2 | SeaBIOS, or OVMF with Secure Boot on x86-64 |
| Display | SVGA3 with Thufur's extension | VMware SVGA II, or SVGA3 for x64 Windows on Q35 with UEFI |

A PC on KVM or WHP keeps its local APICs in the hypervisor and its PICs and I/O APIC on the board. A saved machine resumes on the backend that saved it. A native PC also needs a compatible CPU and register set.

PC debugging uses the translator unless KVM can debug the guest. On Windows, an x64 process running under emulation or unable to create a WHP partition also uses the translator. BlackBerry 10 and flat images always use the translator, and `hardware.accelerated = false` starts any machine on it.

An ARM64 machine gets virtual EL2 when its backend supports it and uses an in-kernel GIC. WHP runs ARM64 guests at EL1. Its [Arm64 state API](https://learn.microsoft.com/en-us/virtualization/api/hypervisor-platform/funcs/whvgetvirtualprocessorstate) has no nested state type for saving and restoring EL2.

An x86-64 machine on KVM or WHP gets VMX or SVM when the backend can save their state. KVM refuses to save a running nested guest on AMD. WHP refuses to save a running nested guest with TSC scaling.

Disks, optical drives, network adapters, sound cards and USB controllers are chosen by class, so a guest gets models it has drivers for.

Each board is code in `src/vmm/src/machine`. It places system-bus devices (`device::Platform`) in its memory map and PCI devices (`PciDevice`) in its slots, and wires their interrupt lines. The machine tree (`src/vmm/src/tree.rs`) saves every device's state under its path in a fixed order and gathers the descriptions the board's device tree and DSDT are built from.

A Windows for Arm guest with Thufur's driver gives memory it can spare back to the host while it runs, and takes it again when it runs short.

## Translator

The translator implements the same execution interface as the hardware backends. A frontend decodes a block of guest code and lowers it to a small typed IR. Guest-independent passes remove dead values and flags and fold constants, and a host backend emits machine code for each IR operation. Direct exits use patched branches on AArch64 and aligned target pointers on x86-64. Guest memory goes through an inline software TLB that the frontend's page walk fills. The AArch64 backend uses acquire and release accesses for x86 memory ordering, which x86-64 provides directly.

The A64 frontend, still experimental, runs little-endian Linux and Windows for Arm at EL0 and EL1, without AArch32 or EL2. Its counter runs at 1 GHz on every host, so saved timers keep their units.

A display's write log marks a page when a vCPU caches write permission to it, and taking the log revokes that permission, so generated stores need no checks of their own.

## Graphics

The SVGA device validates each guest command, keeps the guest's resources and bindings, and hands drawing to a render backend through Rust traits (`src/graphics/device/src/backend.rs`). On macOS an adapter calls the Metal library through its C tables. On Linux and Windows the Vulkan backend (`src/graphics/device/src/backend/vulkan`) implements the traits directly. The device and driver expose only the formats, sample counts and other capabilities the backend reports. Shaders are translated to Metal Shading Language or SPIR-V and cached.

Thufur's WDDM driver uses the SVGA3 extension for shared memory, 64-bit fences and command rings, and serves D3D9 through D3D12 to ARM64, x64 and x86 programs as far as the backend allows. Windows for Arm always has its adapter. On PCs, `graphics.identity = "thufur"` gives it to x64 Windows on Q35 with UEFI, which installing Thufur Tools sets, and the default keeps SVGA II for VMware's drivers.

## Thufur Tools

A guest agent and the host session speak one protocol over a carrier device, with flow-controlled streams and capabilities negotiated by version. The host treats the guest as untrusted and never branches on its system, only on the capabilities its agent announces, so a new guest needs only an agent backend. Linux guests mount the shared folder through virtio-fs (`src/vmm/src/device/virtio`), which asks the same folder server, so the same items and limits apply.

## Saved formats

Thufur must read bundles and both protocols dating back to the first App Store release. Readers for `config.toml` and `hardware.json` ignore unknown keys and supply defaults for new fields missing from older bundles. Saved state and protocols use versions and migrations. [Format fixtures](tests/formats) cover backward compatibility.
