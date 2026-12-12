mod bunko;
mod esp;
mod limine_fetch;
mod qemu;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use qemu::{QemuMode, find_ovmf_firmware, find_qemu_binary, run_qemu};

const TARGET_TRIPLE: &str = "x86_64-unknown-none";
const QEMU_TEST_TIMEOUT: Duration = Duration::from_secs(30);
const QEMU_EXIT_SUCCESS_CODE: i32 = 33; // (0x10 << 1) | 1

const CORE_NODES: &[&str] = &[
    "shisho",
    "kagami",
    "pci-bus",
    "blk-virtio",
    "blk-ram",
    "bunko-fs",
    "nic-virtio",
    "net-stack",
    "yomi",
    "fude",
    "kbd-ps2",
    "router-demo",
    "fb-console",
];
const TEST_NODES: &[&str] = &[
    "shisho",
    "kagami",
    "pci-bus",
    "blk-virtio",
    "blk-ram",
    "bunko-fs",
    "nic-virtio",
    "net-stack",
    "yomi",
    "fude",
    "kbd-ps2",
    "router-demo",
    "fb-console",
    "fault-probe",
    "uam-probe",
];

const REQUIRED_TEST_MARKERS: &[&str] = &[
    "[TEST] PASS: pmm",
    "[TEST] PASS: vmm",
    "[TEST] PASS: idt_bp",
    "[TEST] PASS: heap_alloc",
    "[TEST] PASS: apic_timer",
    "[TEST] PASS: m4_shisho_boot_satsu",
    "[TEST] PASS: m2_sys_sync_timeout",
    "[TEST] PASS: m2_ioport_isolation",
    "[TEST] PASS: m3_zerocopy_pingpong",
    "[TEST] PASS: m3_use_after_move_pf",
    "[TEST] PASS: m2_ring3_pipeline",
    "[TEST] PASS: m4_hotswap_5phase",
    "[TEST] PASS: m4_kagami_wiretap_replay",
    "[TEST] PASS: m5_pci_virtio_blk",
    "[TEST] PASS: m5_bunkofs_subtree_cap",
    "[TEST] PASS: m5_bunkofs_fsdelta",
    "[TEST] PASS: m5_bunkofs_256k_persist",
    "[TEST] PASS: m6_yomi_script",
    "[TEST] PASS: m6_yomi_patchbay",
    "[TEST] PASS: m7_fude_editor",
    "[TEST] PASS: m8_net_virtio_dhcp_ping",
    "[TEST] PASS: m7_5_smp_multicore",
    "[TEST] ALL PASSED",
];

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(cmd) = args.next() else {
        print_usage();
        return ExitCode::SUCCESS;
    };

    let rest: Vec<String> = args.collect();
    match cmd.as_str() {
        "check-env" => cmd_check_env(&rest),
        "build-kernel" => cmd_build_kernel(&rest),
        "build-nodes" => cmd_build_nodes(&rest),
        "mkfs-bunko" => cmd_mkfs_bunko(&rest),
        "build-iso" => cmd_build_iso(&rest),
        "run" => cmd_run(&rest),
        "test" => cmd_test(&rest),
        "-h" | "--help" | "help" => {
            print_usage();
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown xtask subcommand: {other}");
            print_usage();
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    println!(
        "Tsundoku OS xtask runner\n\
         Usage:\n\
         \tcargo xtask check-env [--require-qemu]                Verify Rust toolchain, target, and QEMU/OVMF\n\
         \tcargo xtask build-kernel [--release] [--features ...] Build tsundoku-kernel ELF64 for {TARGET_TRIPLE}\n\
         \tcargo xtask build-nodes [--release]                   Build Ring 3 Patchbay node ELF64 binaries\n\
         \tcargo xtask mkfs-bunko [--output PATH] [--size-mb N]  Generate a populated 64-bit BunkoFS v1 disk image\n\
         \tcargo xtask build-iso [--release] [--output PATH]     Build bootable UEFI+BIOS Limine ISO via xorriso\n\
         \tcargo xtask run [--release]                           Boot Hon + Ring 3 nodes in QEMU (UEFI/Limine)\n\
         \tcargo xtask test [--release]                          Run headless QEMU M1–M8.5 SMP self-test oracle"
    );
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate must live directly under workspace root")
        .to_path_buf()
}

fn run_capture(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn cmd_check_env(args: &[String]) -> ExitCode {
    let require_qemu = args.iter().any(|a| a == "--require-qemu");
    let mut ok = true;

    println!("== Tsundoku OS Environment Check ==");

    match run_capture("rustc", &["--version"]) {
        Some(v) => println!("[OK] rustc:  {v}"),
        None => {
            println!("[FAIL] rustc not found in PATH");
            ok = false;
        }
    }

    match run_capture("cargo", &["--version"]) {
        Some(v) => println!("[OK] cargo:  {v}"),
        None => {
            println!("[FAIL] cargo not found in PATH");
            ok = false;
        }
    }

    if let Some(targets) = run_capture("rustup", &["target", "list", "--installed"]) {
        if targets.lines().any(|l| l.trim() == TARGET_TRIPLE) {
            println!("[OK] target: {TARGET_TRIPLE}");
        } else {
            println!("[FAIL] missing rustup target: {TARGET_TRIPLE}");
            ok = false;
        }
    } else {
        println!("[FAIL] rustup not available to inspect installed targets");
        ok = false;
    }

    if let Some(comps) = run_capture("rustup", &["component", "list", "--installed"]) {
        let has_src = comps.lines().any(|l| l.trim() == "rust-src");
        let has_llvm = comps.lines().any(|l| l.trim().starts_with("llvm-tools"));
        println!(
            "[{}] components: rust-src={}, llvm-tools={}",
            if has_src && has_llvm { "OK" } else { "FAIL" },
            has_src,
            has_llvm
        );
        if !(has_src && has_llvm) {
            ok = false;
        }
    }

    let qemu = find_qemu_binary();
    match &qemu {
        Some(path) => {
            let ver = run_capture(path.to_str().unwrap_or_default(), &["--version"])
                .and_then(|s| s.lines().next().map(str::to_string))
                .unwrap_or_else(|| "installed".to_string());
            println!("[OK] QEMU:   {} ({ver})", path.display());
        }
        None => {
            let tag = if require_qemu { "FAIL" } else { "WARN" };
            println!("[{tag}] QEMU (qemu-system-x86_64) not found");
            if require_qemu {
                ok = false;
            }
        }
    }

    match find_ovmf_firmware(qemu.as_deref()) {
        Some(path) => println!("[OK] OVMF:   {}", path.display()),
        None => {
            let tag = if require_qemu { "FAIL" } else { "WARN" };
            println!("[{tag}] OVMF (edk2-x86_64-code.fd) not found");
            if require_qemu {
                ok = false;
            }
        }
    }

    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

struct BuildKernelOptions {
    release: bool,
    features: Option<String>,
}

fn parse_build_kernel_args(args: &[String]) -> Result<BuildKernelOptions, String> {
    let mut release = false;
    let mut features = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--release" => release = true,
            "--features" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("--features requires a value".to_string());
                };
                features = Some(val.clone());
            }
            arg if arg.starts_with("--features=") => {
                features = Some(arg["--features=".len()..].to_string());
            }
            other => return Err(format!("unknown build-kernel flag: {other}")),
        }
        i += 1;
    }

    Ok(BuildKernelOptions { release, features })
}

