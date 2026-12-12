//! Minimal 16550 UART COM1 (`0x3F8`) serial port driver for early diagnostics.

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};

use spin::Mutex;
use x86_64::instructions::port::Port;

const COM1_PORT: u16 = 0x3F8;
const LSR_TX_EMPTY: u8 = 0x20;
const DMESG_CAP: usize = 8192;

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static SERIAL1: Mutex<SerialPort> = Mutex::new(SerialPort::new(COM1_PORT));

pub struct SerialPort {
    base: u16,
    hw_present: bool,
    dmesg: [u8; DMESG_CAP],
    dmesg_head: usize,
    dmesg_len: usize,
}

impl SerialPort {
    const fn new(base: u16) -> Self {
        Self {
            base,
            hw_present: false,
            dmesg: [0u8; DMESG_CAP],
            dmesg_head: 0,
            dmesg_len: 0,
        }
    }

    fn record_dmesg(&mut self, byte: u8) {
        self.dmesg[self.dmesg_head] = byte;
        self.dmesg_head = (self.dmesg_head + 1) % DMESG_CAP;
        if self.dmesg_len < DMESG_CAP {
            self.dmesg_len += 1;
        }
    }

    fn read_dmesg_chunk(&self, offset: usize, dst: &mut [u8]) -> usize {
        if offset >= self.dmesg_len || dst.is_empty() {
            return 0;
        }
        let start = if self.dmesg_len == DMESG_CAP {
            self.dmesg_head
        } else {
            0
        };
        let avail = self.dmesg_len - offset;
        let count = avail.min(dst.len());
        for (i, out_b) in dst.iter_mut().take(count).enumerate() {
            *out_b = self.dmesg[(start + offset + i) % DMESG_CAP];
        }
        count
    }

    fn init(&mut self) {
        // SAFETY: Standard PC COM1 (0x3F8..0x3FF) 16550 UART programming & floating-bus probe.
        unsafe {
            // Probe for floating bus (`0xFF` on LSR indicates no COM1 hardware present, e.g. VirtualBox default/bare metal).
            let probe_lsr = Port::<u8>::new(self.base + 5).read();
            if probe_lsr == 0xFF {
                self.hw_present = false;
                return;
            }
            Port::<u8>::new(self.base + 1).write(0x00); // Disable all interrupts
            Port::<u8>::new(self.base + 3).write(0x80); // Enable DLAB (set baud rate divisor)
            Port::<u8>::new(self.base).write(0x01); // Divisor low byte: 115200 baud
            Port::<u8>::new(self.base + 1).write(0x00); // Divisor high byte
            Port::<u8>::new(self.base + 3).write(0x03); // 8 bits, no parity, 1 stop bit
            Port::<u8>::new(self.base + 2).write(0xC7); // Enable FIFO, clear, 14-byte threshold
            Port::<u8>::new(self.base + 4).write(0x0B); // IRQs enabled, RTS/DSR set
            // Verify LSR is not stuck at 0xFF or 0x00 with TX never ready.
            let after_lsr = Port::<u8>::new(self.base + 5).read();
            self.hw_present = after_lsr != 0xFF && (after_lsr & LSR_TX_EMPTY) != 0;
        }
    }

    fn is_tx_empty(&self) -> bool {
        // SAFETY: Reading UART Line Status Register (base + 5).
        let lsr = unsafe { Port::<u8>::new(self.base + 5).read() };
        lsr != 0xFF && (lsr & LSR_TX_EMPTY) != 0
    }

    fn write_byte(&mut self, byte: u8) {
        self.record_dmesg(byte);
        if !self.hw_present {
            return;
        }
        if byte == b'\n' {
            self.write_raw_byte(b'\r');
        }
        self.write_raw_byte(byte);
    }

    fn write_raw_byte(&mut self, byte: u8) {
        let mut spins = 0u32;
        while !self.is_tx_empty() {
            spins += 1;
            if spins >= 4096 {
                return;
            }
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

/// Reads a chunk from the in-kernel 8 KiB `dmesg` ring buffer starting at `offset`.
/// Returns `(bytes_copied, total_buffered_len)`.
pub fn read_dmesg(offset: usize, dst: &mut [u8]) -> (usize, usize) {
    super::without_interrupts(|| {
        let guard = SERIAL1.lock();
        let n = guard.read_dmesg_chunk(offset, dst);
        (n, guard.dmesg_len)
    })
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
