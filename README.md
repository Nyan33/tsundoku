# Tsundoku OS

**Tsundoku OS** — экспериментальная операционная система на базе **графового ядра с передачей владения памятью (Ownership-Dataflow Kernel)** и модульной userspace-среды **«Patchbay»**.

Вместо POSIX-парадигмы *«всё есть файл»* и сотен синхронных системных вызовов система строится как живой типизированный граф вычислительных узлов (драйверов, сервисов и приложений), обменивающихся сообщениями через разделяемые кольцевые буферы и передающих крупные данные через аппаратную move-семантику страниц MMU (Zero-Copy).

---

## Ключевые архитектурные инварианты

1. **Один системный вызов (`sys_sync`)**: взаимодействие ядра и userspace сведено к асинхронным кольцевым буферам в разделяемой памяти и единственному вызову ожидания/пробуждения `sys_sync(wait_mask, flags, timeout_ns)`. Высоконагруженные узлы могут работать в polling-режиме (`BUSY_POLL`) вообще без переключений в Ring 0.
2. **Zero-Copy Page Transfer (Move-семантика в MMU)**: у любой физической страницы данных в каждый момент времени ровно один владелец. При передаче страницы через порт ядро атомарно вычёркивает маппинг из таблицы страниц отправителя и вписывает его получателю — гонки данных невозможны физически.
3. **Топологическая изоляция вместо `root` и `/dev`**: в системе нет глобального пространства имён устройств или суперпользователя. Узел видит и может использовать ровно те порты и аппаратные capabilities, к которым подключён в графе.
4. **Горячая замена и сквозная трассировка**: любой узел (драйвер звука, композитор, фильтр) можно поставить на паузу, заменить новой версией и переподключить без перезапуска зависимых программ, а между любыми портами — врезать узел-инспектор (Wiretap / Tee) для записи и детерминированного воспроизведения потока событий.
5. **Слои совместимости как обычные узлы графа**: поддержка Linux ELF (`FOREIGN_ABI` Syscall Redirection по модели Fuchsia Starnix) и Windows PE (через Wine) не раздувает Ring 0, а живёт в изолированных userspace-узлах с обычными портами `DisplayOut`, `AudioOut`, `InputIn`, `Fs`, `Net`.

---

## Структура репозитория

```text
tsundoku/
├── .cargo/config.toml         # Алиас `cargo xtask` и общие настройки Cargo
├── Cargo.toml                 # Корневой Cargo Workspace
├── rust-toolchain.toml        # Фиксация nightly Rust, компонентов и target x86_64-unknown-none
├── README.md
├── docs/
│   ├── ARCHITECTURE.md        # Полная спецификация ядра, ABI, MMU-move, Patchbay и стек
│   ├── ROADMAP.md             # Подробная дорожная карта (M0 → M8 до первого GUI + M9–M11)
│   ├── TECH_STACK.md          # Выбор технологического стека и обоснование альтернатив
│   └── DEV_SETUP.md           # Настройка окружения, тулчейн и проверка QEMU
├── crates/
│   ├── tsundoku-abi/          # #![no_std] ABI-контракты (MsgSlot, RingHeader, SchemaId, sys_sync)
│   ├── tsundoku-node/         # #![no_std] runtime-обёртка для userspace-узлов графа
│   └── tsundoku-kernel/       # Крошечное Ring 0 ядро под Limine (x86_64-unknown-none)
└── xtask/                     # Автоматизация сборки, check-env и будущего запуска QEMU-оракула
```

---

## Документация

