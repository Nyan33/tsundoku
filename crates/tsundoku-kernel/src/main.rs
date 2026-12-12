#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

//! Tsundoku OS Ring 0 Ownership-Dataflow Kernel (`Hon`, M1–M2 Bootstrap, HAL, Ring 3 & Shiori IPC).

extern crate alloc;

mod arch;
mod hal;
mod ipc;
mod loader;
mod mm;
mod sched;
#[cfg(feature = "self-test")]
mod selftest;

use core::panic::PanicInfo;
use core::slice;

use limine::BaseRevision;
use limine::request::{
    FramebufferRequest, HhdmRequest, MemoryMapRequest, ModuleRequest, MpRequest,
    RequestsEndMarker, RequestsStartMarker, StackSizeRequest,
};
use spin::Once;
use tsundoku_abi::{MsgSlot, NodeId, PAGE_SIZE, PortDirection, SYS_SYNC_NR, schema};

use crate::arch::current::ioport::IoPortCap;

const MAX_BOOT_MODULES: usize = 16;

#[derive(Copy, Clone)]
pub struct BootFramebuffer {
    pub phys_base: u64,
    pub hhdm_vaddr: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u16,
}

#[derive(Copy, Clone)]
pub struct BootModule {
    pub data_ptr: *const u8,
    pub size: usize,
    pub name: [u8; 32],
    pub name_len: usize,
}

impl BootModule {
    const EMPTY: Self = Self {
        data_ptr: core::ptr::null(),
        size: 0,
        name: [0u8; 32],
        name_len: 0,
    };

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("")
    }

    /// Returns the module's ELF image slice (backed by `EXECUTABLE_AND_MODULES` RAM).
    pub fn as_bytes(&self) -> &'static [u8] {
        // SAFETY: Limine maps module bytes permanently in `EXECUTABLE_AND_MODULES`.
        unsafe { slice::from_raw_parts(self.data_ptr, self.size) }
    }
}

// SAFETY: Module bytes reside in permanent `EXECUTABLE_AND_MODULES` memory.
unsafe impl Sync for BootModule {}
unsafe impl Send for BootModule {}

#[allow(dead_code)]
struct BootSummary {
    hhdm_offset: u64,
    memmap_entries: usize,
    framebuffer_count: usize,
    primary_fb: Option<BootFramebuffer>,
    module_count: usize,
    modules: [BootModule; MAX_BOOT_MODULES],
}

static BOOT_SUMMARY: Once<BootSummary> = Once::new();

#[used]
#[unsafe(link_section = ".limine_requests_start")]
static _LIMINE_START_MARKER: RequestsStartMarker = RequestsStartMarker::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static BASE_REVISION: BaseRevision = BaseRevision::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static STACK_SIZE_REQUEST: StackSizeRequest = StackSizeRequest::new().with_size(256 * 1024);

#[used]
#[unsafe(link_section = ".limine_requests")]
static FRAMEBUFFER_REQUEST: FramebufferRequest = FramebufferRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static HHDM_REQUEST: HhdmRequest = HhdmRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static MEMORY_MAP_REQUEST: MemoryMapRequest = MemoryMapRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static MODULE_REQUEST: ModuleRequest = ModuleRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static MP_REQUEST: MpRequest = MpRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests_end")]
static _LIMINE_END_MARKER: RequestsEndMarker = RequestsEndMarker::new();

/// Extracts the basename from a Limine module path (e.g. `/boot/kbd-ps2` -> `kbd-ps2`).
fn copy_module_basename(path: &[u8]) -> ([u8; 32], usize) {
    let trimmed = match path.iter().rposition(|&b| b == b'/') {
        Some(pos) => &path[pos + 1..],
        None => path,
    };
    let len = trimmed.len().min(32);
    let mut out = [0u8; 32];
    out[..len].copy_from_slice(&trimmed[..len]);
    (out, len)
}

/// Looks up a Limine boot module by basename (`kbd-ps2`, `kagami`, `boot.satsu.toml`, ...).
pub fn find_boot_module_bytes(name: &str) -> Option<&'static [u8]> {
    let summary = BOOT_SUMMARY.get()?;
    summary.modules[..summary.module_count]
        .iter()
        .find(|m| m.name_str() == name)
        .map(BootModule::as_bytes)
}

/// Returns primary Limine linear framebuffer metadata, if available.
pub fn primary_framebuffer() -> Option<BootFramebuffer> {
    BOOT_SUMMARY.get()?.primary_fb
}

