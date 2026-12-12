//! Preemptive round-robin Ring 3 scheduler with FXSAVE/FXRSTOR and IOPB switching.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::arch::naked_asm;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use spin::Mutex;
use tsundoku_abi::{
    AbiError, ControlPage, DEFAULT_DMA_PAGES, DEFAULT_USER_ARENA_PAGES, DmaRegionMeta,
    FramebufferMeta, NodeId, NodeQos, PAGE_SIZE, PciDeviceMeta, USER_ARENA_BASE_VADDR,
    USER_BOOT_CONFIG_VADDR, USER_CONTROL_PAGE_VADDR, USER_DMA_BASE_VADDR, USER_MMIO_BASE_VADDR,
    USER_RECV_ARENA_BASE_VADDR,
};
use x86_64::structures::paging::{PageTableFlags, PhysFrame};
use x86_64::{PhysAddr, VirtAddr};

use crate::arch::current::{apic, gdt, idt, ioport::IoPortCap, smp::{self, MAX_CPUS}, syscall};
use crate::hal;
use crate::loader::elf;
use crate::mm::pmm;
use crate::mm::vmm::{self, AddressSpace};

const KERNEL_STACK_SIZE: usize = 64 * 1024; // 64 KiB per-task Ring 0 stack
const QUANTUM_TICKS: u64 = 2; // 20 ms round-robin time slice at 100 Hz

#[repr(C, align(16))]
struct FxSaveArea([u8; 512]);