fn cmd_build_kernel(args: &[String]) -> ExitCode {
    let opts = match parse_build_kernel_args(args) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    match build_kernel(&opts) {
        Ok(kernel_path) => {
            let size = fs::metadata(&kernel_path).map(|m| m.len()).unwrap_or(0);
            println!(
                "[OK] Built higher-half ELF64 kernel: {} ({size} bytes)",
                kernel_path.display()
            );
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_build_nodes(args: &[String]) -> ExitCode {
    let release = args.iter().any(|a| a == "--release");
    match build_user_nodes(TEST_NODES, release) {
        Ok(nodes) => {
            for (name, path) in nodes {
                let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                println!("[OK] Built Ring 3 node '{name}': {} ({size} bytes)", path.display());
            }
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_mkfs_bunko(args: &[String]) -> ExitCode {
    let root = workspace_root();
    let mut output = root.join("target").join("bunko.img");
    let mut size_mb = 8u64;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--output" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("[FAIL] --output requires a path");
                    return ExitCode::FAILURE;
                };
                output = PathBuf::from(val);
            }
            "--size-mb" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("[FAIL] --size-mb requires an integer");
                    return ExitCode::FAILURE;
                };
                match val.parse::<u64>() {
                    Ok(v) if v >= 1 => size_mb = v,
                    _ => {
                        eprintln!("[FAIL] invalid --size-mb value: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            other => {
                eprintln!("[FAIL] unknown mkfs-bunko flag: {other}");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    match bunko::build_bunko_image(&root, &output, size_mb) {
        Ok(path) => {
            let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            println!(
                "[OK] Generated 64-bit BunkoFS v1 disk image: {} ({} bytes / {} MiB)",
                path.display(),
                bytes,
                bytes / (1024 * 1024)
            );
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            ExitCode::FAILURE
        }
    }
}

fn build_kernel(opts: &BuildKernelOptions) -> Result<PathBuf, String> {
    let root = workspace_root();

    let mut cmd = Command::new("cargo");
    cmd.current_dir(&root)
        .arg("build")
        .arg("-p")
        .arg("tsundoku-kernel")
        .arg("--target")
        .arg(TARGET_TRIPLE)
        .arg("-Z")
        .arg("build-std=core,alloc,compiler_builtins")
        .arg("-Z")
        .arg("build-std-features=compiler-builtins-mem");

    if opts.release {
        cmd.arg("--release");
    }

    if let Some(features) = &opts.features {
        cmd.arg("--features").arg(features);
    }

    cmd.env(
        "RUSTFLAGS",
        "-C code-model=kernel -C relocation-model=static",
    );

    let status = cmd
        .status()
        .map_err(|e| format!("Failed to execute cargo build: {e}"))?;

    if !status.success() {
        return Err("cargo build for tsundoku-kernel failed".to_string());
    }

    let profile = if opts.release { "release" } else { "debug" };
    let kernel_path = root
        .join("target")
        .join(TARGET_TRIPLE)
        .join(profile)
        .join("tsundoku-kernel");

    verify_elf64_x86_64(&kernel_path)?;
    Ok(kernel_path)
}

fn build_user_nodes<'a>(
    names: &'a [&'a str],
    release: bool,
) -> Result<Vec<(&'a str, PathBuf)>, String> {
    let root = workspace_root();

    let mut cmd = Command::new("cargo");
    cmd.current_dir(&root)
        .arg("build")
        .arg("--target")
        .arg(TARGET_TRIPLE)
        .arg("-Z")
        .arg("build-std=core,alloc,compiler_builtins")
        .arg("-Z")
        .arg("build-std-features=compiler-builtins-mem");

    for name in names {
        cmd.arg("-p").arg(name);
    }

    if release {
        cmd.arg("--release");
    }

    // Lower-half Ring 3 executables (0x400000): small code model + static relocation.
    cmd.env("RUSTFLAGS", "-C relocation-model=static");

    let status = cmd
        .status()
        .map_err(|e| format!("Failed to execute cargo build for userspace nodes: {e}"))?;

    if !status.success() {
        return Err("cargo build for Ring 3 userspace nodes failed".to_string());
    }

    let profile = if release { "release" } else { "debug" };
    let out_dir = root.join("target").join(TARGET_TRIPLE).join(profile);

    let mut built = Vec::with_capacity(names.len());
    for &name in names {
        let path = out_dir.join(name);
        verify_elf64_x86_64(&path)?;
        built.push((name, path));
    }
    Ok(built)
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
        if cfg!(windows) {
            let exe = dir.join(format!("{bin}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn cmd_build_iso(args: &[String]) -> ExitCode {
    let root = workspace_root();
    let mut release = false;
    let mut output = root.join("target").join("tsundoku-os-x86_64.iso");
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--release" => release = true,
            "--output" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("[FAIL] --output requires a path");
                    return ExitCode::FAILURE;
                };
                output = PathBuf::from(val);
            }
            arg if arg.starts_with("--output=") => {
                output = PathBuf::from(&arg["--output=".len()..]);
            }
            other => {
                eprintln!("[FAIL] unknown build-iso flag: {other}");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let kernel_path = match build_kernel(&BuildKernelOptions {
        release,
        features: None,
    }) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    let mut modules = match build_user_nodes(CORE_NODES, release) {
        Ok(n) => n,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };
    let boot_satsu = root.join("configs").join("boot.satsu.toml");
    if !boot_satsu.exists() {
        eprintln!("[FAIL] Missing Satsu boot profile: {}", boot_satsu.display());
        return ExitCode::FAILURE;
    }
    modules.push(("boot.satsu.toml", boot_satsu));

    let limine_files = match limine_fetch::ensure_limine_iso_files(&root) {
        Ok(f) => f,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    let iso_root = match esp::stage_iso_root(&root, &kernel_path, &limine_files, &modules) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    let bunko_img = root.join("target").join("bunko.img");
    if !bunko_img.exists()
        && let Err(msg) = bunko::build_bunko_image(&root, &bunko_img, 8)
    {
        eprintln!("[FAIL] {msg}");
        return ExitCode::FAILURE;
    }

    let xorriso = env::var_os("TSUNDOKU_XORRISO")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| find_in_path("xorriso"));

    let Some(xorriso_bin) = xorriso else {
        eprintln!(
            "[FAIL] 'xorriso' not found in PATH (ISO tree staged at {}).\n\
             Install xorriso (e.g. `sudo apt install xorriso` on Linux/WSL) or use the GitHub Actions 'Build Bootable ISO' workflow.",
            iso_root.display()
        );
        return ExitCode::FAILURE;
    };

    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
        && let Err(e) = fs::create_dir_all(parent)
    {
        eprintln!("[FAIL] failed to create {}: {e}", parent.display());
        return ExitCode::FAILURE;
    }

    if output.exists() {
        let _ = fs::remove_file(&output);
    }

    println!("[INFO] Creating hybrid UEFI+BIOS ISO at {}...", output.display());
    let status = Command::new(&xorriso_bin)
        .arg("-as")
        .arg("mkisofs")
        .arg("-R")
        .arg("-r")
        .arg("-J")
        .arg("-V")
        .arg("TSUNDOKU_OS")
        .arg("-b")
        .arg("boot/limine/limine-bios-cd.bin")
        .arg("-no-emul-boot")
        .arg("-boot-load-size")
        .arg("4")
        .arg("-boot-info-table")
        .arg("-hfsplus")
        .arg("-apm-block-size")
        .arg("2048")
        .arg("--efi-boot")
        .arg("boot/limine/limine-uefi-cd.bin")
        .arg("-efi-boot-part")
        .arg("--efi-boot-image")
        .arg("--protective-msdos-label")
        .arg(&iso_root)
        .arg("-o")
        .arg(&output)
        .status();

    match status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            eprintln!("[FAIL] xorriso exited with status {s}");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("[FAIL] failed to launch {}: {e}", xorriso_bin.display());
            return ExitCode::FAILURE;
        }
    }

    let limine_cli = env::var_os("TSUNDOKU_LIMINE_BIN")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| find_in_path("limine"));

    if let Some(limine_bin) = limine_cli {
        match Command::new(&limine_bin)
            .arg("bios-install")
            .arg(&output)
            .status()
        {
            Ok(s) if s.success() => {
                println!("[OK] Installed Limine hybrid BIOS/USB boot sector");
            }
            Ok(s) => {
                eprintln!("[FAIL] limine bios-install failed with status {s}");
                return ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("[FAIL] failed to run {}: {e}", limine_bin.display());
                return ExitCode::FAILURE;
            }
        }
    } else {
        println!(
            "[WARN] 'limine' host CLI not found; ISO is UEFI + BIOS CD bootable (set TSUNDOKU_LIMINE_BIN or install `limine` for hybrid BIOS USB boot)"
        );
    }

    let iso_bytes = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
    println!(
        "[OK] Built bootable Tsundoku OS ISO: {} ({} bytes / {:.2} MiB)",
        output.display(),
        iso_bytes,
        iso_bytes as f64 / (1024.0 * 1024.0)
    );
    ExitCode::SUCCESS
}

fn cmd_run(args: &[String]) -> ExitCode {
    let release = args.iter().any(|a| a == "--release");
    let root = workspace_root();

    let kernel_path = match build_kernel(&BuildKernelOptions {
        release,
        features: None,
    }) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    let mut modules = match build_user_nodes(CORE_NODES, release) {
        Ok(n) => n,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };
    let boot_satsu = root.join("configs").join("boot.satsu.toml");
    if !boot_satsu.exists() {
        eprintln!("[FAIL] Missing Satsu boot profile: {}", boot_satsu.display());
        return ExitCode::FAILURE;
    }
    modules.push(("boot.satsu.toml", boot_satsu));

    let limine_efi = match limine_fetch::ensure_limine_uefi(&root) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    let esp_dir = match esp::stage_esp(&root, &kernel_path, &limine_efi, &modules) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    let bunko_img = root.join("target").join("bunko.img");
    if !bunko_img.exists()
        && let Err(msg) = bunko::build_bunko_image(&root, &bunko_img, 8)
    {
        eprintln!("[FAIL] {msg}");
        return ExitCode::FAILURE;
    }

    match run_qemu(&root, &esp_dir, Some(&bunko_img), QemuMode::Run, Duration::MAX) {
        Ok(_) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_test(args: &[String]) -> ExitCode {
    let release = args.iter().any(|a| a == "--release");
    let root = workspace_root();

    let kernel_path = match build_kernel(&BuildKernelOptions {
        release,
        features: Some("self-test".to_string()),
    }) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    let mut modules = match build_user_nodes(TEST_NODES, release) {
        Ok(n) => n,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };
    let selftest_satsu = root.join("configs").join("selftest.satsu.toml");
    if !selftest_satsu.exists() {
        eprintln!(
            "[FAIL] Missing Satsu self-test profile: {}",
            selftest_satsu.display()
        );
        return ExitCode::FAILURE;
    }
    modules.push(("boot.satsu.toml", selftest_satsu));

    let limine_efi = match limine_fetch::ensure_limine_uefi(&root) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    let esp_dir = match esp::stage_esp(&root, &kernel_path, &limine_efi, &modules) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    let bunko_img = root.join("target").join("bunko-test.img");
    if let Err(msg) = bunko::build_bunko_image(&root, &bunko_img, 8) {
        eprintln!("[FAIL] {msg}");
        return ExitCode::FAILURE;
    }

    println!("[INFO] Running headless QEMU M1–M8.5 SMP self-test oracle (timeout 30s)...");
    let outcome = match run_qemu(
        &root,
        &esp_dir,
        Some(&bunko_img),
        QemuMode::Test,
        QEMU_TEST_TIMEOUT,
    ) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("[FAIL] {msg}");
            return ExitCode::FAILURE;
        }
    };

    println!("--- QEMU COM1 Serial Output ---");
    print!("{}", outcome.serial_output);
    if !outcome.serial_output.ends_with('\n') {
        println!();
    }
    println!("-------------------------------");

    if !outcome.stderr_output.trim().is_empty() {
        eprintln!(
            "--- QEMU stderr ---\n{}\n-------------------",
            outcome.stderr_output
        );
    }

    if outcome.timed_out {
        eprintln!(
            "[FAIL] QEMU self-test timed out after {}s",
            QEMU_TEST_TIMEOUT.as_secs()
        );
        return ExitCode::FAILURE;
    }

    if outcome.status_code != Some(QEMU_EXIT_SUCCESS_CODE) {
        eprintln!(
            "[FAIL] Expected QEMU isa-debug-exit status {QEMU_EXIT_SUCCESS_CODE}, got {:?}",
            outcome.status_code
        );
        return ExitCode::FAILURE;
    }

    let missing: Vec<&str> = REQUIRED_TEST_MARKERS
        .iter()
        .copied()
        .filter(|marker| !outcome.serial_output.contains(marker))
        .collect();

    if !missing.is_empty() {
        eprintln!("[FAIL] Missing expected serial test markers: {missing:?}");
        return ExitCode::FAILURE;
    }

    // Verify real VirtIO-Blk DMA persistence on the host disk image after VM shutdown!
    let mut expected_256k = vec![0u8; 256 * 1024];
    for (i, b) in expected_256k.iter_mut().enumerate() {
        *b = ((i * 37 + (i >> 8) * 13) & 0xFF) as u8;
    }
    let expected_crc = tsundoku_bunkofs::crc32c(&expected_256k);
    if let Err(msg) =
        bunko::verify_image_file(&bunko_img, "/home/user/bench256k.bin", 262_144, expected_crc)
    {
        eprintln!("[FAIL] Host-side BunkoFS disk persistence check failed: {msg}");
        return ExitCode::FAILURE;
    }
    println!(
        "[OK] Host verified persisted /home/user/bench256k.bin on VirtIO-Blk disk (256 KiB, CRC32C=0x{expected_crc:08X})"
    );

    if let Err(msg) =
        bunko::verify_image_file_contains(&bunko_img, "/home/user/notes.txt", "FUDE_M7_OK Yomi")
    {
        eprintln!("[FAIL] Host-side M7 Fude edit persistence check failed: {msg}");
        return ExitCode::FAILURE;
    }
    println!("[OK] Host verified M7 Fude saved edit ('FUDE_M7_OK Yomi') inside /home/user/notes.txt");

    println!("[OK] QEMU oracle verified all M1–M8.5 SMP Ring 0, Zero-Copy, Shisho, BunkoFS, Yomi, Fude & Network tests!");
    ExitCode::SUCCESS
}

fn verify_elf64_x86_64(path: &Path) -> Result<u64, String> {
    let data = fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if data.len() < 20 {
        return Err("file too short for ELF header".to_string());
    }
    if &data[0..4] != b"\x7fELF" {
        return Err("missing ELF magic bytes".to_string());
    }
    if data[4] != 2 {
        return Err(format!("expected ELF64 (class=2), got {}", data[4]));
    }
    if data[5] != 1 {
        return Err(format!("expected little-endian ELF (data=1), got {}", data[5]));
    }
    let e_machine = u16::from_le_bytes([data[18], data[19]]);
    if e_machine != 0x003E {
        return Err(format!(
            "expected x86_64 e_machine=0x003E, got 0x{e_machine:04X}"
        ));
    }
    Ok(data.len() as u64)
}
