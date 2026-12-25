# Tests

The device suites are Rust tests that link the [device test host](device-host), a machine of RAM and one PCI function that each test drives as a guest would, through registers, ports and guest memory. They catch regressions and say nothing about driver compatibility, which the guest programs below check on a real guest.

| Entry point | Coverage |
| --- | --- |
| `make check` | Rust workspace, the device suites, again as on a GPU of [at most four samples](four_samples.m), and the Metal memory pool |
| `make check-metal` | The same checks under the Metal debug layer, in place of `make check` |
| `make check-vulkan` | The device suites on Linux with Vulkan, in place of `make check`'s |
| `make check-vmm` | The VMM and its devices, booting the firmware |
| `make check-manager` | VM configuration/packages, native lifecycle and Screen Object transport |
| `make check-macos` | Packaged application lifecycle, multiple displays and ARM64/x64 sessions with TPM/Secure Boot |

## Windows tests

Run `script/build-windows --tests` on macOS and copy `.build/windows/arm64` or `.build/windows/x64` to a Windows host. Run the suites from the copied directory in PowerShell.

```powershell
foreach ($suite in Get-ChildItem .\tests\*.exe) {
    & $suite.FullName
    if ($LASTEXITCODE) { throw $suite.Name }
}
```

Run `firmware.exe` and `pc.exe` with `--ignored` to boot the bundled firmware and exercise restore. The x64 build of `pc.exe` also restores a two-CPU guest on WHP. When running it under Prism or without WHP, add `--skip native_pc_resumes`. With a Vulkan 1.3 device, also run `library.exe` and `native_sessions.exe` with `--ignored`. On ARM64 with WHP enabled, `logged.exe --ignored` checks hardware dirty page tracking.

## Device suites

| Suite | Coverage |
| --- | --- |
| [legacy.rs](device-host/tests/legacy.rs) | SVGA2 and SVGA3: capabilities and the SVGA2 record table, surface transfers, fixed-function and SM3 draws, rejected shaders, occlusion counts across queue chunks, presentation and readback, screen objects, two restores retaining RAM, VRAM, surfaces and screens, the format 1 SVGA3 state's restore, and, without a backend, the error of one that does not load |
| [dx.rs](device-host/tests/dx.rs) | DX: SM4 draws with a texture and a constant buffer, occlusion queries, predication and rejected query commands, stream output without rasterization, the SM5 gate before the native extension, SM5 pixels and a compute dispatch with UAV atomics, CAP2's zero-surface, staging and frame-typed screen commands, and restore with a query still counting |
| [extension](device-host/tests/extension) | The native extension: fenced packets on two contexts, a fault that stops only its own context, segment fill and paging to guest pages, segment primaries flipped at VSync, restore with a pending flip, a driver releasing and reinstalling its channels, a texture settled in the segment across a save, traditional contexts, and D3D12's binding |
| [metal_memory.m](metal_memory.m) | The backend's allocated-size pool, LRU reclamation, display pins and realizations. Full-pool cases need `CHECK_ARGS=--large-memory` |

[guest.rs](device-host/src/guest.rs) holds the shared guest view, [dx.rs](device-host/src/dx.rs) a minimal DX pipeline, [extension.rs](device-host/src/extension.rs) the extension's channels and [sm4.rs](device-host/src/sm4.rs) an SM4/SM5 assembler for fxc disassembly syntax. Plain `cargo test` ignores the suites, and `make check` runs them with `THUFUR_BACKEND` naming the built backend.

## Guest programs

`make driver` builds [graphics-workload](guest/graphics-workload.cpp), [d3d12-workload](guest/d3d12-workload.cpp) and the driver-level programs below for ARM64 and x64 (`-x64`). The graphics and sharing programs also run under WoW64 (`-x86`). Each graphics mode compares against expected values, and most have a twin on WARP, Microsoft's software adapter, named with `-warp` or as the second of a letter pair. Run the machine with `THUFUR_METAL_SYNC_PIPELINES=1`, or `THUFUR_VULKAN_SYNC_PIPELINES=1` on other hosts, since the backends otherwise leave out draws whose pipelines are still compiling.

