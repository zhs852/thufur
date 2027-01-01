//! `setup.exe` (x86) delegates to the native-architecture agent under
//! `windows\ARCH` because SetupAPI refuses driver installation from an
//! emulated or WOW64 process.
//!
//! The driver store keeps an existing package with the same `DriverVer` even
//! if its contents changed, and versions only rise at releases, so installing
//! first removes every store package matching our INF names.
use super::{
    notifications, service,
    system::{self, Value, check, owned, wide, wide_path},
    test_mode,
};
use crate::text::Text;
use std::{
    ffi::OsStr,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::Storage::Packaging::Appx::GetPackagesByPackageFamily;
use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::{
        CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT, CM_Get_Device_ID_List_SizeA,
        CM_Get_Device_ID_ListA, CR_SUCCESS, DIIRFLAG_FORCE_INF, DiInstallDriverW,
        DiUninstallDriverW, INFINFO_INF_NAME_IS_ABSOLUTE, SP_INF_INFORMATION,
        SP_ORIGINAL_FILE_INFO_W, SetupGetInfInformationW, SetupQueryInfOriginalFileInformationW,
        SetupSetNonInteractiveMode,
    },
    Foundation::{GENERIC_READ, HANDLE},
    Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, MOVEFILE_DELAY_UNTIL_REBOOT,
        MoveFileExW, OPEN_EXISTING,
    },
    System::{
        IO::DeviceIoControl,
        Ioctl::{FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, IOCTL_STORAGE_EJECT_MEDIA},
        Services::{
            ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW,
            DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
            SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONTROL_STOP,
            SERVICE_ERROR_NORMAL, SERVICE_STATUS, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
            StartServiceW,
        },
        SystemInformation::{
            FirmwareTypeUefi, FirmwareTypeUnknown, GetFirmwareType, GetNativeSystemInfo,
            IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64,
            IMAGE_FILE_MACHINE_I386, PROCESSOR_ARCHITECTURE_AMD64, PROCESSOR_ARCHITECTURE_ARM64,
            PROCESSOR_ARCHITECTURE_INTEL, SYSTEM_INFO,
        },
        Threading::{GetCurrentProcess, GetExitCodeProcess, INFINITE, WaitForSingleObject},
        WindowsProgramming::DRIVE_CDROM,
    },
    UI::{
        Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};
use windows_sys::core::BOOL;

const UNINSTALL: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Thufur Guest Tools";
const STATE: &str = r"SOFTWARE\Thufur\Guest Tools";
const EXECUTABLE: &str = "thufur-agent.exe";
const DRIVERS: [(&str, Text); 2] = [
    ("thufur.inf", Text::DisplayDriverComponent),
    ("thufur-net.inf", Text::NetworkDriverComponent),
];
/// How long the eject waits for the image's programs to end. A window showing
/// the disc also fails the lock, and ejecting closes that.
const EJECT_WAIT: Duration = Duration::from_secs(1);

pub fn setup(arguments: &[String], quiet: bool) -> Result<(), String> {
    let machine = native_machine()?;
    let folder = match machine {
        IMAGE_FILE_MACHINE_ARM64 => "arm64",
        IMAGE_FILE_MACHINE_AMD64 => "x64",
        IMAGE_FILE_MACHINE_I386 => "x86",
        _ => return Err(Text::NoArchitecture.get().into()),
    };
    // The image keeps each architecture's agent and drivers under windows,
    // but for x86, whose agent is Setup itself.
    let native = executable()?.with_file_name("windows").join(folder);
    let agent = native.join(EXECUTABLE);
    if machine != IMAGE_FILE_MACHINE_I386 && !agent.exists() {
        return Err(Text::ImageLacksArchitecture.with(&[folder]));
    }
    let uninstalling = arguments.iter().any(|argument| argument == "uninstall");
    if !quiet && !uninstalling && !confirmed(&native, machine) {
        return Ok(());
    }
    if machine == IMAGE_FILE_MACHINE_I386 {
        return match uninstalling {
            true => uninstall(quiet),
            false => install(quiet),
        };
    }
    let mut command = Command::new(agent);
    command.arg(if uninstalling { "uninstall" } else { "install" });
    if quiet {
        command.arg("/quiet");
    }
    let status = command.status().map_err(|e| e.to_string())?;
    match status.success() {
        true => Ok(()),
        // The agent reported its own failure.
        false => std::process::exit(status.code().unwrap_or(1)),
    }
}

