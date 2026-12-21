//! Generates EWDK bindings and cross-links the Windows drivers inside the
//! builder image, which compiles this file with `rustc` alone: it runs before
//! any Cargo workspace exists for the Windows targets.
use std::{
    env, fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

// The agent's resource writer, which gives the drivers' images their
// version information too.
#[allow(dead_code)]
#[path = "../../src/guest/agent/resource.rs"]
mod resource;

type Result<T = ()> = std::result::Result<T, String>;

/// The guest programs each ARM64 package carries.
const PROBES: [&str; 3] = ["sharing-workload", "residency-workload", "desktop-workload"];
const SDK_INCLUDES: [&str; 5] = ["msvc", "km", "um", "shared", "ucrt"];
/// A real-guest API program, which links more than the probes do.
struct Workload {
    name: &'static str,
    /// What it imports, by DLL, each function with the bytes of its
    /// arguments on x86. Import libraries are made here, since the SDK
    /// layout carries none of these.
    imports: &'static [(&'static str, &'static [(&'static str, u32)])],
    /// Without the C runtime the program enters at `mainCRTStartup`.
    runtime: bool,
}

/// The D3D9 to D3D11 program, for every architecture a guest runs.
const GRAPHICS: Workload = Workload {
    name: "graphics-workload",
    imports: &[
        ("d3d11", &[("D3D11CreateDevice", 40), ("D3D11CreateDeviceAndSwapChain", 48)]),
        ("d3d9", &[("Direct3DCreate9", 4), ("Direct3DCreate9Ex", 8)]),
        ("d3d10", &[("D3D10CreateDevice", 24), ("D3D10CreateDeviceAndSwapChain", 32)]),
        ("d3d10_1", &[("D3D10CreateDevice1", 28), ("D3D10CreateDeviceAndSwapChain1", 36)]),
        ("d2d1", &[("D2D1CreateFactory", 16)]),
        ("gdi32", &[("GetPixel", 12)]),
        ("dxgi", &[("CreateDXGIFactory", 8), ("CreateDXGIFactory1", 8), ("CreateDXGIFactory2", 12)]),
        ("d3dcompiler_47", &[("D3DCompile", 44), ("D3DReflect", 16)]),
    ],
    runtime: false,
};

