//! 64-bit Interrupt Descriptor Table (IDT) and CPU exception / LAPIC / IRQ1 vector handlers.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use spin::Once;
use x86_64::registers::control::Cr2;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

#[cfg(feature = "self-test")]
use super::debug_exit::{QemuExitCode, exit_qemu};
use super::gdt::{DOUBLE_FAULT_IST_INDEX, PAGE_FAULT_IST_INDEX};

pub const LAPIC_TIMER_VECTOR: u8 = 0x30;
pub const IRQ1_VECTOR: u8 = 0x31;
pub const TLB_SHOOTDOWN_VECTOR: u8 = 0x32;
pub const RESCHED_IPI_VECTOR: u8 = 0x33;
pub const LAPIC_SPURIOUS_VECTOR: u8 = 0xFF;

pub static BREAKPOINT_HIT: AtomicBool = AtomicBool::new(false);
pub static TIMER_TICKS: AtomicU64 = AtomicU64::new(0);
pub static USER_FAULT_KILLS: AtomicU64 = AtomicU64::new(0);

static IDT: Once<InterruptDescriptorTable> = Once::new();

/// Initializes and loads the 64-bit IDT.
pub fn init() {
    let idt = IDT.call_once(|| {
        let mut idt = InterruptDescriptorTable::new();
        idt.divide_error.set_handler_fn(divide_error_handler);
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
        idt.general_protection_fault
            .set_handler_fn(general_protection_fault_handler);

        // SAFETY: DOUBLE_FAULT_IST_INDEX and PAGE_FAULT_IST_INDEX are valid IST entries in TSS.
        unsafe {
            idt.double_fault
                .set_handler_fn(double_fault_handler)
                .set_stack_index(DOUBLE_FAULT_IST_INDEX);
            idt.page_fault
                .set_handler_fn(page_fault_handler)
                .set_stack_index(PAGE_FAULT_IST_INDEX);
        }

        idt[LAPIC_TIMER_VECTOR].set_handler_fn(lapic_timer_handler);
        idt[IRQ1_VECTOR].set_handler_fn(irq1_handler);
        idt[TLB_SHOOTDOWN_VECTOR].set_handler_fn(tlb_shootdown_handler);
        idt[RESCHED_IPI_VECTOR].set_handler_fn(resched_ipi_handler);
        idt[LAPIC_SPURIOUS_VECTOR].set_handler_fn(lapic_spurious_handler);
        idt
    });

    idt.load();
}

/// Loads the shared static IDT on an Application Processor (AP).
pub fn load_for_ap() {
    if let Some(idt) = IDT.get() {
        idt.load();
    }
}

#[inline]
fn is_from_ring3(stack_frame: &InterruptStackFrame) -> bool {
    (stack_frame.code_segment.0 & 0b11) == 3
}

fn kill_faulting_ring3(exc_name: &str, rip: u64, err: u64, cr2: Option<u64>) -> ! {
    let node = crate::sched::current_node_name();
    let kills = USER_FAULT_KILLS.fetch_add(1, Ordering::SeqCst) + 1;
    if let Some(addr) = cr2 {
        crate::kprintln!(
            "[FAULT] Ring 3 node '{}' killed on {} (rip={:#x}, err={:#x}, cr2={:#x}, total_kills={})",
            node,
            exc_name,
            rip,
            err,
            addr,
            kills
        );
    } else {
        crate::kprintln!(
            "[FAULT] Ring 3 node '{}' killed on {} (rip={:#x}, err={:#x}, total_kills={})",
            node,
            exc_name,
            rip,
            err,
            kills
        );
    }
    crate::sched::kill_current_user_task();
}

fn abort_or_halt() -> ! {
    #[cfg(feature = "self-test")]
    exit_qemu(QemuExitCode::Failed);

    #[cfg(not(feature = "self-test"))]
    super::hcf();
}

extern "x86-interrupt" fn divide_error_handler(stack_frame: InterruptStackFrame) {
    if is_from_ring3(&stack_frame) {
        kill_faulting_ring3("#DE", stack_frame.instruction_pointer.as_u64(), 0, None);
    }
    crate::kpanic_println!("\n[EXC] #DE Divide Error\n{:#?}", stack_frame);
    abort_or_halt();
}

extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    BREAKPOINT_HIT.store(true, Ordering::SeqCst);
    crate::kprintln!(
        "[IDT] #BP caught at rip={:#x}, rsp={:#x}",
        stack_frame.instruction_pointer.as_u64(),
        stack_frame.stack_pointer.as_u64()
    );
}

extern "x86-interrupt" fn invalid_opcode_handler(stack_frame: InterruptStackFrame) {
    if is_from_ring3(&stack_frame) {
        kill_faulting_ring3("#UD", stack_frame.instruction_pointer.as_u64(), 0, None);
    }
    crate::kpanic_println!("\n[EXC] #UD Invalid Opcode\n{:#?}", stack_frame);
    abort_or_halt();
}

extern "x86-interrupt" fn general_protection_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
    if is_from_ring3(&stack_frame) {
        kill_faulting_ring3(
            "#GP",
            stack_frame.instruction_pointer.as_u64(),
            error_code,
            None,
        );
    }
    crate::kpanic_println!(
        "\n[EXC] #GP General Protection Fault (err={:#x})\n{:#?}",
        error_code,
        stack_frame
    );
    abort_or_halt();
}

extern "x86-interrupt" fn double_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) -> ! {
    crate::kpanic_println!(
        "\n[EXC] #DF Double Fault (err={:#x})\n{:#?}",
        error_code,
        stack_frame
    );
    abort_or_halt();
}

extern "x86-interrupt" fn page_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: PageFaultErrorCode,
) {
    let fault_addr = Cr2::read_raw();
    if is_from_ring3(&stack_frame) {
        kill_faulting_ring3(
            "#PF",
            stack_frame.instruction_pointer.as_u64(),
            error_code.bits(),
            Some(fault_addr),
        );
    }
    crate::kpanic_println!(
        "\n[EXC] #PF Page Fault at CR2={:#x} (err={:?})\n{:#?}",
        fault_addr,
        error_code,
        stack_frame
    );
    abort_or_halt();
}

extern "x86-interrupt" fn lapic_timer_handler(_stack_frame: InterruptStackFrame) {
    let ticks = if super::smp::current_cpu_idx() == 0 {
        TIMER_TICKS.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        TIMER_TICKS.load(Ordering::Relaxed)
    };
    super::apic::eoi();
    crate::sched::on_timer_tick(ticks);
}

extern "x86-interrupt" fn irq1_handler(_stack_frame: InterruptStackFrame) {
    crate::ipc::deliver_irq(1, None);
    super::apic::eoi();
}

extern "x86-interrupt" fn tlb_shootdown_handler(_stack_frame: InterruptStackFrame) {
    crate::mm::tlb::handle_shootdown_ipi();
    super::apic::eoi();
}

extern "x86-interrupt" fn resched_ipi_handler(_stack_frame: InterruptStackFrame) {
    super::apic::eoi();
    crate::sched::on_resched_ipi();
}

extern "x86-interrupt" fn lapic_spurious_handler(_stack_frame: InterruptStackFrame) {
    // Spurious interrupts must NOT issue EOI to the Local APIC.
}