/// The machine Windows runs on, which an emulated x86 process cannot learn
/// from the system's information.
fn native_machine() -> Result<IMAGE_FILE_MACHINE, String> {
    type IsWow64Process2 = unsafe extern "system" fn(HANDLE, *mut u16, *mut u16) -> BOOL;
    // SAFETY: IsWow64Process2's type, from Windows 10 1709.
    let is_wow64 =
        unsafe { system::procedure::<IsWow64Process2>("kernel32.dll", c"IsWow64Process2") };
    if let Some(is_wow64) = is_wow64 {
        let (mut process, mut native) = (0, 0);
        // SAFETY: The current process's pseudo-handle and two out values.
        check(unsafe { is_wow64(GetCurrentProcess(), &mut process, &mut native) })
            .map_err(|e| e.to_string())?;
        return Ok(native);
    }
    // Windows emulates x86 on ARM64 only from 1709 on.
    // SAFETY: An out structure.
    let info = unsafe {
        let mut info: SYSTEM_INFO = std::mem::zeroed();
        GetNativeSystemInfo(&mut info);
        info
    };
    // SAFETY: Every member of the union is plain data.
    Ok(
        match unsafe { info.Anonymous.Anonymous.wProcessorArchitecture } {
            PROCESSOR_ARCHITECTURE_AMD64 => IMAGE_FILE_MACHINE_AMD64,
            PROCESSOR_ARCHITECTURE_ARM64 => IMAGE_FILE_MACHINE_ARM64,
            PROCESSOR_ARCHITECTURE_INTEL => IMAGE_FILE_MACHINE_I386,
            _ => 0,
        },
    )
}

/// The image's drivers, where this Windows can run them: on x64, the display
/// driver's build with its device present, or one the host can bring.
fn drivers(folder: &Path, machine: IMAGE_FILE_MACHINE) -> Option<PathBuf> {
    let path = folder.join("drivers");
    if machine == IMAGE_FILE_MACHINE_ARM64 {
        return Some(path);
    }
    if machine != IMAGE_FILE_MACHINE_AMD64 || system::build() < 19041 {
        return None;
    }
    (present(br"PCI\VEN_5448&DEV_0406&") || replaceable_display()).then_some(path)
}

/// On x64, switching from SVGA II to the Thufur display adapter requires UEFI.
pub(super) fn replaceable_display() -> bool {
    let mut firmware = FirmwareTypeUnknown;
    // SAFETY: A writable firmware type.
    let known = unsafe { GetFirmwareType(&mut firmware) } != 0;
    known && firmware == FirmwareTypeUefi && present(br"PCI\VEN_15AD&DEV_0405&")
}

fn present(prefix: &[u8]) -> bool {
    let filter = windows_sys::core::s!("PCI");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut size = 0;
    // SAFETY: A terminated enumerator name and a writable length.
    if unsafe { CM_Get_Device_ID_List_SizeA(&mut size, filter, flags) } != CR_SUCCESS {
        return false;
    }
    let mut ids = vec![0; size as usize];
    // SAFETY: The buffer holds the requested number of bytes.
    if unsafe { CM_Get_Device_ID_ListA(filter, ids.as_mut_ptr(), size, flags) } != CR_SUCCESS {
        return false;
    }
    ids.split(|&byte| byte == 0)
        .any(|id| id.starts_with(prefix))
}

fn components(drivers: Option<&Path>) -> Vec<&'static str> {
    let mut list = vec![Text::ServiceComponent.get()];
    for (inf, name) in DRIVERS {
        if drivers.is_some_and(|path| path.join(inf).exists()) {
            list.push(name.get());
        }
    }
    list
}

fn missing(drivers: Option<&Path>) -> Vec<&'static str> {
    let mut list = Vec::new();
    if !super::sync::available() {
        list.push(Text::LacksFileSharing.get());
    }
    if drivers.is_none() {
        list.push(Text::LacksDisplayDriver.get());
    }
    list
}

fn has_notifications(folder: &Path) -> bool {
    folder.join(notifications::PACKAGE).is_file() && system::build() >= 19041
}