/// The D3D12 program compares the adapter with WARP and exercises OpenGL
/// through the Compatibility Pack.
const D3D12: Workload = Workload {
    name: "d3d12-workload",
    imports: &[
        ("d3d11", &[("D3D11CreateDevice", 40)]),
        ("d3d12", &[("D3D12CreateDevice", 16), ("D3D12SerializeRootSignature", 16), ("D3D12GetDebugInterface", 8)]),
        ("dxgi", &[("CreateDXGIFactory1", 8), ("CreateDXGIFactory2", 12)]),
        ("d3dcompiler_47", &[("D3DCompile", 44)]),
        ("gdi32", &[("ChoosePixelFormat", 8), ("SetPixelFormat", 12), ("SwapBuffers", 4)]),
        (
            "opengl32",
            &[
                ("wglCreateContext", 4), ("wglMakeCurrent", 8), ("wglDeleteContext", 4), ("wglGetProcAddress", 4),
                ("glGetString", 4), ("glGetError", 0), ("glClearColor", 16), ("glClearDepth", 8), ("glClear", 4),
                ("glViewport", 16), ("glReadPixels", 28), ("glDrawArrays", 12), ("glEnable", 4), ("glDisable", 4),
                ("glDepthFunc", 4), ("glGenTextures", 8), ("glBindTexture", 8), ("glTexImage2D", 36),
                ("glTexParameteri", 12), ("glScissor", 16), ("glFinish", 0), ("glGetIntegerv", 8),
            ],
        ),
    ],
    runtime: true,
};
const ALLOW_TYPES: &str = "(THUFUR_.*|D3D12DDI.*|KSPIN_LOCK|KTIMER|KDPC|KEVENT|KMUTEX|D3D.*DEVICEFUNCS|DRIVER_INITIALIZATION_DATA|DXGK_START_INFO|DXGK_DEVICE_INFO|DXGKRNL_INTERFACE|DXGK_DRIVERCAPS|DXGK_QUERYSEGMENTOUT4|DXGK_SEGMENTDESCRIPTOR4|DXGK_GPUMMUCAPS|DXGK_PAGE_TABLE_LEVEL_DESC|DXGK_QUERYPAGETABLELEVELDESCIN|DXGK_PHYSICALADAPTERCAPS|UNICODE_STRING|OBJECT_ATTRIBUTES|D3D10DDIARG_OPENADAPTER|D3D10_2DDI_ADAPTERFUNCS|D3D10_2DDIARG_GETCAPS|D3DDDIARG_OPENADAPTER|D3DDDI_ADAPTERFUNCS|D3DDDIARG_GETCAPS|D3DDDICAPS_TYPE|D3DCAPS9|FORMATOP|DDRAW_CAPS|DDRAW_MODE_SPECIFIC_CAPS|D3DDDIARG_GETMULTISAMPLEQUALITYLEVELS)";
const ALLOW_FUNCTIONS: &str = "(DxgkInitialize|ZwCreateKey|ZwSetValueKey|ZwFlushKey|ZwClose|ExAllocatePool2|ExFreePoolWithTag|KeBugCheckEx|KeAcquireSpinLockRaiseToDpc|KeReleaseSpinLock|KeTryToAcquireSpinLockAtDpcLevel|KeReleaseSpinLockFromDpcLevel|KeInitializeDpc|KeInsertQueueDpc|KeInitializeTimerEx|KeSetTimerEx|KeCancelTimer|KeFlushQueuedDpcs|KeInitializeEvent|KeSetEvent|KeClearEvent|KeInitializeMutex|KeReleaseMutex|KeWaitForSingleObject|KeQueryPerformanceCounter|MmAllocateContiguousMemorySpecifyCache|MmFreeContiguousMemory|MmGetPhysicalAddress|MmCopyMemory|MmAddPhysicalMemory|MmRemovePhysicalMemory|PsCreateSystemThread|ObReferenceObjectByHandle|ObfDereferenceObject|ZwQuerySystemInformation)";
const ALLOW_VARS: &str = "(THUFUR_.*|DXGK_.*_UNKNOWN|DXGKDDI_INTERFACE_VERSION_WDDM2_0|OBJ_KERNEL_HANDLE|REG_DWORD|KEY_SET_VALUE|REG_OPTION_NON_VOLATILE|PsThreadType)";
const OPAQUE_TYPES: &str = "(_DEVICE_OBJECT|_DRIVER_OBJECT|D3D10.*DEVICEFUNCS|D3D11DDI_DEVICEFUNCS|D3D11_1DDI_VIDEODEVICEFUNCS|D3DWDDM.*DEVICEFUNCS)";
/// The network miniport's NDIS surface.
const NET_TYPES: &str = "(THUFUR_.*|NDIS_MINIPORT_DRIVER_CHARACTERISTICS|NDIS_MINIPORT_ADAPTER_REGISTRATION_ATTRIBUTES|NDIS_MINIPORT_ADAPTER_GENERAL_ATTRIBUTES|NDIS_MINIPORT_ADAPTER_OFFLOAD_ATTRIBUTES|NDIS_MINIPORT_ADAPTER_ATTRIBUTES|NDIS_MINIPORT_INTERRUPT_CHARACTERISTICS|NDIS_MINIPORT_INIT_PARAMETERS|NDIS_MINIPORT_PAUSE_PARAMETERS|NDIS_MINIPORT_RESTART_PARAMETERS|NDIS_SG_DMA_DESCRIPTION|NDIS_OFFLOAD|NDIS_STATISTICS_INFO|NDIS_INTERRUPT_MODERATION_PARAMETERS|NDIS_OID_REQUEST|NDIS_STATUS_INDICATION|NDIS_LINK_STATE|NDIS_HALT_ACTION|NDIS_SHUTDOWN_ACTION|NET_DEVICE_PNP_EVENT|NET_BUFFER_LIST_POOL_PARAMETERS|NET_BUFFER_LIST|NET_BUFFER|MDL|CM_PARTIAL_RESOURCE_LIST|UNICODE_STRING|KSPIN_LOCK|IO_ERROR_LOG_PACKET)";
const NET_FUNCTIONS: &str = "(NdisMRegisterMiniportDriver|NdisMDeregisterMiniportDriver|NdisMSetMiniportAttributes|NdisMMapIoSpace|NdisMUnmapIoSpace|NdisMRegisterScatterGatherDma|NdisMDeregisterScatterGatherDma|NdisMAllocateSharedMemory|NdisMFreeSharedMemory|NdisMRegisterInterruptEx|NdisMDeregisterInterruptEx|NdisMSendNetBufferListsComplete|NdisMPauseComplete|NdisMIndicateReceiveNetBufferLists|NdisMIndicateStatusEx|NdisAllocateNetBufferListPool|NdisFreeNetBufferListPool|NdisAllocateNetBufferAndNetBufferList|NdisFreeNetBufferList|NdisAllocateMdl|NdisFreeMdl|NdisGetDataBuffer|NdisMSleep|NdisWriteErrorLogEntry|IoAllocateErrorLogEntry|IoWriteErrorLogEntry|ExAllocatePool2|ExFreePoolWithTag|KeBugCheckEx|KeAcquireSpinLockRaiseToDpc|KeReleaseSpinLock)";
const NET_VARS: &str = "(THUFUR_.*|OID_GEN_.*|OID_802_3_.*|OID_TCP_OFFLOAD_.*|OID_OFFLOAD_ENCAPSULATION|NDIS_PACKET_TYPE_.*|NDIS_MAC_OPTION_.*|NDIS_STATISTICS_FLAGS_VALID_.*|NDIS_RECEIVE_FLAGS_.*|NDIS_SEND_FLAGS_.*|NDIS_SEND_COMPLETE_FLAGS_.*|NDIS_OBJECT_TYPE_.*|NDIS_MINIPORT_ATTRIBUTES_.*|NDIS_ENCAPSULATION_IEEE_802_3|NDIS_OFFLOAD_SUPPORTED|NDIS_OFFLOAD_NOT_SUPPORTED|NDIS_TCP_LARGE_SEND_OFFLOAD_V2_TYPE|NDIS_SG_DMA_64_BIT_ADDRESS|NDIS_LINK_SPEED_UNKNOWN|IF_TYPE_ETHERNET_CSMACD)";

/// A driver whose bindings come from its own `wrapper.h`.
struct Binding {
    kind: &'static str,
    directory: &'static str,
    types: &'static str,
    functions: &'static str,
    vars: &'static str,
}

