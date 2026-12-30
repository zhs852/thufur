//! A fresh GIC holds nothing enabled, pending, or active, so restore writes
//! only the set registers in restore order.
use super::{INTIDS, failed};
use crate::{Error, Result};
use kvm_bindings::{
    KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS, KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
    KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
    KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT, VGIC_LEVEL_INFO_LINE_LEVEL, kvm_device_attr,
};
use kvm_ioctls::DeviceFd;
use serde::{Deserialize, Serialize};

/// One attribute and its value: 64 bits for a CPU interface register, the
/// low 32 otherwise.
#[derive(Deserialize, Serialize)]
pub struct GicState(Vec<(u32, u64, u64)>);

const GICD_CTLR: u64 = 0x0000;
const GICD_IGROUPR: u64 = 0x0080;
const GICD_ISENABLER: u64 = 0x0100;
const GICD_ISPENDR: u64 = 0x0200;
const GICD_ISACTIVER: u64 = 0x0300;
const GICD_IPRIORITYR: u64 = 0x0400;
const GICD_ICFGR: u64 = 0x0c00;
const GICD_IROUTER: u64 = 0x6000;
/// The SGI and PPI frame follows each redistributor's control frame.
const SGI: u64 = 0x1_0000;

/// A CPU interface register's attribute: op0, op1, CRn, CRm and op2.
const fn icc(op1: u64, crn: u64, crm: u64, op2: u64) -> u64 {
    3 << 14 | op1 << 11 | crn << 7 | crm << 3 | op2
}
const ICC_SRE: u64 = icc(0, 12, 12, 5);
const ICC_CTLR: u64 = icc(0, 12, 12, 4);
/// IGRPEN0, IGRPEN1, PMR, BPR0 and BPR1.
const ICC_OTHERS: [u64; 5] = [
    icc(0, 12, 12, 6),
    icc(0, 12, 12, 7),
    icc(0, 4, 6, 0),
    icc(0, 12, 8, 3),
    icc(0, 12, 12, 3),
];

/// vCPU `index`'s affinity as KVM gives it at reset, in the attribute's
/// MPIDR field.
fn mpidr(index: u32) -> u64 {
    let affinity = u64::from(index & 0xf)
        | u64::from((index >> 4) & 0xff) << 8
        | u64::from((index >> 12) & 0xff) << 16;
    affinity << 32
}

fn attributes(cpus: u32, priority_bits: u64) -> Vec<(u32, u64)> {
    let dist = KVM_DEV_ARM_VGIC_GRP_DIST_REGS;
    let redist = KVM_DEV_ARM_VGIC_GRP_REDIST_REGS;
    let sysregs = KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS;
    let words = |base: u64, bits: u32| {
        let first = 32 * bits / 32;
        (first..INTIDS * bits / 32).map(move |word| (dist, base + 4 * u64::from(word)))
    };
    let mut list = vec![(dist, GICD_CTLR)];
    for cpu in 0..cpus {
        let at = |offset: u64| (redist, mpidr(cpu) | offset);
        for offset in [GICD_IGROUPR, GICD_ISENABLER, GICD_ICFGR + 4] {
            list.push(at(SGI + offset));
        }
        list.extend((0..8).map(|word| at(SGI + GICD_IPRIORITYR + 4 * word)));
        // Pending and active after what decides how they are taken.
        list.push(at(SGI + GICD_ISPENDR));
        list.push(at(SGI + GICD_ISACTIVER));
    }
    list.extend(words(GICD_IGROUPR, 1));
    list.extend(words(GICD_ISENABLER, 1));
    list.extend(words(GICD_ICFGR, 2));
    list.extend(words(GICD_IPRIORITYR, 8));
    for spi in 32..u64::from(INTIDS) {
        let router = GICD_IROUTER + 8 * spi;
        list.extend([(dist, router), (dist, router + 4)]);
    }
    let level = u64::from(VGIC_LEVEL_INFO_LINE_LEVEL << KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT);
    list.extend(
        (32..INTIDS)
            .step_by(32)
            .map(|intid| (KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO, level | u64::from(intid))),
    );
    list.extend(words(GICD_ISPENDR, 1));
    list.extend(words(GICD_ISACTIVER, 1));
    // Five or fewer priority bits need one active-priority register of each
    // group, six two and seven four.
    let priorities = match priority_bits {
        ..=5 => 1,
        6 => 2,
        _ => 4,
    };
    for cpu in 0..cpus {
        let at = |reg: u64| (sysregs, mpidr(cpu) | reg);
        // SRE first: it decides how the others are reached.
        list.extend([ICC_SRE, ICC_CTLR].into_iter().chain(ICC_OTHERS).map(at));
        for n in 0..priorities {
            list.push(at(icc(0, 12, 8, 4 + n)));
            list.push(at(icc(0, 12, 9, n)));
        }
    }
    list
}

/// KVM only tries every vCPU's mutex for redistributor and CPU interface
/// attributes, so a concurrent vCPU ioctl can transiently return EBUSY.
fn access(gic: &DeviceFd, group: u32, attr: u64, value: &mut u64, write: bool) -> Result<()> {
    let attribute = kvm_device_attr {
        flags: 0,
        group,
        attr,
        addr: std::ptr::from_mut(value) as u64,
    };
    for attempt in 0.. {
        let result = if write {
            gic.set_device_attr(&attribute)
        } else {
            let mut attribute = attribute;
            // SAFETY: The address is `value`'s, which holds 64 bits.
            unsafe { gic.get_device_attr(&mut attribute) }
        };
        match result {
            Ok(()) => break,
            Err(error) if error.errno() == libc::EBUSY && attempt < 1000 => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => {
                return Err(failed(if write {
                    "KVM_SET_DEVICE_ATTR"
                } else {
                    "KVM_GET_DEVICE_ATTR"
                })(error));
            }
        }
    }
    Ok(())
}

impl GicState {
    /// Requires all vCPUs to be stopped.
    pub fn save(gic: &DeviceFd, cpus: u32) -> Result<Self> {
        let mut control = 0;
        access(
            gic,
            KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
            mpidr(0) | ICC_CTLR,
            &mut control,
            false,
        )?;
        // ICC_CTLR_EL1.PRIbits holds the bits less one.
        let priority_bits = (control >> 8 & 7) + 1;
        let values = attributes(cpus, priority_bits)
            .into_iter()
            .map(|(group, attr)| {
                let mut value = 0;
                access(gic, group, attr, &mut value, false)?;
                Ok((group, attr, value))
            })
            .collect::<Result<_>>()?;
        Ok(Self(values))
    }

    pub fn restore(&self, gic: &DeviceFd, cpus: u32) -> Result<()> {
        let fits = self.0.iter().all(|&(group, attr, _)| {
            group == KVM_DEV_ARM_VGIC_GRP_DIST_REGS
                || group == KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO
                || (0..cpus).any(|cpu| mpidr(cpu) == attr & !0xffff_ffff)
        });
        if !fits {
            return Err(Error::State("GIC state from another configuration".into()));
        }
        for &(group, attr, mut value) in &self.0 {
            access(gic, group, attr, &mut value, true)?;
        }
        Ok(())
    }
}
