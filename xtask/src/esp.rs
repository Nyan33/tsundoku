use std::fs;
use std::path::{Path, PathBuf};

const LIMINE_CONF: &str = "\
timeout: 0
serial: yes

/Tsundoku OS
    protocol: limine
    path: boot():/boot/tsundoku-kernel
";

pub fn stage_esp(root: &Path, kernel_path: &Path, limine_efi: &Path) -> Result<PathBuf, String> {
    let esp_dir = root.join("target").join("esp");
    let efi_boot_dir = esp_dir.join("EFI").join("BOOT");
    let boot_dir = esp_dir.join("boot");

    fs::create_dir_all(&efi_boot_dir)
        .map_err(|e| format!("failed to create {}: {e}", efi_boot_dir.display()))?;
    fs::create_dir_all(&boot_dir)
        .map_err(|e| format!("failed to create {}: {e}", boot_dir.display()))?;

    let dst_efi = efi_boot_dir.join("BOOTX64.EFI");
    fs::copy(limine_efi, &dst_efi).map_err(|e| {
        format!(
            "failed to copy {} -> {}: {e}",
            limine_efi.display(),
            dst_efi.display()
        )
    })?;

    let dst_kernel = boot_dir.join("tsundoku-kernel");
    fs::copy(kernel_path, &dst_kernel).map_err(|e| {
        format!(
            "failed to copy {} -> {}: {e}",
            kernel_path.display(),
            dst_kernel.display()
        )
    })?;

    let conf_path = esp_dir.join("limine.conf");
    fs::write(&conf_path, LIMINE_CONF)
        .map_err(|e| format!("failed to write {}: {e}", conf_path.display()))?;

    Ok(esp_dir)
}
