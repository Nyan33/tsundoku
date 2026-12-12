/*
 * Shiori C11 ABI Header for Tsundoku OS Polyglot Userspace Nodes (C / C++ / Zig).
 *
 * Matches `crates/tsundoku-abi/src/lib.rs` binary layout (`#[repr(C)]`).
 */
#ifndef TSUNDOKU_SHIORI_H
#define TSUNDOKU_SHIORI_H

#include <stdalign.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SHIORI_SYS_SYNC_NR            0ULL
#define SHIORI_SYS_DEBUG_LOG_NR       1ULL

#define SHIORI_PAGE_SIZE              4096U
#define SHIORI_CACHE_LINE_SIZE        64U
#define SHIORI_MAX_INLINE_PAYLOAD     48U
#define SHIORI_MAX_CONSOLE_TEXT_BYTES 46U
#define SHIORI_MAX_BOUND_PORTS        64U
#define SHIORI_DEFAULT_RING_CAPACITY  128U

#define SHIORI_USER_CONTROL_PAGE_VADDR 0x0000000010000000ULL
#define SHIORI_USER_RING_BASE_VADDR    0x0000000020000000ULL
#define SHIORI_USER_RING_STRIDE        0x0000000000010000ULL
#define SHIORI_USER_MMIO_BASE_VADDR    0x0000000040000000ULL
#define SHIORI_USER_ARENA_BASE_VADDR   0x0000000050000000ULL
#define SHIORI_USER_RECV_ARENA_VADDR   0x0000000060000000ULL
#define SHIORI_USER_BOOT_CONFIG_VADDR  0x0000000030000000ULL

/* SyncFlags */
#define SHIORI_SYNC_WAIT_ANY       (1U << 0)
#define SHIORI_SYNC_WAIT_ALL       (1U << 1)
#define SHIORI_SYNC_NOTIFY_ONLY    (1U << 2)
#define SHIORI_SYNC_BUSY_POLL_HINT (1U << 3)

/* MsgFlags */
#define SHIORI_MSG_INLINE          (1U << 0)
#define SHIORI_MSG_PAGE_TRANSFER   (1U << 1)
#define SHIORI_MSG_END_OF_STREAM   (1U << 2)
#define SHIORI_MSG_URGENT          (1U << 3)

/* PagePerms */
#define SHIORI_PERM_READ           (1U << 0)
#define SHIORI_PERM_WRITE          (1U << 1)
#define SHIORI_PERM_EXEC           (1U << 2)

/* PortState */
#define SHIORI_PORT_ACTIVE         0U
#define SHIORI_PORT_PAUSED         1U
#define SHIORI_PORT_DRAINING       2U
#define SHIORI_PORT_CLOSED         3U

/* PortDirection */
#define SHIORI_DIR_UNUSED          0U
#define SHIORI_DIR_INPUT           1U
#define SHIORI_DIR_OUTPUT          2U

/* Negative AbiError return values from shiori_sys_sync */
#define SHIORI_ERR_INVALID_ARG       (-1)
#define SHIORI_ERR_BAD_ADDRESS       (-2)
#define SHIORI_ERR_WOULD_BLOCK       (-3)
#define SHIORI_ERR_TIMED_OUT         (-4)
#define SHIORI_ERR_PORT_PAUSED       (-5)
#define SHIORI_ERR_PORT_CLOSED       (-6)
#define SHIORI_ERR_PERMISSION_DENIED (-7)
#define SHIORI_ERR_NOT_OWNER         (-8)
#define SHIORI_ERR_BUFFER_FULL       (-9)
#define SHIORI_ERR_SCHEMA_MISMATCH   (-10)
#define SHIORI_ERR_OUT_OF_MEMORY     (-11)
#define SHIORI_ERR_PINNED_BY_DMA     (-12)

typedef struct ShioriIrqEvent {
    uint32_t gsi;
    uint32_t count;
    uint64_t timestamp_ns;
    uint8_t raw_byte;
    uint8_t has_raw_byte;
    uint8_t _reserved[6];
} ShioriIrqEvent;

typedef struct ShioriKeyEvent {
    uint16_t scancode;
    uint16_t modifiers;
    uint32_t codepoint;
    uint8_t pressed;
    uint8_t _reserved[7];
} ShioriKeyEvent;

typedef struct ShioriConsoleText {
    uint8_t len;
    uint8_t flags;
    uint8_t bytes[SHIORI_MAX_CONSOLE_TEXT_BYTES];
} ShioriConsoleText;