fn notification_certificate(folder: &Path, drivers: Option<&Path>) -> Option<PathBuf> {
    let path = folder.join("drivers").join(test_mode::CERTIFICATE);
    (drivers.is_none() && has_notifications(folder) && path.is_file()).then_some(path)
}

fn confirmed(folder: &Path, machine: IMAGE_FILE_MACHINE) -> bool {
    let new = thufur_guest_protocol::AGENT_VERSION;
    let installed = system::get(UNINSTALL, "DisplayVersion").and_then(|mut v| v.pop());
    let (question, action) = match installed {
        None => (Text::InstallQuestion.with(&[new]), Text::Install),
        Some(old) if old == new => (Text::ReinstallQuestion.with(&[new]), Text::Reinstall),
        Some(old) => (Text::UpdateQuestion.with(&[&old, new]), Text::Update),
    };
    let mut text = Text::Installs.get().to_string();
    let drivers = drivers(folder, machine);
    for component in components(drivers.as_deref()) {
        text.push_str("\n\u{2022} ");
        text.push_str(component);
    }
    for note in missing(drivers.as_deref()) {
        text.push_str("\n\n");
        text.push_str(note);
    }
    if let Some(consent) = drivers.as_deref().and_then(test_mode::consent) {
        text.push_str("\n\n");
        text.push_str(&consent);
    } else if notification_certificate(folder, drivers.as_deref()).is_some() {
        text.push_str("\n\n");
        text.push_str(Text::NotificationCertificate.get());
    }
    system::ask(&question, &text, action.get())
}

fn eject_later(folder: &Path, installed: &Path) {
    let Some(drive) = folder.components().next() else {
        return;
    };
    let root = wide(&format!("{}\\", drive.as_os_str().display()));
    // SAFETY: A terminated path.
    if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_CDROM {
        let _ = Command::new(installed)
            .arg("eject")
            .arg(drive.as_os_str())
            .spawn();
    }
}

pub fn eject(drive: &str) -> Result<(), String> {
    let path = wide(&format!(r"\\.\{drive}"));
    // SAFETY: A terminated path, opened anew.
    let volume = unsafe {
        owned(CreateFileW(
            path.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        ))
    }
    .map_err(|e| e.to_string())?;
    let control = |code| {
        let mut returned = 0;
        // SAFETY: An open volume and a control code that takes no buffers.
        let ok = unsafe {
            DeviceIoControl(
                volume.as_raw_handle(),
                code,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        ok != 0
    };
    // A lock succeeds once no program runs from the disc.
    let deadline = Instant::now() + EJECT_WAIT;
    while !control(FSCTL_LOCK_VOLUME) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(250));
    }
    control(FSCTL_DISMOUNT_VOLUME);
    match control(IOCTL_STORAGE_EJECT_MEDIA) {
        true => Ok(()),
        false => Err(std::io::Error::last_os_error().to_string()),
    }
}

fn executable() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| e.to_string())
}

pub(super) fn target() -> PathBuf {
    let programs = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    Path::new(&programs).join("Thufur")
}

fn elevate(command: &str, quiet: bool) -> Result<(), String> {
    let executable = executable()?;
    let (verb, file) = (wide("runas"), wide_path(&executable));
    let parameters = wide(&format!("{command}{}", if quiet { " /quiet" } else { "" }));
    let mut execute = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: parameters.as_ptr(),
        // Its first window, the closing task dialog, shows as this says.
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: Terminated strings that outlive the call.
    check(unsafe { ShellExecuteExW(&mut execute) }).map_err(|e| e.to_string())?;
    // SAFETY: SEE_MASK_NOCLOSEPROCESS hands the new process's handle over.
    let process = unsafe { owned(execute.hProcess) }.map_err(|e| e.to_string())?;
    let mut code = 1;
    // SAFETY: Waiting on and reading the exit code of an owned handle.
    unsafe {
        WaitForSingleObject(process.as_raw_handle(), INFINITE);
        GetExitCodeProcess(process.as_raw_handle(), &mut code);
    }
    match code {
        0 => Ok(()),
        code => std::process::exit(code as i32),
    }
}

struct Manager(SC_HANDLE);

