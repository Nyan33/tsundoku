# Tsundoku OS

**Tsundoku OS** is an experimental 64-bit operating system built around an **Ownership-Dataflow Graph Kernel** (**Hon**) and a modular **Patchbay** userspace environment.

Instead of the classic POSIX *"everything is a file"* paradigm and hundreds of synchronous syscalls, the OS runs as a live typed graph of isolated nodes (drivers, services, and applications) communicating via shared-memory ring buffers and passing bulk data through hardware MMU page-ownership moves (Zero-Copy).

---

## Core Architectural Invariants

1. **Single Data-Plane Syscall (`sys_sync`)**: Kernel–userspace interaction reduces to asynchronous shared-memory ring buffers (`PortRing`) and a single wait/notify syscall `sys_sync(wait_mask, flags, timeout_ns)`. High-throughput nodes can run in `BUSY_POLL` mode with zero Ring 0 transitions.
2. **Zero-Copy Page Transfer (MMU Move Semantics)**: Every physical data page has strictly one owner at any point in time. Sending a page over a port atomically unmaps it from the sender's page tables and maps it into the receiver's — data races are physically impossible.
3. **Topological Isolation Instead of `root` and `/dev`**: There is no global device namespace or superuser. A node only sees the typed ports and hardware capabilities wired to it in the graph.
4. **Hot-Swap & End-to-End Wiretapping**: Any node (driver, compositor, filter) can be paused, replaced, and rewired live without crashing consumers, while inspector nodes (`Kagami`) can tap any connection for logging or deterministic replay.
5. **Polyglot Userspace & Compatibility Layers**: Because `Shiori` defines a clean `#[repr(C)]` binary ABI over static ELF64 executables and `sys_sync`, userspace graph nodes are not locked to a single language (Rust, C, C++, or Zig can coexist natively). Linux ELF (`FOREIGN_ABI` syscall redirection) and Windows PE (via Wine) run as ordinary userspace graph nodes.

---

## Repository Structure

```text
tsundoku/
├── .cargo/config.toml         # `cargo xtask` alias and workspace Cargo settings
├── Cargo.toml                 # Root Cargo Workspace
├── rust-toolchain.toml        # Pinned nightly Rust toolchain and x86_64-unknown-none target
├── README.md
├── docs/
│   ├── ARCHITECTURE.md        # Ring 0 boundaries, sys_sync, MMU move, Patchbay, compat layers
│   ├── ROADMAP.md             # Detailed 64-bit roadmap (M0 → M8 first GUI + M9–M11)
│   ├── TECH_STACK.md          # Language, bootloader, build, and QEMU oracle choices
│   └── DEV_SETUP.md           # Environment setup, toolchain, and QEMU/OVMF verification
├── configs/
│   ├── boot.satsu.toml        # Satsu interactive boot profile (Yomi + BunkoFS + VirtIO-Blk + ANSI fb-console)
│   └── selftest.satsu.toml    # Satsu automated M1–M6 QEMU self-test profile
├── crates/
│   ├── tsundoku-abi/          # Shiori: #![no_std] ABI contracts (MsgSlot, RingHeader, SchemaId, CONTROL_V1, BLK/FS)
│   ├── tsundoku-satsu/        # Satsu: #![no_std] zero-alloc *.satsu.toml topology parser & validator
│   ├── tsundoku-bunkofs/      # BunkoFS v1: #![no_std] 64-bit extent-based capability-isolated filesystem
│   ├── tsundoku-tui/          # TUI: #![no_std] double-buffered minimal-diff ANSI/VT screen & key library
│   ├── tsundoku-fude/         # Fude: #![no_std] nano-style text/config editor engine with syntax highlighting
│   ├── tsundoku-yomi/         # Yomi: #![no_std] bash-like shell engine, line editor & Patchbay command parser
│   ├── tsundoku-node/         # Shiori: #![no_std] userspace runtime, SPSC rings & sys_sync wrapper
│   └── tsundoku-kernel/       # Hon: 64-bit Ring 0 kernel for Limine (x86_64-unknown-none)
├── include/
│   └── shiori.h               # C11 binary ABI header for polyglot C/C++/Zig userspace nodes
├── nodes/
│   ├── shisho/                # Ring 3 graph supervisor (Satsu boot, CONTROL_V1, 5-phase Hot-Swap, SHISHO_SHELL_V1)
│   ├── kagami/                # Ring 3 Wiretap/Tee proxy & deterministic Replay inspector node
│   ├── pci-bus/               # Ring 3 PCI bus enumerator (IoPortCap 0xCF8..=0xCFF)
│   ├── blk-virtio/            # Ring 3 VirtIO-Blk PCI driver (BAR0 IoPortCap + DmaCap + Zero-Copy BLK_IO_V1)
│   ├── blk-ram/               # Ring 3 in-memory fallback block device (BLK_IO_V1)
│   ├── bunko-fs/              # Ring 3 64-bit BunkoFS v2 server (FS_RPC_V1, FS_DELTA_V1, SubtreeCap, 128 KiB LRU)
│   ├── nic-virtio/            # Ring 3 VirtIO-Net PCI NIC driver (IoPortCap + DmaCap + Zero-Copy NET_PACKET_V1)
│   ├── net-stack/             # Ring 3 smoltcp TCP/IP stack (Ethernet, ARP, DHCPv4, ICMP, DNS, TCP, NET_RPC_V1)
│   ├── yomi/                  # Ring 3 interactive multi-user graph shell (SHA-256 auth, fastfetch, BunkoFS, Net, Patchbay)
│   ├── fude/                  # Ring 3 nano-style config & text editor over BunkoFS (`Ctrl+O`/`Ctrl+X`/`Ctrl+W`)
│   ├── kbd-ps2/               # Ring 3 PS/2 keyboard driver (IoPortCap 0x60/0x64 + IrqCap 1)
│   ├── router-demo/           # Ring 3 M2/M3 KeyEvent -> ConsoleText + Zero-Copy 64 KiB banner router
│   ├── fb-console/            # Ring 3 ANSI/VT linear framebuffer console (16-color SGR, CSI cursor, Zero-Copy blit)
│   ├── fault-probe/           # Ring 3 isolation test probe (unauthorized I/O port #GP check)
│   └── uam-probe/             # Ring 3 fail-fast Use-After-Move #PF test probe (M3 Zero-Copy)
└── xtask/                     # Build automation, mkfs-bunko, node builds, and QEMU oracle runner
```

