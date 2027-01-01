# Tests

The [device host](device-host) simulates guest access to one PCI function through registers, ports and RAM. Check driver compatibility with the [guest programs](#guest-programs) on a real guest.

| Entry point | Coverage |
| --- | --- |
| `make check` | Rust workspace, Metal device suites with and without a [four-sample cap](four_samples.m), memory pool |
| `make check-metal` | Replaces `make check` with the same suites under Metal validation |
| `make check-vulkan` | Device suites on Linux with Vulkan |
| `make check-vmm` | VMM, devices and firmware boot |
| `make check-manager` | VM configuration, bundles, native sessions and Screen Object transport |
| `make check-macos` | Packaged app lifecycle, multiple displays, ARM64/x64 sessions with TPM and Secure Boot |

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

`make check` sets `THUFUR_BACKEND` and runs the backend tests that plain `cargo test` skips.

| Suite | Use it to check |
| --- | --- |
| [legacy.rs](device-host/tests/legacy.rs) | SVGA2/3 rendering and presentation, format 1 restore and backend load failures |
| [dx.rs](device-host/tests/dx.rs) | SM4/SM5 draws, queries across restore, tessellation and compute |
| [extension](device-host/tests/extension) | Fault isolation, fences, paging, pending flips across restore and [D3D12 bindings](device-host/tests/extension/d3d12.rs) |
| [metal_memory.m](metal_memory.m) | Pool reclamation and display pins. Add `CHECK_ARGS=--large-memory` for full-pool cases |

Shared helpers cover [guest access](device-host/src/guest.rs), the [DX pipeline](device-host/src/dx.rs), [extension channels](device-host/src/extension.rs) and [SM4/SM5 assembly](device-host/src/sm4.rs).

## Guest programs

`make driver` builds the programs for ARM64 and x64 (`-x64`), plus x86 (`-x86`) for graphics and sharing. Start the VM with `THUFUR_METAL_SYNC_PIPELINES=1` or `THUFUR_VULKAN_SYNC_PIPELINES=1` so draws wait for pipeline compilation.

### [graphics-workload](guest/graphics-workload.cpp)

Run one mode at a time (default `10`). For software rendering with WARP, use the second name in a pair or append `-warp` to a hyphenated mode. `10-replacement`, `11-power`, `11-offer`, `11-srgb-present-full` and `11-stretch-present` require hardware.

| Mode | Coverage |
| --- | --- |
| `9`, `10`, `10q`/`10w` | D3D9 HAL readback, D3D11 at FL10_0, overlapping occlusion queries |
| `10g`/`10z` | Geometry shaders, stream output, DrawAuto and predication |
| `10b`/`10c`, `10t`/`10u` | Constant-buffer updates and discards. The second pair adds pipeline statistics |
| `10v`/`10x` | Binding limits for slots, arrays and constant buffers |
| `10m` | Sampling live depth views before the default workload |
| `10r`/`10s` | Region operations across formats, arrays and volumes, including `10k` |
| `10i`/`10j` | Vertex input formats |
| `10d`/`10e` | Direct2D, DirectWrite and composition |
| `10p`/`10o`, `10f` | `10p` presents windowed and fullscreen, `10o` windowed only, `10f` fullscreen only |
| `10-runtime` | D3D10 runtime |
| `10-sm41`, `10-sm41-samples` | SM4.1 at FL10_1 or sample queries alone |
| `10h`, `11-offer` | Offer/reclaim at FL10_0 or FL11_0. Requires a 64–512 MiB segment and nonzero local memory budget |
| `10k`/`10l` | Typed and typeless colour formats, blending and sRGB conversion |
| `10n`/`10y` | Depth/stencil formats, view hazards and subresource isolation |
| `10-msaa` | Four-sample colour and depth at FL10_1, including copies, depth loads and resolves |
| `10-mips` | GenerateMips with linear and sRGB views |
| `10-clear` | ClearView conversions, rectangles, predication and discard hints |
| `10-buffer-targets` | Buffer RTV bounds, blending and occlusion |
| `10-typed-buffers` | Typed buffer SRVs, bounds and missing components |
| `10-paired-rgb` | Paired RGB byte layouts |
| `10-copy-bits` | Raw copies preserving NaN payloads and sign bits |
| `10-states` | Blending, write masks and scissor |
| `10-compressed` | BC1–BC5 blocks, mip tails and sampling |
| `10-subresources` | Non-power-of-two mips, layers, staging and partial updates |
| `10-inputs` | Draw offsets, missing layout elements and `WRITE_DISCARD` updates |
| `10-constant-windows` | D3D11.1 constant-buffer offsets, including out-of-bounds windows |
| `11-raster` | Pixel UAVs and early depth/stencil |
| `11-1` | FL11_1 logic operations, forced samples, UAVs and ClearView |
| `11-sm5`, `11-compute-core`, `11-layered` | SM5 arithmetic, compute, array and viewport selection |
| `11-compute` | Combined SM5 workload. Run individual groups with `11-eval`, `11-linkage`, `11-formats`, `11-tessellation`, `11-execution` or `11-clears` |
| `11-conditional-views` | Mismatched views skipped by a uniform branch |
| `11-limits` | Texture dimensions, mips, layers, cube arrays and register indexing |
| `11-srgb-present`, `11-srgb-present-full`, `11-stretch-present` | sRGB back buffers, fullscreen sRGB and stretching |
| `11-staging-structured` | CPU reads from a structured staging buffer |
| `11-admission` | Long shaders, GPU loops, mixed render targets and nonfinite clears |

For these events, replace `<PID>` with the workload's process ID.

- `10-replacement` — At `replacement-ready`, replace the driver and signal `Global\ThufurGraphicsReplacement-<PID>`. After `replacement-presented`, verify the display and signal `Global\ThufurGraphicsReplacementVisible-<PID>`.
- `11-power` — At `power-ready`, save and restore the VM, then signal `Global\ThufurGraphicsPower-<PID>`.

### [d3d12-workload](guest/d3d12-workload.cpp)

Run without arguments to compare adapter and WARP readbacks line by line.

| Arguments | Purpose |
| --- | --- |
| `hold MS`, `hold-tiled MS` | Save and restore when `holding` appears. `MS` sets the pause in milliseconds. `hold-tiled` needs FL11_1 or higher and tiled resources tier 2 or higher on the first adapter |
| `present` | Open a flip-model swap chain |
| `removal` | Remove and recreate the device on the first adapter |
| `sm6` | Compile DXIL with `dxcompiler.dll` beside the executable |
| `opengl` | Check OpenGL rendering, readback and presentation |
| `rate LISTS DRAWS SIZE FRAMES` | Time the first adapter in ms/frame. `LISTS` is clamped to 1–64. `FRAMES` must exceed the 10 warmup frames |

### Driver tests

- [residency-workload](guest/residency-workload.cpp) needs a 1–4 GiB segment. Use `s` for routine eviction, no argument for overcommit or `m` for mixed-size overcommit.
- [sharing-workload](guest/sharing-workload.cpp) checks cross-process grants, ungranted access and denial after the last close.
- [desktop-workload](guest/desktop-workload.cpp) checks composition. Use `modes` for modes and scanlines, `vsync` for vertical blank waits or `latency` for frame timings. Set the host viewport first. An output without a preferred mode appears disconnected.