typedef struct ShioriPageTransferDesc {
    uint64_t cap_or_batch_id;
    uint64_t src_vaddr;
    uint64_t dst_hint_vaddr;
    uint32_t page_count;
    uint8_t page_order;
    uint8_t perms;
    uint16_t meta_len;
    uint8_t inline_meta[16];
} ShioriPageTransferDesc;

typedef struct alignas(64) ShioriMsgSlot {
    uint64_t schema_id;
    uint16_t flags;
    uint16_t len;
    uint32_t seq;
    uint8_t payload[SHIORI_MAX_INLINE_PAYLOAD];
} ShioriMsgSlot;

typedef struct alignas(64) ShioriConsumerCursor {
    uint32_t head;
    uint8_t _pad[60];
} ShioriConsumerCursor;

typedef struct alignas(64) ShioriProducerCursor {
    uint32_t tail;
    uint32_t pending_notify;
    uint8_t _pad[56];
} ShioriProducerCursor;

typedef struct alignas(64) ShioriRingMeta {
    uint64_t schema_id;
    uint64_t port_id;
    uint32_t capacity_mask;
    uint32_t state;
    uint32_t flags;
    uint8_t _reserved[36];
} ShioriRingMeta;

typedef struct alignas(64) ShioriRingHeader {
    ShioriConsumerCursor consumer;
    ShioriProducerCursor producer;
    ShioriRingMeta meta;
} ShioriRingHeader;

typedef struct ShioriFramebufferMeta {
    uint64_t vaddr;
    uint64_t size;
    uint32_t width;
    uint32_t height;
    uint32_t pitch;
    uint16_t bpp;
    uint16_t pixel_format;
} ShioriFramebufferMeta;

typedef struct ShioriDmaRegionMeta {
    uint64_t vaddr;
    uint64_t paddr;
    uint64_t size;
} ShioriDmaRegionMeta;

typedef struct ShioriPciDeviceMeta {
    uint64_t bar0_addr;
    uint64_t bar0_size;
    uint16_t vendor_id;
    uint16_t device_id;
    uint8_t bus;
    uint8_t dev;
    uint8_t func;
    uint8_t bar0_is_io;
    uint8_t class_code;
    uint8_t subclass;
    uint8_t prog_if;
    uint8_t irq_line;
    uint32_t _reserved;
} ShioriPciDeviceMeta;

typedef struct alignas(4096) ShioriControlPage {
    uint64_t node_id;
    uint64_t notify_mask;
    uint64_t ready_mask;
    uint64_t bound_ports[SHIORI_MAX_BOUND_PORTS];
    uint64_t port_vaddrs[SHIORI_MAX_BOUND_PORTS];
    uint8_t port_dirs[SHIORI_MAX_BOUND_PORTS];
    ShioriFramebufferMeta fb;
    uint64_t arena_vaddr;
    uint32_t arena_pages;
    uint32_t boot_flags;
    uint64_t config_vaddr;
    uint32_t config_len;
    uint32_t _config_pad;
    ShioriDmaRegionMeta dma;
    ShioriPciDeviceMeta pci_dev;
    uint8_t _reserved[2864];
} ShioriControlPage;

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(ShioriIrqEvent) == 24, "ShioriIrqEvent must be 24 bytes");
_Static_assert(sizeof(ShioriKeyEvent) == 16, "ShioriKeyEvent must be 16 bytes");
_Static_assert(sizeof(ShioriConsoleText) == 48, "ShioriConsoleText must be 48 bytes");
_Static_assert(sizeof(ShioriPageTransferDesc) == 48, "ShioriPageTransferDesc must be 48 bytes");
_Static_assert(sizeof(ShioriMsgSlot) == 64, "ShioriMsgSlot must be 64 bytes");
_Static_assert(sizeof(ShioriRingHeader) == 192, "ShioriRingHeader must be 192 bytes");
_Static_assert(sizeof(ShioriControlPage) == 4096, "ShioriControlPage must be 4096 bytes");
#endif

#if defined(__x86_64__)
static inline int64_t shiori_sys_sync(uint64_t wait_mask, uint32_t flags, uint64_t timeout_ns) {
    int64_t ret;
    register uint64_t rax __asm__("rax") = SHIORI_SYS_SYNC_NR;
    register uint64_t rdi __asm__("rdi") = wait_mask;
    register uint64_t rsi __asm__("rsi") = (uint64_t)flags;
    register uint64_t rdx __asm__("rdx") = timeout_ns;
    __asm__ __volatile__(
        "syscall"
        : "=a"(ret)
        : "a"(rax), "D"(rdi), "S"(rsi), "d"(rdx)
        : "rcx", "r11", "memory"
    );
    return ret;
}
#endif

#ifdef __cplusplus
}
#endif

#endif /* TSUNDOKU_SHIORI_H */
