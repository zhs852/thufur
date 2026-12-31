# Architecture

Thufur is a cross-platform app and a command line over one virtual machine monitor of its own. Hypervisor.framework, KVM and Windows Hypervisor Platform (WHP) run guests on matching hardware, and Thufur's translator runs the rest. Windows guests draw through VMware's SVGA devices or Thufur's own display driver, and the host renders with Metal on macOS and Vulkan elsewhere. Thufur Tools connect a running guest to the host's desktop.

## Source tree

| Path | Crate | Role |
| --- | --- | --- |
| `src/app/macos` | | The app, in Swift, which links the manager |
| `src/app/linux` | `thufur-linux` | The app on Linux, in GTK 4 and libadwaita, which links the manager |
| `src/app/windows` | `thufur-windows` | The app on Windows, in WinUI 3, which links the manager |
| `src/cli` | `thufur` | The command line, and the worker process the app starts for each machine |
| `src/manager` | `thufur-manager` | The app's machine library and sessions: starting workers, saved state, logs, displays and Thufur Tools |
| `src/config` | `thufur-config` | The machine format both front ends share: `config.toml`, its defaults and validation, and the bundle's layout |
| `src/mcp` | `thufur-mcp` | The Model Context Protocol server for agents, shared by `thufur mcp` and the app |
| `src/vmm` | `thufur-vmm` | The VMM library: machines, devices, Hypervisor.framework, KVM, WHP and the host services |
| `src/vmm/platform` | `thufur-platform` | Host files, locks, local sockets, the check for hardware virtualization and the choice of Vulkan device, shared by the VMM and its front ends |
| `src/vmm/protocol` | `thufur-vmm-protocol` | The control protocol between the manager and a worker |
| `src/vmm/translator` | `thufur-translator` | The guest-independent translator: IR, passes, code generation, translation cache and software TLB |
| `src/vmm/translator/x86` | `thufur-x86` | The x86 frontend: decoding, lowering to IR, paging, system state, x87, SSE and AVX |
| `src/vmm/translator/arm64` | `thufur-arm64` | The A64 frontend, including EL0 and EL1 translation, exceptions, system registers, timers, floating point and Advanced SIMD |
| `src/network` | `thufur-network` | Bridging a machine to the host's networks, shared by the manager and the command line |
| `src/helper` | `thufur-helper` | The privileged helper. On Linux, run through polkit, it opens USB devices and makes TAP devices. On Windows, run through UAC, it carries frames through a Hyper-V switch and lends USB devices |
| `src/graphics/device` | `thufur-svga-device` | The VMware SVGA II and SVGA3 devices with SVGA3D |
| `src/graphics/svga` | `thufur-svga` | Formats, transfers and validation shared by the device and the Metal backend |
| `src/graphics/shader` | `thufur-shader` | Direct3D shader bytecode, SM1 to SM5, to Metal Shading Language and SPIR-V |
| `src/graphics/metal` | | The Metal backend, in Objective-C, loaded by the device |
| `src/graphics/adapter` | `thufur-svga-adapter` | Registers the SVGA device with the VMM |
| `src/driver/display` | `thufur-kmd`, `thufur-umd` | The ARM64 and x64 Windows display driver: a WDDM kernel-mode driver and the D3D9, D3D10/11 and D3D12 user-mode drivers |
| `src/driver/dxil` | `thufur-dxil` | DXIL, the SM6 shader format of D3D12, as the SM5.1 tokens the device validates and translates |
| `src/driver/protocol` | `thufur-driver-protocol` | The display device's contract, shared by the device and the driver |
| `src/driver/network` | `thufur-net` | The Windows vmxnet3 network driver |
| `src/guest/protocol` | `thufur-guest-protocol` | The Thufur Tools wire protocol |
| `src/guest/session` | `thufur-guest` | The host's Thufur Tools session |
| `src/guest/desktop` | `thufur-desktop` | The host desktop's side: pasteboard, drags, windows, notifications and Now Playing |
| `src/guest/agent` | `thufur-agent` | The Thufur Tools agent that runs in Windows and Linux guests |
| `src/guest/notifications` | `thufur-notifications` | The Windows guest's notification listener and background task |
| `src/firmware` | | Patches and additions for the EDK2 and SeaBIOS firmware builds |
| `tests` | `thufur-device-host` | Device suites, guest test programs and the saved-format fixtures |

Dependencies run one way: the app links the manager, the manager and `thufur` link the configuration and Thufur Tools crates, and only `thufur` and its SVGA adapter link the VMM. Nothing below a front end links one.

## Processes

Each running machine is one `thufur` process. The app starts it as a worker and talks to it over the control protocol. `thufur run` runs a machine in its own process with a window or headless. A machine is a `NAME.thufur` folder holding `config.toml` and its disks, firmware variables, saved state and logs, so either front end runs any bundle, one at a time under its lock. The worker shares display frames with the manager through IOSurfaces on macOS, memory files on Linux and named file mappings on Windows.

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

The SVGA device validates each guest command, keeps the guest's resources and bindings, and hands drawing to a render backend through Rust traits (`src/graphics/device/src/backend.rs`). On macOS an adapter calls the Metal library through its C tables. On Linux and Windows the Vulkan backend (`src/graphics/device/src/backend/vulkan`) implements the traits directly. A backend reports what it can do, such as its formats, sample counts and binding tier, and the device and the guest driver offer the guest only that. Shaders are translated to Metal Shading Language or SPIR-V and cached.

Thufur's WDDM driver uses the SVGA3 extension for shared memory, 64-bit fences and command rings, and serves D3D9 through D3D12 to ARM64, x64 and x86 programs as far as the backend allows. Windows for Arm always has its adapter. On PCs, `graphics.identity = "thufur"` gives it to x64 Windows on Q35 with UEFI, which installing Thufur Tools sets, and the default keeps SVGA II for VMware's drivers.

## Thufur Tools

A guest agent and the host session speak one protocol over a carrier device, with flow-controlled streams and capabilities negotiated by version. The host treats the guest as untrusted and never branches on its system, only on the capabilities its agent announces, so a new guest needs only an agent backend. Linux guests mount the shared folder through virtio-fs (`src/vmm/src/device/virtio`), which asks the same folder server, so the same items and limits apply.

## Saved formats

`config.toml`, the saved hardware, the saved machine state and both protocols stay readable from the first App Store release on. Configuration keys default when missing, and the saved state and protocols carry versions with migrations. The fixtures in [`tests/formats`](tests/formats) must keep reading.