const BINDINGS: [Binding; 3] = [
    Binding { kind: "kmd", directory: "src/driver/display/kmd", types: ALLOW_TYPES, functions: ALLOW_FUNCTIONS, vars: ALLOW_VARS },
    Binding { kind: "umd", directory: "src/driver/display/umd", types: ALLOW_TYPES, functions: ALLOW_FUNCTIONS, vars: ALLOW_VARS },
    Binding { kind: "net", directory: "src/driver/network", types: NET_TYPES, functions: NET_FUNCTIONS, vars: NET_VARS },
];
const CATALOGS: [&str; 2] = ["thufur.cat", "thufur-x64.cat"];
/// The package's signed images.
const IMAGES: [&str; 6] = [
    "thufur-kmd.sys", "thufur-net.sys", "thufur-umd.dll", "thufur-umd32.dll",
    "thufur-kmd-x64.sys", "thufur-umd-x64.dll",
];
/// The Thufur Tools agent's builds: the image's folder, the target and the
/// SDK's libraries for its CRT and imports. The x86 agent is also the
/// image's Setup.
const AGENTS: [(&str, &str, &str); 3] = [
    ("arm64", "aarch64-pc-windows-msvc", "lib"),
    ("x64", "x86_64-pc-windows-msvc", "lib/x64"),
    ("x86", "i686-pc-windows-msvc", "lib/x86"),
];

/// What a run names: the sources, the SDK, the output and the common flags.
struct Build {
    source: PathBuf,
    sdk: PathBuf,
    out: PathBuf,
    /// The signing key and certificate, kept outside every build.
    signing: PathBuf,
    cargo_env: Vec<(String, String)>,
}

