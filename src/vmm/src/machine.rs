mod acpi;
pub mod arm;
mod drives;
pub mod flat;
pub mod kernel;
pub mod pc;
pub mod runtime;
pub mod saved;
pub mod smbios;

use crate::{
    Error, Result,
    block::{self, Block},
    bus::Bus,
    device::{
        Paced, Platform,
        display::{self, Card, Guest},
        network::{NetworkAdapter, pcnet::Pcnet, rtl8139::Rtl8139, vmxnet3::Vmxnet3},
        pci::{self, PciBus, PciDevice},
        sound::{SoundCard, ac97::Ac97, es1371::Es1371, hda::Hda},
        storage::{
            ata::{Disk, Drive, Optical, Removable},
            scsi::Cdrom,
        },
        usb::{
            Ports, Speed,
            carrier::{self, Carrier},
        },
        virtio::fs::VirtioFs,
    },
    host::{
        audio::{Microphone, Ring},
        net::{Adapter, Backend, capture::Capture, user, user::User},
    },
    tree::Tree,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};
pub use thufur_vmm_protocol::{Boot, NetworkModel, SharedFolder, SoundModel};

#[derive(Clone)]
pub enum Pci {
    Display(Arc<dyn Card>),
    Network(NetworkModel, Nic),
    Sound(SoundModel, Option<Arc<Microphone>>),
    SharedFolder(SharedFolder),
}

#[derive(Clone, Copy)]
pub struct Slots {
    pub display: u8,
    pub network: u8,
    pub sound: u8,
    pub shared_folder: u8,
}

impl Pci {
    fn usual_slot(&self, slots: Slots) -> u8 {
        match self {
            Self::Display(_) => slots.display,
            Self::Network(..) => slots.network,
            Self::Sound(..) => slots.sound,
            Self::SharedFolder(_) => slots.shared_folder,
        }
    }
}

fn layout(devices: Vec<Pci>, slots: Slots, free: impl Fn(u8) -> bool) -> Result<Vec<(u8, Pci)>> {
    let mut taken: [bool; 32] = std::array::from_fn(|slot| !free(slot as u8));
    let mut placed: Vec<_> = devices
        .into_iter()
        .map(|device| {
            let slot = device.usual_slot(slots);
            let usual = !std::mem::replace(&mut taken[usize::from(slot)], true);
            (usual.then_some(slot), device)
        })
        .collect();
    for (slot, _) in placed.iter_mut().filter(|(slot, _)| slot.is_none()) {
        let free = taken
            .iter()
            .position(|taken| !taken)
            .ok_or_else(|| Error::Config("the devices do not fit the PCI bus".into()))?;
        taken[free] = true;
        *slot = Some(free as u8);
    }
    Ok(placed
        .into_iter()
        .map(|(slot, device)| (slot.unwrap(), device))
        .collect())
}

fn open(path: &Path, read_only: bool) -> Result<Box<dyn Block>> {
    block::open(path, read_only)
        .map_err(|e| Error::Config(format!("opening {}: {e}", path.display())))
}

fn device_path<D: Platform>(base: u64) -> String {
    format!("/{}@{base:x}", D::NAME)
}

fn place<D: Platform>(bus: &Bus, tree: &mut Tree, base: u64, device: &Arc<D>) -> Result<()> {
    for (offset, size, window) in device.windows() {
        bus.insert(base + offset, size, window)?;
    }
    tree.add(device_path::<D>(base), device.section())?;
    if let Some(description) = device.description(base) {
        tree.describe(description);
    }
    Ok(())
}

struct Images<'a> {
    disks: &'a [PathBuf],
    removable: Option<Option<&'a Path>>,
    optical: Option<&'a Path>,
}

/// Serials number each drive's position from one so a disk keeps its identity
/// while it keeps its position.
fn drives(images: Images, disks: &[usize], optical: usize) -> Result<Vec<(usize, Drive)>> {
    let count = images.disks.len() + usize::from(images.removable.is_some());
    if count > disks.len() {
        return Err(Error::Config(format!(
            "the machine holds at most {} hard disks",
            disks.len()
        )));
    }
    let serial = |position: usize| format!("QM{:05}", position + 1);
    let image = images.optical.map(|path| open(path, true)).transpose()?;
    let optical_drive = Optical::new(Cdrom::new(image), "Thufur DVD-ROM", &serial(optical));
    let mut drives = vec![(optical, Drive::Optical(optical_drive))];
    for (path, &position) in images.disks.iter().zip(disks) {
        let disk = Disk::new(open(path, false)?, "Thufur Hard Disk", &serial(position));
        drives.push((position, Drive::Disk(disk)));
    }
    if let Some(image) = images.removable {
        let position = disks[images.disks.len()];
        let image = image.map(|path| open(path, false)).transpose()?;
        let disk = Removable::new(image, "Thufur Removable Disk", &serial(position));
        drives.push((position, Drive::Removable(Box::new(disk))));
    }
    Ok(drives)
}