impl FxSaveArea {
    fn new_initial() -> Self {
        let mut area = Self([0u8; 512]);
        // Standard x86_64 initial FPU control word (0x037F) and MXCSR (0x1F80).
        area.0[0] = 0x7F;
        area.0[1] = 0x03;
        area.0[24] = 0x80;
        area.0[25] = 0x1F;
        area
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum TaskState {
    Ready,
    Running,
    /// Outgoing task whose registers are currently being saved onto its kernel stack by a CPU.
    /// Prevents any other SMP core from stealing this task before `switch_context` completes.
    SwitchingOut,
    Blocked {
        #[allow(dead_code)]
        wait_mask: u64,
        #[allow(dead_code)]
        wait_all: bool,
        deadline_tick: Option<u64>,
    },
    Paused,
    Dead,
}

struct Task {
    node_id: NodeId,
    name: String,
    is_user: bool,
    pinned_cpu: Option<usize>,
    state: TaskState,
    post_switch_state: TaskState,
    wake_pending: bool,
    qos: NodeQos,
    cpu_ticks: u64,
    syscall_count: u64,
    address_space: Option<AddressSpace>,
    #[allow(dead_code)]
    kernel_stack: Option<Box<[u8]>>,
    kernel_stack_top: u64,
    saved_rsp: u64,
    fxsave: Box<FxSaveArea>,
    control_page_hhdm: Option<*mut ControlPage>,
    io_caps: Vec<IoPortCap>,
    recv_arena_cursor: u64,
    active_cpus_mask: u64,
}

// SAFETY: Access is serialized through the interrupt-disabled `SCHED` spin-mutex across SMP cores.
unsafe impl Send for Task {}

struct Scheduler {
    tasks: Vec<Box<Task>>,
    current_idx: [usize; MAX_CPUS],
    idle_idx: [usize; MAX_CPUS],
    slice_remaining: [u64; MAX_CPUS],
    pending_release: [Option<usize>; MAX_CPUS],
    next_node_id: u64,
}

impl Scheduler {
    const fn new() -> Self {
        Self {
            tasks: Vec::new(),
            current_idx: [0; MAX_CPUS],
            idle_idx: [0; MAX_CPUS],
            slice_remaining: [QUANTUM_TICKS; MAX_CPUS],
            pending_release: [None; MAX_CPUS],
            next_node_id: 1,
        }
    }
}

static SCHED: Mutex<Scheduler> = Mutex::new(Scheduler::new());
static SCHED_ACTIVE: AtomicBool = AtomicBool::new(false);
static AP_USER_TICKS: AtomicU64 = AtomicU64::new(0);

/// Returns the number of scheduler timer ticks where an Application Processor (AP) ran a Ring 3 node.
#[allow(dead_code)]
pub fn ap_user_ticks() -> u64 {
    AP_USER_TICKS.load(Ordering::Relaxed)
}

/// Initializes task 0 (the Ring 0 BSP bootstrap / idle / test-orchestrator thread).
pub fn init() {
    hal::without_interrupts(|| {
        let mut sched = SCHED.lock();
        if !sched.tasks.is_empty() {
            return;
        }
        let kstack_top = hal::read_rsp() & !0xF;
        sched.tasks.push(Box::new(Task {
            node_id: NodeId(0),
            name: String::from("hon-kernel"),
            is_user: false,
            pinned_cpu: Some(0),
            state: TaskState::Running,
            post_switch_state: TaskState::Ready,
            wake_pending: false,
            qos: NodeQos::Default,
            cpu_ticks: 0,
            syscall_count: 0,
            address_space: None,
            kernel_stack: None,
            kernel_stack_top: kstack_top,
            saved_rsp: 0,
            fxsave: Box::new(FxSaveArea::new_initial()),
            control_page_hhdm: None,
            io_caps: Vec::new(),
            recv_arena_cursor: 0,
            active_cpus_mask: 1,
        }));
        sched.current_idx[0] = 0;
        sched.idle_idx[0] = 0;
        sched.slice_remaining[0] = QUANTUM_TICKS;
    });
}

/// Registers an Application Processor's dedicated Ring 0 idle thread pinned to `cpu_idx`.
pub fn init_ap_idle(cpu_idx: usize) {
    let cpu = cpu_idx.min(MAX_CPUS - 1);
    hal::without_interrupts(|| {
        let mut sched = SCHED.lock();
        let idx = sched.tasks.len();
        let kstack_top = hal::read_rsp() & !0xF;
        let name = alloc::format!("ap-idle-{cpu}");
        sched.tasks.push(Box::new(Task {
            node_id: NodeId(0),
            name,
            is_user: false,
            pinned_cpu: Some(cpu),
            state: TaskState::Running,
            post_switch_state: TaskState::Ready,
            wake_pending: false,
            qos: NodeQos::Background,
            cpu_ticks: 0,
            syscall_count: 0,
            address_space: None,
            kernel_stack: None,
            kernel_stack_top: kstack_top,
            saved_rsp: 0,
            fxsave: Box::new(FxSaveArea::new_initial()),
            control_page_hhdm: None,
            io_caps: Vec::new(),
            recv_arena_cursor: 0,
            active_cpus_mask: 1u64 << cpu,
        }));
        sched.current_idx[cpu] = idx;
        sched.idle_idx[cpu] = idx;
        sched.slice_remaining[cpu] = QUANTUM_TICKS;
    });
}

/// Enables timer-driven preemption and task switching.
pub fn set_active(active: bool) {
    SCHED_ACTIVE.store(active, Ordering::Release);
}

/// Loads a static ELF64 userspace node into a fresh Ring 3 `AddressSpace` with its `ControlPage`.
pub fn spawn_user_node(
    name: &str,
    elf_bytes: &[u8],
    io_caps: &[IoPortCap],
    fb_mmio: Option<(u64, u64, u32, u32, u32, u16)>,
) -> Result<NodeId, &'static str> {
    spawn_user_node_ext(name, elf_bytes, io_caps, fb_mmio, false, None)
}

/// Extended Ring 3 node spawner supporting pinned `DmaCap` regions and PCI device metadata.
pub fn spawn_user_node_ext(
    name: &str,
    elf_bytes: &[u8],
    io_caps: &[IoPortCap],
    fb_mmio: Option<(u64, u64, u32, u32, u32, u16)>,
    grant_dma: bool,
    pci_dev: Option<PciDeviceMeta>,
) -> Result<NodeId, &'static str> {
    let space = AddressSpace::new_user()?;
    let loaded = elf::load_elf64(elf_bytes, &space)?;

    let cp_frame = pmm::alloc_zeroed_frame().ok_or("OOM allocating node ControlPage")?;
    space.map_user_page(
        VirtAddr::new(USER_CONTROL_PAGE_VADDR),
        cp_frame,
        PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE,
    )?;

    let cp_hhdm =
        pmm::hhdm_offset().wrapping_add(cp_frame.start_address().as_u64()) as *mut ControlPage;

    let mut fb_meta = FramebufferMeta::ZEROED;
    if let Some((phys_base, size, width, height, pitch, bpp)) = fb_mmio {
        space.map_user_mmio_range(USER_MMIO_BASE_VADDR, phys_base, size as usize)?;
        fb_meta = FramebufferMeta {
            vaddr: USER_MMIO_BASE_VADDR,
            size,
            width,
            height,
            pitch,
            bpp,
            pixel_format: 0,
        };
    }

    let node_id = hal::without_interrupts(|| {
        let mut sched = SCHED.lock();
        let id = NodeId(sched.next_node_id);
        sched.next_node_id += 1;
        id
    });