---

## Documentation

> Note: Detailed design specifications in `docs/` are currently written in Russian.

- [Roadmap to First GUI (`docs/ROADMAP.md`)](docs/ROADMAP.md) — full breakdown of milestones M0 → M8 (`Hon`, `Shiori`, `Shisho`, `BunkoFS`, `Yomi`, `Fude`, `Byobu`, `Hondana`, `Kami`, `Sumi`) and M9–M11 horizon.
- [System Architecture (`docs/ARCHITECTURE.md`)](docs/ARCHITECTURE.md) — Ring 0 limits, `sys_sync`, 64-byte `MsgSlot` layout, Zero-Copy MMU transfers, capability isolation, hot-swap protocol, `FOREIGN_ABI`, and graphics stack.
- [Tech Stack (`docs/TECH_STACK.md`)](docs/TECH_STACK.md) — rationale for Rust (`nightly`, `#![no_std]`), Limine, `x86_64`, `xtask`, and QEMU/OVMF.
- [Developer Setup (`docs/DEV_SETUP.md`)](docs/DEV_SETUP.md) — toolchain installation and verified host environment versions.

---

## Roadmap (M0 → M8 + M9–M11)

See [docs/ROADMAP.md](docs/ROADMAP.md) for concrete technical checklists and QEMU-oracle acceptance criteria.