/// Boot graph handle passed to `selftest` (either `Shisho`-supervised or legacy static graph).
pub struct BootGraph {
    pub shisho_managed: bool,
    pub fault_probe_node: Option<NodeId>,
    pub uam_probe_node: Option<NodeId>,
}

fn setup_shisho_supervisor(modules: &[BootModule]) -> Option<BootGraph> {
    let shisho_mod = find_module(modules, "shisho")?;
    let config_mod = find_module(modules, "boot.satsu.toml")?;

    let shisho_node = sched::spawn_user_node("shisho", shisho_mod.as_bytes(), &[], None)
        .expect("spawn Shisho supervisor failed");
    let is_self_test = cfg!(feature = "self-test");
    sched::attach_boot_config(shisho_node, config_mod.as_bytes(), is_self_test)
        .expect("attach boot.satsu.toml to Shisho failed");
    ipc::setup_shisho_control_ports(shisho_node)
        .expect("setup Shisho CONTROL_V1 ports failed");

    klog!(
        "GRAPH",
        "Launched Ring 3 supervisor Shisho ({}) with boot.satsu.toml ({} B)",
        shisho_node.0,
        config_mod.size
    );

    Some(BootGraph {
        shisho_managed: true,
        fault_probe_node: None,
        uam_probe_node: None,
    })
}

fn find_module<'a>(modules: &'a [BootModule], name: &str) -> Option<&'a BootModule> {
    modules.iter().find(|m| m.name_str() == name)
}

fn setup_m2_graph(
    modules: &[BootModule],
    primary_fb: Option<BootFramebuffer>,
) -> Option<BootGraph> {
    let kbd_mod = find_module(modules, "kbd-ps2")?;
    let router_mod = find_module(modules, "router-demo")?;
    let fb_mod = find_module(modules, "fb-console")?;

    let kbd_caps = [IoPortCap::single(0x60), IoPortCap::single(0x64)];
    let kbd_node = sched::spawn_user_node("kbd-ps2", kbd_mod.as_bytes(), &kbd_caps, None)
        .expect("spawn kbd-ps2 failed");
    let router_node = sched::spawn_user_node("router-demo", router_mod.as_bytes(), &[], None)
        .expect("spawn router-demo failed");

    let fb_mmio = primary_fb.map(|fb| {
        (
            fb.phys_base,
            fb.size,
            fb.width,
            fb.height,
            fb.pitch,
            fb.bpp,
        )
    });
    let fb_node = sched::spawn_user_node("fb-console", fb_mod.as_bytes(), &[], fb_mmio)
        .expect("spawn fb-console failed");

    // Wire graph: IRQ1 -> kbd-ps2[0], kbd-ps2[1] -> router-demo[0], router-demo[1] -> fb-console[0]
    let irq_port = ipc::create_irq1_port().expect("create IRQ1 port");
    ipc::bind_port(irq_port, kbd_node, 0, PortDirection::Input).expect("bind IRQ1 -> kbd-ps2");

    let key_port = ipc::create_port(schema::KEY_EVENT_V1, None).expect("create KEY_EVENT port");
    ipc::bind_port(key_port, kbd_node, 1, PortDirection::Output)
        .expect("bind kbd-ps2 -> key_port");
    ipc::bind_port(key_port, router_node, 0, PortDirection::Input)
        .expect("bind key_port -> router-demo");

    let console_port =
        ipc::create_port(schema::CONSOLE_TEXT_V1, None).expect("create CONSOLE_TEXT port");
    ipc::bind_port(console_port, router_node, 1, PortDirection::Output)
        .expect("bind router-demo -> console_port");
    ipc::bind_port(console_port, fb_node, 0, PortDirection::Input)
        .expect("bind console_port -> fb-console");

    // M3 Zero-Copy ping-pong ports: router-demo[2] -> fb-console[1] and fb-console[2] -> router-demo[3]
    let fb_fwd_port =
        ipc::create_port(schema::FRAMEBUFFER_V1, None).expect("create FRAMEBUFFER fwd port");
    ipc::bind_port(fb_fwd_port, router_node, 2, PortDirection::Output)
        .expect("bind router-demo -> fb_fwd_port");
    ipc::bind_port(fb_fwd_port, fb_node, 1, PortDirection::Input)
        .expect("bind fb_fwd_port -> fb-console");

    let fb_ret_port =
        ipc::create_port(schema::FRAMEBUFFER_V1, None).expect("create FRAMEBUFFER ret port");
    ipc::bind_port(fb_ret_port, fb_node, 2, PortDirection::Output)
        .expect("bind fb-console -> fb_ret_port");
    ipc::bind_port(fb_ret_port, router_node, 3, PortDirection::Input)
        .expect("bind fb_ret_port -> router-demo");

    let fault_probe_node = find_module(modules, "fault-probe").map(|m| {
        sched::spawn_user_node("fault-probe", m.as_bytes(), &[], None)
            .expect("spawn fault-probe failed")
    });

    let uam_probe_node = find_module(modules, "uam-probe").map(|m| {
        let node = sched::spawn_user_node("uam-probe", m.as_bytes(), &[], None)
            .expect("spawn uam-probe failed");
        let uam_port =
            ipc::create_port(schema::FRAMEBUFFER_V1, None).expect("create UAM test port");
        ipc::bind_port(uam_port, node, 0, PortDirection::Output)
            .expect("bind uam-probe -> uam_port");
        ipc::bind_port(uam_port, fb_node, 3, PortDirection::Input)
            .expect("bind uam_port -> fb-console");
        node
    });

    klog!(
        "GRAPH",
        "Wired M3 Ring 3 graph: IRQ1 -> kbd-ps2({}) -> router-demo({}) <-> fb-console({})",
        kbd_node.0,
        router_node.0,
        fb_node.0
    );

    Some(BootGraph {
        shisho_managed: false,
        fault_probe_node,
        uam_probe_node,
    })
}