    // Map initial owned Zero-Copy transfer arena (`DEFAULT_USER_ARENA_PAGES` x 4 KiB) for this node.
    let arena_flags = PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
    for i in 0..DEFAULT_USER_ARENA_PAGES {
        let frame = pmm::alloc_user_owned_frame(node_id)
            .ok_or("OOM allocating user owned Zero-Copy arena")?;
        let va = VirtAddr::new(USER_ARENA_BASE_VADDR + (i * PAGE_SIZE) as u64);
        space.map_user_page(va, frame, arena_flags)?;
    }

    // Optionally allocate & map a physically contiguous pinned DMA region (`DmaCap`).
    let mut dma_meta = DmaRegionMeta::ZEROED;
    if grant_dma {
        let base_frame = pmm::alloc_dma_frames(node_id, DEFAULT_DMA_PAGES)
            .ok_or("OOM allocating contiguous DMA region")?;
        let base_paddr = base_frame.start_address().as_u64();
        for i in 0..DEFAULT_DMA_PAGES {
            let paddr = base_paddr + (i * PAGE_SIZE) as u64;
            let frame = PhysFrame::containing_address(PhysAddr::new(paddr));
            let va = VirtAddr::new(USER_DMA_BASE_VADDR + (i * PAGE_SIZE) as u64);
            space.map_user_page(va, frame, arena_flags)?;
        }
        dma_meta = DmaRegionMeta {
            vaddr: USER_DMA_BASE_VADDR,
            paddr: base_paddr,
            size: (DEFAULT_DMA_PAGES * PAGE_SIZE) as u64,
        };
    }

    let mut kstack = vec![0u8; KERNEL_STACK_SIZE].into_boxed_slice();
    let kstack_top = ((kstack.as_mut_ptr() as u64) + KERNEL_STACK_SIZE as u64) & !0xF;
    let sel = gdt::selectors();

    // Build initial Ring 0 kernel stack frame consumed by `switch_context` -> `enter_usermode_trampoline`.
    let initial_rsp = unsafe {
        let mut sp = kstack_top as *mut u64;
        let mut push = |val: u64| {
            sp = sp.sub(1);
            ptr::write(sp, val);
        };
        // IRETQ frame (Ring 3): SS, RSP, RFLAGS(IF=1), CS, RIP
        push(u64::from(sel.user_data.0));
        push(loaded.user_rsp);
        push(0x202); // IF = 1, reserved bit 1 = 1
        push(u64::from(sel.user_code.0));
        push(loaded.entry_rip);
        // `switch_context` return address & callee-saved registers + initial RFLAGS (IF=0)
        push(enter_usermode_trampoline as *const () as usize as u64);
        push(0); // rbx
        push(0); // rbp
        push(0); // r12
        push(0); // r13
        push(0); // r14
        push(0); // r15
        push(0x002); // rflags (IF=0 until iretq)
        sp as u64
    };

    hal::without_interrupts(|| {
        let mut sched = SCHED.lock();

        // SAFETY: `cp_hhdm` points to newly allocated 4 KiB ControlPage frame.
        unsafe {
            ptr::write(cp_hhdm, ControlPage::new(node_id));
            (*cp_hhdm).fb = fb_meta;
            (*cp_hhdm).arena_vaddr = USER_ARENA_BASE_VADDR;
            (*cp_hhdm).arena_pages = DEFAULT_USER_ARENA_PAGES as u32;
            (*cp_hhdm).dma = dma_meta;
            if let Some(dev) = pci_dev {
                (*cp_hhdm).pci_dev = dev;
            }
            #[cfg(feature = "self-test")]
            {
                (*cp_hhdm).boot_flags |= ControlPage::BOOT_FLAG_SELF_TEST;
            }
        }

        sched.tasks.push(Box::new(Task {
            node_id,
            name: String::from(name),
            is_user: true,
            pinned_cpu: None,
            state: TaskState::Ready,
            post_switch_state: TaskState::Ready,
            wake_pending: false,
            qos: default_qos_for_name(name),
            cpu_ticks: 0,
            syscall_count: 0,
            address_space: Some(space),
            kernel_stack: Some(kstack),
            kernel_stack_top: kstack_top,
            saved_rsp: initial_rsp,
            fxsave: Box::new(FxSaveArea::new_initial()),
            control_page_hhdm: Some(cp_hhdm),
            io_caps: io_caps.to_vec(),
            recv_arena_cursor: USER_RECV_ARENA_BASE_VADDR,
            active_cpus_mask: 0,
        }));

        Ok(node_id)
    })
}

pub fn node_address_space(node_id: NodeId) -> Option<AddressSpace> {
    hal::without_interrupts(|| {
        let sched = SCHED.lock();
        sched
            .tasks
            .iter()
            .find(|t| t.node_id == node_id)
            .and_then(|t| t.address_space)
    })
}

