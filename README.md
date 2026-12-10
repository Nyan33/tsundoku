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
│   ├── ARCHITECTURE.md        # Полная спецификация ядра, ABI, MMU-move, Patchbay и Roadmap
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

- [Архитектура системы (`docs/ARCHITECTURE.md`)](docs/ARCHITECTURE.md) — границы Ring 0, `sys_sync`, структура 64-байтного `MsgSlot`, протокол Zero-Copy Page Transfer, capability-изоляция, горячая замена узлов, `FOREIGN_ABI` и графический стек.
- [Технологический стек (`docs/TECH_STACK.md`)](docs/TECH_STACK.md) — выбор Rust (`nightly`, `#![no_std]`), Limine, `x86_64`, `xtask` и QEMU/OVMF.
- [Настройка окружения (`docs/DEV_SETUP.md`)](docs/DEV_SETUP.md) — установка Rust, QEMU/OVMF и проверка сборки.

---

## Roadmap (M0 → M6)

| Этап | Цель | Критерий готовности (Definition of Done) |
| :--- | :--- | :--- |
| **M0** | Инженерный фундамент | Git, документация, Cargo workspace, `tsundoku-abi` с unit-тестами, сборка ELF64-заглушки ядра под Limine. |
| **M1** | «QEMU-оракул» и ранний Ring 0 | Загрузка в QEMU/OVMF через Limine, COM1 serial-логи, GDT/IDT, PMM/VMM, HHDM, `isa-debug-exit` в `cargo xtask test`. |
| **M2** | Кольцевые буферы и `sys_sync` | Переход в Ring 3, планировщик, `SYSCALL`/`SYSRET`, `ControlPage`, `PortRing`, 3-узловой прототип (`kbd-ps2` → `router` → `fb-console`). |
| **M3** | MMU Move-семантика (Zero-Copy) | Таблица владения фреймами в PMM, `PageTransferDesc`, пакетный unmap/remap, PCID/ASID, тест на `#PF` при обращении к переданной странице. |
| **M4** | Patchbay Coordinator и Hot-Swap | Графовый супервизор, 5-фазная горячая замена узла без перезапуска потребителей, Wiretap/Tee-инспектор и детерминированный replay. |
| **M5** | `FOREIGN_ABI` и Linux ELF | Перехват чужого `syscall`, userspace-узел `LinuxPersonality`, базовые POSIX-вызовы, CoW `fork`, `epoll`, `futex`, запуск `busybox`/`sh`. |
| **M6** | Графика и Wine | QEMU VirtIO-GPU (+ Venus/Vulkan), нативный композитор на Zero-Copy страницах, Wayland-мост и портирование Wine поверх `LinuxPersonality`. |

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
