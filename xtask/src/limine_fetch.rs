use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const LIMINE_EFI_URL: &str =
    "https://raw.githubusercontent.com/Limine-Bootloader/Limine/v9.x-binary/BOOTX64.EFI";
const MIN_EFI_BYTES: usize = 64 * 1024;

pub fn ensure_limine_uefi(root: &Path) -> Result<PathBuf, String> {
    let limine_dir = root.join("target").join("limine");
    let efi_path = limine_dir.join("BOOTX64.EFI");

    if is_valid_pe_efi(&efi_path) {
        return Ok(efi_path);
    }

    fs::create_dir_all(&limine_dir)
        .map_err(|e| format!("failed to create {}: {e}", limine_dir.display()))?;

    let tmp_path = limine_dir.join("BOOTX64.EFI.part");
    if tmp_path.exists() {
        let _ = fs::remove_file(&tmp_path);
    }

    println!("[INFO] Downloading Limine BOOTX64.EFI (v9.x-binary)...");
    download_file(LIMINE_EFI_URL, &tmp_path)?;

    if !is_valid_pe_efi(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err("downloaded BOOTX64.EFI failed PE header validation".to_string());
    }

    if efi_path.exists() {
        fs::remove_file(&efi_path)
            .map_err(|e| format!("failed to replace {}: {e}", efi_path.display()))?;
    }
    fs::rename(&tmp_path, &efi_path)
        .map_err(|e| format!("failed to finalize {}: {e}", efi_path.display()))?;

    println!("[OK] Cached Limine UEFI binary at {}", efi_path.display());
    Ok(efi_path)
}

fn is_valid_pe_efi(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    bytes.len() >= MIN_EFI_BYTES && bytes.starts_with(b"MZ")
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
