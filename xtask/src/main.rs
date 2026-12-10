use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const TARGET_TRIPLE: &str = "x86_64-unknown-none";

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
         \tcargo xtask check-env [--require-qemu]   Verify Rust toolchain, target, and QEMU/OVMF\n\
         \tcargo xtask build-kernel [--release]     Build tsundoku-kernel ELF64 for {TARGET_TRIPLE}"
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

fn find_qemu_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "qemu-system-x86_64.exe"
    } else {
        "qemu-system-x86_64"
    };

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if cfg!(windows) {
        let mut candidates = vec![PathBuf::from(r"C:\Program Files\qemu").join(bin_name)];
        if let Some(local_app_data) = env::var_os("LOCALAPPDATA") {
            candidates.push(
                PathBuf::from(local_app_data)
                    .join("Programs")
                    .join("qemu")
                    .join(bin_name),
            );
        }
        for candidate in candidates {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn find_ovmf_firmware(qemu_bin: Option<&Path>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(bin) = qemu_bin
        && let Some(bin_dir) = bin.parent()
    {
        candidates.push(bin_dir.join("share").join("edk2-x86_64-code.fd"));
        candidates.push(bin_dir.join("../share/qemu/edk2-x86_64-code.fd"));
    }

    if !cfg!(windows) {
        candidates.push(PathBuf::from("/usr/share/OVMF/OVMF_CODE.fd"));
        candidates.push(PathBuf::from("/usr/share/OVMF/OVMF_CODE_4M.fd"));
        candidates.push(PathBuf::from("/usr/share/edk2/ovmf/OVMF_CODE.fd"));
    }

    candidates.into_iter().find(|p| p.is_file())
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

fn cmd_build_kernel(args: &[String]) -> ExitCode {
    let release = args.iter().any(|a| a == "--release");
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

    if release {
        cmd.arg("--release");
    }

    cmd.env(
        "RUSTFLAGS",
        "-C code-model=kernel -C relocation-model=static",
    );

    let status = match cmd.status() {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Failed to execute cargo build: {err}");
            return ExitCode::FAILURE;
        }
    };

    if !status.success() {
        return ExitCode::FAILURE;
    }

    let profile = if release { "release" } else { "debug" };
    let kernel_path = root
        .join("target")
        .join(TARGET_TRIPLE)
        .join(profile)
        .join("tsundoku-kernel");

    match verify_elf64_x86_64(&kernel_path) {
        Ok(size) => {
            println!(
                "[OK] Built higher-half ELF64 kernel: {} ({size} bytes)",
                kernel_path.display()
            );
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("[FAIL] Kernel artifact verification failed: {msg}");
            ExitCode::FAILURE
        }
    }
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
        return Err(format!("expected x86_64 e_machine=0x003E, got 0x{e_machine:04X}"));
    }
    Ok(data.len() as u64)
}