pub fn node_control_page(node_id: NodeId) -> Option<*mut ControlPage> {
    hal::without_interrupts(|| {
        let sched = SCHED.lock();
        sched
            .tasks
            .iter()
            .find(|t| t.node_id == node_id)
            .and_then(|t| t.control_page_hhdm)
    })
}

pub fn current_node_id() -> NodeId {
    hal::without_interrupts(|| {
        let cpu = smp::current_cpu_idx();
        let sched = SCHED.lock();
        sched
            .tasks
            .get(sched.current_idx[cpu])
            .map_or(NodeId(0), |t| t.node_id)
    })
}

pub fn current_node_name() -> String {
    hal::without_interrupts(|| {
        let cpu = smp::current_cpu_idx();
        let sched = SCHED.lock();
        sched
            .tasks
            .get(sched.current_idx[cpu])
            .map_or_else(|| String::from("hon-kernel"), |t| t.name.clone())
    })
}

/// Maps read-only `boot.satsu.toml` bytes into `node_id` (used for `Shisho`) and sets `boot_flags`.
pub fn attach_boot_config(
    node_id: NodeId,
    config_bytes: &[u8],
    is_self_test: bool,
) -> Result<(), &'static str> {
    let space = node_address_space(node_id).ok_or("node not found")?;
    let cp_ptr = node_control_page(node_id).ok_or("control page not found")?;

    let pages = config_bytes.len().div_ceil(PAGE_SIZE).max(1);
    let hhdm = pmm::hhdm_offset();
    for i in 0..pages {
        let frame = pmm::alloc_zeroed_frame().ok_or("OOM allocating boot config page")?;
        let src_start = i * PAGE_SIZE;
        if src_start < config_bytes.len() {
            let len = (config_bytes.len() - src_start).min(PAGE_SIZE);
            let dst = hhdm.wrapping_add(frame.start_address().as_u64()) as *mut u8;
            // SAFETY: Freshly allocated zeroed page mapped via HHDM.
            unsafe {
                core::ptr::copy_nonoverlapping(config_bytes.as_ptr().add(src_start), dst, len);
            }
        }
        let va = VirtAddr::new(USER_BOOT_CONFIG_VADDR + (i * PAGE_SIZE) as u64);
        space.map_user_page(va, frame, PageTableFlags::NO_EXECUTE)?;
    }

    // SAFETY: `cp_ptr` is the node's valid HHDM-mapped ControlPage.
    unsafe {
        (*cp_ptr).config_vaddr = USER_BOOT_CONFIG_VADDR;
        (*cp_ptr).config_len = config_bytes.len() as u32;
        if is_self_test {
            (*cp_ptr).boot_flags |= ControlPage::BOOT_FLAG_SELF_TEST;
        }
    }
    Ok(())
}

/// Terminates a target Ring 3 node by `NodeId` and reclaims all its `FRAME_USER_OWNED` frames.
pub fn destroy_node(target: NodeId) -> Result<(), AbiError> {
    if target.0 == 0 || target == current_node_id() {
        return Err(AbiError::PermissionDenied);
    }
    let my_cpu = smp::current_cpu_idx();
    let found = hal::without_interrupts(|| {
        let mut sched = SCHED.lock();
        let task = sched
            .tasks
            .iter_mut()
            .find(|t| t.node_id == target && t.is_user)?;
        task.state = TaskState::Dead;
        let running_elsewhere = (task.active_cpus_mask & !(1u64 << my_cpu)) != 0;
        Some((task.name.clone(), running_elsewhere))
    });

    let Some((name, running_elsewhere)) = found else {
        return Err(AbiError::InvalidArg);
    };

    if running_elsewhere && smp::online_cpus() > 1 {
        apic::send_ipi_all_excluding_self(idt::RESCHED_IPI_VECTOR);
        for _ in 0..2_000_000u32 {
            let still_active = hal::without_interrupts(|| {
                let sched = SCHED.lock();
                sched
                    .tasks
                    .iter()
                    .find(|t| t.node_id == target)
                    .is_some_and(|t| t.active_cpus_mask != 0)
            });
            if !still_active {
                break;
            }
            core::hint::spin_loop();
        }
    }

    let reclaimed = pmm::reclaim_node_frames(target);
    crate::klog!(
        "MM",
        "Destroyed node '{}' ({}) and reclaimed {} owned frames",
        name,
        target.0,
        reclaimed
    );
    Ok(())
}