impl Manager {
    fn open() -> Result<Self, String> {
        // SAFETY: The local service manager with full access.
        let handle = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_ALL_ACCESS) };
        match handle.is_null() {
            true => Err(std::io::Error::last_os_error().to_string()),
            false => Ok(Self(handle)),
        }
    }

    fn service(&self) -> Option<Service> {
        let name = wide(service::NAME);
        // SAFETY: A terminated name in an open manager.
        let handle = unsafe { OpenServiceW(self.0, name.as_ptr(), SERVICE_ALL_ACCESS) };
        (!handle.is_null()).then_some(Service(handle))
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        // SAFETY: Closed once.
        unsafe { CloseServiceHandle(self.0) };
    }
}

struct Service(SC_HANDLE);

impl Service {
    fn start(&self) {
        // SAFETY: An open service handle and no arguments.
        unsafe { StartServiceW(self.0, 0, null()) };
    }

    fn stop(&self) {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: An open service handle.
        unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &mut status) };
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            // SAFETY: The service handle remains open and status is writable.
            let read = unsafe { QueryServiceStatus(self.0, &mut status) } != 0;
            if !read || status.dwCurrentState == SERVICE_STOPPED {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // SAFETY: Closed once.
        unsafe { CloseServiceHandle(self.0) };
    }
}

/// Makes `path` writable; files copied from the image are read-only.
pub(super) fn writable(path: &Path) {
    if let Ok(metadata) = std::fs::metadata(path) {
        let mut permissions = metadata.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(path, permissions);
    }
}

/// Copies `from` over `to`, waiting briefly for a stopping agent to let go.
fn replace(from: &Path, to: &Path) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        writable(to);
        match std::fs::copy(from, to) {
            Ok(_) => {
                writable(to);
                return Ok(());
            }
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
            Err(error) => return Err(Text::CopyAgentFailed.with(&[&error.to_string()])),
        }
    }
}

pub(super) fn install_drivers(folder: &Path) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Ok(());
    };
    let mut infs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("inf"))
        })
        .collect();
    infs.sort();
    let names: Vec<&str> = infs
        .iter()
        .filter_map(|inf| inf.file_name().and_then(OsStr::to_str))
        .collect();
    remove_drivers(&names)?;
    for inf in &infs {
        let path = wide_path(inf);
        let mut reboot = 0;
        // SAFETY: A terminated path; the package goes to every matching
        // device, as SetupAPI ranks it or not.
        check(unsafe {
            DiInstallDriverW(null_mut(), path.as_ptr(), DIIRFLAG_FORCE_INF, &mut reboot)
        })
        .map_err(|error| {
            let name = inf.file_name().unwrap_or_default().to_string_lossy();
            Text::InstallDriverFailed.with(&[&name, &error.to_string()])
        })?;
    }
    Ok(())
}

fn remove_drivers(names: &[&str]) -> Result<(), String> {
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    // The store publishes each package's INF as oemN.inf here.
    let entries = std::fs::read_dir(Path::new(&system).join("INF")).map_err(|e| e.to_string())?;
    let mut published: Vec<(PathBuf, String)> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let name = name.to_ascii_lowercase();
            name.starts_with("oem") && name.ends_with(".inf")
        })
        .filter_map(|path| original_name(&path).map(|original| (path, original)))
        .filter(|(_, original)| names.iter().any(|name| name.eq_ignore_ascii_case(original)))
        .collect();
    published.sort();
    for (path, original) in published {
        let inf = wide_path(&path);
        let mut reboot = 0;
        // SAFETY: A terminated path to a published INF.
        check(unsafe { DiUninstallDriverW(null_mut(), inf.as_ptr(), 0, &mut reboot) }).map_err(
            |error| {
                let oem = path.file_name().unwrap_or_default().to_string_lossy();
                let package = format!("{original} ({oem})");
                Text::RemoveDriverFailed.with(&[&package, &error.to_string()])
            },
        )?;
    }
    Ok(())
}

