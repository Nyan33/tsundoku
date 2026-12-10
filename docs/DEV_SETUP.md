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
# Запустить из PowerShell с правами администратора:
winget install --id SoftwareFreedomConservancy.QEMU --exact --accept-package-agreements --accept-source-agreements
```

В состав официальной сборки QEMU для Windows входит OVMF-прошивка `C:\Program Files\qemu\share\edk2-x86_64-code.fd`.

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

## 5. Зафиксированный статус окружения (будет обновлён после установки)

> Ниже фиксируются фактические версии инструментов на рабочей машине после выполнения шагов настройки.

- **ОС хоста**: Windows AMD64
- **Git**: `git version 2.53.0.windows.3`
- **MSVC / VS**: установлен (`C:\Program Files\Microsoft Visual Studio\18\Community`)
- **Rust / Cargo**: *ожидает установки*
- **QEMU / OVMF**: *ожидает установки*