/// Returns `true` if `node_id` exists and is not `Dead`.
pub fn is_node_alive(node_id: NodeId) -> bool {
    hal::without_interrupts(|| {
        let sched = SCHED.lock();
        sched
            .tasks
            .iter()
            .find(|t| t.node_id == node_id)
            .is_some_and(|t| t.state != TaskState::Dead)
    })
}

/// Returns `NodeId` of the first spawned node with the given name (used by oracle).
#[allow(dead_code)]
pub fn find_node_by_name(name: &str) -> Option<NodeId> {
    hal::without_interrupts(|| {
        let sched = SCHED.lock();
        sched
            .tasks
            .iter()
            .find(|t| t.name == name)
            .map(|t| t.node_id)
    })
}

/// Allocates a contiguous virtual address range inside `node_id`'s receive arena for `PAGE_TRANSFER`.
pub fn alloc_recv_vaddr(node_id: NodeId, page_count: u32) -> Option<u64> {
    let bytes = (page_count as u64).checked_mul(PAGE_SIZE as u64)?;
    hal::without_interrupts(|| {
        let mut sched = SCHED.lock();
        let task = sched.tasks.iter_mut().find(|t| t.node_id == node_id)?;
        let base = task.recv_arena_cursor;
        let next = base.checked_add(bytes)?;
        // Cap receive arena window to 256 MiB below user stack.
        if next >= USER_RECV_ARENA_BASE_VADDR + 256 * 1024 * 1024 {
            return None;
        }
        task.recv_arena_cursor = next;
        Some(base)
    })
}

/// Returns the bitmask of CPUs where `node_id`'s address space is currently loaded in `CR3`.
pub fn node_active_cpus_mask(node_id: NodeId) -> u64 {
    hal::without_interrupts(|| {
        let sched = SCHED.lock();
        sched
            .tasks
            .iter()
            .find(|t| t.node_id == node_id)
            .map_or(0, |t| t.active_cpus_mask)
    })
}

#[allow(dead_code)]
pub fn is_node_dead(node_id: NodeId) -> bool {
    hal::without_interrupts(|| {
        let sched = SCHED.lock();
        sched
            .tasks
            .iter()
            .find(|t| t.node_id == node_id)
            .is_some_and(|t| t.state == TaskState::Dead)
    })
}

/// Returns the number of live (non-dead) Ring 3 user nodes currently in the scheduler.
pub fn active_user_node_count() -> u64 {
    hal::without_interrupts(|| {
        let sched = SCHED.lock();
        sched
            .tasks
            .iter()
            .filter(|t| t.is_user && t.state != TaskState::Dead)
            .count() as u64
    })
}

/// Records a `sys_sync` invocation for the currently executing task's telemetry counter.
pub fn record_current_syscall() {
    hal::without_interrupts(|| {
        let cpu = smp::current_cpu_idx();
        let mut sched = SCHED.lock();
        let idx = sched.current_idx[cpu];
        if let Some(task) = sched.tasks.get_mut(idx) {
            task.syscall_count = task.syscall_count.saturating_add(1);
        }
    });
}

/// Updates a Ring 3 node's macOS-style QoS scheduling tier (`Realtime`/`Interactive`/`Default`/`Background`).
pub fn set_node_qos(node_id: NodeId, qos: NodeQos) -> Result<(), AbiError> {
    hal::without_interrupts(|| {
        let mut sched = SCHED.lock();
        let task = sched
            .tasks
            .iter_mut()
            .find(|t| t.node_id == node_id && t.state != TaskState::Dead)
            .ok_or(AbiError::InvalidArg)?;
        task.qos = qos;
        Ok(())
    })
}

/// Freezes (`paused = true`, App Nap / SIGSTOP) or resumes (`paused = false`) a Ring 3 node.
pub fn set_node_paused(node_id: NodeId, paused: bool) -> Result<(), AbiError> {
    if node_id.0 == 0 {
        return Err(AbiError::PermissionDenied);
    }
    hal::without_interrupts(|| {
        let mut sched = SCHED.lock();
        let task = sched
            .tasks
            .iter_mut()
            .find(|t| t.node_id == node_id && t.state != TaskState::Dead)
            .ok_or(AbiError::InvalidArg)?;
        if paused {
            if task.state == TaskState::SwitchingOut {
                task.post_switch_state = TaskState::Paused;
            } else {
                task.state = TaskState::Paused;
            }
        } else if task.state == TaskState::Paused {
            task.state = TaskState::Ready;
        } else if task.state == TaskState::SwitchingOut && task.post_switch_state == TaskState::Paused {
            task.post_switch_state = TaskState::Ready;
        }
        Ok(())
    })
}

