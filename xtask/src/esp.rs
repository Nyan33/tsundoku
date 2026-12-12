use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

pub fn stage_esp(
    root: &Path,
    kernel_path: &Path,
    limine_efi: &Path,
    modules: &[(&str, PathBuf)],
) -> Result<PathBuf, String> {
    let esp_dir = root.join("target").join("esp");
    let efi_boot_dir = esp_dir.join("EFI").join("BOOT");
    let boot_dir = esp_dir.join("boot");

    if boot_dir.exists() {
        let _ = fs::remove_dir_all(&boot_dir);
    }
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

    let mut limine_conf = String::from(
        "timeout: 0\n\
         serial: yes\n\n\
         /Tsundoku OS\n\
         \x20\x20\x20\x20protocol: limine\n\
         \x20\x20\x20\x20path: boot():/boot/tsundoku-kernel\n",
    );

    for (name, src_path) in modules {
        let dst_mod = boot_dir.join(name);
        fs::copy(src_path, &dst_mod).map_err(|e| {
            format!(
                "failed to copy module {} -> {}: {e}",
                src_path.display(),
                dst_mod.display()
            )
        })?;
        let _ = writeln!(limine_conf, "    module_path: boot():/boot/{name}");
    }

    let conf_path = esp_dir.join("limine.conf");
    fs::write(&conf_path, limine_conf)
        .map_err(|e| format!("failed to write {}: {e}", conf_path.display()))?;

    Ok(esp_dir)
}
