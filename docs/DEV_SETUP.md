# Настройка окружения разработчика (Dev Setup)

Инструкция по развёртыванию тулчейна **Tsundoku OS** на Windows (PowerShell) и Linux/macOS, а также фиксация проверенных версий инструментов.

---

## 1. Требования к хосту

- **Git** (`>= 2.40`)
- **Rust (`rustup`)** с тулчейном `nightly`:
  - компоненты: `rust-src`, `llvm-tools-preview`, `rustfmt`, `clippy`
  - target: `x86_64-unknown-none`
- **Системный линкер для хост-инструментов (`xtask`, unit-тесты)**:
  - на Windows: Visual Studio Build Tools / Community (MSVC C++ workload) — на текущем хосте уже установлен (`Visual Studio 18 Community`)
  - на Linux: `gcc` / `clang` + `lld`
- **QEMU (`qemu-system-x86_64`)** с прошивкой UEFI **OVMF** (`edk2-x86_64-code.fd`) для запуска и автотестов в эмуляторе.

---

## 2. Установка на Windows (PowerShell)

### 2.1. Установка Rust toolchain (без прав администратора)

```powershell
# Скачать официальный установщик rustup-init.exe
Invoke-WebRequest -Uri "https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe" -OutFile "$env:TEMP\rustup-init.exe"

# Установить nightly + компоненты и target x86_64-unknown-none
& "$env:TEMP\rustup-init.exe" -y --default-toolchain nightly --profile minimal --component rust-src,llvm-tools-preview,clippy,rustfmt --target x86_64-unknown-none
```

После установки перезапустить терминал (или добавить `$env:USERPROFILE\.cargo\bin` в `$env:PATH`).

### 2.2. Установка QEMU

Стандартный установщик QEMU на Windows требует прав администратора (UAC) для установки в `C:\Program Files\qemu`:

```powershell
# Вариант A: из PowerShell с правами администратора:
winget install --id SoftwareFreedomConservancy.QEMU --exact --accept-package-agreements --accept-source-agreements
```

Если прав администратора нет, официальный установщик QEMU можно распаковать с помощью 7-Zip в пользовательский каталог `%LOCALAPPDATA%\Programs\qemu` (который автоматически проверяется в `cargo xtask check-env`):

```powershell
# Вариант B: пользовательская распаковка без UAC
& "C:\Program Files\7-Zip\7z.exe" x -y "-o$env:LOCALAPPDATA\Programs\qemu" "<путь к qemu-w64-setup.exe>"
```

В состав официальной сборки QEMU для Windows входит UEFI OVMF-прошивка `share\edk2-x86_64-code.fd`.

---

## 3. Установка на Linux (Ubuntu / Debian / Arch)

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain nightly --component rust-src,llvm-tools-preview,clippy,rustfmt --target x86_64-unknown-none

# Ubuntu / Debian:
sudo apt update && sudo apt install -y qemu-system-x86 ovmf
```

---

## 4. Команды проверки окружения и сборки

```powershell
# Проверка тулчейна Rust, target и наличия QEMU/OVMF
cargo xtask check-env

# Запуск unit-тестов ABI и node-обёрток на хосте
cargo test

# Сборка ядра tsundoku-kernel в ELF64 под x86_64-unknown-none
cargo xtask build-kernel
```

---

## 5. Зафиксированный статус окружения

> Фактические версии инструментов и зависимостей, проверенные на рабочей машине.

- **ОС хоста**: Windows AMD64
- **Git**: `git version 2.53.0.windows.3`
- **MSVC / VS**: установлен (`C:\Program Files\Microsoft Visual Studio\18\Community`)
- **Rust**: `rustc 1.102.0-nightly (4d56d8a17 2026-12-09)`
- **Cargo**: `cargo 1.102.0-nightly (17f7fa48a 2026-12-05)`
- **Target и компоненты**: `x86_64-unknown-none`, `rust-src`, `llvm-tools-preview`, `clippy`, `rustfmt`
- **QEMU**: `QEMU emulator version 11.1.0 (v11.1.0-12130-ge470268ff4)` (`%LOCALAPPDATA%\Programs\qemu\qemu-system-x86_64.exe`)
- **OVMF**: `%LOCALAPPDATA%\Programs\qemu\share\edk2-x86_64-code.fd`
- **Зафиксированные крейты (`Cargo.lock`)**: `limine 0.5.0`, `x86_64 0.15.5`, `spin 0.12.3`, `bitflags 2.13.2`