fn original_name(path: &Path) -> Option<String> {
    let path = wide_path(path);
    let mut size = 0;
    // SAFETY: A terminated path; with no buffer the call only sizes one.
    unsafe {
        SetupGetInfInformationW(
            path.as_ptr().cast(),
            INFINFO_INF_NAME_IS_ABSOLUTE,
            null_mut(),
            0,
            &mut size,
        )
    };
    // Words, for the structure's alignment.
    let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
    let information = buffer.as_mut_ptr().cast::<SP_INF_INFORMATION>();
    // SAFETY: A buffer of the size the first call asked for.
    check(unsafe {
        SetupGetInfInformationW(
            path.as_ptr().cast(),
            INFINFO_INF_NAME_IS_ABSOLUTE,
            information,
            size,
            null_mut(),
        )
    })
    .ok()?;
    let mut original = SP_ORIGINAL_FILE_INFO_W {
        cbSize: size_of::<SP_ORIGINAL_FILE_INFO_W>() as u32,
        ..Default::default()
    };
    // SAFETY: The information just read, of its first INF.
    check(unsafe { SetupQueryInfOriginalFileInformationW(information, 0, null(), &mut original) })
        .ok()?;
    // A copy, as the structure is packed on x86.
    let name = original.OriginalInfName;
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..end]))
}

pub fn install(quiet: bool) -> Result<(), String> {
    if !system::elevated() {
        return elevate("install", quiet);
    }
    if quiet {
        // A package Windows cannot verify fails rather than asking.
        // SAFETY: Sets this process's SetupAPI mode.
        unsafe { SetupSetNonInteractiveMode(1) };
    }
    let installer = executable()?;
    let source = installer.parent().ok_or("the agent has no folder")?;
    let drivers = drivers(source, native_machine()?);
    let folder = target();
    let installed = folder.join(EXECUTABLE);
    let manager = Manager::open()?;
    if let Some(service) = manager.service() {
        service.stop();
    }
    std::fs::create_dir_all(&folder).map_err(|e| {
        Text::CreateFolderFailed.with(&[&folder.display().to_string(), &e.to_string()])
    })?;
    if installer != installed {
        replace(&installer, &installed)?;
    }
    if source != folder && has_notifications(source) {
        for file in notifications::FILES {
            let to = folder.join(file);
            if file != notifications::TASK {
                replace(&source.join(file), &to)?;
                continue;
            }
            // BackgroundTaskHost can keep the DLL mapped after the listener exits.
            let old = to.with_extension(format!("{}.old", std::process::id()));
            let moved = std::fs::rename(&to, &old).is_ok();
            if let Err(error) = replace(&source.join(file), &to) {
                if moved {
                    let _ = std::fs::rename(old, to);
                }
                return Err(error);
            }
            if moved && std::fs::remove_file(&old).is_err() {
                remove_at_restart(&old);
            }
        }
    }
    if source != folder {
        let certificate = notification_certificate(source, drivers.as_deref());
        test_mode::package_certificate(certificate.as_deref())
            .map_err(|error| Text::TrustCertificateFailed.with(&[&error]))?;
    }
    let mut test_mode = match drivers {
        Some(drivers) => {
            let plan = test_mode::install(&drivers, &folder)?;
            if plan.drivers {
                install_drivers(&drivers)?;
            }
            plan
        }
        None => test_mode::revert()?,
    };
    test_mode.ready();
    let service = register_service(&manager, &installed)?;
    // A restart that test mode needs starts the service anew, and the host's
    // restart holds its carrier meanwhile.
    if !test_mode.restarts() {
        service.start();
    }
    register_uninstall(&folder, &installed)?;
    if !quiet {
        let link = format!("<a href=\"{OPENGL_PACK}\">");
        let pack = lacks_opengl_pack().then(|| Text::OpenGLPack.get().replace("<a>", &link));
        let text = [test_mode.note().map(str::to_string), pack]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n");
        system::inform(Text::Installed.get(), &text);
    }
    // This process may still run from the image while it asks the host.
    if !test_mode.finish() {
        service.start();
    }
    if !quiet {
        eject_later(source, &installed);
    }
    Ok(())
}

/// Microsoft's compatibility pack in Microsoft Store: Mesa's OpenGL, OpenCL
/// and Vulkan over Direct3D 12, which ARM64 Windows runs on the display
/// driver.
const OPENGL_PACK: &str = "ms-windows-store://pdp/?ProductId=9NQPSL29BFFF";

