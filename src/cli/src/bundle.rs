//! Machine bundles: creating a blank one, and the machine description a
//! bundle runs as, with the firmware and render backend it runs on.
use crate::discard;
use clap::Args;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
};
use thufur_config::{Architecture, Capabilities, Config, Guest, bundle, host, machine};
#[cfg(target_os = "macos")]
use thufur_network::Bridged as _;
use thufur_vmm::block::qcow2::{Layout, Qcow2};
use thufur_vmm::{control::Launch, machine::saved::Image};
use thufur_vmm_protocol as protocol;

// The configuration plans memory with the device library's working set
// without linking that library, which the app's manager does not need.
const _: () =
    assert!(thufur_config::graphics::STAGING as u64 == thufur_svga::WORKING_SET_BYTES >> 20);

#[derive(Args, Default)]
pub struct ResourceArgs {
    /// The directory holding the firmware, by default the app's
    /// runtime around this executable, or the build tree's.
    #[arg(long)]
    firmware: Option<PathBuf>,
    /// The render backend's library, found the same way.
    #[cfg(target_os = "macos")]
    #[arg(long)]
    backend: Option<PathBuf>,
}

pub struct Resources {
    pub firmware: PathBuf,
    pub backend: PathBuf,
}

impl ResourceArgs {
    pub fn resolve(&self) -> Result<Resources, String> {
        let executable = std::env::current_exe().map_err(|e| e.to_string())?;
        let bin = executable
            .parent()
            .ok_or("the executable has no directory")?;
        // A distribution and the app's runtime keep bin, lib and share side
        // by side; a build tree keeps target/PROFILE below its root.
        let found = |given: &Option<PathBuf>, candidates: &[PathBuf], what: &str| {
            given
                .clone()
                .or_else(|| candidates.iter().find(|path| path.exists()).cloned())
                .and_then(|path| path.canonicalize().ok())
                .ok_or(format!("cannot find the {what}"))
        };
        let code = Architecture::HOST.firmware();
        let firmware = found(
            &self.firmware.as_ref().map(|directory| directory.join(code)),
            &[
                bin.join("../share/thufur"),
                bin.join("../../.build/firmware"),
            ]
            .map(|directory| directory.join(code)),
            "UEFI firmware; pass --firmware DIRECTORY",
        )?
        .with_file_name("");
        #[cfg(target_os = "macos")]
        let backend = found(
            &self.backend,
            &[
                bin.join("../lib/libthufur_render_metal.dylib"),
                bin.join("../lib/thufur/libthufur_render_metal.dylib"),
                bin.join("../../.build/metal/libthufur_render_metal.dylib"),
            ],
            "render backend; pass --backend DYLIB",
        )?;
        // Other hosts draw through the device library's own Vulkan backend.
        #[cfg(not(target_os = "macos"))]
        let backend = PathBuf::new();
        Ok(Resources { firmware, backend })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Check,
    Run,
    Discard,
}

pub struct Opened {
    pub start: Launch,
    pub guest_tools: bool,
    pub clipboard: thufur_config::clipboard::Clipboard,
    /// Whether the guest's tools may run programs for the monitor.
    pub commands: bool,
    /// Whether the guest's heads follow the viewport's size.
    pub auto_resize: bool,
    pub sharing: thufur_config::sharing::Config,
    /// Whether a cold boot may use hardware virtualization.
    pub accelerated: bool,
    pub capabilities: Capabilities,
    pub clones: Option<discard::Clones>,
    _lock: Option<thufur_platform::DirectoryLock>,
    _bridge: Option<Bridged>,
}

/// The bridge the command line starts for a machine, and the directory of
/// its sockets, removed once it stops.
struct Bridged {
    #[cfg(target_os = "macos")]
    bridge: Option<thufur_network::Bridge>,
    runtime: PathBuf,
}

impl Bridged {
    /// The address vmnet gave the machine.
    fn mac(&self) -> [u8; 6] {
        #[cfg(target_os = "macos")]
        if let Some(bridge) = &self.bridge {
            return bridge.mac();
        }
        [0; 6]
    }
}

impl Drop for Bridged {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        drop(self.bridge.take());
        let _ = fs::remove_dir_all(&self.runtime);
    }
}

