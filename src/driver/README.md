# Windows drivers

The display driver is built for ARM64 and x64, and the network driver for ARM64 only.

`make driver` builds in a Docker container with the headers, libraries and tools of the Enterprise WDK 10.0.28000, extracted to `.build/ewdk/sdk/`. Copy them out of the mounted ISO, since the container cannot read the mount reliably. Keep header names as they are, and make library file names lowercase.

| Destination | EWDK source |
| --- | --- |
| `km/`, `shared/`, `um/`, `ucrt/` | `Program Files/Windows Kits/10/Include/10.0.28000.0/` |
| `msvc/` | `Program Files/Microsoft Visual Studio/18/BuildTools/VC/Tools/MSVC/14.50.35717/include/` |
| `lib/km/` | ARM64 `displib`, `ndis`, `ntoskrnl`, `hal`, `libcntpr`, `bufferoverflowfastfailk` from Kits `Lib/10.0.28000.0/km/arm64/` |
| `lib/x64/km/` | The same kernel libraries for x64 except `ndis` |
| `lib/crt/` | ARM64 `libcmt`, `libvcruntime`, `oldnames`, `legacy_stdio_definitions`, `delayimp` from MSVC, and `libucrt` from Kits `Lib/10.0.28000.0/ucrt/arm64/` |
| `lib/um/` | ARM64 `kernel32`, `user32`, `advapi32`, `ntdll`, `userenv`, `ws2_32`, `bcrypt`, `crypt32`, `wintrust`, `dbghelp`, `ole32`, `shell32`, `runtimeobject`, `uuid`, `softintrin`, `arm64rt` from Kits `Lib/10.0.28000.0/um/arm64/` |
| `lib/x86/crt/` | The same six CRT libraries from the x86 MSVC and Kits directories |
| `lib/x86/um/` | The user-mode libraries above from Kits `Lib/10.0.28000.0/um/x86/`, without `arm64rt` |
| `lib/x64/crt/`, `lib/x64/um/` | The same for x64 |
| `tools/` | `signtool.exe`, `wintrust.dll`, `wintrust.dll.ini` and `Microsoft.Windows.Build.Signing.wintrust.dll.manifest` from Kits `bin/10.0.28000.0/arm64/`, and `Inf2Cat.exe` with its manifest, `WindowsProtectedFiles.xml` and the `Microsoft.UniversalStore.HardwareWorkflow.{Cabinets,Catalogs,InfReader,SubmissionBuilder}.dll` files from Kits `bin/10.0.28000.0/x86/` |

To build the `thufur` command for Windows, also copy MSVC's ARM64 and x64 `libcpmt.lib` to `lib/crt/` and `lib/x64/crt/`.

To package the drivers, make their catalogs after each build:

1. Copy `.build/driver/package/` to Windows 11 on ARM64 and run `powershell -NoProfile -ExecutionPolicy Bypass -File .\catalog.ps1 -Inf2Cat .\tools\Inf2Cat.exe` there.
2. Copy `thufur.cat` and `thufur-x64.cat` back to `.build/driver/package/`.
3. Run `script/build-driver --catalog-only` to sign them, then `make tools-image`.
