# Выбор технологического стека Tsundoku OS

Документ фиксирует стек разработки для **Tsundoku OS**, рассматривает альтернативы и объясняет инженерные компромиссы, ориентированные на разработку с Windows/Linux хостов и быструю автоматическую верификацию в QEMU.

---

## 1. Сводная таблица стека

| Слой | Выбранная технология | Альтернативы | Причина выбора |
| :--- | :--- | :--- | :--- |
| **Язык (ядро, ABI, узлы, xtask)** | **Rust (`nightly`)** (`#![no_std]` + `std` для `xtask`) | C / C++ / Zig | Аппаратная модель Move-владения зеркально отражает идиомы Rust; единый крейт `tsundoku-abi` без дублирования заголовков; встроенный `rust-lld` не требует cross-GCC/MinGW на Windows. |
| **Целевая архитектура** | **`x86_64`** (`x86_64-unknown-none`) первой очереди | `riscv64`, `aarch64` | Максимальная скорость и точность эмуляции/виртуализации, наличие `PCID` и `isa-debug-exit` в QEMU, зрелые крейты (`x86_64`) и прямая совместимость с десктопным Linux/Windows софтом. HAL изолирован для будущего порта на `riscv64`. |
| **Загрузчик и протокол** | **Limine** (UEFI, Limine Boot Protocol v8+) | GRUB / Multiboot2 / кастомный UEFI-стаб | Сразу переводит CPU в 64-bit Long Mode, даёт HHDM, карту памяти, линейный framebuffer, SMP и передаёт ELF userspace-узлы как `ModuleRequest` без написания драйвера ФС в ядре на этапе M1–M3. |
| **Сборка и оркестрация** | **Cargo Workspace + `cargo xtask`** (чистый Rust) | Makefile + Bash + `xorriso` | Кроссплатформенно работает на Windows (PowerShell) без WSL/MSYS2; генерирует boot-директорию/FAT32 ESP образ на чистом Rust без внешней утилиты `xorriso`. |
| **Эмуляция и оракул** | **QEMU (`qemu-system-x86_64`) + OVMF** (`edk2-x86_64-code.fd`) | Bochs, VirtualBox, VMware | Headless режим, COM1 serial pipe, `isa-debug-exit` для автоматических pass/fail тестов, GDB stub и поддержка `VirtIO-GPU` + Venus (Vulkan). |

---

## 2. Язык программирования: Rust (`nightly`)

### Почему Rust, а не C / Zig
1. **Семантическое единство с ядром**: концепция *Ownership-Dataflow* переносит систему владения Rust на уровень MMU. Внутри кода `tsundoku-kernel` система типов гарантирует отсутствие гонок в таблицах владения фреймами и `PortRing` за исключением чётко очерченных `unsafe`-блоков HAL/MMU.
2. **Единый источник правды для ABI**: крейт `tsundoku-abi` компилируется и как `#![no_std]` библиотека для Ring 0 и Ring 3 узлов, и как обычный тестируемый крейт на хосте (`cargo test`). Ошибки расхождения размеров структур (`MsgSlot` ≠ 64 байта) ловятся на этапе компиляции (`const { assert!(...) }`).
3. **Бесшовная кросс-компиляция на Windows**: `rustup` с компонентами `rust-src` и `llvm-tools-preview` включает компоновщик `rust-lld` и собирает ELF64-бинарники `x86_64-unknown-none` прямо из Windows без установки WSL, Docker или кросс-компилятора `x86_64-elf-gcc`.
4. **Почему именно `nightly`**: для `#![no_std]` bare-metal сборки необходим `-Z build-std=core,alloc,compiler_builtins` и `-Z build-std-features=compiler-builtins-mem` (чтобы автоматически собрать `core`/`alloc` под `x86_64-unknown-none` с нужным `code-model=kernel` и без SSE/AVX-инструкций в Ring 0 при необходимости). Также в будущем потребуются unstable-атрибуты вроде `naked_functions` / `abi_x86_interrupt` (для обработчиков прерываний без обёрток).

