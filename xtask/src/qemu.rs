use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum QemuMode {
    Run,
    Test,
}

#[derive(Debug)]
pub struct QemuOutcome {
    pub status_code: Option<i32>,
    pub serial_output: String,
    pub stderr_output: String,
    pub timed_out: bool,
}

pub fn find_qemu_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "qemu-system-x86_64.exe"
    } else {
        "qemu-system-x86_64"
    };

    if let Some(override_path) = env::var_os("TSUNDOKU_QEMU") {
        let p = PathBuf::from(override_path);
        if p.is_file() {
            return Some(p);
        }
        let nested = p.join(bin_name);
        if nested.is_file() {
            return Some(nested);
        }
    }

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if cfg!(windows) {
        let mut candidates = vec![
            PathBuf::from(r"C:\Program Files\qemu").join(bin_name),
            PathBuf::from(r"D:\Programs\qemu").join(bin_name),
            PathBuf::from(r"D:\Tools\qemu").join(bin_name),
        ];
        if let Some(local_app_data) = env::var_os("LOCALAPPDATA") {
            candidates.push(
                PathBuf::from(local_app_data)
                    .join("Programs")
                    .join("qemu")
                    .join(bin_name),
            );
        }
        if let Some(user_profile) = env::var_os("USERPROFILE") {
            candidates.push(
                PathBuf::from(user_profile)
                    .join("scoop")
                    .join("apps")
                    .join("qemu")
                    .join("current")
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

pub fn find_ovmf_firmware(qemu_bin: Option<&Path>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(override_path) = env::var_os("TSUNDOKU_OVMF") {
        candidates.push(PathBuf::from(override_path));
    }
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

pub fn run_qemu(
    root: &Path,
    esp_dir: &Path,
    bunko_img: Option<&Path>,
    mode: QemuMode,
    timeout: Duration,
) -> Result<QemuOutcome, String> {
    let qemu_bin = find_qemu_binary()
        .ok_or_else(|| "qemu-system-x86_64 not found (run `cargo xtask check-env --require-qemu`)".to_string())?;
    let ovmf_fd = find_ovmf_firmware(Some(&qemu_bin))
        .ok_or_else(|| "OVMF firmware (edk2-x86_64-code.fd) not found".to_string())?;

    let esp_rel = esp_dir
        .strip_prefix(root)
        .unwrap_or(esp_dir)
        .to_string_lossy()
        .replace('\\', "/");

    let start = Instant::now();
    let outcome = run_qemu_with_cpu(
        root,
        &qemu_bin,
        &ovmf_fd,
        &esp_rel,
        bunko_img,
        "max",
        mode,
        timeout,
    )?;

    if !outcome.timed_out
        && start.elapsed() < Duration::from_secs(2)
        && outcome.status_code != Some(0)
        && outcome.status_code != Some(33)
        && outcome.status_code != Some(35)
        && (outcome.stderr_output.contains("CPU") || outcome.stderr_output.contains("max"))
    {
        return run_qemu_with_cpu(
            root,
            &qemu_bin,
            &ovmf_fd,
            &esp_rel,
            bunko_img,
            "qemu64,+apic",
            mode,
            timeout,
        );
    }

    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn run_qemu_with_cpu(
    root: &Path,
    qemu_bin: &Path,
    ovmf_fd: &Path,
    esp_rel: &str,
    bunko_img: Option<&Path>,
    cpu_model: &str,
    mode: QemuMode,
    timeout: Duration,
) -> Result<QemuOutcome, String> {
    let mut cmd = Command::new(qemu_bin);
    cmd.current_dir(root)
        .arg("-machine")
        .arg("q35")
        .arg("-cpu")
        .arg(cpu_model)
        .arg("-smp")
        .arg("2")
        .arg("-m")
        .arg("256M")
        .arg("-drive")
        .arg(format!(
            "if=pflash,format=raw,readonly=on,file={}",
            ovmf_fd.display()
        ))
        .arg("-drive")
        .arg(format!("format=raw,if=virtio,readonly=on,file=fat:ro:{esp_rel}"))
        .arg("-serial")
        .arg("stdio")
        .arg("-device")
        .arg("isa-debug-exit,iobase=0xf4,iosize=0x04")
        .arg("-netdev")
        .arg("user,id=net0")
        .arg("-device")
        .arg("virtio-net-pci,netdev=net0,disable-modern=on")
        .arg("-no-reboot");

    if let Some(img) = bunko_img {
        let img_rel = img
            .strip_prefix(root)
            .unwrap_or(img)
            .to_string_lossy()
            .replace('\\', "/");
        cmd.arg("-drive")
            .arg(format!("file={img_rel},format=raw,if=none,id=bunkodisk"))
            .arg("-device")
            .arg("virtio-blk-pci,drive=bunkodisk,disable-modern=on");
    }

    if mode == QemuMode::Test {
        cmd.arg("-display")
            .arg("none")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", qemu_bin.display()))?;

        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let out_handle = thread::spawn(move || read_all(stdout));
        let err_handle = thread::spawn(move || read_all(stderr));

        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        break child
                            .wait()
                            .map_err(|e| format!("failed waiting on killed QEMU: {e}"))?;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(format!("failed polling QEMU process: {e}")),
            }
        };

        let serial_bytes = out_handle.join().unwrap_or_default();
        let stderr_bytes = err_handle.join().unwrap_or_default();

        Ok(QemuOutcome {
            status_code: status.code(),
            serial_output: String::from_utf8_lossy(&serial_bytes).into_owned(),
            stderr_output: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            timed_out,
        })
    } else {
        cmd.arg("-display").arg("gtk,zoom-to-fit=on");
        let status = cmd
            .status()
            .map_err(|e| format!("failed to run {}: {e}", qemu_bin.display()))?;

        Ok(QemuOutcome {
            status_code: status.code(),
            serial_output: String::new(),
            stderr_output: String::new(),
            timed_out: false,
        })
    }
}

fn read_all<R: Read>(mut reader: R) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    buf
}