/// Whether this is ARM64 Windows, where OpenGL comes only from that pack,
/// and the user has not installed it.
fn lacks_opengl_pack() -> bool {
    if !cfg!(target_arch = "aarch64") {
        return false;
    }
    let (mut count, mut length) = (0, 0);
    // SAFETY: A terminated family name and two out counts; with no buffers
    // the call only counts the user's packages of that family.
    let _ = unsafe {
        GetPackagesByPackageFamily(
            windows::core::w!("Microsoft.D3DMappingLayers_8wekyb3d8bbwe"),
            &mut count,
            None,
            &mut length,
            None,
        )
    };
    count == 0
}

fn register_service(manager: &Manager, installed: &Path) -> Result<Service, String> {
    let binary = wide(&format!("\"{}\" service", installed.display()));
    let (name, display) = (wide(service::NAME), wide(Text::ProductName.get()));
    match manager.service() {
        Some(service) => {
            // SAFETY: An open service and terminated strings; the rest
            // stays as it is.
            check(unsafe {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    binary.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    null(),
                    null(),
                    display.as_ptr(),
                )
            })
            .map_err(|e| Text::UpdateServiceFailed.with(&[&e.to_string()]))?;
            Ok(service)
        }
        None => {
            // SAFETY: An open manager and terminated strings; the service
            // runs as LocalSystem.
            let handle = unsafe {
                CreateServiceW(
                    manager.0,
                    name.as_ptr(),
                    display.as_ptr(),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    binary.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    null(),
                    null(),
                )
            };
            if handle.is_null() {
                let error = std::io::Error::last_os_error().to_string();
                return Err(Text::CreateServiceFailed.with(&[&error]));
            }
            Ok(Service(handle))
        }
    }
}

fn register_uninstall(folder: &Path, installed: &Path) -> Result<(), String> {
    let location = folder.display().to_string();
    let command = format!("\"{}\" uninstall", installed.display());
    for (name, value) in [
        ("DisplayName", Value::Text(Text::ProductName.get())),
        (
            "DisplayVersion",
            Value::Text(thufur_guest_protocol::AGENT_VERSION),
        ),
        ("Publisher", Value::Text("Thufur")),
        ("InstallLocation", Value::Text(&location)),
        ("DisplayIcon", Value::Text(&installed.display().to_string())),
        ("UninstallString", Value::Text(&command)),
        (
            "QuietUninstallString",
            Value::Text(&format!("{command} /quiet")),
        ),
        ("NoModify", Value::Number(1)),
        ("NoRepair", Value::Number(1)),
    ] {
        system::set(UNINSTALL, name, value).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn remove_at_restart(path: &Path) {
    let path = wide_path(path);
    // SAFETY: A terminated path and no new name.
    unsafe { MoveFileExW(path.as_ptr(), null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
}

pub fn uninstall(quiet: bool) -> Result<(), String> {
    if !system::elevated() {
        return elevate("uninstall", quiet);
    }
    let manager = Manager::open()?;
    let service = manager.service();
    if let Some(service) = &service {
        service.stop();
    }
    // The drivers and then what test mode changed go first, so that a
    // failure leaves the rest to try again.
    let reverted = remove_drivers(&DRIVERS.map(|(inf, _)| inf)).and_then(|()| test_mode::revert());
    let mut test_mode = match reverted {
        Ok(test_mode) => test_mode,
        Err(error) => {
            if let Some(service) = &service {
                service.start();
            }
            return Err(error);
        }
    };
    if let Some(service) = service {
        // SAFETY: An open service handle.
        unsafe { DeleteService(service.0) };
    }
    test_mode.ready();
    // Explorer would otherwise keep listing the shared folder.
    super::sync::unregister();
    notifications::unregister();
    test_mode::package_certificate(None)?;
    let _ = system::delete(STATE);
    system::delete_empty(r"SOFTWARE\Thufur");
    let _ = system::delete(UNINSTALL);
    let folder = target();
    if std::fs::remove_dir_all(&folder).is_err() {
        // The running agent removes itself at the next restart.
        let files = notifications::FILES.map(|file| folder.join(file));
        for path in files.into_iter().chain([folder.join(EXECUTABLE), folder]) {
            remove_at_restart(&path);
        }
    }
    if !quiet {
        let note = test_mode.note().unwrap_or_default();
        system::inform(Text::Removed.get(), note);
    }
    test_mode.finish();
    Ok(())
}