### Принцип `#![no_std]` vs `std`
- `crates/tsundoku-abi`: `#![no_std]` (только `core` + `bitflags`), компилируется и под `x86_64-unknown-none`, и под хост-ОС для unit-тестов.
- `crates/tsundoku-node`: `#![no_std]` (поддержка `alloc` опционально), содержит `sys_sync` через inline `asm!("syscall")` на `target_os = "none"` и тестовую заглушку на хосте.
- `crates/tsundoku-kernel`: `#![no_std]`, `#![no_main]`, target `x86_64-unknown-none`, `code-model=kernel`, `relocation-model=static`, кастомный `linker.ld` в higher-half (`0xffffffff80000000`).
- `xtask`: полноценный `std` бинарник для хоста (оркестрация сборки, формирование UEFI ESP/Limine образа, запуск QEMU-оракула).

---

## 3. Загрузчик: Limine (UEFI)

Вместо написания собственного BIOS/UEFI загрузчика или использования устаревшего Multiboot2 (требующего 32-битного трамплина и ручной настройки ранних таблиц страниц) выбран **Limine**:
- **Готовый 64-bit Higher-Half Long Mode**: ядро сразу стартует по виртуальному адресу `0xffffffff80000000` с настроенным стеком и Higher-Half Direct Map (**HHDM**).
- **Чистый декларативный протокол**: запросы в секции `.limine_requests` (`BaseRevision`, `MemoryMapRequest`, `HhdmRequest`, `FramebufferRequest`, `ModuleRequest`, `MpRequest`).
- **Модули без драйвера диска**: Limine загружает в память ELF-бинарники первых userspace-узлов (`kbd-ps2`, `router`, `fb-console`, `patchbay-coordinator`) до того, как в системе появится драйвер NVMe или файловой системы.
- **Простая упаковка под Windows**: при использовании UEFI-режима Limine достаточно скопировать `BOOTX64.EFI`, `limine.conf`, `tsundoku-kernel` и ELF-модули в каталог или FAT32-образ `EFI/BOOT/` (через QEMU `vvfat` на этапе разработки или pure-Rust крейт `fatfs` для воспроизводимых `.img`), без использования `xorriso` или `mkisofs`.

---

## 4. Ключевые зависимости (Crates)

Зафиксированы в `[workspace.dependencies]` корневого `Cargo.toml`:

- **`limine`** — официальные Rust-биндинги к Limine Boot Protocol (запросы HHDM, MemoryMap, Framebuffer, Modules, SMP).
- **`x86_64`** — безопасные обёртки над регистрами управления (`CR0`/`CR2`/`CR3`/`CR4`), таблицами GDT/IDT/TSS, страничной адресацией (`OffsetPageTable`, `Mapper`), портами ввода-вывода и инструкциями (`invlpg`, `hlt`).
- **`bitflags`** (`no_std`) — типобезопасные флаги в ABI (`MsgFlags`, `SyncFlags`, `PagePerms`) и регистрах ядра.
- **`spin`** (`no_std`) — базовые `Mutex`/`RwLock`/`Once` на спин-локах для Ring 0 (пока не построена блокирующая синхронизация планировщика; используются строго с отключёнными прерываниями там, где есть доступ из IRQ).
- **Планируется на M1–M2**: `uart_16550` (или минимальный собственный драйвер COM1 для ранних паник), `linked_list_allocator` / собственный slab-аллокатор для `alloc` в Ring 0, `object` / `goblin` (парсинг ELF64 userspace-узлов в `#![no_std]`), `fatfs` в `xtask` (генерация FAT32 UEFI образов без внешних инструментов).

---

## 5. Политика изоляции конфигурации сборки

Чтобы `cargo test` на хосте (Windows/Linux) и `cargo xtask build-kernel` для bare-metal ядра не конфликтовали:
- Корневой `.cargo/config.toml` содержит **только** общие настройки вроде `[alias] xtask = ...` и **не** задаёт глобальный `target` или `rustflags = ["-Tlinker.ld", ...]`.
- Линкерный скрипт `crates/tsundoku-kernel/linker.ld` подключается точечно через `crates/tsundoku-kernel/build.rs` только когда `CARGO_CFG_TARGET_OS == "none"`.
- `default-members` в `Cargo.toml` исключает `tsundoku-kernel`, поэтому обычный `cargo test` в корне репозитория тестирует ABI и инструментарий на хосте за секунды, а сборка ядра выполняется явно через `cargo xtask build-kernel`.
