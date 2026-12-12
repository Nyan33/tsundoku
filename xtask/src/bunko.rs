//! Host-side BunkoFS v1 disk image generator (`cargo xtask mkfs-bunko`) and verifier.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use tsundoku_bunkofs::{BLOCK_SIZE, BlockDevice, BunkoError, BunkoFs, SubtreeCap, crc32c};

/// Host file-backed 4 KiB-block device implementing [`BlockDevice`].
pub struct FileBlockDevice {
    file: File,
    total_blocks: u64,
}

impl FileBlockDevice {
    pub fn create(path: &Path, size_bytes: u64) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
        }
        let blocks = (size_bytes / BLOCK_SIZE as u64).max(64);
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("failed to create {}: {e}", path.display()))?;
        file.set_len(blocks * BLOCK_SIZE as u64)
            .map_err(|e| format!("failed to size {}: {e}", path.display()))?;
        Ok(Self {
            file,
            total_blocks: blocks,
        })
    }

    pub fn open_existing(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
        let len = file
            .metadata()
            .map_err(|e| format!("failed to stat {}: {e}", path.display()))?
            .len();
        Ok(Self {
            file,
            total_blocks: len / BLOCK_SIZE as u64,
        })
    }
}

impl BlockDevice for FileBlockDevice {
    fn total_blocks(&self) -> u64 {
        self.total_blocks
    }

    fn read_block(&mut self, lba: u64, buf: &mut [u8; BLOCK_SIZE]) -> Result<(), BunkoError> {
        if lba >= self.total_blocks {
            return Err(BunkoError::IoError);
        }
        self.file
            .seek(SeekFrom::Start(lba * BLOCK_SIZE as u64))
            .map_err(|_| BunkoError::IoError)?;
        self.file.read_exact(buf).map_err(|_| BunkoError::IoError)
    }

    fn write_block(&mut self, lba: u64, buf: &[u8; BLOCK_SIZE]) -> Result<(), BunkoError> {
        if lba >= self.total_blocks {
            return Err(BunkoError::IoError);
        }
        self.file
            .seek(SeekFrom::Start(lba * BLOCK_SIZE as u64))
            .map_err(|_| BunkoError::IoError)?;
        self.file.write_all(buf).map_err(|_| BunkoError::IoError)
    }

    fn flush(&mut self) -> Result<(), BunkoError> {
        self.file.sync_all().map_err(|_| BunkoError::IoError)
    }
}

/// Generates a populated BunkoFS v1 disk image (`bunko.img`) with initial configs and user files.
pub fn build_bunko_image(root: &Path, output: &Path, size_mb: u64) -> Result<PathBuf, String> {
    let size_bytes = size_mb.max(1) * 1024 * 1024;
    let dev = FileBlockDevice::create(output, size_bytes)?;
    let mut fs = BunkoFs::format(dev, 16, 1)
        .map_err(|e| format!("failed to format BunkoFS v1 image: {e:?}"))?;

    // Human-centric BunkoFS v2 layout:
    //   /home/user/{Documents,Scripts,Trash}  (user workspace + safe Trash/null bin)
    //   /system/configs, /configs             (system Satsu profiles)
    //   /apps, /tmp, /secret                  (apps, temp, capability isolation test)
    for dir in [
        "/configs",
        "/system",
        "/system/configs",
        "/apps",
        "/tmp",
        "/home",
        "/home/user",
        "/home/user/Documents",
        "/home/user/Scripts",
        "/home/user/Trash",
        "/home/guest",
        "/home/guest/Documents",
        "/home/guest/Scripts",
        "/home/guest/Trash",
        "/secret",
    ] {
        fs.mkdir(SubtreeCap::ROOT_RW, dir, 2)
            .map_err(|e| format!("mkdir {dir} failed: {e:?}"))?;
    }

    // Populate `/configs/boot.satsu.toml` and `/system/configs/boot.satsu.toml`.
    let boot_satsu_path = root.join("configs").join("boot.satsu.toml");
    if let Ok(bytes) = fs::read(&boot_satsu_path) {
        write_file_into(&mut fs, "/configs/boot.satsu.toml", &bytes, 10)?;
        write_file_into(&mut fs, "/system/configs/boot.satsu.toml", &bytes, 10)?;
    }

    // Populate user home files, Documents, Scripts, and `/secret/vault.txt`.
    write_file_into(
        &mut fs,
        "/home/user/welcome.txt",
        b"Welcome to Tsundoku OS BunkoFS v2 (64-bit capability-isolated storage)!\nTry 'tree', 'sysinfo', 'top', 'date', 'dmesg', 'fude notes.txt', or 'help'.\n",
        11,
    )?;
    write_file_into(
        &mut fs,
        "/home/user/notes.txt",
        b"Tsundoku OS Notes:\n- Hon: Ring 0 graph microkernel\n- Shisho: Patchbay supervisor\n- BunkoFS: 64-bit capability filesystem\n- Yomi: Graph-native shell\n",
        12,
    )?;
    write_file_into(
        &mut fs,
        "/home/user/Documents/guide.txt",
        b"Tsundoku OS Quick Guide:\n- rm <file> moves files safely into /Trash (use 'trash' and 'restore <file>')\n- top shows macOS-style Activity Monitor (QoS, RAM, CPU ticks, syscalls)\n- qos <node> <rt|ui|def|bg> changes live scheduler priority\n- pause/resume <node> puts any Ring 3 node into App Nap\n",
        12,
    )?;
    write_file_into(
        &mut fs,
        "/home/user/Scripts/demo.yomi",
        b"# Sample Yomi script in /Scripts\necho \"System date: $(date)\"\necho \"Files in /Documents:\"\nls /Documents\n",
        12,
    )?;
    write_file_into(
        &mut fs,
        "/home/user/test.yomi",
        b"# Yomi M6 automated verification script\nmkdir demo\nNAME=tsundoku\necho \"hello $NAME\" > demo/hello.txt\necho \"second line\" >> demo/hello.txt\ncat demo/hello.txt | grep tsundoku\n",
        13,
    )?;
    write_file_into(
        &mut fs,
        "/home/guest/readme.txt",
        b"Welcome, guest! You have a standard (non-admin) capability profile.\nTry 'fastfetch', 'top', 'tree', 'whoami', 'id', or 'su user tsundoku' for admin access.\n",
        14,
    )?;
    let users_db = tsundoku_yomi::UserDb::default_seed().serialize();
    write_file_into(&mut fs, "/home/.users.db", users_db.as_bytes(), 14)?;
    let net_conf = tsundoku_nmtui::NetConfig::default().serialize();
    write_file_into(&mut fs, "/home/.net.conf", net_conf.as_bytes(), 14)?;
    write_file_into(
        &mut fs,
        "/secret/vault.txt",
        b"TOP_SECRET_OUTSIDE_USER_SUBTREE\n",
        14,
    )?;

    fs.sync()
        .map_err(|e| format!("BunkoFS sync failed: {e:?}"))?;
    Ok(output.to_path_buf())
}