| Mode | Coverage |
| --- | --- |
| `9`, `10`, `10q`/`10w` | The fixed workloads: D3D9 HAL with readback, D3D11 at FL10_0, overlapping occlusion queries |
| `10g`/`10z` | GS/SO with protected bytes, append and overflow, DrawAuto, GPU predicates on draws and clears, overlapping queries. Present ignores a suppressing predicate |
| `10b`/`10c`, `10t`/`10u` | Constant-buffer discards and updates through the constant ring. `t`/`u` add a pipeline-statistics query |
| `10v`/`10x` | Binding limits: slots, arrays and constant buffers |
| `10m` | Depth views sampled from current GPU contents, then the fixed workload |
| `10r`/`10s` | Every region check: optional formats, arrays, volumes, colour views, the colours of `10k`, opaque and compressed regions |
| `10i`/`10j` | Vertex input formats |
| `10d`/`10e` | Direct2D, DirectWrite and composition through the D3D11 runtime |
| `10p`, `10f`, `10o` | Windowed and fullscreen presentation, `f` fullscreen only and `o` windowed on WARP |
| `10-runtime` | The D3D10 runtime, apart from D3D11's feature-level selection |
| `10-sm41`, `10-sm41-samples` | SM4.1 at FL10_1, or its sample queries alone |
| `10h` | Offer/Reclaim under pressure with an observed discard, for a segment of at most 512 MiB |
| `10k`/`10l` | 86 small typed and typeless colour formats: raw bytes, clears, shader output, loads, filtering, blending, linear/sRGB interchange |
| `10n`/`10y` | Depth/stencil formats with typed and typeless storage, comparisons, stencil operations, SRVs, view hazards and subresource isolation |
| `10-msaa` | 43 four-sample colour formats and four depth formats: layers, sample masks, typed loads, resolves. The WARP twin adds FL10_1 copies and depth loads |
| `10-replacement` | Device removal and recreation across a driver package switch, signalled through `Global\ThufurGraphicsReplacement-<PID>` |
| `10-mips` | GenerateMips over 1D, arrays, cubes and volumes with linear/sRGB views and typeless storage |
| `10-clear` | ClearView conversions, rectangles, predication and discard hints |
| `10-buffer-targets` | Buffer RTVs with protected bytes, view-relative coordinates, blends, occlusion counts and invalid ranges |
| `10-typed-buffers` | Typed buffer SRVs, view bounds, defaults for missing components, views crossing internal row boundaries |
| `10-paired-rgb` | Both paired RGB byte arrangements as standalone resources |
| `10-copy-bits` | Raw copies between compatible formats preserving NaN payloads and sign bits |
| `10-states` | Blend factors including dual source, write masks and scissor |
| `10-compressed` | BC1 to BC5 regions, raw blocks, mip tails, linear/sRGB and signed sampling |
| `10-subresources` | Non-power-of-two mips and layers of every topology, staging maps, partial updates, selected views |
| `10-inputs` | Binding offsets, draw starts, BaseVertex, missing layout elements, `WRITE_DISCARD` vertex and index updates |
| `10-constant-windows` | D3D11.1 constant-buffer offsets, including windows outside the allocation |
| `11-raster` | Pixel UAVs and early depth/stencil across retained geometry slices |
| `11-1` | FL11_1: logic operations, forced sample counts, UAVs at every stage, 16-bit formats, constant buffer offsets, ClearView, discards |
| `11-sm5`, `11-compute-core`, `11-layered` | SM5 arithmetic, compute, GS array and viewport selection |
| `11-compute` | Every SM5 group in one device. `11-eval`, `11-linkage`, `11-formats`, `11-tessellation`, `11-execution` and `11-clears` run one group each |
| `11-conditional-views` | A view whose shape mismatches the shader, legal where a uniform branch skips the access |
| `11-limits` | 16K extents, 15 mips, 2048 layers, cube arrays and register indexing |
| `11-srgb-present`, `11-stretch-present` | sRGB back buffers, `11-srgb-present-full` in fullscreen too, and stretched presentation |
| `11-staging-structured` | A CPU-read structured staging buffer |
| `11-power`, `11-offer` | State across save/restore, offer under pressure in the same segment as `10h` |
| `11-admission` | Long shaders and GPU loops, mixed MRTs, nonfinite clears, raw-bit UAV casts, indirect and tessellation |

`d3d12-workload` prints what the adapter and WARP read back for line-by-line comparison: copies, root signatures, placed and reserved resources, geometry and compute, ExecuteIndirect, views, multisampling, queries, predication, stream output, typed UAV loads, min/max filtering and tiled resources. `hold MS` and `hold-tiled` keep objects across a save, `present` opens a flip-model chain, `removal` checks a replacement device, and `sm6` compiles to DXIL with the `dxcompiler.dll` beside it.

Two programs drive the kernel driver through D3DKMT alone. The [residency workload](guest/residency-workload.cpp) keeps markers at both ends of every page across explicit eviction (`s`, the routine case) and across overcommit of a segment of 1 to 4 GiB (no argument, or `m` for mixed sizes). The [sharing workload](guest/sharing-workload.cpp), also for x86, checks cross-process grants, independent MOB bytes, a fault on ungranted access and last-close denial. The [desktop workload](guest/desktop-workload.cpp) checks each output's modes and scanlines (`modes`), vertical-blank waits (`vsync`) and DWM composition through window moves, resizes and scrolls, which `latency` times step by step. Supply the host viewport first, since the native KMD reports an output with no preferred mode as disconnected.

