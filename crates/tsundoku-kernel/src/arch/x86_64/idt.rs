//! 64-bit Interrupt Descriptor Table (IDT) and CPU exception / LAPIC vector handlers.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use spin::Once;
use x86_64::registers::control::Cr2;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

#[cfg(feature = "self-test")]
use super::debug_exit::{QemuExitCode, exit_qemu};
use super::gdt::{DOUBLE_FAULT_IST_INDEX, PAGE_FAULT_IST_INDEX};

pub const LAPIC_TIMER_VECTOR: u8 = 0x30;
pub const LAPIC_SPURIOUS_VECTOR: u8 = 0xFF;

pub static BREAKPOINT_HIT: AtomicBool = AtomicBool::new(false);
pub static TIMER_TICKS: AtomicU64 = AtomicU64::new(0);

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
        idt[LAPIC_SPURIOUS_VECTOR].set_handler_fn(lapic_spurious_handler);
        idt
    });

    idt.load();
}

fn abort_or_halt() -> ! {
    #[cfg(feature = "self-test")]
    exit_qemu(QemuExitCode::Failed);

    #[cfg(not(feature = "self-test"))]
    super::hcf();
}

extern "x86-interrupt" fn divide_error_handler(stack_frame: InterruptStackFrame) {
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
    crate::kpanic_println!("\n[EXC] #UD Invalid Opcode\n{:#?}", stack_frame);
    abort_or_halt();
}

extern "x86-interrupt" fn general_protection_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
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
    crate::kpanic_println!(
        "\n[EXC] #PF Page Fault at CR2={:#x} (err={:?})\n{:#?}",
        fault_addr,
        error_code,
        stack_frame
    );
    abort_or_halt();
}

extern "x86-interrupt" fn lapic_timer_handler(_stack_frame: InterruptStackFrame) {
    TIMER_TICKS.fetch_add(1, Ordering::Relaxed);
    super::apic::eoi();
}

extern "x86-interrupt" fn lapic_spurious_handler(_stack_frame: InterruptStackFrame) {
    // Spurious interrupts must NOT issue EOI to the Local APIC.
}