fn write_file_into<D: BlockDevice>(
    fs: &mut BunkoFs<D>,
    path: &str,
    data: &[u8],
    now_ns: u64,
) -> Result<(), String> {
    let (id, _) = fs
        .open(SubtreeCap::ROOT_RW, path, true, true, now_ns)
        .map_err(|e| format!("open {path} failed: {e:?}"))?;
    fs.write_inode_bytes(id, 0, data, now_ns)
        .map_err(|e| format!("write {path} failed: {e:?}"))?;
    Ok(())
}

/// Opens an existing BunkoFS disk image on the host and verifies a persisted file's size and CRC32C.
#[allow(dead_code)]
pub fn verify_image_file(
    image_path: &Path,
    path: &str,
    expected_size: u64,
    expected_crc32c: u32,
) -> Result<(), String> {
    let dev = FileBlockDevice::open_existing(image_path)?;
    let mut fs =
        BunkoFs::mount(dev).map_err(|e| format!("failed to mount {}: {e:?}", image_path.display()))?;
    let st = fs
        .stat(SubtreeCap::ROOT_RW, path)
        .map_err(|e| format!("stat {path} failed: {e:?}"))?;
    if st.size != expected_size {
        return Err(format!(
            "persisted {path} size mismatch: expected {expected_size}, got {}",
            st.size
        ));
    }
    let mut buf = vec![0u8; st.size as usize];
    let n = fs
        .read_inode_bytes(st.inode_id, 0, &mut buf)
        .map_err(|e| format!("read {path} failed: {e:?}"))?;
    if n as u64 != expected_size {
        return Err(format!("short read on {path}: {n} != {expected_size}"));
    }
    let actual_crc = crc32c(&buf);
    if actual_crc != expected_crc32c {
        return Err(format!(
            "persisted {path} CRC32C mismatch: expected 0x{expected_crc32c:08X}, got 0x{actual_crc:08X}"
        ));
    }
    Ok(())
}

/// Opens an existing BunkoFS disk image and verifies that `path` contains `expected_substring`.
pub fn verify_image_file_contains(
    image_path: &Path,
    path: &str,
    expected_substring: &str,
) -> Result<(), String> {
    let dev = FileBlockDevice::open_existing(image_path)?;
    let mut fs =
        BunkoFs::mount(dev).map_err(|e| format!("failed to mount {}: {e:?}", image_path.display()))?;
    let st = fs
        .stat(SubtreeCap::ROOT_RW, path)
        .map_err(|e| format!("stat {path} failed: {e:?}"))?;
    let mut buf = vec![0u8; st.size as usize];
    fs.read_inode_bytes(st.inode_id, 0, &mut buf)
        .map_err(|e| format!("read {path} failed: {e:?}"))?;
    let text = String::from_utf8_lossy(&buf);
    if !text.contains(expected_substring) {
        return Err(format!(
            "persisted {path} missing expected text '{expected_substring}' (got: {text:?})"
        ));
    }
    Ok(())
}
