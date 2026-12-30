//! The memory map of the second stage: which RAM is ours, and the page tables
//! that turn the caches on.

use core::arch::asm;
use platform_qemu_virt::fdt::{FdtInfo, MemoryRegion};
use platform_qemu_virt::heap;
use platform_qemu_virt::worker::BMLLM_SECONDARY_MMU;

use crate::{adsp, button, hw, screen, speed, usb};

const BLOCK: u64 = 2 << 20;
const GIB: u64 = 1 << 30;
/// The highest address the tables reach; an 8 GB phone's RAM ends below it.
const TOP: u64 = 10 * GIB;

/// RAM that is not ours, from the SDM845 and OnePlus 6/6T device trees. Even a
/// read the core does on its own, ahead of the program, may be answered with
/// a reset there, so none of it is mapped.
const RESERVED: [(u64, u64); 4] = [
    // Hypervisor, secure world, and what the modem, DSPs and others run from.
    (0x8570_0000, 0x97c0_0000),
    // The splash picture, which gets its own mapping, and what follows it.
    (screen::BASE as u64, 0xa000_0000),
    (LOG as u64, LOG as u64 + 0x40_0000),
    // Modem file system.
    (0xf5a0_0000, 0xf600_0000),
];

/// Where the log goes: the memory Android reserves for the last kernel's.
pub const LOG: usize = 0xac30_0000;

const TABLE: u64 = 0b11;
const VALID: u64 = 0b01;
const ACCESSED: u64 = 1 << 10;
const INNER_SHAREABLE: u64 = 3 << 8;
const NEVER_EXECUTE: u64 = 3 << 53;
// Indices into MAIR.
const DEVICE: u64 = ACCESSED | NEVER_EXECUTE;
const CACHED: u64 = ACCESSED | INNER_SHAREABLE | 1 << 2;
const UNCACHED: u64 = ACCESSED | INNER_SHAREABLE | 2 << 2 | NEVER_EXECUTE;
/// Device-nGnRE, Normal write-back, Normal non-cacheable.
const MAIR: u64 = 0x44 << 16 | 0xff << 8 | 0x04;
/// 39-bit addresses, 4 KiB granule, cached and shared table walks, no TTBR1,
/// 40-bit physical addresses.
const TCR: u64 = 25 | 1 << 8 | 1 << 10 | 3 << 12 | 1 << 23 | 2 << 32;

#[repr(C, align(4096))]
struct Table([u64; 512]);
static mut L1: Table = Table([0; 512]);
/// Single pages of the first 2 MB: the rest, with address 0, stays unmapped.
static mut L3: Table = Table([0; 512]);
static mut L2: [Table; (TOP / GIB) as usize] = [const { Table([0; 512]) }; (TOP / GIB) as usize];

extern "C" {
    static __image_start: u8;
    static __image_end: u8;
}

/// The kernel with its stacks.
pub fn image() -> (u64, u64) {
    (
        &raw const __image_start as u64,
        &raw const __image_end as u64,
    )
}