- [Дорожная карта до первого GUI (`docs/ROADMAP.md`)](docs/ROADMAP.md) — подробная декомпозиция этапов M0 → M8 (`Hon`, `Shiori`, `Shisho`, `BunkoFS`, `Yomi`, `Fude`, `Byobu`, `Kami`, `Sumi`) и горизонт M9–M11.
- [Архитектура системы (`docs/ARCHITECTURE.md`)](docs/ARCHITECTURE.md) — границы Ring 0, `sys_sync`, структура 64-байтного `MsgSlot`, протокол Zero-Copy Page Transfer, capability-изоляция, горячая замена узлов, `FOREIGN_ABI` и графический стек.
- [Технологический стек (`docs/TECH_STACK.md`)](docs/TECH_STACK.md) — выбор Rust (`nightly`, `#![no_std]`), Limine, `x86_64`, `xtask` и QEMU/OVMF.
- [Настройка окружения (`docs/DEV_SETUP.md`)](docs/DEV_SETUP.md) — установка Rust, QEMU/OVMF и проверка сборки.

---

## Roadmap (M0 → M8 + M9–M11)

Подробные технические чек-листы, форматы и критерии приёмки см. в [docs/ROADMAP.md](docs/ROADMAP.md).

| Этап | Цель | Ключевые компоненты и критерий готовности |
| :--- | :--- | :--- |
| **M0** | Инженерный фундамент *(✅)* | Git, документация, Cargo workspace, `tsundoku-abi` (`Shiori`) с unit-тестами, сборка ELF64-заглушки `Hon` под Limine. |
| **M1** | «QEMU-оракул» и 64-битный Ring 0 | Загрузка UEFI/Limine в QEMU, COM1-логи, GDT/IDT/TSS, APIC, PMM (`FrameMeta`), VMM (4-level paging + HHDM), `isa-debug-exit`. |
| **M2** | Кольца `Shiori` и Ring 3 прототип | `SYSCALL`/`SYSRET`, планировщик, `ControlPage`, `PortRing`, `sys_sync`, 3-узловой контур (`kbd-ps2` → `router-demo` → `fb-console`). |
| **M3** | Move-семантика в MMU (Zero-Copy) | `PAGE_TRANSFER`, batching, `PCID`/`INVPCID`, тест передачи страниц и fail-fast `#PF` при доступе к отданной странице. |
| **M4** | Библиотекарь `Shisho` и `Kagami` | Графовый супервизор `Shisho`, конфиги `*.satsu.toml`, 5-фазный hot-swap без падения клиентов, Wiretap/replay-инспектор `Kagami`. |
| **M5** | Диски и 64-битная ФС `BunkoFS` | PCI, `blk-virtio` / `blk-ram`, 64-битная ФС `BunkoFS` (4 КБ блоки, экстенты, capability-поддеревья, поток `FsDelta`), `mkfs-bunko`. |
| **M6** | Графовый шелл `Yomi` | Bash-эргономика (история, `Tab`, переменные, скрипты `*.yomi`, перенаправления, утилиты) + нативные команды графа (`wire`, `tap`, `swap`). |
| **M7** | Редактор конфигов `Fude` | Консольный `nano`-подобный TUI-редактор (`Ctrl+O`/`X`/`W`/`K`/`U`), UTF-8, подсветка `.satsu.toml` и `.yomi` поверх `BunkoFS`. |
| **M8** | **Первый GUI (`Byobu` + `Sumi`)** | M8a: Zero-Copy листы `Kami`, `Sumi`, мышь/дисплей. M8b: скеоморфизм (Leopard), полка `Hondana`, треугольные кнопки-японские светофоры (слева/справа), Patchbay. |
| **M9–M11** | Сеть, Linux ELF и 3D/Wine | `nic-virtio` + `smoltcp` (M9); `FOREIGN_ABI` + `LinuxPersonality` (M10); `VirtIO-GPU` Venus/Vulkan, Wayland-мост и Wine (M11). |

---

## Быстрый старт (текущий этап M0)

```powershell
# Проверка установленного окружения (Rust, target x86_64-unknown-none, QEMU/OVMF)
cargo xtask check-env

# Запуск unit-тестов ABI и библиотек на хосте
cargo test

# Кросс-компиляция ядра в ELF64 под Limine (x86_64-unknown-none)
cargo xtask build-kernel
```