/// Returns per-node profiling stats `(cpu_ticks, syscall_count, owned_pages, qos_u8, state_code)`.
pub fn query_node_stats(node_id: NodeId) -> Result<(u64, u64, u64, u8, u8), AbiError> {
    let owned_pages = pmm::count_node_owned_frames(node_id) as u64;
    hal::without_interrupts(|| {
        let sched = SCHED.lock();
        let task = sched
            .tasks
            .iter()
            .find(|t| t.node_id == node_id)
            .ok_or(AbiError::InvalidArg)?;
        let state_code = match task.state {
            TaskState::Ready => 0,
            TaskState::Running | TaskState::SwitchingOut => 1,
            TaskState::Blocked { .. } => 2,
            TaskState::Paused => 3,
            TaskState::Dead => 4,
        };
        Ok((
            task.cpu_ticks,
            task.syscall_count,
            owned_pages,
            task.qos as u8,
            state_code,
        ))
    })
}

fn default_qos_for_name(name: &str) -> NodeQos {
    match name {
        "kbd-ps2" | "i8042-input" => NodeQos::Realtime,
        "fb-console" | "yomi" | "fude" | "byobu" | "sumi" => NodeQos::Interactive,
        "kagami" => NodeQos::Background,
        _ => NodeQos::Default,
    }
}

/// Marks a blocked node as `Ready` so it will be scheduled (and nudges idle AP cores via IPI).
pub fn wake_node(node_id: NodeId) {
    let woke = hal::without_interrupts(|| {
        let mut sched = SCHED.lock();
        if let Some(task) = sched.tasks.iter_mut().find(|t| t.node_id == node_id) {
            if matches!(task.state, TaskState::Blocked { .. }) {
                task.state = TaskState::Ready;
                return true;
            }
            if task.state == TaskState::SwitchingOut {
                task.wake_pending = true;
                return true;
            }
        }
        false
    });
    if woke && smp::online_cpus() > 1 && SCHED_ACTIVE.load(Ordering::Acquire) {
        apic::send_ipi_all_excluding_self(idt::RESCHED_IPI_VECTOR);
    }
}

/// Atomically transitions the current Ring 3 node into `Blocked` via `SwitchingOut` and yields CPU.
pub fn block_current(wait_mask: u64, wait_all: bool, deadline_tick: Option<u64>) {
    hal::without_interrupts(|| {
        schedule_with_outgoing_state(Some(TaskState::Blocked {
            wait_mask,
            wait_all,
            deadline_tick,
        }));
    });
}

/// Voluntarily yields the CPU to the next runnable task.
pub fn yield_now() {
    hal::without_interrupts(|| schedule_with_outgoing_state(None));
}

/// Invoked on remote CPUs by `RESCHED_IPI_VECTOR` to immediately pick woken tasks or vacate killed tasks.
pub fn on_resched_ipi() {
    if !SCHED_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let cpu = smp::current_cpu_idx();
    let should_resched = {
        let sched = SCHED.lock();
        let cur = sched.current_idx[cpu];
        sched
            .tasks
            .get(cur)
            .is_some_and(|t| !t.is_user || t.state == TaskState::Dead || t.state == TaskState::Paused)
    };
    if should_resched {
        schedule_locked_irqs_off();
    }
}

/// Called from the 100 Hz LAPIC timer IRQ handler (after EOI) on every online CPU.
pub fn on_timer_tick(now_ticks: u64) {
    if !SCHED_ACTIVE.load(Ordering::Acquire) {
        return;
    }

    let cpu = smp::current_cpu_idx();
    let should_resched = {
        let mut sched = SCHED.lock();
        let mut woke_any = false;
        if cpu == 0 {
            for task in sched.tasks.iter_mut() {
                if let TaskState::Blocked {
                    deadline_tick: Some(deadline),
                    ..
                } = task.state
                    && now_ticks >= deadline
                {
                    task.state = TaskState::Ready;
                    woke_any = true;
                } else if task.state == TaskState::SwitchingOut
                    && let TaskState::Blocked {
                        deadline_tick: Some(deadline),
                        ..
                    } = task.post_switch_state
                    && now_ticks >= deadline
                {
                    task.wake_pending = true;
                    woke_any = true;
                }
            }
        }

        let cur = sched.current_idx[cpu];
        let mut cur_is_user = false;
        let mut cur_force_switch = false;
        if let Some(cur_task) = sched.tasks.get_mut(cur) {
            cur_task.cpu_ticks = cur_task.cpu_ticks.saturating_add(1);
            cur_is_user = cur_task.is_user;
            if cur_is_user && cpu > 0 {
                AP_USER_TICKS.fetch_add(1, Ordering::Relaxed);
            }
            cur_force_switch =
                cur_task.state == TaskState::Dead || cur_task.state == TaskState::Paused;
        }
        if cur_force_switch {
            true
        } else if sched.slice_remaining[cpu] > 1 {
            sched.slice_remaining[cpu] -= 1;
            (!cur_is_user) || (woke_any && !cur_is_user)
        } else {
            sched.slice_remaining[cpu] = sched.tasks[cur].qos.quantum_ticks();
            true
        }
    };

    if should_resched {
        schedule_locked_irqs_off();
    }
}