| Milestone | Goal | Key Components & Definition of Done |
| :--- | :--- | :--- |
| **M0** | Foundation *(✅)* | Git repo, specs, Cargo workspace, `tsundoku-abi` (`Shiori`) unit tests, ELF64 `Hon` kernel stub under Limine. |
| **M1** | QEMU Oracle & Early 64-bit Ring 0 *(✅)* | UEFI/Limine boot in QEMU, COM1 serial logs, GDT/IDT/TSS, APIC, PMM (`FrameMeta`), VMM (4-level paging + HHDM), `isa-debug-exit`. |
| **M2** | `Shiori` Rings & Ring 3 Prototype *(✅)* | `SYSCALL`/`SYSRET`, scheduler, `ControlPage`, `PortRing`, `sys_sync`, 3-node loop (`kbd-ps2` → `router-demo` → `fb-console`), `shiori.h`. |
| **M3** | MMU Move Semantics (Zero-Copy) *(✅)* | `PAGE_TRANSFER`, batching, `PCID`/`INVPCID`, cross-node 64 KiB ping-pong transfer + fail-fast `#PF` on sender use-after-move. |
| **M4** | Librarian `Shisho` & `Kagami` *(✅)* | Graph supervisor `Shisho`, `*.satsu.toml` profiles, 5-phase live hot-swap, `Kagami` wiretap/tee & replay node. |
| **M5** | Storage & 64-bit `BunkoFS` *(✅)* | PCI, `blk-virtio` / `blk-ram`, 64-bit `BunkoFS` (4 KiB blocks, extents, capability subtrees, `FsDelta` stream), `mkfs-bunko`. |
| **M6** | Graph Shell `Yomi` *(✅)* | Bash-like ergonomics (history, `Tab`, variables, `*.yomi` scripts, redirections, coreutils) + native Patchbay commands (`wire`, `tap`, `swap`). |
| **M7** | Config Editor `Fude` *(✅)* | `nano`-style console TUI editor (`^O`/`^X`/`^W`/`^K`/`^U`), UTF-8, `.satsu.toml` & `.yomi` highlighting over `BunkoFS`. |
| **M7.5** | Modern Kernel, macOS QoS & Multi-Core SMP *(✅)* | Full-screen `Fude` + QEMU `zoom-to-fit`, CMOS RTC (`date`), `dmesg`, `RDRAND`, CPUID `fastfetch`, 4-tier `NodeQos` + App Nap (`top`, `qos`, `pause`/`resume`, `kill`), `Shisho` watchdog, Limine SMP (`-smp 2`, per-CPU GDT/TSS/SYSCALL/LAPIC + IPI TLB shootdown), LTO `--release`. |
| **M7.8** | Human-Centric `BunkoFS v2` *(✅)* | 128 KiB Ring 3 LRU block cache, Zero-Copy long-path RPCs, `/home/user/{Documents,Scripts,Trash}`, safe `rm` → `/Trash`, `trash`/`restore`, `tree`, `find`, `du`, `rm -r`. |
| **M8** | Networking & Internet (`nic-virtio` + `smoltcp`) *(✅)* | Ring 3 `VirtIO-Net` driver (`NET_PACKET_V1`), `#![no_std]` `smoltcp` TCP/IP stack (`DHCP`, `ICMP`, `DNS`, `TCP`), streaming `ping`, `ip`/`dns`/`curl`. |
| **M8.5** | Network Manager (`nmtui` & Custom DNS/Wi-Fi) *(✅)* | `#![no_std]` `nmtui` TUI, persistent `/.net.conf`, custom DNS override, static/DHCP profiles, `wifi` scan/connect. |
| **M8.6** | Plug-and-Play Live ISO & Bare-Metal Hardening *(✅)* | Hybrid UEFI+BIOS `build-iso`, GitHub Actions nightly ISO & dual QEMU smoke tests, 4 MiB `blk-ram` + `BunkoFs::mount_or_format` Live mode, offline no-NIC boot, UART/IOAPIC/i8042 hardening. |
| **M8.7** | **Real-Hardware Drivers & ACPI** *(Next)* | ACPI (`MADT`/`FADT` real poweroff/reboot & IRQ routing), Ring 3 **SATA/AHCI** (`blk-ahci`), **NVMe** (`blk-nvme`), and **Intel e1000** (`nic-e1000`) with automatic driver priority in `Shisho` — full VirtualBox/VMware/bare-metal support without VirtIO. |
| **M8.8** | **Dynamic VMM 2.0, Input & Disk Installer** | Ring 3 dynamic `mmap` / demand paging (removing fixed 256 KiB heap limits for GUI), PS/2 mouse + `xHCI` USB HID prep, and `tsundoku-install` Live-ISO-to-disk installer. |
| **M9** | **First GUI (`Byobu` + `Sumi`)** | **M9a**: Zero-Copy `Kami` surfaces, `Byobu` compositor, `Sumi` terminal. **M9b**: Leopard-inspired skeuomorphism, `Hondana` dock, configurable left/right rounded-triangle Japanese traffic-light buttons, Patchbay overlay. |
| **M10–M11** | Linux ELF & 3D/Wine | `FOREIGN_ABI` + `LinuxPersonality` (M10); `VirtIO-GPU` Venus/Vulkan, Wayland bridge & Wine (M11). |

---

## Quick Start (Current Stage: M8.6 — Next: M8.7 Real-Hardware Drivers & ACPI)

```powershell
# Verify installed toolchain (Rust nightly, x86_64-unknown-none, QEMU/OVMF)
cargo xtask check-env --require-qemu

# Run host unit tests for ABI, Satsu, BunkoFS, TUI, Fude, Nmtui, Yomi, and SPSC/Zero-Copy helpers
cargo test

# Generate a populated 64-bit BunkoFS disk image (`target/bunko.img`)
cargo xtask mkfs-bunko

# Run headless QEMU M1–M8.5 2-core SMP self-test oracle
cargo xtask test --release

# Boot interactively in QEMU directly into the Yomi graph shell + Fude + nmtui
cargo xtask run --release

# Build a bootable UEFI + BIOS Limine ISO (`target/tsundoku-os-x86_64.iso`, requires `xorriso`)
cargo xtask build-iso --release
```

Every push to `main` (or `v*` release tag) also triggers the [Build Bootable ISO](.github/workflows/build-iso.yml) GitHub Actions runner, which verifies tests/clippy/QEMU SMP oracle, builds `tsundoku-os-x86_64.iso` + `bunko.img`, smoke-tests booting the ISO directly in QEMU, and uploads downloadable artifacts.

---

## License

Tsundoku OS is licensed under the **GNU General Public License v3.0** — see [LICENSE](LICENSE) for details.
