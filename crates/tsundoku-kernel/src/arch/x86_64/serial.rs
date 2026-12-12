//! Minimal 16550 UART COM1 (`0x3F8`) serial port driver for early diagnostics.

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};

use spin::Mutex;
use x86_64::instructions::port::Port;

const COM1_PORT: u16 = 0x3F8;
const LSR_TX_EMPTY: u8 = 0x20;

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static SERIAL1: Mutex<SerialPort> = Mutex::new(SerialPort::new(COM1_PORT));

pub struct SerialPort {
    base: u16,
}

impl SerialPort {
    const fn new(base: u16) -> Self {
        Self { base }
    }

    fn init(&mut self) {
        // SAFETY: Standard PC COM1 (0x3F8..0x3FF) 16550 UART programming.
        unsafe {
            Port::<u8>::new(self.base + 1).write(0x00); // Disable all interrupts
            Port::<u8>::new(self.base + 3).write(0x80); // Enable DLAB (set baud rate divisor)
            Port::<u8>::new(self.base).write(0x01); // Divisor low byte: 115200 baud
            Port::<u8>::new(self.base + 1).write(0x00); // Divisor high byte
            Port::<u8>::new(self.base + 3).write(0x03); // 8 bits, no parity, 1 stop bit
            Port::<u8>::new(self.base + 2).write(0xC7); // Enable FIFO, clear, 14-byte threshold
            Port::<u8>::new(self.base + 4).write(0x0B); // IRQs enabled, RTS/DSR set
        }
    }

    fn is_tx_empty(&self) -> bool {
        // SAFETY: Reading UART Line Status Register (base + 5).
        let lsr = unsafe { Port::<u8>::new(self.base + 5).read() };
        (lsr & LSR_TX_EMPTY) != 0
    }

    fn write_byte(&mut self, byte: u8) {
        if byte == b'\n' {
            self.write_raw_byte(b'\r');
        }
        self.write_raw_byte(byte);
    }

    fn write_raw_byte(&mut self, byte: u8) {
        while !self.is_tx_empty() {
            core::hint::spin_loop();
        }
        // SAFETY: Writing byte to UART THR after LSR TX-empty check.
        unsafe {
            Port::<u8>::new(self.base).write(byte);
        }
    }
}

impl Write for SerialPort {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            self.write_byte(byte);
        }
        Ok(())
    }
}

/// Initializes COM1 at 115200 8N1.
pub fn init() {
    super::without_interrupts(|| {
        SERIAL1.lock().init();
        INITIALIZED.store(true, Ordering::Release);
    });
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments<'_>) {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    super::without_interrupts(|| {
        let _ = SERIAL1.lock().write_fmt(args);
    });
}

/// Emergency lock-breaking serial output for panic and double-fault handlers.
///
/// # Safety
/// Must only be invoked when halting or aborting execution (interrupts disabled)
/// where another context may have been interrupted while holding `SERIAL1`.
#[doc(hidden)]
pub unsafe fn _force_unlock_print(args: fmt::Arguments<'_>) {
    // SAFETY: Caller guarantees aborting/halting path; force-unlock avoids deadlock.
    unsafe {
        SERIAL1.force_unlock();
    }
    let mut port = SERIAL1.lock();
    if !INITIALIZED.load(Ordering::Acquire) {
        port.init();
        INITIALIZED.store(true, Ordering::Release);
    }
    let _ = port.write_fmt(args);
}