/// Completes the outgoing task's transition out of `SwitchingOut` after `switch_context`
/// has safely saved its registers and switched to the incoming task's kernel stack.
fn finish_task_switch() {
    let cpu = smp::current_cpu_idx();
    let mut sched = SCHED.lock();
    if let Some(prev_idx) = sched.pending_release[cpu].take()
        && let Some(prev) = sched.tasks.get_mut(prev_idx)
    {
        prev.active_cpus_mask &= !(1u64 << cpu);
        if prev.state == TaskState::SwitchingOut {
            prev.state = if prev.wake_pending && matches!(prev.post_switch_state, TaskState::Blocked { .. }) {
                TaskState::Ready
            } else {
                prev.post_switch_state
            };
            prev.wake_pending = false;
        }
    }
}

extern "C" fn finish_task_switch_trampoline() {
    finish_task_switch();
}

/// Terminates the currently faulting Ring 3 task, reclaims its owned frames, and switches away.
pub fn kill_current_user_task() -> ! {
    hal::disable_interrupts();
    let cpu = smp::current_cpu_idx();
    let (dead_node_id, dead_node_name, switch) = {
        let mut sched = SCHED.lock();
        let cur = sched.current_idx[cpu];
        let idle = sched.idle_idx[cpu];
        let mut dead_id = NodeId(0);
        let mut dead_name = String::new();
        if let Some(task) = sched.tasks.get_mut(cur)
            && task.is_user
        {
            task.state = TaskState::Dead;
            task.active_cpus_mask &= !(1u64 << cpu);
            dead_id = task.node_id;
            dead_name = task.name.clone();
        }
        let next = pick_next_task(&sched, cur, cpu).unwrap_or(idle);
        sched.current_idx[cpu] = next;
        sched.slice_remaining[cpu] = sched.tasks[next].qos.quantum_ticks();
        sched.tasks[next].state = TaskState::Running;
        sched.tasks[next].active_cpus_mask |= 1u64 << cpu;
        let next_task = &sched.tasks[next];
        gdt::apply_io_caps(&next_task.io_caps);
        (
            dead_id,
            dead_name,
            (
                next_task.saved_rsp,
                next_task.fxsave.0.as_ptr(),
                next_task.kernel_stack_top,
                next_task.address_space,
            ),
        )
    };

    if dead_node_id.0 != 0 {
        let reclaimed = pmm::reclaim_node_frames(dead_node_id);
        crate::klog!(
            "MM",
            "Reclaimed {} owned frames from dead node '{}' ({})",
            reclaimed,
            dead_node_name,
            dead_node_id.0
        );
        crate::ipc::record_dead_node_reclaim(&dead_node_name, reclaimed);
    }

    let (new_rsp, new_fx, new_kstack_top, new_space) = switch;
    gdt::set_rsp0(VirtAddr::new(new_kstack_top));
    syscall::set_kernel_rsp(new_kstack_top);
    match new_space {
        Some(space) => space.switch_to(),
        None => vmm::switch_to_kernel_space(),
    }

    // SAFETY: Switching away permanently from dead Ring 3 task to valid runnable task stack.
    unsafe {
        switch_context_noreturn(new_rsp, new_fx);
    }
}

fn schedule_locked_irqs_off() {
    schedule_with_outgoing_state(None);
}