/// Starts the bridge `config` asks for. vmnet opens one here only for root,
/// so the command line runs under sudo for it, and then becomes the user
/// who ran sudo again before it touches the bundle, whose files stay theirs.
#[cfg(target_os = "macos")]
fn bridge(config: &Config, prepare: bool) -> Result<Option<Bridged>, String> {
    if !prepare {
        return Ok(None);
    }
    if !rustix::process::geteuid().is_root() {
        return Err(
            "A bridged network needs root on the command line: run the machine with \
             sudo, or in the app, which holds Apple's networking entitlement."
                .into(),
        );
    }
    let runtime = thufur_config::bundle::runtime_directory()?;
    let mut bridged = Bridged {
        bridge: None,
        runtime,
    };
    let (local, peer) = (bridged.runtime.join("net"), bridged.runtime.join("net.vm"));
    // Root goes once the bridge starts, and with it the moving to another
    // interface: an automatic bridge stays on the one it starts on.
    let interface = match &config.network.interface {
        Some(name) => name.clone(),
        None => {
            thufur_network::automatic().ok_or("This host has no network interface to bridge to.")?
        }
    };
    bridged.bridge = Some(thufur_network::Bridge::start(
        Some(&interface),
        &config.id,
        &local,
        &peer,
    )?);
    if let Some((user, group)) = invoker() {
        for path in [&bridged.runtime, &local] {
            std::os::unix::fs::chown(path, Some(user), Some(group)).map_err(|e| e.to_string())?;
        }
        // SAFETY: These change only this process's credentials, groups first
        // while it may still.
        let dropped = unsafe {
            libc::setgroups(0, std::ptr::null()) == 0
                && libc::setgid(group) == 0
                && libc::setuid(user) == 0
        };
        if !dropped {
            return Err(std::io::Error::last_os_error().to_string());
        }
    }
    Ok(Some(bridged))
}

#[cfg(not(target_os = "macos"))]
fn bridge(_: &Config, _: bool) -> Result<Option<Bridged>, String> {
    Err("Bridged networking is unavailable here. Set network.mode = \"nat\" in config.toml.".into())
}

/// The user and group that ran sudo.
#[cfg(target_os = "macos")]
fn invoker() -> Option<(u32, u32)> {
    let id = |name: &str| std::env::var(name).ok()?.parse().ok();
    Some((id("SUDO_UID")?, id("SUDO_GID")?))
}

impl Opened {
    pub fn description(&self, json: bool) -> Result<String, String> {
        let (backend, fallback) = self
            .start
            .backend(!self.accelerated)
            .map_err(|e| e.to_string())?;
        if json {
            let description = json!({
                "machine": self.start.machine,
                "capabilities": self.capabilities,
                "backend": backend,
                "fallback": fallback,
            });
            return serde_json::to_string_pretty(&description).map_err(|e| e.to_string());
        }
        let reason = fallback.map_or_else(String::new, |reason| format!(" ({reason})"));
        Ok(format!(
            "{:#?}\n{:#?}\nBackend: {backend}{reason}",
            self.start.machine, self.capabilities
        ))
    }
}

