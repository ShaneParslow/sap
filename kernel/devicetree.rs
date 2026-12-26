//! Boot information from a flattened device tree.
//!
//! The kernel reads only what it needs to run; finding devices belongs to
//! userspace, which gets the blob itself (`sap_abi::root_task::BootInfo`).

use fdt::Fdt;
use fdt::standard_nodes::Cpu;

use crate::boot::{BootInfo, Region, Regions};

/// Parse the blob at physical address `dtb`, reached through the direct map.
/// Panics on an invalid blob or a missing required node: the kernel can't
/// boot without this information.
/// The Devicetree Specification requires `/cpus` and `/memory`, which is why
/// the `fdt` crate's accessors for them panic rather than return `None`.
pub fn parse(dtb: usize, boot_cpu: usize) -> BootInfo {
    let fdt = open(dtb);
    let blob = Region {
        start: dtb,
        size: fdt.total_size(),
    };

    let mut memory = Regions::new();
    for r in fdt.memory().regions() {
        let Some(size) = r.size else {
            continue;
        };
        let start = r.starting_address as usize;
        if !memory.push(Region { start, size }) {
            // Losing a memory region only wastes RAM.
            crate::warn!("devicetree: too many memory regions, ignoring {start:#x}");
        }
    }

    // The specification has two ways to reserve memory, and firmware may use
    // either: the older memory reservation block in the blob's header (plain
    // address/size pairs), and the `/reserved-memory` node, whose children
    // can also carry flags such as `no-map`. OpenSBI uses the node. Neither
    // is architecture-specific. Children with a `size` but no `reg` ask the
    // OS to allocate a region; nothing here needs those, so they're skipped.
    let mut reserved = Regions::new();
    let mut reserve = |region: Region| {
        // Dropping a reservation could hand firmware memory to the
        // allocator, so this is fatal rather than a warning.
        let kept = reserved.push(region);
        assert!(kept, "devicetree: too many reserved regions");
    };
    for r in fdt.memory_reservations() {
        let start = r.address() as usize;
        let size = r.size();
        reserve(Region { start, size });
    }
    if let Some(node) = fdt.find_node("/reserved-memory") {
        for child in node.children() {
            for r in child.reg().into_iter().flatten() {
                if let Some(size) = r.size {
                    let start = r.starting_address as usize;
                    reserve(Region { start, size });
                }
            }
        }
    }
    reserve(blob);

    // Of sap's own making (tools/board).
    let chosen = fdt.find_node("/chosen");
    let restarts_instead = chosen.is_some_and(|node| {
        let property = node.property("sap,restart-instead-of-off");
        property.is_some()
    });

    BootInfo {
        boot_cpu,
        cpus: fdt.cpus().count(),
        memory,
        reserved,
        kernel_devices: Regions::new(),
        devicetree: Some(blob),
        restarts_instead,
    }
}

/// The numbers of the CPUs that the kernel can run on.
pub fn usable_cpus<'a>(tree: &Fdt<'a>) -> impl Iterator<Item = usize> {
    let is_usable = |cpu: &Cpu| {
        let status = cpu.property("status").and_then(|status| status.as_str());
        !matches!(status, Some("disabled" | "fail")) && crate::arch::is_usable_cpu(cpu)
    };
    tree.cpus().filter(is_usable).map(|cpu| cpu.ids().first())
}

/// The blob at physical address `dtb`, read through the direct map. For
/// architecture code, which finds its own devices in it.
pub fn open(dtb: usize) -> Fdt<'static> {
    let at = crate::arch::phys_to_virt(dtb) as *const u8;
    // SAFETY: firmware passes a valid blob address; the blob stays reserved
    // (never untyped memory) for the kernel's lifetime, so nothing writes
    // it, and the direct map covers it. `from_ptr` checks the header and
    // bounds every later read by its `totalsize`. A bad address would fault
    // in here and panic through the trap handler; there is no unwinding.
    let parsed = unsafe { Fdt::from_ptr(at) };
    match parsed {
        Ok(fdt) => fdt,
        Err(e) => panic!("invalid device tree at {dtb:#x}: {e:?}"),
    }
}