/// Kernel entry point invoked by Limine in 64-bit higher-half Long Mode.
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    hal::disable_interrupts();
    hal::serial::init();

    klog!("HON", "Tsundoku OS (Hon) M7 booting...");

    if !BASE_REVISION.is_supported() {
        panic!("Unsupported Limine base revision");
    }

    arch::current::init_fpu_sse();
    arch::current::gdt::init();
    klog!("HAL", "64-bit GDT & TSS (IST #DF/#PF + IOPB) initialized");

    arch::current::idt::init();
    klog!("HAL", "64-bit IDT loaded");

    arch::current::syscall::init();
    klog!("HAL", "SYSCALL/SYSRET MSRs configured");

    let hhdm_offset = HHDM_REQUEST
        .get_response()
        .expect("Missing Limine HHDM response")
        .offset();
    let memmap_resp = MEMORY_MAP_REQUEST
        .get_response()
        .expect("Missing Limine MemoryMap response");
    let memmap_entries = memmap_resp.entries();

    let mut fb_count = 0usize;
    let mut primary_fb = None;
    if let Some(fb_resp) = FRAMEBUFFER_REQUEST.get_response() {
        for fb in fb_resp.framebuffers() {
            if primary_fb.is_none() {
                let hhdm_vaddr = fb.addr() as u64;
                let phys_base = hhdm_vaddr.wrapping_sub(hhdm_offset);
                let size = fb.pitch().saturating_mul(fb.height());
                primary_fb = Some(BootFramebuffer {
                    phys_base,
                    hhdm_vaddr,
                    size,
                    width: fb.width() as u32,
                    height: fb.height() as u32,
                    pitch: fb.pitch() as u32,
                    bpp: fb.bpp(),
                });
            }
            fb_count += 1;
        }
    }

    let mut modules = [BootModule::EMPTY; MAX_BOOT_MODULES];
    let mut module_count = 0usize;
    if let Some(mod_resp) = MODULE_REQUEST.get_response() {
        for m in mod_resp.modules() {
            if module_count >= MAX_BOOT_MODULES {
                break;
            }
            let (name, name_len) = copy_module_basename(m.path().to_bytes());
            modules[module_count] = BootModule {
                data_ptr: m.addr(),
                size: m.size() as usize,
                name,
                name_len,
            };
            module_count += 1;
        }
    }

    BOOT_SUMMARY.call_once(|| BootSummary {
        hhdm_offset,
        memmap_entries: memmap_entries.len(),
        framebuffer_count: fb_count,
        primary_fb,
        module_count,
        modules,
    });

    let pmm_initial = mm::pmm::init(memmap_entries, hhdm_offset).expect("PMM init failed");
    let pcid_enabled = mm::vmm::init(hhdm_offset);
    let invpcid_enabled = mm::tlb::init();
    let pinned_pt_pages = mm::vmm::mark_active_page_tables_pinned();

    mm::heap::init().expect("Kernel heap init failed");
    let apic_info = arch::current::apic::init().expect("Local APIC init failed");
    arch::current::apic::init_ioapic_irq1().expect("IOAPIC IRQ1 init failed");
    sched::init();

    let (online_cpus, bsp_lapic_id) = if let Some(mp_resp) = MP_REQUEST.get_response() {
        let count = arch::current::smp::start_aps(mp_resp);
        (count, mp_resp.bsp_lapic_id())
    } else {
        arch::current::smp::init_bsp(u32::from(arch::current::apic::current_lapic_id()));
        (1, u32::from(arch::current::apic::current_lapic_id()))
    };

    // Safe to reclaim Limine bootloader memory now that all APs pivoted to permanent `.bss` stacks.
    let reclaimed_frames = mm::pmm::reclaim_bootloader_memory();
    let pmm_after = mm::pmm::stats().expect("PMM stats after reclaim");

    let abi_sanity = (SYS_SYNC_NR, core::mem::size_of::<MsgSlot>());
    klog!(
        "BOOT",
        "HHDM={:#x}, memmap_entries={}, modules={}, ABI=(sys_sync:{}, slot:{}B)",
        hhdm_offset,
        memmap_entries.len(),
        module_count,
        abi_sanity.0,
        abi_sanity.1
    );
    klog!(
        "PMM",
        "total={} ({} MiB), free={} (reclaimed {} pages / {} KiB, initial_reclaimable={}), kernel_pinned={}",
        pmm_after.total_frames,
        (pmm_after.total_frames * PAGE_SIZE) / (1024 * 1024),
        pmm_after.free_frames,
        reclaimed_frames,
        (reclaimed_frames * PAGE_SIZE) / 1024,
        pmm_initial.reclaimable_frames,
        pinned_pt_pages
    );
    klog!(
        "VMM",
        "4-level paging active, PCID={}, INVPCID={}, heap={} KiB @ {:#x}",
        pcid_enabled,
        invpcid_enabled,
        mm::heap::HEAP_SIZE / 1024,
        mm::heap::HEAP_START
    );
    if let Some(fb) = primary_fb {
        klog!(
            "GFX",
            "Limine LFB {}x{} {}bpp (pitch={}, phys={:#x}, count={})",
            fb.width,
            fb.height,
            fb.bpp,
            fb.pitch,
            fb.phys_base,
            fb_count
        );
    } else {
        klog!("GFX", "No framebuffer attached");
    }
    klog!(
        "APIC",
        "LAPIC phys={:#x} virt={:#x}, 10ms_ticks={}, timer_hz={}, tsc_mhz={}",
        apic_info.phys_base,
        apic_info.virt_base,
        apic_info.ticks_per_10ms,
        apic_info.timer_hz,
        apic_info.tsc_mhz
    );
    klog!(
        "SMP",
        "{} x86_64 CPUs online (BSP LAPIC {}, APs={})",
        online_cpus,
        bsp_lapic_id,
        online_cpus.saturating_sub(1)
    );

    let rtc_dt = arch::current::rtc::init();
    let has_rdrand = arch::current::rng::init();
    klog!(
        "RTC",
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC, RNG(RDRAND)={}",
        rtc_dt.year,
        rtc_dt.month,
        rtc_dt.day,
        rtc_dt.hour,
        rtc_dt.minute,
        rtc_dt.second,
        has_rdrand
    );

    let active_modules = &modules[..module_count];
    let graph = setup_shisho_supervisor(active_modules)
        .or_else(|| setup_m2_graph(active_modules, primary_fb));

    #[cfg(feature = "self-test")]
    selftest::run_all(graph, primary_fb);

    #[cfg(not(feature = "self-test"))]
    {
        if graph.is_some() {
            sched::set_active(true);
            klog!("HON", "M2 Ring 3 Patchbay graph running.");
        } else {
            klog!("HON", "M2 bootstrap complete (no boot modules); idling.");
        }
        hal::enable_interrupts();
        loop {
            sched::yield_now();
            hal::halt();
        }
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    hal::disable_interrupts();
    kpanic_println!("\n[PANIC] {}", info);

    #[cfg(feature = "self-test")]
    hal::exit_qemu(hal::QemuExitCode::Failed);

    #[cfg(not(feature = "self-test"))]
    hal::hcf();
}