fn graphics_memory(config: &Config, saved: Option<&Image>) -> Result<Option<u32>, String> {
    let svga3 = config.svga3();
    let requested = if let Some(image) = saved {
        let platform = machine::platform(config, config.graphics.identity.protocol());
        let section = image.display(&platform).map_err(|e| e.to_string())?;
        if section.is_some() != config.graphics.enabled {
            return Err("The saved display configuration does not match config.toml.".into());
        }
        let Some(section) = section else {
            return Ok(None);
        };
        let memory = thufur_svga_adapter::State::graphics_memory(section, svga3)
            .map_err(|e| e.to_string())?;
        thufur_config::graphics::Allocation { memory }.validate(svga3)?;
        Some(memory)
    } else if config.graphics.enabled {
        config.graphics.memory
    } else {
        return Ok(None);
    };
    host::Resources::read()?
        .graphics_memory(config.hardware.memory, 0, 0, requested, svga3)
        .map(Some)
}

pub fn open(
    path: &Path,
    resources: &Resources,
    restore: bool,
    mode: Mode,
) -> Result<Opened, String> {
    let prepare = mode != Mode::Check;
    let config = bundle::read_config(path)?;
    for key in bundle::unknown_keys(path)? {
        eprintln!("thufur: config.toml has no key {key}; it stays as written");
    }
    if config.sharing.enabled
        && config
            .sharing
            .entries
            .iter()
            .any(|entry| !entry.path.is_absolute())
    {
        return Err(
            "Update the shared paths in config.toml to use absolute paths on this host.".into(),
        );
    }
    let architecture = config.hardware.architecture;
    let bridged =
        config.network.enabled && config.network.mode == thufur_config::NetworkMode::Bridged;
    // First, so that nothing in the bundle is made as root.
    let bridge = if bridged {
        bridge(&config, prepare)?
    } else {
        None
    };
    let lock = prepare.then(|| bundle::lock(path)).transpose()?;
    let disks = bundle::disks(path, &config)?;
    let removable = bundle::removable(path, &config)?;
    let saved = if restore {
        if !path
            .join(bundle::SAVED_STATE)
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err("The bundle has no saved state.".into());
        }
        let name = bundle::SAVED_STATE.trim_start_matches("State/");
        let state = bundle::owned_in(path, bundle::STATE, name)?;
        Some(Image::open(&state).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let tpm = config
        .hardware
        .tpm
        .then(|| bundle::tpm_state(path, mode == Mode::Run && !restore))
        .transpose()?;
    let firmware = config.firmware();
    let optical = config
        .storage
        .optical_images()
        .next()
        .map(|name| bundle::image(path, name))
        .transpose()?;
    let floppy = bundle::floppy_drive_of(path, &config)?;
    let graphics = graphics_memory(&config, saved.as_ref())?;
    let forwards = config
        .network
        .port_mappings
        .iter()
        .map(|mapping| protocol::Forward {
            protocol: match mapping.protocol {
                thufur_config::Protocol::Tcp => protocol::Protocol::Tcp,
                thufur_config::Protocol::Udp => protocol::Protocol::Udp,
            },
            host: mapping.host_port,
            guest: mapping.guest_port,
        })
        .collect();
    let mut machine = machine::machine(
        &config,
        graphics,
        config.graphics.identity.protocol(),
        host::battery::read()?,
        match &bridge {
            Some(bridge) => protocol::NetworkBackend::Bridge {
                socket: bridge.runtime.join("net.vm"),
                peer: bridge.runtime.join("net"),
                mac: bridge.mac(),
            },
            // A check describes the bridge; vmnet gives the address at the start.
            None if bridged => protocol::NetworkBackend::Bridge {
                socket: "net.vm".into(),
                peer: "net".into(),
                mac: [0; 6],
            },
            None => protocol::NetworkBackend::User { forwards },
        },
        machine::Files {
            bundle: path,
            disks: &disks,
            removable: removable.as_deref().map(Some),
            optical: optical.as_deref(),
            floppy,
            firmware: &resources.firmware.join(firmware),
            variables: path.join(architecture.vars_file()),
            tpm,
            tools: None,
            vmport: None,
            shared_folder: None,
            backend: &resources.backend,
            service: None,
        },
    );
    let clones = (mode == Mode::Discard)
        .then(|| discard::clone(path, &config, &mut machine))
        .transpose()?;
    if prepare {
        let root = clones.as_ref().map_or(path, |c| &c.directory);
        bundle::variables(root, &config, &resources.firmware, restore)?;
    }
    Ok(Opened {
        start: Launch {
            machine,
            restore: saved,
        },
        guest_tools: config.supports_guest_tools(),
        capabilities: config.capabilities(),
        clipboard: config.tools.clipboard,
        commands: config.tools.commands,
        auto_resize: config.graphics.resizes(),
        sharing: config.sharing,
        accelerated: config.hardware.accelerated,
        clones,
        _lock: lock,
        _bridge: bridge,
    })
}

pub fn check(path: &Path, json: bool, resources: &ResourceArgs) -> Result<(), String> {
    let opened = open(path, &resources.resolve()?, false, Mode::Check)?;
    println!("{}", opened.description(json)?);
    Ok(())
}

#[derive(Args)]
pub struct Blank {
    /// The disk's virtual size, such as 64G, rounded up to whole 512-byte sectors.
    #[arg(long, default_value = "64G", value_parser = crate::disk::size)]
    pub disk: u64,
    /// The system the machine is for: windows, linux, blackberry_10 or
    /// other.
    #[arg(long, default_value = "windows")]
    pub guest: Guest,
    /// aarch64, x86_64 or x86. Defaults to the guest's usual architecture
    /// on this host.
    #[arg(long)]
    pub architecture: Option<Architecture>,
    /// An installer or other optical image to copy into the bundle, which
    /// the machine then starts from.
    #[arg(long, value_name = "IMAGE")]
    pub optical: Option<PathBuf>,
}

impl Blank {
    /// What an agent's `create` call asks for.
    pub fn from_arguments(arguments: &serde_json::Value) -> Result<Self, String> {
        let text = |key: &str| arguments[key].as_str();
        Ok(Self {
            disk: arguments["disk_gib"].as_u64().unwrap_or(64) << 30,
            guest: text("guest").map_or(Ok(Guest::Windows), str::parse)?,
            architecture: text("architecture").map(str::parse).transpose()?,
            optical: arguments["optical"].as_str().map(PathBuf::from),
        })
    }
}

pub fn create(path: &Path, blank: &Blank) -> Result<(), String> {
    use std::fs;
    let name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or("the bundle needs a name")?;
    let mut config = Config::blank(name, blank.guest, blank.architecture)?;
    let optical = blank
        .optical
        .as_deref()
        .map(|image| {
            let name = image.file_name().and_then(|name| name.to_str());
            let name = name.filter(|name| thufur_config::image_name(name));
            Ok::<_, String>((
                image,
                name.ok_or("the optical image needs a plain file name")?,
            ))
        })
        .transpose()?;
    if let Some((_, name)) = optical {
        config
            .storage
            .media
            .insert(0, thufur_config::optical_entry(name));
    }
    fs::create_dir(path).map_err(|e| format!("creating {}: {e}", path.display()))?;
    let result = (|| {
        let images = path.join(bundle::IMAGES);
        fs::create_dir(&images).map_err(|e| e.to_string())?;
        fs::create_dir(path.join(bundle::DISKS)).map_err(|e| e.to_string())?;
        if let Some((image, name)) = optical {
            // A clone where the filesystem makes one, so it costs no space.
            fs::copy(image, images.join(name))
                .map_err(|e| format!("copying {}: {e}", image.display()))?;
        }
        let text = toml_text(&config)?;
        fs::write(path.join("config.toml"), text).map_err(|e| e.to_string())?;
        Qcow2::create(
            &path.join(thufur_config::FIRST_DISK),
            blank.disk,
            Layout::default(),
        )
        .map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(path);
    }
    result
}

/// The template's `config.toml`, its choices described in comments.
fn toml_text(config: &Config) -> Result<String, String> {
    const HEADER: &str = "\
# A Thufur machine. Edit this file, then run the bundle with `thufur run`.
# `thufur check` prints the machine it describes. With `--json` it also lists
# every choice, and under `recommended` the models the guest has drivers for.
# A machine needs its id, name, guest.kind, hardware.architecture, chipset,
# cpus and memory, and boot.firmware. Any other key left out takes the value
# a new file gives it, and a key a new file leaves out is automatic.
#
# guest.kind               windows, linux, blackberry_10 or other
# guest.blackberry_device  BlackBerry 10's device: all_touch_1280x768,
#                          keyboard_720x720, all_touch_1280x720,
#                          keyboard_1440x1440 or classic_720x720
# hardware.architecture    aarch64, x86_64 or x86
# hardware.chipset         virt on aarch64, q35 or i440fx on x86_64 and x86
# hardware.cpus            processors for the guest
# hardware.memory          guest memory in MiB
# hardware.tpm             false to leave out the TPM 2.0, which systems older
#                          than Windows 8 have no driver for
# hardware.serial          true for a serial port, which `thufur run --serial`
#                          connects and whose output otherwise joins the log
# hardware.vmport          false to leave out VMware's guest RPC, which VMware
#                          Tools and open-vm-tools use
# hardware.accelerated     false to run on the translator even where hardware
#                          virtualization could, as for DOS software that
#                          needs the A20 gate
# boot.firmware            uefi on aarch64, uefi or bios on q35 with x86_64,
#                          bios elsewhere
# boot.secure_boot         true to enforce Secure Boot, with UEFI
# boot.kernel.image        a kernel UEFI starts in place of the boot devices.
#                          Relative paths start in the bundle
# boot.kernel.initrd       its initial RAM disk
# boot.kernel.cmdline      its command line, such as \"console=ttyAMA0 root=/dev/sda2\"
# graphics.enabled         false to leave out the display adapter, so the guest
#                          has no display
# graphics.memory          MiB in steps of 512, or leave it out for automatic
# graphics.auto_resize     true to follow the window's size
# graphics.identity        automatic or thufur. On x86_64 Windows with Q35 and
#                          UEFI, thufur selects SVGA3 for Thufur's display driver.
#                          On aarch64, automatic uses VMware's PCI identity until
#                          Thufur's driver runs. Linux needs VMware's for 3D.
# audio.enabled            false to leave out the sound card
# audio.input              true to let the guest record from the host's sound input
# audio.model              hda, ac97 or es1371, or leave it out for the guest's default
# network.enabled          false to leave out the network adapter
# network.mode             nat, or bridged where the host supports it
# network.model            vmxnet3, rtl8139 or pcnet, or leave it out for the default
# network.interface        the host interface to bridge to, or leave it out for automatic
# network.port_mappings    [{ protocol = \"tcp\", host_port = 2222, guest_port = 22 }]
# storage.media            the machine's storage in boot order, each a path in
#                          the bundle: disks as Disks/NAME, made with
#                          `thufur disk create` (three on i440fx, five on q35
#                          and virt), optical images as Images/NAME, and
#                          floppy images of 360 KB to 2.88 MB as
#                          Floppies/NAME, on x86 with a BIOS. Each drive boots
#                          at its first image
# storage.removable        a raw disk image as Removable/NAME, which the guest
#                          sees as removable media after the disks and may
#                          eject. It holds Windows Setup's answer file
# sharing.enabled          true to share sharing.entries with a guest that
#                          runs Thufur Tools
# sharing.entries          [{ path = \"/Users/me/Shared\", writable = true }]
# tools.clipboard          both, to_guest, to_host or off: which way copied
#                          content crosses with Thufur Tools
# tools.commands           true to let `thufur` and connected agents run
#                          programs in the guest
";
    let body = bundle::to_toml(config)?;
    Ok(format!("{HEADER}\n{body}"))
}
