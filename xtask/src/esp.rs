use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::limine_fetch::LimineIsoFiles;

fn build_limine_conf(timeout_secs: u32, modules: &[(&str, PathBuf)]) -> String {
    let mut limine_conf = format!(
        "timeout: {timeout_secs}\n\
         serial: yes\n\n\
         /Tsundoku OS\n\
         \x20\x20\x20\x20protocol: limine\n\
         \x20\x20\x20\x20path: boot():/boot/tsundoku-kernel\n"
    );

    for (name, _) in modules {
        let _ = writeln!(limine_conf, "    module_path: boot():/boot/{name}");
    }
    limine_conf
}

fn copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    fs::copy(src, dst)
        .map(|_| ())
        .map_err(|e| format!("failed to copy {} -> {}: {e}", src.display(), dst.display()))
}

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

    copy_file(limine_efi, &efi_boot_dir.join("BOOTX64.EFI"))?;
    copy_file(kernel_path, &boot_dir.join("tsundoku-kernel"))?;

    for (name, src_path) in modules {
        copy_file(src_path, &boot_dir.join(name))?;
    }

    let limine_conf = build_limine_conf(0, modules);
    let conf_path = esp_dir.join("limine.conf");
    fs::write(&conf_path, limine_conf)
        .map_err(|e| format!("failed to write {}: {e}", conf_path.display()))?;

    Ok(esp_dir)
}

pub fn stage_iso_root(
    root: &Path,
    kernel_path: &Path,
    limine: &LimineIsoFiles,
    modules: &[(&str, PathBuf)],
) -> Result<PathBuf, String> {
    let iso_root = root.join("target").join("iso_root");
    if iso_root.exists() {
        let _ = fs::remove_dir_all(&iso_root);
    }

    let efi_boot_dir = iso_root.join("EFI").join("BOOT");
    let boot_dir = iso_root.join("boot");
    let boot_limine_dir = boot_dir.join("limine");

    for dir in [&efi_boot_dir, &boot_dir, &boot_limine_dir] {
        fs::create_dir_all(dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    }

    copy_file(&limine.efi, &efi_boot_dir.join("BOOTX64.EFI"))?;
    copy_file(&limine.bios_sys, &boot_limine_dir.join("limine-bios.sys"))?;
    copy_file(&limine.bios_cd, &boot_limine_dir.join("limine-bios-cd.bin"))?;
    copy_file(&limine.uefi_cd, &boot_limine_dir.join("limine-uefi-cd.bin"))?;
    copy_file(kernel_path, &boot_dir.join("tsundoku-kernel"))?;

    for (name, src_path) in modules {
        copy_file(src_path, &boot_dir.join(name))?;
    }

    let limine_conf = build_limine_conf(2, modules);
    for conf_path in [
        iso_root.join("limine.conf"),
        boot_limine_dir.join("limine.conf"),
    ] {
        fs::write(&conf_path, &limine_conf)
            .map_err(|e| format!("failed to write {}: {e}", conf_path.display()))?;
    }

    Ok(iso_root)
}