fn tools(
    socket: PathBuf,
    usb: (impl Ports + 'static, usize, Speed),
    tree: &mut Tree,
    controller: &str,
) -> Result<carrier::Running> {
    let (ports, port, speed) = usb;
    let carrier = Carrier::new(socket, ports, port, speed)
        .map_err(|e| Error::Config(format!("starting the Thufur Tools carrier: {e}")))?;
    let section = Arc::new(carrier::Port(Arc::clone(&carrier)));
    tree.add(format!("{controller}/tools"), section)?;
    Ok(carrier::Running(carrier))
}

fn bootorder(boot: &[Boot], path: impl Fn(Boot) -> Option<String>) -> (String, Vec<u8>) {
    let paths: Vec<_> = boot.iter().filter_map(|&device| path(device)).collect();
    let mut file = paths.join("\n").into_bytes();
    file.push(0);
    ("bootorder".into(), file)
}

#[derive(Clone)]
pub struct Nic {
    pub mac: [u8; 6],
    pub network: Network,
    pub capture: Option<Arc<Capture>>,
}

#[derive(Clone)]
pub enum Network {
    User(user::Config),
    Socket { local: PathBuf, peer: PathBuf },
}

/// VMware Tools' service starts only on a VMware system identity, even without
/// a display.
pub(crate) fn vmware_system(vmport: bool, devices: &[Pci]) -> bool {
    vmport
        && !devices.iter().any(
            |device| matches!(device, Pci::Display(card) if card.identity().vendor != pci::VMWARE),
        )
}

fn adapter<D: PciDevice + NetworkAdapter + 'static>(
    pci: &mut PciBus,
    tree: &mut Tree,
    slot: u8,
    options: D::Options,
    nic: Nic,
) -> Result<(Arc<dyn Backend>, Arc<dyn NetworkAdapter>)> {
    let adapter = pci.attach::<D>(tree, slot, options)?;
    let mut weak: Weak<dyn Adapter> = Arc::downgrade(&adapter) as Weak<D>;
    let incoming = nic
        .capture
        .as_ref()
        .map(|capture| capture.incoming(weak.clone()));
    if let Some(incoming) = &incoming {
        weak = Arc::downgrade(incoming);
    }
    let mut backend: Arc<dyn Backend> = match nic.network {
        Network::User(config) => User::start(config, weak).map(|user| user as _),
        Network::Socket { local, peer } => {
            crate::host::net::socket::Socket::start(&local, &peer, weak).map(|socket| socket as _)
        }
    }
    .map_err(|e| Error::Config(format!("starting the network: {e}")))?;
    if let (Some(capture), Some(incoming)) = (&nic.capture, incoming) {
        backend = capture.outgoing(backend, incoming);
    }
    adapter.connect(Arc::clone(&backend));
    Ok((backend, adapter))
}

#[derive(Default)]
struct Catalog {
    display: Option<Arc<dyn display::Adapter>>,
    /// Held so the network backends stop with the machine.
    networks: Vec<Arc<dyn Backend>>,
    adapters: Vec<Arc<dyn NetworkAdapter>>,
    paced: Vec<Arc<dyn Paced>>,
    outputs: Vec<Arc<Ring>>,
}

fn attach(
    pci: &mut PciBus,
    tree: &mut Tree,
    devices: Vec<Pci>,
    slots: Slots,
    guest: &Arc<dyn Guest>,
) -> Result<Catalog> {
    let mut entries = layout(devices, slots, |slot| pci.free(slot))?;
    entries.sort_by_key(|&(slot, _)| slot);
    let mut catalog = Catalog::default();
    for (slot, device) in entries {
        match device {
            Pci::Display(card) => {
                if catalog.display.is_some() {
                    return Err(Error::Config("a machine has one display adapter".into()));
                }
                catalog.display = Some(card.attach(pci, tree, slot, guest)?);
            }
            Pci::Network(model, nic) => {
                let mac = nic.mac;
                let (backend, adapter) = match model {
                    NetworkModel::Vmxnet3 => adapter::<Vmxnet3>(pci, tree, slot, mac, nic),
                    NetworkModel::Rtl8139 => adapter::<Rtl8139>(pci, tree, slot, mac, nic),
                    NetworkModel::Pcnet => adapter::<Pcnet>(pci, tree, slot, mac, nic),
                }?;
                catalog.networks.push(backend);
                catalog.adapters.push(adapter);
            }
            Pci::Sound(model, microphone) => {
                let card: Arc<dyn SoundCard> = match model {
                    SoundModel::Hda => pci.attach::<Hda>(tree, slot, microphone)?,
                    SoundModel::Ac97 => pci.attach::<Ac97>(tree, slot, microphone)?,
                    SoundModel::Es1371 if microphone.is_some() => {
                        return Err(Error::Config("the ES1371 has no microphone input".into()));
                    }
                    SoundModel::Es1371 => pci.attach::<Es1371>(tree, slot, ())?,
                };
                catalog.outputs.extend(card.outputs());
                catalog.paced.push(card);
            }
            Pci::SharedFolder(options) => {
                pci.attach::<VirtioFs>(tree, slot, options)?;
            }
        }
    }
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOTS: Slots = Slots {
        display: 1,
        network: 4,
        sound: 5,
        shared_folder: 6,
    };

    fn sound() -> Pci {
        Pci::Sound(SoundModel::Hda, None)
    }

    fn slots(devices: Vec<Pci>, free: impl Fn(u8) -> bool) -> Vec<u8> {
        let placed = layout(devices, SLOTS, free).unwrap();
        placed.into_iter().map(|(slot, _)| slot).collect()
    }

    #[test]
    fn devices_keep_their_class_slot_and_extras_take_the_lowest_free() {
        assert_eq!(slots(vec![sound()], |slot| slot != 0), [5]);
        let free = |slot| !matches!(slot, 0 | 2 | 3);
        assert_eq!(slots(vec![sound(), sound(), sound()], free), [5, 1, 4]);
        assert!(layout(vec![sound(); 2], SLOTS, |slot| slot == 5).is_err());
    }
}