fn schedule_with_outgoing_state(requested_outgoing: Option<TaskState>) {
    if !SCHED_ACTIVE.load(Ordering::Acquire) {
        return;
    }

    let cpu = smp::current_cpu_idx();
    let transition = {
        let mut sched = SCHED.lock();
        if sched.tasks.len() <= 1 {
            return;
        }
        let cur = sched.current_idx[cpu];
        let desired_outgoing = match requested_outgoing {
            Some(st) => {
                // Temporarily reflect blocking intent for `pick_next_task` while holding `SCHED`.
                sched.tasks[cur].state = st;
                st
            }
            None => {
                if sched.tasks[cur].state == TaskState::Running {
                    TaskState::Ready
                } else {
                    sched.tasks[cur].state
                }
            }
        };
        let Some(next) = pick_next_task(&sched, cur, cpu) else {
            return;
        };
        if next == cur {
            if requested_outgoing.is_some() {
                sched.tasks[cur].state = TaskState::Running;
            }
            return;
        }

        sched.tasks[cur].state = TaskState::SwitchingOut;
        sched.tasks[cur].post_switch_state = desired_outgoing;
        sched.tasks[cur].wake_pending = false;
        sched.pending_release[cpu] = Some(cur);
        sched.tasks[next].state = TaskState::Running;
        sched.tasks[next].active_cpus_mask |= 1u64 << cpu;
        sched.current_idx[cpu] = next;
        sched.slice_remaining[cpu] = sched.tasks[next].qos.quantum_ticks();

        let old_rsp_ptr = &raw mut sched.tasks[cur].saved_rsp;
        let old_fx_ptr = sched.tasks[cur].fxsave.0.as_mut_ptr();
        let new_rsp = sched.tasks[next].saved_rsp;
        let new_fx_ptr = sched.tasks[next].fxsave.0.as_ptr();
        let new_kstack_top = sched.tasks[next].kernel_stack_top;
        let new_space = sched.tasks[next].address_space;

        gdt::apply_io_caps(&sched.tasks[next].io_caps);

        (
            old_rsp_ptr,
            new_rsp,
            old_fx_ptr,
            new_fx_ptr,
            new_kstack_top,
            new_space,
        )
    };

    let (old_rsp_ptr, new_rsp, old_fx_ptr, new_fx_ptr, new_kstack_top, new_space) = transition;
    gdt::set_rsp0(VirtAddr::new(new_kstack_top));
    syscall::set_kernel_rsp(new_kstack_top);
    match new_space {
        Some(space) => space.switch_to(),
        None => vmm::switch_to_kernel_space(),
    }

    // SAFETY: Both tasks have valid kernel stacks and 16-byte aligned FXSAVE areas.
    unsafe {
        switch_context(old_rsp_ptr, new_rsp, old_fx_ptr, new_fx_ptr);
    }

    finish_task_switch();
}

fn pick_next_task(sched: &Scheduler, current: usize, cpu: usize) -> Option<usize> {
    let n = sched.tasks.len();
    let idle = sched.idle_idx[cpu];
    // QoS-aware round-robin: prefer highest runnable priority tier (0=Realtime .. 3=Background),
    // rotating fairly starting after `current`, skipping tasks pinned to other CPUs.
    let mut best_idx: Option<usize> = None;
    let mut best_qos = u8::MAX;
    for offset in 1..=n {
        let idx = (current + offset) % n;
        let t = &sched.tasks[idx];
        if t.state == TaskState::Ready {
            if let Some(pin) = t.pinned_cpu
                && pin != cpu
            {
                continue;
            }
            let q = t.qos as u8;
            if q < best_qos {
                best_qos = q;
                best_idx = Some(idx);
                if q == 0 {
                    break;
                }
            }
        }
    }
    if best_idx.is_some() {
        return best_idx;
    }
    if sched.tasks[current].state == TaskState::Running {
        Some(current)
    } else if sched.tasks[idle].state == TaskState::Ready {
        Some(idle)
    } else if current == idle && sched.tasks[idle].state != TaskState::Dead {
        Some(idle)
    } else {
        None
    }
}

#[unsafe(naked)]
unsafe extern "C" fn switch_context(
    old_rsp: *mut u64,
    new_rsp: u64,
    old_fx: *mut u8,
    new_fx: *const u8,
) {
    naked_asm!(
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "pushfq",
        "fxsave64 [rdx]",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "fxrstor64 [rcx]",
        "popfq",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
    );
}

#[unsafe(naked)]
unsafe extern "C" fn switch_context_noreturn(new_rsp: u64, new_fx: *const u8) -> ! {
    naked_asm!(
        "mov rsp, rdi",
        "fxrstor64 [rsi]",
        "popfq",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
    );
}

#[unsafe(naked)]
unsafe extern "C" fn enter_usermode_trampoline() -> ! {
    naked_asm!(
        "sub rsp, 8",
        "call {finish}",
        "add rsp, 8",
        "xor rax, rax",
        "xor rbx, rbx",
        "xor rcx, rcx",
        "xor rdx, rdx",
        "xor rsi, rsi",
        "xor rbp, rbp",
        "xor r8, r8",
        "xor r9, r9",
        "xor r10, r10",
        "xor r11, r11",
        "xor r12, r12",
        "xor r13, r13",
        "xor r14, r14",
        "xor r15, r15",
        "mov rdi, {cp_vaddr}",
        "iretq",
        finish = sym finish_task_switch_trampoline,
        cp_vaddr = const USER_CONTROL_PAGE_VADDR,
    );
}