fn overlap(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// Whether the whole block is RAM we may use.
fn ours(info: &FdtInfo, block: u64) -> bool {
    let range = (block, block + BLOCK);
    let ram = |m: &MemoryRegion| m.base <= range.0 && range.1 <= m.base.saturating_add(m.size);
    let tree = info.reserved[..info.reserved_count]
        .iter()
        .chain(&info.memreserve[..info.memreserve_count])
        .map(|m| (m.base, m.base.saturating_add(m.size)));
    info.memory[..info.memory_count].iter().any(ram)
        && !RESERVED.into_iter().chain(tree).any(|r| overlap(range, r))
}

fn map(block: u64, attributes: u64) {
    // SAFETY: `block` is below `TOP`; one core runs and the MMU is off.
    unsafe {
        L2[(block / GIB) as usize].0[(block / BLOCK) as usize % 512] = block | attributes | VALID;
    }
}

/// Maps the memory, turns the MMU and caches on and gives the rest to the heap.
/// Panics if the bootloader put something where it cannot be used. Once, on
/// core 0, with the MMU off.
///
/// With `usb` it also maps that port, and returns an uncached block for it.
pub fn init(info: &FdtInfo, usb: bool) -> usize {
    let image = image();
    let tree = (info.dtb_base, info.dtb_base + u64::from(info.dtb_size));
    let ramdisk = (info.initrd_start, info.initrd_end.max(info.initrd_start));
    let used = [image, tree, ramdisk];
    for (i, a) in used.iter().enumerate() {
        for b in &used[i + 1..] {
            assert!(!overlap(*a, *b), "loaded over each other: {a:x?} {b:x?}");
        }
    }

    // Runs of our blocks, cut where something is loaded.
    let mut free = [MemoryRegion::default(); 32];
    let mut count = 0;
    let mut covered = 0;
    for block in (2 * GIB..TOP).step_by(BLOCK as usize) {
        if !ours(info, block) {
            continue;
        }
        let range = (block, block + BLOCK);
        covered += used
            .iter()
            .map(|u| u.1.min(range.1).saturating_sub(u.0.max(range.0)))
            .sum::<u64>();
        let code = if overlap(range, image) {
            0
        } else {
            NEVER_EXECUTE
        };
        map(block, CACHED | code);
        if used.iter().any(|u| overlap(range, *u)) {
            continue;
        }
        if count > 0 && free[count - 1].base + free[count - 1].size == block {
            free[count - 1].size += BLOCK;
        } else if count < free.len() {
            free[count] = MemoryRegion {
                base: block,
                size: BLOCK,
            };
            count += 1;
        }
    }
    let loaded: u64 = used.iter().map(|u| u.1 - u.0).sum();
    assert!(covered == loaded, "loaded outside usable memory: {used:x?}");
    for block in (screen::BASE..screen::BASE + screen::REGION).step_by(BLOCK as usize) {
        map(block as u64, UNCACHED);
    }
    for block in (LOG as u64 & !(BLOCK - 1)..LOG as u64 + 0x40_0000).step_by(BLOCK as usize) {
        map(block, UNCACHED);
    }
    map(hw::WDT as u64 & !(BLOCK - 1), DEVICE);
    let shared = if usb { map_usb(&mut free[..count]) } else { 0 };
    enable();
    assert!(heap::init(&free[..count]), "no memory left for the heap");
    shared as usize
}

/// Maps the registers of the USB port, the clocks, the button and the audio
/// DSP, that one's memory, and the last free block below 4 GB (not every part
/// of the port is sure to reach higher) without caches.
fn map_usb(free: &mut [MemoryRegion]) -> u64 {
    let ports = [usb::CORE, usb::SMMU, usb::PHY];
    let others = speed::DEVICES
        .into_iter()
        .chain(button::DEVICES)
        .chain(adsp::devices());
    for device in ports.into_iter().chain(others) {
        map(device as u64 & !(BLOCK - 1), DEVICE);
    }
    // SAFETY: as in `map`.
    unsafe {
        for page in usb::GCC_PAGES.into_iter().chain([adsp::GCC_PAGE]) {
            L3.0[page / 4096] = page as u64 | DEVICE | TABLE;
        }
        L2[0].0[0] = &raw const L3 as u64 | TABLE;
    }
    let region = free
        .iter_mut()
        .rfind(|r| r.base + r.size <= 4 * GIB)
        .expect("no memory below 4 GB for USB");
    region.size -= BLOCK;
    let block = region.base + region.size;
    map(block, UNCACHED);
    for line in (block..block + BLOCK).step_by(64) {
        // SAFETY: drops what the caches hold of a free block, so that it does
        // not land on top of what the USB port writes.
        unsafe { asm!("dc civac, {}", in(reg) line, options(nostack)) };
    }
    // SAFETY: a barrier.
    unsafe { asm!("dsb sy", options(nostack)) };
    block
}

fn enable() {
    let mut sctlr = hw::sysreg!("sctlr_el1");
    sctlr &= !(1 << 1 | 1 << 3); // no alignment checks on ordinary memory
    sctlr |= 1 | 1 << 2 | 1 << 12; // MMU, data and instruction caches
                                   // SAFETY: the tables map the running code, the stack and everything in
                                   // use at the address it already has, so execution carries on. The barriers
                                   // put the table writes before the walks. The registers are then left for
                                   // the other cores, which read them with their caches off: hence the clean.
    unsafe {
        let l1 = &raw mut L1.0;
        let l2 = &raw const L2 as *const Table;
        for (i, entry) in (*l1).iter_mut().take((TOP / GIB) as usize).enumerate() {
            *entry = l2.add(i) as u64 | TABLE;
        }
        let l1 = l1 as u64;
        asm!(
            "dsb sy",
            "msr mair_el1, {mair}",
            "msr tcr_el1, {tcr}",
            "msr ttbr0_el1, {l1}",
            "isb",
            "tlbi vmalle1",
            "ic iallu",
            "dsb nsh",
            "isb",
            "msr sctlr_el1, {sctlr}",
            "isb",
            mair = in(reg) MAIR, tcr = in(reg) TCR, l1 = in(reg) l1, sctlr = in(reg) sctlr,
            options(nostack),
        );
        let shared = &raw mut BMLLM_SECONDARY_MMU;
        shared.write_volatile([MAIR, TCR, l1, sctlr]);
        asm!("dc cvac, {0}", "dc cvac, {1}", "dsb sy",
             in(reg) shared, in(reg) shared as usize + 31, options(nostack));
    }
}