fn s(path: impl AsRef<Path>) -> String {
    path.as_ref().display().to_string()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

fn run(program: &str, args: &[String]) -> Result {
    run_with(program, args, &[], Stdio::inherit()).map(drop)
}

/// Runs `program` with `env`, sending its standard output to `stdout`.
fn run_with(
    program: &str,
    args: &[String],
    env: &[(String, String)],
    stdout: Stdio,
) -> Result<Vec<u8>> {
    let piped = Command::new(program)
        .args(args)
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdout(stdout)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !piped.status.success() {
        return Err(format!("{program} failed: {}", piped.status));
    }
    Ok(piped.stdout)
}

fn write_changed(path: &Path, content: &[u8]) -> Result {
    if fs::read(path).is_ok_and(|held| held == content) {
        return Ok(());
    }
    // An older build may have preserved a source file's read-only mode.
    if let Ok(meta) = fs::metadata(path)
        && meta.permissions().readonly()
    {
        let mut permissions = meta.permissions();
        permissions.set_mode(permissions.mode() | 0o200);
        fs::set_permissions(path, permissions).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    fs::write(path, content).map_err(|e| format!("{}: {e}", path.display()))
}

/// The version information of the image `file` from the INF in
/// `src/driver/FOLDER`: its `DriverVer`'s version and its Disk and Provider
/// strings, written beside the build as `FILE.res`.
fn driver_resources(source: &Path, out: &Path, inf: &str, kind: resource::Kind, file: &str) -> Result<PathBuf> {
    let path = source.join("src/driver").join(inf);
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    // A key's value in the text that follows `section`.
    let value = |section: &str, key: &str| {
        text.split_once(section)
            .map_or("", |(_, rest)| rest)
            .lines()
            .find_map(|line| line.strip_prefix(key)?.trim().strip_prefix('='))
            .map(|value| value.trim().trim_matches('"'))
            .ok_or_else(|| format!("{} has no {key} in {section}", path.display()))
    };
    let version = value("[Version]", "DriverVer")?.split(',').nth(1).unwrap_or_default().trim();
    let parts = resource::parts(version).ok_or_else(|| format!("{}: DriverVer {version}", path.display()))?;
    let strings = [
        ("FileDescription", value("[Strings]", "Disk")?),
        ("FileVersion", version),
        ("LegalCopyright", "Copyright (c) 2026 Akarin."),
        ("OriginalFilename", file),
        ("ProductName", value("[Strings]", "Provider")?),
        ("ProductVersion", version),
    ];
    let mut resources = resource::Resources::default();
    resources.version(parts, kind, &[(0x0409, &strings)]);
    let res = out.join(format!("{file}.res"));
    write_changed(&res, &resources.into_bytes())?;
    Ok(res)
}

fn copy_changed(from: &Path, to: &Path) -> Result {
    let bytes = fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?;
    write_changed(to, &bytes)
}

/// Mirrors `from` into `to`, copying only changed files and removing what
/// `from` no longer holds, so that a deleted source never builds again;
/// `keep` names what other copies put in `to`.
fn copy_tree(from: &Path, to: &Path, keep: &[&str]) -> Result {
    fs::create_dir_all(to).map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    for entry in fs::read_dir(from).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let target = to.join(entry.file_name());
        match entry.path().is_dir() {
            true => copy_tree(&entry.path(), &target, &[])?,
            false => copy_changed(&entry.path(), &target)?,
        }
        names.push(entry.file_name());
    }
    for entry in fs::read_dir(to).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if names.contains(&name) || keep.iter().any(|kept| name == *kept) {
            continue;
        }
        match entry.path().is_dir() {
            true => fs::remove_dir_all(entry.path()),
            false => fs::remove_file(entry.path()),
        }
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn json(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `path` as a VFS overlay directory named `name`.
fn overlay(path: &Path, name: &str) -> Result<String> {
    let mut contents = Vec::new();
    for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let file = entry.file_name().to_string_lossy().into_owned();
        contents.push(match entry.path().is_dir() {
            true => overlay(&entry.path(), &file)?,
            false => format!(
                r#"{{"type":"file","name":{},"external-contents":{}}}"#,
                json(&file),
                json(&s(entry.path()))
            ),
        });
    }
    Ok(format!(
        r#"{{"type":"directory","name":{},"contents":[{}]}}"#,
        json(name),
        contents.join(",")
    ))
}

/// Windows SDK includes mix filename case, so clang sees an exact VFS map.
fn headers(sdk: &Path, temporary: &Path) -> Result<Vec<String>> {
    let roots = SDK_INCLUDES
        .iter()
        .map(|name| overlay(&sdk.join(name), &s(sdk.join(name))))
        .collect::<Result<Vec<_>>>()?;
    let path = temporary.join("headers.json");
    let map = format!(
        r#"{{"version":0,"case-sensitive":"false","roots":[{}]}}"#,
        roots.join(",")
    );
    fs::write(&path, map).map_err(|e| e.to_string())?;
    let mut flags = vec![
        "-ivfsoverlay".into(),
        s(path),
        "--target=aarch64-pc-windows-msvc".into(),
        "-fms-extensions".into(),
        "-fms-compatibility".into(),
        "-D__ptr32=".into(),
        "-D__ptr64=".into(),
        "-DNTDDI_VERSION=0x0A00000B".into(),
        "-D_ARM64_=1".into(),
    ];
    for name in SDK_INCLUDES {
        flags.extend(["-isystem".into(), s(sdk.join(name))]);
    }
    Ok(flags)
}

fn bindings(source: &Path, out: &Path, clang: &[String], binding: &Binding) -> Result {
    let kind = binding.kind;
    let mut args = vec![s(source.join(binding.directory).join("wrapper.h"))];
    args.extend(strings(&[
        "--use-core",
        "--ctypes-prefix",
        "core::ffi",
        "--no-layout-tests",
        "--no-doc-comments",
        "--allowlist-type",
        binding.types,
        "--allowlist-function",
        binding.functions,
        "--allowlist-var",
        binding.vars,
        "--opaque-type",
        OPAQUE_TYPES,
        "--",
    ]));
    args.extend_from_slice(clang);
    let text = run_with("bindgen", &args, &[], Stdio::piped())?;
    let mut text = String::from_utf8(text).map_err(|e| e.to_string())?;
    if kind == "umd" {
        // Bindgen folds WINAPI into C on 64-bit targets, while Rust retains
        // distinct C and system types. These DDI callbacks all use WINAPI.
        text = text
            .replace("extern \"C\"", "extern \"system\"")
            .replace("extern \"stdcall\"", "extern \"system\"");
    }
    write_changed(&out.join(format!("{kind}.rs")), text.as_bytes())
}

/// The guest workspace: the drivers and the Thufur Tools agent with the
/// root's package fields, lints and profiles, so the Linux build does not
/// need the app's dependencies.
fn workspace_manifest(root: &str) -> String {
    let mut manifest = String::from(
        "[workspace]\nmembers=[\"protocol\",\"dxil\",\"display/kmd\",\"display/umd\",\"network\",\"guest/protocol\",\"guest/session\",\"guest/agent\"]\nresolver=\"3\"\n",
    );
    let mut kept = false;
    for line in root.lines() {
        if line.starts_with('[') {
            kept = ["[workspace.package]", "[workspace.lints.", "[profile.release]", "[profile.driver]", "[profile.agent]"]
                .iter()
                .any(|section| line.starts_with(section));
        }
        if kept {
            manifest.push_str(line);
            manifest.push('\n');
        }
    }
    manifest
}

fn target_flags(clang: &[String], target: &str, macro_name: &str) -> Vec<String> {
    let mut flags: Vec<String> = clang
        .iter()
        .filter(|flag| !flag.starts_with("--target=") && *flag != "-D_ARM64_=1")
        .cloned()
        .collect();
    flags.extend([format!("--target={target}"), format!("-D{macro_name}=1")]);
    flags
}

impl Build {
    fn cargo(&self, env: &[(String, String)], args: &[String]) -> Result {
        run_with("cargo", args, env, Stdio::inherit()).map(drop)
    }

    fn manifest_args(&self, target: &str, profile: &str, packages: &[&str]) -> Vec<String> {
        let mut args = strings(&["--offline", "--manifest-path"]);
        args.push(s(self.out.join("project/Cargo.toml")));
        args.extend(strings(&["--target", target, "--profile", profile]));
        for package in packages {
            args.extend(["-p".into(), package.to_string()]);
        }
        args
    }

    fn check_and_build(
        &self,
        env: &[(String, String)],
        cargo: &[String],
        check_only: bool,
    ) -> Result {
        let mut clippy = vec!["clippy".to_string()];
        clippy.extend_from_slice(cargo);
        clippy.extend(strings(&["--lib", "--bins", "--", "-D", "warnings"]));
        self.cargo(env, &clippy)?;
        if check_only {
            return Ok(());
        }
        let mut build = vec!["build".to_string()];
        build.extend_from_slice(cargo);
        self.cargo(env, &build)
    }

    /// Lints and builds the agent for each architecture into `agent/`.
    fn agents(&self, check_only: bool) -> Result {
        for (folder, target, libraries) in AGENTS {
            let libraries = self.sdk.join(libraries);
            let mut env: Vec<(String, String)> = self
                .cargo_env
                .iter()
                .filter(|(name, _)| name != "RUSTFLAGS")
                .cloned()
                .collect();
            env.push((
                "RUSTFLAGS".into(),
                format!(
                    // The CRT's libraries name PDBs the SDK does not carry.
                    "-C target-feature=+crt-static -C linker=lld-link -C link-arg=/ignore:4099 -L native={} -L native={}",
                    s(libraries.join("crt")),
                    s(libraries.join("um"))
                ),
            ));
            let cargo = self.manifest_args(target, "agent", &["thufur-agent"]);
            self.check_and_build(&env, &cargo, check_only)?;
            if check_only {
                continue;
            }
            let to = self.out.join("agent").join(folder);
            fs::create_dir_all(&to).map_err(|e| e.to_string())?;
            let built = self.out.join(format!("target/{target}/agent/thufur-agent.exe"));
            copy_changed(&built, &to.join("thufur-agent.exe"))?;
        }
        Ok(())
    }

    /// Compiles a guest program and starts its link command.
    fn compile_guest(
        &self,
        source: &str,
        clang: &[String],
        flags: &[&str],
        machine: &str,
        libraries: &Path,
        name: &str,
    ) -> Result<Vec<String>> {
        let object = self.out.join(format!("{name}.obj"));
        let mut args = clang.to_vec();
        args.extend(strings(&["-O2", "-fno-exceptions", "-fno-rtti"]));
        args.extend(strings(flags));
        args.extend([
            "-I".into(),
            s(self.out.join("generated")),
            "-c".into(),
            s(self.source.join(format!("tests/guest/{source}.cpp"))),
            "-o".into(),
            s(&object),
        ]);
        run("clang++", &args)?;
        Ok(vec![
            "/subsystem:console".into(),
            format!("/machine:{machine}"),
            format!("/out:{}/{name}.exe", s(self.out.join("package"))),
            s(object),
            format!("/libpath:{}", s(libraries)),
        ])
    }

    /// Compiles and links `workload` for `machine` into `name` in the
    /// package, against import libraries made for what it names.
    fn workload(
        &self,
        workload: &Workload,
        clang: &[String],
        machine: &str,
        libraries: &Path,
        name: &str,
    ) -> Result {
        let flags = ["-std=c++17", "-mno-stack-arg-probe", "-D_CRT_SECURE_NO_WARNINGS"];
        let mut link = self.compile_guest(workload.name, clang, &flags, machine, libraries, name)?;
        let imports = self.out.join("imports").join(machine);
        fs::create_dir_all(&imports).map_err(|e| e.to_string())?;
        // x86 names a stdcall function with the bytes of its arguments,
        // which the DLL's export leaves out.
        let (target, decorated) = match machine {
            "x86" => ("i386", true),
            "x64" => ("i386:x86-64", false),
            _ => ("arm64", false),
        };
        for (dll, functions) in workload.imports {
            let mut definition = format!("LIBRARY {dll}.dll\nEXPORTS\n");
            for (function, bytes) in *functions {
                definition += function;
                if decorated {
                    definition += &format!("@{bytes}");
                }
                definition += "\n";
            }
            let (def, lib) = (imports.join(format!("{dll}.def")), imports.join(format!("{dll}.lib")));
            fs::write(&def, definition).map_err(|e| e.to_string())?;
            let mut args = strings(&["-m", target, "-d"]);
            args.extend([s(def), "-l".into(), s(&lib)]);
            if decorated {
                args.push("-k".into());
            }
            run("llvm-dlltool", &args)?;
            link.push(s(lib));
        }
        if workload.runtime {
            link.push(format!("/libpath:{}", s(libraries.with_file_name("crt"))));
            link.extend(strings(&[
                "libcmt.lib",
                "libucrt.lib",
                "libvcruntime.lib",
                "legacy_stdio_definitions.lib",
            ]));
        } else {
            link.extend(strings(&["/nodefaultlib", "/entry:mainCRTStartup", "shell32.lib"]));
        }
        link.extend(strings(&["kernel32.lib", "user32.lib", "ole32.lib", "uuid.lib"]));
        run("lld-link", &link)
    }

    /// Compiles and links guest program `probe` into `name` in the package.
    fn probe(
        &self,
        probe: &str,
        clang: &[String],
        machine: &str,
        libraries: &Path,
        name: &str,
    ) -> Result {
        let mut link = self.compile_guest(probe, clang, &["-fno-builtin"], machine, libraries, name)?;
        link.extend(strings(&["/entry:mainCRTStartup", "/nodefaultlib", "kernel32.lib", "user32.lib"]));
        run("lld-link", &link)
    }

    /// The ARM64X and WoW64 UMDs from the same sources and SDK contracts.
    fn umds(&self, clang: &[String], diagnostics: bool, check_only: bool) -> Result {
        let sdk = &self.sdk;
        let [umd, umd32, umd64] = ["thufur-umd.dll", "thufur-umd32.dll", "thufur-umd-x64.dll"]
            .map(|file| driver_resources(&self.source, &self.out, "display/thufur.inf", resource::Kind::Dll, file));
        let (umd, umd32, umd64) = (umd?, umd32?, umd64?);
        for (arch, target, header_target, macro_name, libraries) in [
            (
                "x64",
                "x86_64-pc-windows-msvc",
                "x86_64-pc-windows-msvc",
                "_AMD64_",
                sdk.join("lib/x64"),
            ),
            (
                "arm64ec",
                "arm64ec-pc-windows-msvc",
                "x86_64-pc-windows-msvc",
                "_ARM64EC_",
                sdk.join("lib"),
            ),
            (
                "x86",
                "i686-pc-windows-msvc",
                "i686-pc-windows-msvc",
                "_X86_",
                sdk.join("lib/x86"),
            ),
        ] {
            let generated = self.out.join(arch);
            fs::create_dir_all(&generated).map_err(|e| e.to_string())?;
            let mut flags = target_flags(clang, header_target, macro_name);
            if arch == "arm64ec" {
                // Parse the EC data ABI as x64. Clang 14 reserves two names
                // the SDK's EC-only softintrin.h defines; neither is emitted.
                flags.extend(strings(&[
                    "-D_M_ARM64EC=1",
                    "-D__stosb=thufur_header_stosb",
                    "-D__ud2=thufur_header_ud2",
                ]));
            }
            let mut packages = vec!["thufur-umd"];
            if arch == "x64" {
                bindings(&self.source, &generated, &flags, &BINDINGS[0])?;
                packages.push("thufur-kmd");
            }
            bindings(&self.source, &generated, &flags, &BINDINGS[1])?;
            let mut settings = self.cargo_env.clone();
            settings.retain(|(name, _)| !name.starts_with("THUFUR_DRIVER_"));
            settings.push(("THUFUR_DRIVER_BINDINGS".into(), s(&generated)));
            settings.push(("THUFUR_DRIVER_LIBS".into(), s(libraries)));
            // Cargo links the x86 and x64 UMDs. The ARM64X DLL is linked below.
            if arch != "arm64ec" {
                settings.push(("THUFUR_DRIVER_RESOURCES".into(), s(if arch == "x64" { &umd64 } else { &umd32 })));
            }
            let mut cargo = self.manifest_args(target, "driver", &packages);
            if arch == "x64" && diagnostics {
                cargo.extend(strings(&["--features", "thufur-kmd/diagnostics"]));
            }
            self.check_and_build(&settings, &cargo, check_only)?;
        }
        if check_only {
            return Ok(());
        }
        let package = self.out.join("package");
        let exports = self.out.join("umd.def");
        fs::write(&exports, "EXPORTS\n    OpenAdapter\n    OpenAdapter10_2\n    OpenAdapter12\n").map_err(|e| e.to_string())?;
        let mut args = vec![
            "/dll".to_string(),
            "/machine:arm64x".into(),
            "/opt:ref".into(),
            format!("/out:{}/thufur-umd.dll", s(&package)),
            format!("/map:{}/thufur-umd.map", s(&self.out)),
            format!("/def:{}", s(&exports)),
            format!("/defarm64native:{}", s(&exports)),
            s(&umd),
            s(self
                .out
                .join("target/aarch64-pc-windows-msvc/driver/thufur_umd.lib")),
            s(self
                .out
                .join("target/arm64ec-pc-windows-msvc/driver/thufur_umd.lib")),
            format!("/libpath:{}", s(sdk.join("lib/crt"))),
            format!("/libpath:{}", s(sdk.join("lib/um"))),
            "libcmt.lib".into(),
            "libvcruntime.lib".into(),
            "libucrt.lib".into(),
        ];
        let mut libraries: Vec<_> = fs::read_dir(sdk.join("lib/um"))
            .map_err(|e| e.to_string())?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|extension| extension == "lib"))
            .collect();
        libraries.sort();
        args.extend(libraries.iter().map(s));
        run("lld-link", &args)?;
        for (arch, target, macro_name, libraries) in [
            (
                "x64",
                "x86_64-pc-windows-msvc",
                "_AMD64_",
                sdk.join("lib/x64/um"),
            ),
            (
                "x86",
                "i686-pc-windows-msvc",
                "_X86_",
                sdk.join("lib/x86/um"),
            ),
        ] {
            let flags = target_flags(clang, target, macro_name);
            let dll = if arch == "x64" { "thufur-umd-x64.dll" } else { "thufur-umd32.dll" };
            fs::copy(self.out.join(format!("target/{target}/driver/thufur_umd.dll")), package.join(dll))
                .map_err(|e| e.to_string())?;
            if arch == "x64" {
                self.workload(&D3D12, &flags, arch, &libraries, "d3d12-workload-x64")?;
            }
            for probe in PROBES.into_iter().filter(|&p| arch == "x64" || p == "sharing-workload") {
                self.probe(probe, &flags, arch, &libraries, &format!("{probe}-{arch}"))?;
            }
            self.workload(&GRAPHICS, &flags, arch, &libraries, &format!("{}-{arch}", GRAPHICS.name))?;
        }
        Ok(())
    }

    /// Signs the package's images and the agents with a development
    /// certificate, created on first use, and puts the certificate in the
    /// package.
    fn sign(&self) -> Result {
        let package = self.out.join("package");
        let (key, cert) = certificate(&self.signing)?;
        let mut args = strings(&["x509", "-in"]);
        args.extend([
            s(&cert),
            "-outform".into(),
            "DER".into(),
            "-out".into(),
            s(package.join("test.cer")),
        ]);
        run("openssl", &args)?;
        let images = IMAGES.map(|name| package.join(name)).into_iter();
        Self::sign_files(&key, &cert, images.chain(self.agent_paths()))
    }

    /// The agents' paths in the output.
    fn agent_paths(&self) -> [PathBuf; 3] {
        AGENTS.map(|(folder, ..)| self.out.join("agent").join(folder).join("thufur-agent.exe"))
    }

    /// Signs each of `paths` in place with Thufur's key.
    fn sign_files(key: &Path, cert: &Path, paths: impl IntoIterator<Item = PathBuf>) -> Result {
        for path in paths {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let signed = path.with_file_name(format!("signed-{name}"));
            let mut args = strings(&["sign", "-certs"]);
            args.extend([
                s(cert),
                "-key".into(),
                s(key),
                "-h".into(),
                "sha256".into(),
            ]);
            args.extend([
                "-n".into(),
                "Thufur Tools".into(),
                "-in".into(),
            ]);
            args.extend([s(&path), "-out".into(), s(&signed)]);
            run("osslsigncode", &args)?;
            fs::rename(&signed, &path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Records the digests of the protocol and the package, and the images'
    /// headers.
    fn report(&self) -> Result {
        let package = self.out.join("package");
        let digest = |path: &Path| -> Result<String> {
            let line = run_with("sha256sum", &[s(path)], &[], Stdio::piped())?;
            let line = String::from_utf8_lossy(&line).into_owned();
            Ok(line.split_whitespace().next().unwrap_or("").to_string())
        };
        let mut names: Vec<_> = fs::read_dir(&package)
            .map_err(|e| e.to_string())?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_file())
            .collect();
        names.sort();
        let artifacts = names
            .iter()
            .map(|path| {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                Ok(format!("    {}: {}", json(&name), json(&digest(path)?)))
            })
            .collect::<Result<Vec<_>>>()?;
        let protocol = digest(&self.out.join("project/protocol/src/registers.rs"))?;
        let report = format!(
            "{{\n  \"protocol_sha256\": {},\n  \"artifacts\": {{\n{}\n  }}\n}}\n",
            json(&protocol),
            artifacts.join(",\n")
        );
        fs::write(self.out.join("build.json"), report).map_err(|e| e.to_string())?;
        let mut args = strings(&[
            "--file-headers",
            "--coff-imports",
            "--coff-exports",
            "--coff-basereloc",
            "--coff-load-config",
        ]);
        args.extend(
            IMAGES.map(|name| s(package.join(name))),
        );
        let images = run_with("llvm-readobj", &args, &[], Stdio::piped())?;
        let mut log = fs::File::create(self.out.join("images.txt")).map_err(|e| e.to_string())?;
        log.write_all(&images).map_err(|e| e.to_string())
    }
}

/// Thufur's signing key and certificate in `signing`, created there on first
/// use: the same for every checkout and build, and valid for a century, since
/// the signatures carry no timestamp and PnP rejects an expired signer.
fn certificate(signing: &Path) -> Result<(PathBuf, PathBuf)> {
    let (key, cert) = (signing.join("thufur.key"), signing.join("thufur.pem"));
    if !key.exists() || !cert.exists() {
        let mut args = strings(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:3072",
            "-nodes",
            "-sha256",
            "-days",
            "36500",
            "-subj",
            "/O=Thufur/CN=Thufur",
            "-addext",
            "extendedKeyUsage=codeSigning",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-addext",
            "keyUsage=critical,digitalSignature",
            "-keyout",
        ]);
        args.extend([s(&key), "-out".into(), s(&cert)]);
        run_with("openssl", &args, &[], Stdio::null())?;
        run("chmod", &["600".into(), s(&key)])?;
    }
    Ok((key, cert))
}

fn main() -> Result {
    let (mut sdk, mut out, mut signing) = (None, None, None);
    let (mut catalog_only, mut check_only, mut diagnostics) = (false, false, false);
    let mut agents_only = false;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--sdk" => sdk = args.next().map(PathBuf::from),
            "--output" => out = args.next().map(PathBuf::from),
            "--signing" => signing = args.next().map(PathBuf::from),
            "--catalog-only" => catalog_only = true,
            "--agents-only" => agents_only = true,
            "--check-only" => check_only = true,
            "--diagnostics" => diagnostics = true,
            other => return Err(format!("unknown option {other}")),
        }
    }
    let ((sdk, out), signing) = sdk
        .zip(out)
        .zip(signing)
        .ok_or("--sdk, --output and --signing are required")?;
    fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let out = out.canonicalize().map_err(|e| e.to_string())?;
    if catalog_only {
        let (key, cert) = certificate(&signing)?;
        return Build::sign_files(&key, &cert, CATALOGS.map(|name| out.join("package").join(name)));
    }
    let source = PathBuf::from("/source");
    let project = out.join("project");
    // The guest and VMM crates, the agent's icon and the manifests join the
    // driver sources.
    copy_tree(
        &source.join("src/driver"),
        &project,
        &["app", "guest", "vmm", "Cargo.toml", "Cargo.lock"],
    )?;
    for tree in ["app/windows/Assets", "guest", "vmm/platform", "vmm/protocol"] {
        copy_tree(&source.join("src").join(tree), &project.join(tree), &[])?;
    }
    let root = fs::read_to_string(source.join("Cargo.toml")).map_err(|e| e.to_string())?;
    write_changed(&project.join("Cargo.toml"), workspace_manifest(&root).as_bytes())?;
    // The app's lock pins the agent's crates to those the registry holds.
    copy_changed(&source.join("Cargo.lock"), &project.join("Cargo.lock"))?;
    let cargo_env = vec![
        ("THUFUR_DRIVER_BINDINGS".to_string(), s(&out)),
        ("THUFUR_DRIVER_LIBS".to_string(), s(sdk.join("lib"))),
        ("CARGO_TARGET_DIR".to_string(), s(out.join("target"))),
        (
            "RUSTFLAGS".to_string(),
            "-C target-feature=+crt-static -C linker=lld-link".to_string(),
        ),
    ];
    let build = Build {
        source,
        sdk,
        out,
        signing,
        cargo_env,
    };
    // The agents alone, signed, for a tools image whose drivers and their
    // catalog stay as they are.
    if agents_only {
        build.agents(check_only)?;
        if check_only {
            return Ok(());
        }
        let (key, cert) = certificate(&build.signing)?;
        Build::sign_files(&key, &cert, build.agent_paths())?;
        println!("Windows agents built and signed.");
        return Ok(());
    }
    let include = PathBuf::from("/tmp/driver-headers");
    fs::create_dir(&include).map_err(|e| e.to_string())?;
    let clang = headers(&build.sdk, &include)?;
    for binding in &BINDINGS {
        bindings(&build.source, &build.out, &clang, binding)?;
    }
    let mut cargo = build.manifest_args("aarch64-pc-windows-msvc", "driver", &["thufur-kmd", "thufur-net", "thufur-umd"]);
    if diagnostics {
        cargo.extend(["--features".to_string(), "thufur-kmd/diagnostics".to_string()]);
    }
    build.check_and_build(&build.cargo_env, &cargo, check_only)?;
    build.agents(check_only)?;
    if check_only {
        build.umds(&clang, diagnostics, true)?;
        println!("Windows-target driver and agent checks passed.");
        return Ok(());
    }
    let package = build.out.join("package");
    fs::create_dir_all(&package).map_err(|e| e.to_string())?;
    for name in CATALOGS {
        let _ = fs::remove_file(package.join(name));
    }
    // The display driver's INF and catalog script, the network driver's INF,
    // and the SDK's tools.
    for (from, to, inf_only) in [
        (build.source.join("src/driver/display"), package.clone(), false),
        (build.source.join("src/driver/network"), package.clone(), true),
        (build.sdk.join("tools"), package.join("tools"), false),
    ] {
        fs::create_dir_all(&to).map_err(|e| e.to_string())?;
        for entry in fs::read_dir(&from).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            let wanted = !inf_only || path.extension().is_some_and(|extension| extension == "inf");
            if path.is_file() && wanted {
                copy_changed(&path, &to.join(path.file_name().unwrap()))?;
            }
        }
    }
    let generated = build.out.join("generated/thufur");
    fs::create_dir_all(&generated).map_err(|e| e.to_string())?;
    let mut env = build.cargo_env.clone();
    env.retain(|(name, _)| name != "RUSTFLAGS");
    let mut header = strings(&["run", "--offline", "--quiet", "--manifest-path"]);
    header.push(s(project.join("Cargo.toml")));
    header.extend(strings(&[
        "-p",
        "thufur-driver-protocol",
        "--bin",
        "protocol-header",
    ]));
    let text = run_with("cargo", &header, &env, Stdio::piped())?;
    fs::write(generated.join("protocol-registers.h"), text).map_err(|e| e.to_string())?;
    build.umds(&clang, diagnostics, false)?;
    for (machine, cpu, libraries, driver, name, import, inf, kind) in [
        ("arm64", "aarch64", "lib/km", "thufur_kmd", "thufur-kmd", "displib", "display/thufur.inf", resource::Kind::DisplayDriver),
        ("arm64", "aarch64", "lib/km", "thufur_net", "thufur-net", "ndis", "network/thufur-net.inf", resource::Kind::NetworkDriver),
        ("x64", "x86_64", "lib/x64/km", "thufur_kmd", "thufur-kmd-x64", "displib", "display/thufur.inf", resource::Kind::DisplayDriver),
    ] {
        let file = format!("{name}.sys");
        let version = driver_resources(&build.source, &build.out, inf, kind, &file)?;
        run(
            "lld-link",
            &[
                "/driver".into(),
                "/subsystem:native".into(),
                "/entry:GsDriverEntry".into(),
                "/nodefaultlib".into(),
                "/opt:ref".into(),
                "/tsaware:no".into(),
                format!("/machine:{machine}"),
                format!("/out:{}/{file}", s(&package)),
                format!("/map:{}/{name}.map", s(&build.out)),
                s(build.out.join(format!("target/{cpu}-pc-windows-msvc/driver/{driver}.lib"))),
                s(version),
                format!("/libpath:{}", s(build.sdk.join(libraries))),
                format!("{import}.lib"),
                "ntoskrnl.lib".into(),
                "hal.lib".into(),
                "libcntpr.lib".into(),
                "bufferoverflowfastfailk.lib".into(),
            ],
        )?;
    }
    for probe in PROBES {
        build.probe(
            probe,
            &clang,
            "arm64",
            &build.sdk.join("lib/um"),
            probe,
        )?;
    }
    for workload in [&GRAPHICS, &D3D12] {
        build.workload(
            workload,
            &clang,
            "arm64",
            &build.sdk.join("lib/um"),
            workload.name,
        )?;
    }
    build.sign()?;
    build.report()
}
