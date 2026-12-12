//! x86_64 CMOS Real-Time Clock (MC146818 on ports `0x70`/`0x71`) driver.
//!
//! Reads the hardware wall-clock UTC time once at boot, converts it to Unix epoch
//! seconds, and derives live timestamps by adding `apic::monotonic_ns()`.

use core::sync::atomic::{AtomicU64, Ordering};

use x86_64::instructions::port::Port;

use super::apic;

const CMOS_ADDR: u16 = 0x70;
const CMOS_DATA: u16 = 0x71;

static BOOT_UNIX_SECS: AtomicU64 = AtomicU64::new(0);

#[derive(Copy, Clone, Debug)]
pub struct RtcDateTime {
    pub year: u32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

#[inline]
fn cmos_read(reg: u8) -> u8 {
    // SAFETY: Standard PC CMOS RTC ports 0x70/0x71; bit 7 stays clear (NMI unmasked).
    unsafe {
        Port::<u8>::new(CMOS_ADDR).write(reg & 0x7F);
        Port::<u8>::new(CMOS_DATA).read()
    }
}

#[inline]
fn bcd_to_bin(val: u8) -> u8 {
    (val & 0x0F) + ((val >> 4) * 10)
}

fn read_cmos_once() -> RtcDateTime {
    // Wait until Update-In-Progress (register 0x0A bit 7) is clear.
    for _ in 0..100_000 {
        if (cmos_read(0x0A) & 0x80) == 0 {
            break;
        }
        core::hint::spin_loop();
    }

    let mut sec = cmos_read(0x00);
    let mut min = cmos_read(0x02);
    let mut hour = cmos_read(0x04);
    let mut day = cmos_read(0x07);
    let mut month = cmos_read(0x08);
    let mut year = cmos_read(0x09);
    let reg_b = cmos_read(0x0B);

    let is_binary = (reg_b & 0x04) != 0;
    let is_24h = (reg_b & 0x02) != 0;
    let pm_flag = (hour & 0x80) != 0;
    hour &= 0x7F;

    if !is_binary {
        sec = bcd_to_bin(sec);
        min = bcd_to_bin(min);
        hour = bcd_to_bin(hour);
        day = bcd_to_bin(day);
        month = bcd_to_bin(month);
        year = bcd_to_bin(year);
    }

    if !is_24h && pm_flag {
        hour = (hour + 12) % 24;
    }

    RtcDateTime {
        year: 2000 + u32::from(year),
        month: month.clamp(1, 12),
        day: day.clamp(1, 31),
        hour: hour.min(23),
        minute: min.min(59),
        second: sec.min(59),
    }
}

fn is_leap_year(y: u32) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

fn days_in_month(y: u32, m: u8) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap_year(y) { 29 } else { 28 },
        _ => 30,
    }
}

fn datetime_to_unix(dt: RtcDateTime) -> u64 {
    let mut days = 0u64;
    for y in 1970..dt.year {
        days += if is_leap_year(y) { 366 } else { 365 };
    }
    for m in 1..dt.month {
        days += u64::from(days_in_month(dt.year, m));
    }
    days += u64::from(dt.day.saturating_sub(1));
    days * 86_400 + u64::from(dt.hour) * 3600 + u64::from(dt.minute) * 60 + u64::from(dt.second)
}

/// Initializes the wall-clock epoch from CMOS RTC and returns the initial UTC datetime.
pub fn init() -> RtcDateTime {
    let dt = read_cmos_once();
    let unix = datetime_to_unix(dt);
    BOOT_UNIX_SECS.store(unix, Ordering::Release);
    dt
}

/// Returns current live `(unix_epoch_secs, subsec_ms)` combining CMOS boot epoch + LAPIC monotonic time.
pub fn now_unix() -> (u64, u64) {
    let boot = BOOT_UNIX_SECS.load(Ordering::Acquire);
    let mono_ms = apic::monotonic_ns() / 1_000_000;
    (boot + (mono_ms / 1000), mono_ms % 1000)
}
