use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const LIMINE_BASE_URL: &str =
    "https://raw.githubusercontent.com/Limine-Bootloader/Limine/v9.x-binary";
const MIN_EFI_BYTES: usize = 64 * 1024;
const MIN_BIOS_BYTES: usize = 16 * 1024;

pub struct LimineIsoFiles {
    pub efi: PathBuf,
    pub bios_sys: PathBuf,
    pub bios_cd: PathBuf,
    pub uefi_cd: PathBuf,
}

pub fn ensure_limine_uefi(root: &Path) -> Result<PathBuf, String> {
    let limine_dir = root.join("target").join("limine");
    ensure_limine_file(&limine_dir, "BOOTX64.EFI", MIN_EFI_BYTES, true)
}

pub fn ensure_limine_iso_files(root: &Path) -> Result<LimineIsoFiles, String> {
    let limine_dir = root.join("target").join("limine");
    let efi = ensure_limine_file(&limine_dir, "BOOTX64.EFI", MIN_EFI_BYTES, true)?;
    let bios_sys = ensure_limine_file(&limine_dir, "limine-bios.sys", MIN_BIOS_BYTES, false)?;
    let bios_cd = ensure_limine_file(&limine_dir, "limine-bios-cd.bin", MIN_BIOS_BYTES, false)?;
    let uefi_cd = ensure_limine_file(&limine_dir, "limine-uefi-cd.bin", MIN_EFI_BYTES, false)?;
    Ok(LimineIsoFiles {
        efi,
        bios_sys,
        bios_cd,
        uefi_cd,
    })
}

fn ensure_limine_file(
    limine_dir: &Path,
    filename: &str,
    min_bytes: usize,
    require_pe: bool,
) -> Result<PathBuf, String> {
    let dst_path = limine_dir.join(filename);
    if is_valid_file(&dst_path, min_bytes, require_pe) {
        return Ok(dst_path);
    }

    fs::create_dir_all(limine_dir)
        .map_err(|e| format!("failed to create {}: {e}", limine_dir.display()))?;

    let tmp_path = limine_dir.join(format!("{filename}.part"));
    if tmp_path.exists() {
        let _ = fs::remove_file(&tmp_path);
    }

    let url = format!("{LIMINE_BASE_URL}/{filename}");
    println!("[INFO] Downloading Limine {filename} (v9.x-binary)...");
    download_file(&url, &tmp_path)?;

    if !is_valid_file(&tmp_path, min_bytes, require_pe) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("downloaded {filename} failed validation"));
    }

    if dst_path.exists() {
        fs::remove_file(&dst_path)
            .map_err(|e| format!("failed to replace {}: {e}", dst_path.display()))?;
    }
    fs::rename(&tmp_path, &dst_path)
        .map_err(|e| format!("failed to finalize {}: {e}", dst_path.display()))?;

    println!("[OK] Cached Limine binary at {}", dst_path.display());
    Ok(dst_path)
}

fn is_valid_file(path: &Path, min_bytes: usize, require_pe: bool) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    if bytes.len() < min_bytes {
        return false;
    }
    !require_pe || bytes.starts_with(b"MZ")
}

fn download_file(url: &str, dest: &Path) -> Result<(), String> {
    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    if let Ok(out) = Command::new(curl_bin)
        .arg("-fsSL")
        .arg("-L")
        .arg("-o")
        .arg(dest)
        .arg(url)
        .output()
        && out.status.success()
    {
        return Ok(());
    }

    if cfg!(windows) {
        let dest_escaped = dest.to_string_lossy().replace('\'', "''");
        let url_escaped = url.replace('\'', "''");
        let script = format!(
            "$ProgressPreference = 'SilentlyContinue'; \
             Invoke-WebRequest -UseBasicParsing -Uri '{url_escaped}' -OutFile '{dest_escaped}'"
        );
        let out = Command::new("powershell")
            .arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-Command")
            .arg(script)
            .output()
            .map_err(|e| format!("failed to invoke powershell downloader: {e}"))?;

        if out.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("PowerShell download failed: {stderr}"));
    }

    Err(format!("failed to download {url} via curl"))
}
