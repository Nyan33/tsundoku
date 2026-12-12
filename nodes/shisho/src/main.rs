#![no_std]
#![no_main]

//! Shisho (司書 — Librarian): Ring 3 Patchbay Graph Supervisor.
//!
//! - Parses `configs/boot.satsu.toml` mapped read-only by `Hon`.
//! - Spawns nodes, enforces capabilities, creates typed `PortRing`s, and wires the graph via
//!   `schema::CONTROL_V1` + `sys_sync`.
//! - Implements the 5-phase Hot-Swap protocol (`Pause -> Spawn -> Destroy -> Rewire -> Resume`).
//! - In QEMU `self-test` mode, orchestrates the M4 Hot-Swap (100 seqs) and Kagami Wiretap/Replay
//!   (20 `KeyEvent`s) integration tests.

use core::panic::PanicInfo;

use tsundoku_bunkofs::crc32c;
use tsundoku_node::{
    AbiError, ControlPage, ControlPageClient, FsDeltaEvent, FsDeltaKind, FsRpcOp, FsRpcPageMeta,
    FsRpcReply, FsRpcRequest, KeyEventPayload, KeyModifiers, MsgFlags, MsgSlot, NodeId, NodeQos,
    OwnedPagePool, OwnedPageSpan, PAGE_SIZE, PagePerms, PciDeviceMeta, PortDirection, PortId,
    PortState, RingReader, RingWriter, SchemaId, ShishoControlCmd, ShishoControlReply,
    SpawnCapFlags, SyncFlags, WaitMask, schema, send_pages, sys_debug_log,
};
use tsundoku_satsu::{MAX_SATSU_NODES, RestartPolicy, WireSource, parse_satsu};

struct ControlClient {
    cmd_out: RingWriter,
    reply_in: RingReader,
}

impl ControlClient {
    fn call(&mut self, client: &ControlPageClient, cmd: ShishoControlCmd) -> Result<u64, AbiError> {
        let seq = self.cmd_out.next_seq();
        let slot = cmd.to_msg_slot(seq)?;
        self.cmd_out.try_push(slot)?;
        client.mark_notify(0);
        let reply_wait = WaitMask::bit(1).unwrap();
        let _ = client.sync(reply_wait, SyncFlags::WAIT_ANY, 1_000_000_000);

        loop {
            match self.reply_in.try_pop() {
                Ok(rslot) => {
                    let reply = ShishoControlReply::from_msg_slot(&rslot)
                        .ok_or(AbiError::SchemaMismatch)?;
                    if reply.req_seq != seq {
                        continue;
                    }
                    if reply.status == 0 {
                        return Ok(reply.value0);
                    }
                    return Err(
                        AbiError::decode_syscall_ret(i64::from(reply.status))
                            .err()
                            .unwrap_or(AbiError::InvalidArg),
                    );
                }
                Err(AbiError::WouldBlock) => {
                    let _ = client.sync(reply_wait, SyncFlags::WAIT_ANY, 50_000_000);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn spawn_node(
        &mut self,
        client: &ControlPageClient,
        binary: &str,
        caps: SpawnCapFlags,
    ) -> Result<NodeId, AbiError> {
        let cmd = ShishoControlCmd::spawn_node(binary, caps)?;
        Ok(NodeId(self.call(client, cmd)?))
    }

    fn destroy_node(&mut self, client: &ControlPageClient, node: NodeId) -> Result<(), AbiError> {
        self.call(client, ShishoControlCmd::destroy_node(node))?;
        Ok(())
    }

    fn create_port(
        &mut self,
        client: &ControlPageClient,
        schema_id: SchemaId,
        irq_gsi: Option<u32>,
    ) -> Result<PortId, AbiError> {
        Ok(PortId(
            self.call(client, ShishoControlCmd::create_port(schema_id, irq_gsi))?,
        ))
    }

    fn bind_port(
        &mut self,
        client: &ControlPageClient,
        port: PortId,
        node: NodeId,
        slot: u8,
        dir: PortDirection,
    ) -> Result<(), AbiError> {
        self.call(client, ShishoControlCmd::bind_port(port, node, slot, dir))?;
        Ok(())
    }

    fn set_port_state(
        &mut self,
        client: &ControlPageClient,
        port: PortId,
        state: PortState,
    ) -> Result<(), AbiError> {
        self.call(client, ShishoControlCmd::set_port_state(port, state))?;
        Ok(())
    }

    fn rewire_port(
        &mut self,
        client: &ControlPageClient,
        port: PortId,
        new_node: NodeId,
        new_slot: u8,
        dir: PortDirection,
    ) -> Result<(), AbiError> {
        self.call(
            client,
            ShishoControlCmd::rewire_port(port, new_node, new_slot, dir),
        )?;
        Ok(())
    }

    fn is_node_alive(&mut self, client: &ControlPageClient, node: NodeId) -> bool {
        self.call(client, ShishoControlCmd::query_node_status(node))
            .is_ok_and(|v| v != 0)
    }

    fn call_pair(
        &mut self,
        client: &ControlPageClient,
        cmd: ShishoControlCmd,
    ) -> Result<(u64, u64), AbiError> {
        let seq = self.cmd_out.next_seq();
        let slot = cmd.to_msg_slot(seq)?;
        loop {
            match self.cmd_out.try_push(slot) {
                Ok(()) => break,
                Err(AbiError::BufferFull) => {
                    client.mark_notify(0);
                    let _ = client.flush_notifications();
                    core::hint::spin_loop();
                }
                Err(e) => return Err(e),
            }
        }
        client.mark_notify(0);
        let _ = client.flush_notifications();

        let wait_reply = WaitMask::bit(1).unwrap();
        loop {
            if let Ok(rslot) = self.reply_in.try_pop()
                && let Some(reply) = ShishoControlReply::from_msg_slot(&rslot)
            {
                if reply.status == 0 {
                    return Ok((reply.value0, reply.value1));
                }
                return Err(AbiError::InvalidArg);
            }
            let _ = client.sync(wait_reply, SyncFlags::WAIT_ANY, 20_000_000);
        }
    }

    fn shutdown(&mut self, client: &ControlPageClient) {
        let _ = self.call(client, ShishoControlCmd::shutdown());
    }

    fn query_sysinfo(&mut self, client: &ControlPageClient, kind: u32) -> (u64, u64) {
        self.call_pair(client, ShishoControlCmd::query_sysinfo(kind))
            .unwrap_or((0, 0))
    }

    fn read_kernel_log(&mut self, client: &ControlPageClient, offset: u32) -> ([u8; 8], usize, usize) {
        let (packed, meta) = self
            .call_pair(client, ShishoControlCmd::read_kernel_log(offset))
            .unwrap_or((0, 0));
        let n = (meta & 0xFFFF_FFFF) as usize;
        let total = (meta >> 32) as usize;
        (packed.to_le_bytes(), n.min(8), total)
    }

    fn get_entropy(&mut self, client: &ControlPageClient) -> (u64, u64) {
        self.call_pair(client, ShishoControlCmd::get_entropy())
            .unwrap_or((0, 0))
    }

    fn set_node_qos(
        &mut self,
        client: &ControlPageClient,
        node: NodeId,
        qos: NodeQos,
    ) -> Result<(), AbiError> {
        self.call(client, ShishoControlCmd::set_node_qos(node, qos))?;
        Ok(())
    }

    fn set_node_paused(
        &mut self,
        client: &ControlPageClient,
        node: NodeId,
        paused: bool,
    ) -> Result<(), AbiError> {
        self.call(client, ShishoControlCmd::set_node_paused(node, paused))?;
        Ok(())
    }

    /// Returns `(cpu_ticks, syscalls, owned_pages, qos, state_code)`.
    fn query_node_stats(
        &mut self,
        client: &ControlPageClient,
        node: NodeId,
    ) -> Option<(u64, u64, u64, NodeQos, u8)> {
        let (v0, v1) = self
            .call_pair(client, ShishoControlCmd::query_node_stats(node))
            .ok()?;
        let cpu_ticks = v0 & 0xFFFF_FFFF;
        let syscalls = v0 >> 32;
        let owned_pages = v1 & 0xFFFF_FFFF;
        let qos = NodeQos::from_u8(((v1 >> 32) & 0xFF) as u8).unwrap_or(NodeQos::Default);
        let state_code = ((v1 >> 40) & 0xFF) as u8;
        Some((cpu_ticks, syscalls, owned_pages, qos, state_code))
    }
}

/// 5-phase live Hot-Swap self-test:
/// Streams `seq = 1..=100` through `kagami_old`, pauses at `seq = 50`, swaps to `kagami_new`
/// without recreating producer/consumer ports, resumes, and verifies all 100 messages arrive in order.
fn run_hotswap_selftest(client: &ControlPageClient, ctrl: &mut ControlClient) {
    let self_id = client.node_id();
    let mid_old = ctrl
        .spawn_node(client, "kagami", SpawnCapFlags::empty())
        .expect("spawn kagami_old for hotswap");

    let in_port = ctrl
        .create_port(client, schema::CONSOLE_TEXT_V1, None)
        .expect("create hotswap in_port");
    let out_port = ctrl
        .create_port(client, schema::CONSOLE_TEXT_V1, None)
        .expect("create hotswap out_port");

    ctrl.bind_port(client, in_port, self_id, 2, PortDirection::Output)
        .expect("bind shisho[2] -> in_port");
    ctrl.bind_port(client, in_port, mid_old, 0, PortDirection::Input)
        .expect("bind in_port -> kagami_old[0]");
    ctrl.bind_port(client, out_port, mid_old, 1, PortDirection::Output)
        .expect("bind kagami_old[1] -> out_port");
    ctrl.bind_port(client, out_port, self_id, 3, PortDirection::Input)
        .expect("bind out_port -> shisho[3]");

    let mut gen_out = client.open_writer(2).expect("open hotswap writer slot 2");
    let mut sink_in = client.open_reader(3).expect("open hotswap reader slot 3");
    let sink_wait = WaitMask::bit(3).unwrap();

    // Send & verify first half: seq 1..=50 through `kagami_old`.
    for seq in 1..=50u32 {
        let payload = seq.to_le_bytes();
        let msg = MsgSlot::inline(schema::CONSOLE_TEXT_V1, seq, &payload).unwrap();
        while gen_out.try_push(msg) == Err(AbiError::BufferFull) {
            client.mark_notify(2);
            let _ = client.sync(sink_wait, SyncFlags::WAIT_ANY, 10_000_000);
        }
    }
    client.mark_notify(2);
    let _ = client.flush_notifications();

    let mut received = 0u32;
    while received < 50 {
        match sink_in.try_pop() {
            Ok(slot) => {
                received += 1;
                assert_eq!(slot.seq, received, "hotswap pre-swap seq mismatch");
            }
            Err(AbiError::WouldBlock) => {
                let _ = client.sync(sink_wait, SyncFlags::WAIT_ANY, 20_000_000);
            }
            Err(_) => panic!("unexpected error draining pre-swap stream"),
        }
    }

    // === 5-Phase Live Hot-Swap Protocol at seq = 50 ===
    // Phase 1: Pause both ports so producer/consumer don't crash.
    ctrl.set_port_state(client, in_port, PortState::Paused)
        .expect("hotswap phase 1 pause in");
    ctrl.set_port_state(client, out_port, PortState::Paused)
        .expect("hotswap phase 1 pause out");
    // Phase 2: Spawn replacement node `kagami_new`.
    let mid_new = ctrl
        .spawn_node(client, "kagami", SpawnCapFlags::empty())
        .expect("hotswap phase 2 spawn kagami_new");
    // Phase 3: Terminate old node (crash / replacement boundary).
    ctrl.destroy_node(client, mid_old)
        .expect("hotswap phase 3 destroy kagami_old");
    // Phase 4: Rewire existing rings onto `kagami_new`.
    ctrl.rewire_port(client, in_port, mid_new, 0, PortDirection::Input)
        .expect("hotswap phase 4 rewire in");
    ctrl.rewire_port(client, out_port, mid_new, 1, PortDirection::Output)
        .expect("hotswap phase 4 rewire out");
    // Phase 5: Resume both ports.
    ctrl.set_port_state(client, in_port, PortState::Active)
        .expect("hotswap phase 5 resume in");
    ctrl.set_port_state(client, out_port, PortState::Active)
        .expect("hotswap phase 5 resume out");

    // Send & verify second half: seq 51..=100 through `kagami_new`.
    for seq in 51..=100u32 {
        let payload = seq.to_le_bytes();
        let msg = MsgSlot::inline(schema::CONSOLE_TEXT_V1, seq, &payload).unwrap();
        while gen_out.try_push(msg) == Err(AbiError::BufferFull) {
            client.mark_notify(2);
            let _ = client.sync(sink_wait, SyncFlags::WAIT_ANY, 10_000_000);
        }
    }
    client.mark_notify(2);
    let _ = client.flush_notifications();

    while received < 100 {
        match sink_in.try_pop() {
            Ok(slot) => {
                received += 1;
                assert_eq!(slot.seq, received, "hotswap post-swap seq mismatch");
            }
            Err(AbiError::WouldBlock) | Err(AbiError::PortPaused) => {
                let _ = client.sync(sink_wait, SyncFlags::WAIT_ANY, 20_000_000);
            }
            Err(_) => panic!("unexpected error draining post-swap stream"),
        }
    }

    let _ = ctrl.destroy_node(client, mid_new);
    sys_debug_log("M4_HOTSWAP_100_OK");
}

/// Kagami Wiretap (Tee) + Deterministic Replay self-test:
/// Sends 20 unique `KeyEvent`s through `Kagami`, verifies 1:1 live forwarding AND
/// bit-for-bit identical deterministic replay of all 20 events.
fn run_kagami_selftest(client: &ControlPageClient, ctrl: &mut ControlClient) {
    let self_id = client.node_id();
    let kagami = ctrl
        .spawn_node(client, "kagami", SpawnCapFlags::empty())
        .expect("spawn kagami inspector");

    let tap_in = ctrl
        .create_port(client, schema::KEY_EVENT_V1, None)
        .expect("create tap_in");
    let tap_out = ctrl
        .create_port(client, schema::KEY_EVENT_V1, None)
        .expect("create tap_out");
    let replay_out = ctrl
        .create_port(client, schema::KEY_EVENT_V1, None)
        .expect("create replay_out");

    ctrl.bind_port(client, tap_in, self_id, 4, PortDirection::Output)
        .expect("bind shisho[4] -> tap_in");
    ctrl.bind_port(client, tap_in, kagami, 0, PortDirection::Input)
        .expect("bind tap_in -> kagami[0]");
    ctrl.bind_port(client, tap_out, kagami, 1, PortDirection::Output)
        .expect("bind kagami[1] -> tap_out");
    ctrl.bind_port(client, tap_out, self_id, 5, PortDirection::Input)
        .expect("bind tap_out -> shisho[5]");
    ctrl.bind_port(client, replay_out, kagami, 2, PortDirection::Output)
        .expect("bind kagami[2] -> replay_out");
    ctrl.bind_port(client, replay_out, self_id, 6, PortDirection::Input)
        .expect("bind replay_out -> shisho[6]");

    let mut src_out = client.open_writer(4).expect("open tap src writer");
    let mut live_in = client.open_reader(5).expect("open tap live reader");
    let mut replay_in = client.open_reader(6).expect("open tap replay reader");
    let wait_both = WaitMask::bit(5).unwrap().union(WaitMask::bit(6).unwrap());

    let mut expected = [MsgSlot::ZEROED; 20];
    for i in 0..20usize {
        let seq = (i as u32) + 1;
        let ev = KeyEventPayload {
            scancode: 0x10 + (i as u16),
            modifiers: if i % 2 == 0 {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::empty()
            },
            codepoint: ('a' as u32) + (i as u32),
            pressed: 1,
            _reserved: [0; 7],
        };
        let mut slot = ev.to_msg_slot(seq).unwrap();
        if i == 19 {
            slot.flags |= MsgFlags::END_OF_STREAM;
        }
        expected[i] = slot;
        src_out.try_push(slot).expect("push kagami test KeyEvent");
    }
    client.mark_notify(4);
    let _ = client.flush_notifications();

    let mut live_count = 0usize;
    let mut replay_count = 0usize;
    while live_count < 20 || replay_count < 20 {
        while live_count < 20 {
            match live_in.try_pop() {
                Ok(slot) => {
                    assert_eq!(slot, expected[live_count], "kagami live wiretap mismatch");
                    live_count += 1;
                }
                Err(AbiError::WouldBlock) => break,
                Err(_) => panic!("kagami live reader error"),
            }
        }
        while replay_count < 20 {
            match replay_in.try_pop() {
                Ok(slot) => {
                    assert_eq!(
                        slot, expected[replay_count],
                        "kagami deterministic replay bit mismatch"
                    );
                    replay_count += 1;
                }
                Err(AbiError::WouldBlock) => break,
                Err(_) => panic!("kagami replay reader error"),
            }
        }
        if live_count < 20 || replay_count < 20 {
            let _ = client.sync(wait_both, SyncFlags::WAIT_ANY, 20_000_000);
        }
    }

    let _ = ctrl.destroy_node(client, kagami);
    sys_debug_log("M4_KAGAMI_REPLAY_20_OK");
}

fn send_fs_rpc(
    client: &ControlPageClient,
    out: &mut RingWriter,
    in_r: &mut RingReader,
    req: FsRpcRequest,
) -> FsRpcReply {
    let seq = out.next_seq();
    let slot = req.to_msg_slot(seq).expect("valid FsRpcRequest slot");
    loop {
        match out.try_push(slot) {
            Ok(()) => {
                client.mark_notify(7);
                let _ = client.flush_notifications();
                break;
            }
            Err(AbiError::BufferFull | AbiError::PortPaused) => {
                let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
            }
            Err(_) => panic!("FS_RPC_V1 send failed"),
        }
    }
    let wait = WaitMask::bit(8).unwrap();
    loop {
        if let Ok(rslot) = in_r.try_pop()
            && let Some(rep) = FsRpcReply::from_msg_slot(&rslot)
        {
            return rep;
        }
        let _ = client.sync(wait, SyncFlags::WAIT_ANY, 20_000_000);
    }
}

fn wait_fs_page_reply(
    client: &ControlPageClient,
    in_r: &mut RingReader,
) -> (OwnedPageSpan, FsRpcPageMeta) {
    let wait = WaitMask::bit(8).unwrap();
    loop {
        if let Ok(rslot) = in_r.try_pop()
            && let Some(desc) = rslot.as_page_transfer()
        {
            let meta = FsRpcPageMeta::from_bytes(&desc.inline_meta);
            let span = OwnedPageSpan {
                vaddr: desc.dst_hint_vaddr,
                page_count: desc.page_count,
            };
            return (span, meta);
        }
        let _ = client.sync(wait, SyncFlags::WAIT_ANY, 20_000_000);
    }
}

/// M5 Storage & BunkoFS v1 end-to-end self-test:
/// 1. Enumerates PCI bus from Ring 3 (`pci-bus`) and verifies VirtIO-Blk discovery.
/// 2. Spawns `blk-virtio` (with `DmaCap` + BAR0 `IoPortCap`) and `bunko-fs`.
/// 3. Confines client port to `/home/user` (`SubtreeCap`), verifies `../../secret/vault.txt` is denied.
/// 4. Writes a 256 KiB (64-page) file via Zero-Copy `PAGE_TRANSFER`, flushes via `Sync`, and verifies
///    `FsDelta` (`Created` + `Modified`) notifications arrive on the watcher port.
/// 5. Restarts `bunko-fs` live (destroy -> spawn -> rewire), re-reads all 256 KiB via `PAGE_TRANSFER`,
///    and verifies exact CRC32C match across restart.
fn run_m5_storage_selftest(client: &ControlPageClient, ctrl: &mut ControlClient) {
    let self_id = client.node_id();

    // Step 1: Ring 3 PCI bus scan via `pci-bus` (`IoPortCap(0xCF8..=0xCFF)`).
    let pci_node = ctrl
        .spawn_node(client, "pci-bus", SpawnCapFlags::PCI_CONFIG)
        .expect("spawn pci-bus");
    let pci_port = ctrl
        .create_port(client, schema::PCI_BUS_V1, None)
        .expect("create PCI_BUS_V1 port");
    ctrl.bind_port(client, pci_port, pci_node, 0, PortDirection::Output)
        .expect("bind pci-bus[0]");
    ctrl.bind_port(client, pci_port, self_id, 10, PortDirection::Input)
        .expect("bind shisho[10] <- pci-bus");

    let mut pci_in = client.open_reader(10).expect("open PCI reader slot 10");
    let pci_wait = WaitMask::bit(10).unwrap();
    let mut found_virtio_blk = false;
    loop {
        match pci_in.try_pop() {
            Ok(slot) => {
                if slot.flags.contains(MsgFlags::END_OF_STREAM) {
                    break;
                }
                if let Some(dev) = PciDeviceMeta::from_msg_slot(&slot)
                    && dev.vendor_id == 0x1AF4
                    && dev.device_id == 0x1001
                {
                    found_virtio_blk = true;
                }
            }
            Err(AbiError::WouldBlock) => {
                let _ = client.sync(pci_wait, SyncFlags::WAIT_ANY, 20_000_000);
            }
            Err(_) => panic!("pci-bus reader error"),
        }
    }
    assert!(
        found_virtio_blk,
        "Ring 3 pci-bus must discover VirtIO-Blk PCI device"
    );
    let _ = ctrl.destroy_node(client, pci_node);
    sys_debug_log("M5_PCI_SCAN_OK");

    // Step 2: Spawn Ring 3 `blk-virtio` and `bunko-fs`, wire BLK_IO_V1 + FS_RPC_V1 + FS_DELTA_V1.
    let blk_node = ctrl
        .spawn_node(client, "blk-virtio", SpawnCapFlags::VIRTIO_BLK)
        .expect("spawn blk-virtio");
    let bunko_old = ctrl
        .spawn_node(client, "bunko-fs", SpawnCapFlags::empty())
        .expect("spawn bunko-fs");

    let blk_req_port = ctrl
        .create_port(client, schema::BLK_IO_V1, None)
        .expect("create blk_req_port");
    let blk_rep_port = ctrl
        .create_port(client, schema::BLK_IO_V1, None)
        .expect("create blk_rep_port");
    let fs_req_port = ctrl
        .create_port(client, schema::FS_RPC_V1, None)
        .expect("create fs_req_port");
    let fs_rep_port = ctrl
        .create_port(client, schema::FS_RPC_V1, None)
        .expect("create fs_rep_port");
    let fs_delta_port = ctrl
        .create_port(client, schema::FS_DELTA_V1, None)
        .expect("create fs_delta_port");

    ctrl.bind_port(client, blk_req_port, bunko_old, 0, PortDirection::Output)
        .expect("bunko[0] -> blk_req");
    ctrl.bind_port(client, blk_req_port, blk_node, 0, PortDirection::Input)
        .expect("blk_req -> blk-virtio[0]");
    ctrl.bind_port(client, blk_rep_port, blk_node, 1, PortDirection::Output)
        .expect("blk-virtio[1] -> blk_rep");
    ctrl.bind_port(client, blk_rep_port, bunko_old, 1, PortDirection::Input)
        .expect("blk_rep -> bunko[1]");

    ctrl.bind_port(client, fs_req_port, self_id, 7, PortDirection::Output)
        .expect("shisho[7] -> fs_req");
    ctrl.bind_port(client, fs_req_port, bunko_old, 2, PortDirection::Input)
        .expect("fs_req -> bunko[2]");
    ctrl.bind_port(client, fs_rep_port, bunko_old, 3, PortDirection::Output)
        .expect("bunko[3] -> fs_rep");
    ctrl.bind_port(client, fs_rep_port, self_id, 8, PortDirection::Input)
        .expect("fs_rep -> shisho[8]");
    ctrl.bind_port(client, fs_delta_port, bunko_old, 4, PortDirection::Output)
        .expect("bunko[4] -> fs_delta");
    ctrl.bind_port(client, fs_delta_port, self_id, 9, PortDirection::Input)
        .expect("fs_delta -> shisho[9]");

    let mut fs_out = client.open_writer(7).expect("open fs_out slot 7");
    let mut fs_in = client.open_reader(8).expect("open fs_in slot 8");
    let mut delta_in = client.open_reader(9).expect("open delta_in slot 9");

    // Step 3: Confine client port strictly to `/home/user` subtree capability.
    let mnt = send_fs_rpc(
        client,
        &mut fs_out,
        &mut fs_in,
        FsRpcRequest::new_path(1, FsRpcOp::MountSubtree, 0, 0, 0, "/home/user").unwrap(),
    );
    assert_eq!(mnt.status, 0, "MountSubtree(/home/user) failed");

    // Verify `../../secret/vault.txt` escape attempt is strictly denied!
    let escape = send_fs_rpc(
        client,
        &mut fs_out,
        &mut fs_in,
        FsRpcRequest::new_path(2, FsRpcOp::Open, 0, 0, 0, "../../secret/vault.txt").unwrap(),
    );
    assert_eq!(
        escape.status,
        -(AbiError::PermissionDenied as i32),
        "subtree escape must return PermissionDenied"
    );
    sys_debug_log("M5_SUBTREE_DENIED_OK");

    // Step 4: Create `bench256k.bin` and write 256 KiB (64 pages) in a single Zero-Copy PAGE_TRANSFER!
    let opened = send_fs_rpc(
        client,
        &mut fs_out,
        &mut fs_in,
        FsRpcRequest::new_path(
            3,
            FsRpcOp::Open,
            FsRpcRequest::FLAG_CREATE | FsRpcRequest::FLAG_TRUNCATE,
            0,
            0,
            "bench256k.bin",
        )
        .unwrap(),
    );
    assert_eq!(opened.status, 0, "open/create bench256k.bin failed");
    let file_inode = opened.inode_id as u32;

    let mut pool = OwnedPagePool::from_control_page(client).expect("shisho owned page arena");
    let mut span = pool.take_span(64).expect("64 pages (256 KiB) from arena");
    let expected_crc = unsafe {
        let bytes = span.as_mut_slice();
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = ((i * 37 + (i >> 8) * 13) & 0xFF) as u8;
        }
        crc32c(bytes)
    };

    let write_meta = FsRpcPageMeta {
        req_id: 4,
        op: FsRpcOp::Write as u16,
        status: 0,
        inode_id: file_inode,
        byte_len: (64 * PAGE_SIZE) as u32,
    };
    send_pages(
        client,
        &mut fs_out,
        7,
        schema::FS_RPC_V1,
        span,
        0,
        PagePerms::READ | PagePerms::WRITE,
        &write_meta.to_bytes(),
    )
    .expect("Zero-Copy 256 KiB Write PAGE_TRANSFER");

    let (returned_span, write_rep) = wait_fs_page_reply(client, &mut fs_in);
    assert_eq!(write_rep.status, 0, "256 KiB Zero-Copy write failed");
    assert_eq!(write_rep.byte_len, (64 * PAGE_SIZE) as u32);

    // Sync BunkoFS metadata + VirtIO-Blk flush to disk.
    let synced = send_fs_rpc(
        client,
        &mut fs_out,
        &mut fs_in,
        FsRpcRequest::new_path(5, FsRpcOp::Sync, 0, 0, 0, "").unwrap(),
    );
    assert_eq!(synced.status, 0, "BunkoFS Sync failed");

    // Verify `FsDelta` watcher received both `Created` and `Modified` events for `bench256k.bin`.
    let mut saw_created = false;
    let mut saw_modified = false;
    let delta_wait = WaitMask::bit(9).unwrap();
    for _ in 0..50 {
        while let Ok(dslot) = delta_in.try_pop() {
            if let Some(ev) = FsDeltaEvent::from_msg_slot(&dslot)
                && ev.name_str() == Some("bench256k.bin")
            {
                match FsDeltaKind::from_u16(ev.kind) {
                    Some(FsDeltaKind::Created) => saw_created = true,
                    Some(FsDeltaKind::Modified) => saw_modified = true,
                    _ => {}
                }
            }
        }
        if saw_created && saw_modified {
            break;
        }
        let _ = client.sync(delta_wait, SyncFlags::WAIT_ANY, 10_000_000);
    }
    assert!(
        saw_created && saw_modified,
        "FsDelta watcher missed Created/Modified events"
    );
    sys_debug_log("M5_FSDELTA_OK");

    // Step 5: Live restart of `bunko-fs` (destroy -> spawn -> rewire) to verify persistence from disk!
    for &p in &[
        blk_req_port,
        blk_rep_port,
        fs_req_port,
        fs_rep_port,
        fs_delta_port,
    ] {
        ctrl.set_port_state(client, p, PortState::Paused)
            .expect("pause storage port");
    }
    ctrl.destroy_node(client, bunko_old)
        .expect("destroy old bunko-fs");
    let bunko_new = ctrl
        .spawn_node(client, "bunko-fs", SpawnCapFlags::empty())
        .expect("spawn fresh bunko-fs");

    ctrl.rewire_port(client, blk_req_port, bunko_new, 0, PortDirection::Output)
        .expect("rewire blk_req -> bunko_new[0]");
    ctrl.rewire_port(client, blk_rep_port, bunko_new, 1, PortDirection::Input)
        .expect("rewire blk_rep -> bunko_new[1]");
    ctrl.rewire_port(client, fs_req_port, bunko_new, 2, PortDirection::Input)
        .expect("rewire fs_req -> bunko_new[2]");
    ctrl.rewire_port(client, fs_rep_port, bunko_new, 3, PortDirection::Output)
        .expect("rewire fs_rep -> bunko_new[3]");
    ctrl.rewire_port(client, fs_delta_port, bunko_new, 4, PortDirection::Output)
        .expect("rewire fs_delta -> bunko_new[4]");

    for &p in &[
        blk_req_port,
        blk_rep_port,
        fs_req_port,
        fs_rep_port,
        fs_delta_port,
    ] {
        ctrl.set_port_state(client, p, PortState::Active)
            .expect("resume storage port");
    }

    // Re-mount `/home/user`, open `bench256k.bin`, clear buffer, Zero-Copy Read 256 KiB, check CRC32C!
    let mnt2 = send_fs_rpc(
        client,
        &mut fs_out,
        &mut fs_in,
        FsRpcRequest::new_path(6, FsRpcOp::MountSubtree, 0, 0, 0, "/home/user").unwrap(),
    );
    assert_eq!(mnt2.status, 0, "re-MountSubtree(/home/user) failed");

    let open2 = send_fs_rpc(
        client,
        &mut fs_out,
        &mut fs_in,
        FsRpcRequest::new_path(7, FsRpcOp::Open, 0, 0, 0, "bench256k.bin").unwrap(),
    );
    assert_eq!(open2.status, 0, "re-open bench256k.bin failed");
    assert_eq!(open2.size, (64 * PAGE_SIZE) as u64);

    let mut read_span = returned_span;
    unsafe {
        read_span.as_mut_slice().fill(0);
    }

    let read_meta = FsRpcPageMeta {
        req_id: 8,
        op: FsRpcOp::Read as u16,
        status: 0,
        inode_id: open2.inode_id as u32,
        byte_len: (64 * PAGE_SIZE) as u32,
    };
    send_pages(
        client,
        &mut fs_out,
        7,
        schema::FS_RPC_V1,
        read_span,
        0,
        PagePerms::READ | PagePerms::WRITE,
        &read_meta.to_bytes(),
    )
    .expect("Zero-Copy 256 KiB Read PAGE_TRANSFER");

    let (verified_span, read_rep) = wait_fs_page_reply(client, &mut fs_in);
    assert_eq!(read_rep.status, 0, "256 KiB Zero-Copy read failed");
    assert_eq!(read_rep.byte_len, (64 * PAGE_SIZE) as u32);

    let actual_crc = unsafe { crc32c(verified_span.as_slice()) };
    assert_eq!(
        actual_crc, expected_crc,
        "256 KiB persisted file CRC32C mismatch after bunko-fs restart"
    );

    let _ = ctrl.destroy_node(client, bunko_new);
    let _ = ctrl.destroy_node(client, blk_node);
    sys_debug_log("M5_BUNKOFS_256K_OK");
}

#[derive(Copy, Clone)]
struct LiveNode {
    id: NodeId,
    name: [u8; 24],
    name_len: usize,
    binary: [u8; 24],
    bin_len: usize,
    subgraph: [u8; 16],
    sub_len: usize,
    caps: SpawnCapFlags,
    restart: RestartPolicy,
    restarts: u32,
    active: bool,
}

impl LiveNode {
    const EMPTY: Self = Self {
        id: NodeId(0),
        name: [0; 24],
        name_len: 0,
        binary: [0; 24],
        bin_len: 0,
        subgraph: [0; 16],
        sub_len: 0,
        caps: SpawnCapFlags::empty(),
        restart: RestartPolicy::Never,
        restarts: 0,
        active: false,
    };

    fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("")
    }

    fn sub_str(&self) -> &str {
        core::str::from_utf8(&self.subgraph[..self.sub_len]).unwrap_or("")
    }
}

#[derive(Copy, Clone)]
struct LiveWire {
    port_id: PortId,
    from_node: NodeId,
    from_slot: u8,
    to_node: NodeId,
    to_slot: u8,
    active: bool,
}

impl LiveWire {
    const EMPTY: Self = Self {
        port_id: PortId(0),
        from_node: NodeId(0),
        from_slot: 0,
        to_node: NodeId(0),
        to_slot: 0,
        active: false,
    };
}

struct GraphRegistry {
    nodes: [LiveNode; 24],
    wires: [LiveWire; 32],
    pci_scan_port: Option<PortId>,
}

impl GraphRegistry {
    const fn new() -> Self {
        Self {
            nodes: [LiveNode::EMPTY; 24],
            wires: [LiveWire::EMPTY; 32],
            pci_scan_port: None,
        }
    }

    fn add_node(&mut self, id: NodeId, name: &str, subgraph: &str) {
        self.add_node_full(id, name, name, subgraph, SpawnCapFlags::empty(), RestartPolicy::Never);
    }

    fn add_node_full(
        &mut self,
        id: NodeId,
        name: &str,
        binary: &str,
        subgraph: &str,
        caps: SpawnCapFlags,
        restart: RestartPolicy,
    ) {
        for slot in &mut self.nodes {
            if !slot.active {
                let nb = name.as_bytes();
                let nlen = nb.len().min(24);
                let bb = binary.as_bytes();
                let blen = bb.len().min(24);
                let sb = subgraph.as_bytes();
                let slen = sb.len().min(16);
                slot.id = id;
                slot.name[..nlen].copy_from_slice(&nb[..nlen]);
                slot.name_len = nlen;
                slot.binary[..blen].copy_from_slice(&bb[..blen]);
                slot.bin_len = blen;
                slot.subgraph[..slen].copy_from_slice(&sb[..slen]);
                slot.sub_len = slen;
                slot.caps = caps;
                slot.restart = restart;
                slot.restarts = 0;
                slot.active = true;
                return;
            }
        }
    }

    /// Re-spawns a dead node (launchd-style Watchdog) and transparently rewires all its ports.
    fn respawn_node(
        &mut self,
        client: &ControlPageClient,
        ctrl: &mut ControlClient,
        node_idx: usize,
    ) -> Option<NodeId> {
        let old_id = self.nodes[node_idx].id;
        let caps = self.nodes[node_idx].caps;
        let mut bin_copy = [0u8; 24];
        let blen = self.nodes[node_idx].bin_len;
        bin_copy[..blen].copy_from_slice(&self.nodes[node_idx].binary[..blen]);
        let bin_str = core::str::from_utf8(&bin_copy[..blen]).unwrap_or("");
        if bin_str.is_empty() {
            return None;
        }

        for w in &self.wires {
            if w.active && (w.from_node == old_id || w.to_node == old_id) {
                let _ = ctrl.set_port_state(client, w.port_id, PortState::Paused);
            }
        }
        let new_id = ctrl.spawn_node(client, bin_str, caps).ok()?;
        for w in &mut self.wires {
            if !w.active {
                continue;
            }
            if w.from_node == old_id {
                let _ = ctrl.rewire_port(client, w.port_id, new_id, w.from_slot, PortDirection::Output);
                w.from_node = new_id;
                let _ = ctrl.set_port_state(client, w.port_id, PortState::Active);
            }
            if w.to_node == old_id {
                let _ = ctrl.rewire_port(client, w.port_id, new_id, w.to_slot, PortDirection::Input);
                w.to_node = new_id;
                let _ = ctrl.set_port_state(client, w.port_id, PortState::Active);
            }
        }
        self.nodes[node_idx].id = new_id;
        self.nodes[node_idx].restarts = self.nodes[node_idx].restarts.saturating_add(1);
        Some(new_id)
    }

    /// Checks all managed nodes and auto-restarts any dead `Always` / `OnCrash` service.
    fn poll_watchdog(&mut self, client: &ControlPageClient, ctrl: &mut ControlClient) {
        let self_id = client.node_id();
        for idx in 0..self.nodes.len() {
            if !self.nodes[idx].active || self.nodes[idx].id == self_id {
                continue;
            }
            if matches!(
                self.nodes[idx].restart,
                RestartPolicy::Always | RestartPolicy::OnCrash
            ) && !ctrl.is_node_alive(client, self.nodes[idx].id)
            {
                let _ = self.respawn_node(client, ctrl, idx);
            }
        }
    }

    fn remove_node(&mut self, id: NodeId) {
        for slot in &mut self.nodes {
            if slot.active && slot.id == id {
                slot.active = false;
            }
        }
        for w in &mut self.wires {
            if w.active && (w.from_node == id || w.to_node == id) {
                w.active = false;
            }
        }
    }

    fn add_wire(&mut self, port_id: PortId, from_node: NodeId, from_slot: u8, to_node: NodeId, to_slot: u8) {
        for w in &mut self.wires {
            if !w.active {
                *w = LiveWire {
                    port_id,
                    from_node,
                    from_slot,
                    to_node,
                    to_slot,
                    active: true,
                };
                return;
            }
        }
    }

    fn find_node(&self, name: &str) -> Option<NodeId> {
        self.nodes
            .iter()
            .find(|n| n.active && n.name_str() == name)
            .map(|n| n.id)
    }

    fn name_of(&self, id: NodeId) -> &str {
        if id.0 == 0 {
            return "irq";
        }
        self.nodes
            .iter()
            .find(|n| n.active && n.id == id)
            .map_or("?", LiveNode::name_str)
    }
}

struct StrBuf {
    buf: [u8; 2048],
    len: usize,
}

impl StrBuf {
    const fn new() -> Self {
        Self {
            buf: [0; 2048],
            len: 0,
        }
    }

    fn push_str(&mut self, s: &str) {
        let b = s.as_bytes();
        let avail = self.buf.len().saturating_sub(self.len);
        let take = b.len().min(avail);
        self.buf[self.len..self.len + take].copy_from_slice(&b[..take]);
        self.len += take;
    }

    fn push_u64(&mut self, mut val: u64) {
        if val == 0 {
            self.push_str("0");
            return;
        }
        let mut tmp = [0u8; 20];
        let mut i = 20;
        while val > 0 && i > 0 {
            i -= 1;
            tmp[i] = b'0' + (val % 10) as u8;
            val /= 10;
        }
        if let Ok(s) = core::str::from_utf8(&tmp[i..20]) {
            self.push_str(s);
        }
    }

    fn push_hex(&mut self, val: u64, digits: usize) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for shift in (0..digits).rev() {
            let nib = ((val >> (shift * 4)) & 0xF) as usize;
            let ch = [HEX[nib]];
            if let Ok(s) = core::str::from_utf8(&ch) {
                self.push_str(s);
            }
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

fn pci_device_label(vendor: u16, device: u16, class: u8, subclass: u8) -> &'static str {
    match (vendor, device) {
        (0x8086, 0x29C0) => "Intel Q35 DRAM Host Bridge",
        (0x8086, 0x2918) => "Intel ICH9 LPC Interface",
        (0x8086, 0x2922) => "Intel ICH9 AHCI SATA",
        (0x8086, 0x2930) => "Intel ICH9 SMBus",
        (0x1234, 0x1111) => "QEMU Standard VGA (Bochs LFB)",
        (0x1AF4, 0x1001) => "Red Hat VirtIO-Blk (Legacy PCI)",
        (0x1AF4, 0x1042) => "Red Hat VirtIO-Blk (Modern PCI)",
        (0x1AF4, 0x1000) | (0x1AF4, 0x1041) => "Red Hat VirtIO-Net",
        (0x1AF4, 0x1050) => "Red Hat VirtIO-GPU",
        _ => match (class, subclass) {
            (0x01, _) => "Mass Storage Controller",
            (0x02, _) => "Network Controller",
            (0x03, _) => "Display Controller",
            (0x06, _) => "PCI Bridge",
            (0x0C, _) => "Serial Bus Controller",
            _ => "PCI Device",
        },
    }
}

fn parse_endpoint_str(s: &str) -> Option<(&str, u8)> {
    let (name, slot_s) = s.split_once(':')?;
    let mut acc = 0u32;
    for &b in slot_s.as_bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc * 10 + u32::from(b - b'0');
    }
    if acc >= 64 {
        return None;
    }
    Some((name, acc as u8))
}

fn send_shell_reply(client: &ControlPageClient, out: &mut RingWriter, data: &[u8]) {
    let mut off = 0usize;
    while off < data.len() || off == 0 {
        let end = (off + 48).min(data.len());
        let mut slot = MsgSlot::inline(schema::SHISHO_SHELL_V1, out.next_seq(), &data[off..end])
            .expect("valid shell reply slot");
        if end == data.len() {
            slot.flags |= MsgFlags::END_OF_STREAM;
        }
        loop {
            match out.try_push(slot) {
                Ok(()) => {
                    client.mark_notify(12);
                    let _ = client.flush_notifications();
                    break;
                }
                Err(AbiError::BufferFull | AbiError::PortPaused) => {
                    let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
                }
                Err(_) => return,
            }
        }
        off = end;
        if data.is_empty() {
            break;
        }
    }
}

fn unix_to_utc(secs: u64) -> (u32, u8, u8, u8, u8, u8) {
    let mut days = secs / 86_400;
    let rem = secs % 86_400;
    let hh = (rem / 3600) as u8;
    let mm = ((rem % 3600) / 60) as u8;
    let ss = (rem % 60) as u8;

    let mut y = 1970u32;
    loop {
        let leap = (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400);
        let yd = if leap { 366 } else { 365 };
        if days < yd {
            break;
        }
        days -= yd;
        y += 1;
    }
    let leap = (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400);
    let mdays = [
        31u64,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut m = 1u8;
    for &md in &mdays {
        if days < md {
            break;
        }
        days -= md;
        m += 1;
    }
    (y, m, (days + 1) as u8, hh, mm, ss)
}

fn handle_shell_command(
    client: &ControlPageClient,
    ctrl: &mut ControlClient,
    graph: &mut GraphRegistry,
    cmd_line: &str,
) -> StrBuf {
    let mut out = StrBuf::new();
    let trimmed = cmd_line.trim();
    let mut parts = trimmed.split_whitespace();
    let verb = parts.next().unwrap_or("");

    match verb {
        "nodes" | "ps" | "graph" => {
            out.push_str("ID  STATE   NODE            SUBGRAPH\n");
            for n in &graph.nodes {
                if !n.active {
                    continue;
                }
                let alive = if n.id == client.node_id() {
                    true
                } else {
                    ctrl.is_node_alive(client, n.id)
                };
                out.push_u64(n.id.0);
                out.push_str(if n.id.0 < 10 { "   " } else { "  " });
                out.push_str(if alive { "Active  " } else { "Dead    " });
                out.push_str(n.name_str());
                let pad = 16usize.saturating_sub(n.name_len);
                for _ in 0..pad {
                    out.push_str(" ");
                }
                out.push_str(n.sub_str());
                out.push_str("\n");
            }
            if verb == "graph" {
                out.push_str("\nWIRES:\n");
                for w in &graph.wires {
                    if !w.active {
                        continue;
                    }
                    out.push_str("  #");
                    out.push_u64(w.port_id.0);
                    out.push_str("  ");
                    out.push_str(graph.name_of(w.from_node));
                    out.push_str(":");
                    out.push_u64(u64::from(w.from_slot));
                    out.push_str(" -> ");
                    out.push_str(graph.name_of(w.to_node));
                    out.push_str(":");
                    out.push_u64(u64::from(w.to_slot));
                    out.push_str("\n");
                }
            }
        }
        "wire" => {
            let a = parts.next().unwrap_or("");
            let sep = parts.next().unwrap_or("");
            let b = if sep == "->" {
                parts.next().unwrap_or("")
            } else {
                sep
            };
            if let (Some((src_name, src_slot)), Some((dst_name, dst_slot))) =
                (parse_endpoint_str(a), parse_endpoint_str(b))
            {
                if let (Some(src_id), Some(dst_id)) =
                    (graph.find_node(src_name), graph.find_node(dst_name))
                {
                    if let Ok(pid) = ctrl.create_port(client, schema::ANY, None) {
                        let r1 = ctrl.bind_port(client, pid, src_id, src_slot, PortDirection::Output);
                        let r2 = ctrl.bind_port(client, pid, dst_id, dst_slot, PortDirection::Input);
                        if r1.is_ok() && r2.is_ok() {
                            graph.add_wire(pid, src_id, src_slot, dst_id, dst_slot);
                            out.push_str("OK wired ");
                            out.push_str(a);
                            out.push_str(" -> ");
                            out.push_str(b);
                            out.push_str(" (port ");
                            out.push_u64(pid.0);
                            out.push_str(")\n");
                        } else {
                            out.push_str("ERR bind_port failed\n");
                        }
                    } else {
                        out.push_str("ERR create_port failed\n");
                    }
                } else {
                    out.push_str("ERR unknown node in wire command\n");
                }
            } else {
                out.push_str("usage: wire <src:slot> -> <dst:slot>\n");
            }
        }
        "tap" => {
            let src = parts.next().unwrap_or("");
            let dst = parts.next().unwrap_or("");
            if src.is_empty() || dst.is_empty() {
                out.push_str("usage: tap <src_node> <dst_node>\n");
            } else if graph.find_node(src).is_some() && graph.find_node(dst).is_some() {
                if let Ok(kag_id) = ctrl.spawn_node(client, "kagami", SpawnCapFlags::empty()) {
                    graph.add_node(kag_id, "kagami-tap", "inspector");
                    out.push_str("OK kagami tap armed between ");
                    out.push_str(src);
                    out.push_str(" and ");
                    out.push_str(dst);
                    out.push_str(" (node ");
                    out.push_u64(kag_id.0);
                    out.push_str(")\n");
                } else {
                    out.push_str("ERR spawn kagami failed\n");
                }
            } else {
                out.push_str("ERR unknown node in tap command\n");
            }
        }
        "swap" => {
            let target = parts.next().unwrap_or("");
            let binary = parts.next().unwrap_or(target);
            if target.is_empty() {
                out.push_str("usage: swap <node> [binary]\n");
            } else if let Some(old_id) = graph.find_node(target) {
                // 5-phase live Hot-Swap: Pause -> Spawn -> Destroy -> Rewire -> Resume
                for w in &graph.wires {
                    if w.active && (w.from_node == old_id || w.to_node == old_id) {
                        let _ = ctrl.set_port_state(client, w.port_id, PortState::Paused);
                    }
                }
                if let Ok(new_id) = ctrl.spawn_node(client, binary, SpawnCapFlags::empty()) {
                    let _ = ctrl.destroy_node(client, old_id);
                    for w in &mut graph.wires {
                        if !w.active {
                            continue;
                        }
                        if w.from_node == old_id {
                            let _ = ctrl.rewire_port(
                                client,
                                w.port_id,
                                new_id,
                                w.from_slot,
                                PortDirection::Output,
                            );
                            w.from_node = new_id;
                            let _ = ctrl.set_port_state(client, w.port_id, PortState::Active);
                        }
                        if w.to_node == old_id {
                            let _ = ctrl.rewire_port(
                                client,
                                w.port_id,
                                new_id,
                                w.to_slot,
                                PortDirection::Input,
                            );
                            w.to_node = new_id;
                            let _ = ctrl.set_port_state(client, w.port_id, PortState::Active);
                        }
                    }
                    for n in &mut graph.nodes {
                        if n.active && n.id == old_id {
                            n.id = new_id;
                        }
                    }
                    out.push_str("OK 5-phase hot-swap ");
                    out.push_str(target);
                    out.push_str(" -> ");
                    out.push_str(binary);
                    out.push_str(" (node ");
                    out.push_u64(new_id.0);
                    out.push_str(")\n");
                } else {
                    out.push_str("ERR spawn replacement failed\n");
                }
            } else {
                out.push_str("ERR unknown node for swap\n");
            }
        }
        "top" | "monitor" => {
            let (total_f, free_f) = ctrl.query_sysinfo(client, 0);
            let (up_ms, tsc_mhz) = ctrl.query_sysinfo(client, 1);
            let (zc_pages, active_n) = ctrl.query_sysinfo(client, 2);
            let used_mib = ((total_f.saturating_sub(free_f)) * 4) / 1024;
            let total_mib = (total_f * 4) / 1024;

            out.push_str("\x1b[1;36mTsundoku Activity Monitor (Shisho + Hon QoS)\x1b[0m  up ");
            out.push_u64(up_ms / 1000);
            out.push_str("s | CPU ~");
            out.push_u64(tsc_mhz);
            out.push_str(" MHz | RAM ");
            out.push_u64(used_mib);
            out.push_str("/");
            out.push_u64(total_mib);
            out.push_str(" MiB | Nodes ");
            out.push_u64(active_n);
            out.push_str(" | ZC ");
            out.push_u64(zc_pages);
            out.push_str("p\n");
            out.push_str("\x1b[7mID  NODE            STATE    QOS          TICKS    RAM(KiB)  SYSCALLS  RESTARTS\x1b[0m\n");

            for n in &graph.nodes {
                if !n.active {
                    continue;
                }
                let (ticks, syscalls, pages, qos, st_code) = ctrl
                    .query_node_stats(client, n.id)
                    .unwrap_or((0, 0, 0, NodeQos::Default, 4));
                let state_s = match st_code {
                    0 => "Ready  ",
                    1 => "Run    ",
                    2 => "Sleep  ",
                    3 => "AppNap ",
                    _ => "Dead   ",
                };
                out.push_u64(n.id.0);
                out.push_str(if n.id.0 < 10 { "   " } else { "  " });
                out.push_str(n.name_str());
                for _ in 0..16usize.saturating_sub(n.name_len) {
                    out.push_str(" ");
                }
                out.push_str(state_s);
                out.push_str("  ");
                let qos_color = match qos {
                    NodeQos::Realtime => "\x1b[1;31m",
                    NodeQos::Interactive => "\x1b[1;36m",
                    NodeQos::Default => "\x1b[0m",
                    NodeQos::Background => "\x1b[90m",
                };
                out.push_str(qos_color);
                let qs = qos.as_str();
                out.push_str(qs);
                out.push_str("\x1b[0m");
                for _ in 0..13usize.saturating_sub(qs.len()) {
                    out.push_str(" ");
                }
                out.push_u64(ticks);
                out.push_str("       ");
                out.push_u64(pages * 4);
                out.push_str("       ");
                out.push_u64(syscalls);
                out.push_str("         ");
                out.push_u64(u64::from(n.restarts));
                out.push_str("\n");
            }
        }
        "qos" => {
            let target = parts.next().unwrap_or("");
            let tier = parts.next().unwrap_or("");
            let parsed = match tier {
                "rt" | "realtime" => Some(NodeQos::Realtime),
                "ui" | "interactive" => Some(NodeQos::Interactive),
                "def" | "default" => Some(NodeQos::Default),
                "bg" | "background" | "appnap" => Some(NodeQos::Background),
                _ => None,
            };
            if let (Some(id), Some(qos)) = (graph.find_node(target), parsed) {
                if ctrl.set_node_qos(client, id, qos).is_ok() {
                    out.push_str("OK set QoS of ");
                    out.push_str(target);
                    out.push_str(" -> ");
                    out.push_str(qos.as_str());
                    out.push_str("\n");
                } else {
                    out.push_str("ERR set_node_qos failed\n");
                }
            } else {
                out.push_str("usage: qos <node> <rt|interactive|default|bg>\n");
            }
        }
        "pause" | "resume" => {
            let target = parts.next().unwrap_or("");
            let do_pause = verb == "pause";
            if let Some(id) = graph.find_node(target) {
                if id == client.node_id() {
                    out.push_str("ERR cannot pause supervisor shisho\n");
                } else if ctrl.set_node_paused(client, id, do_pause).is_ok() {
                    out.push_str(if do_pause {
                        "OK paused (AppNap) "
                    } else {
                        "OK resumed "
                    });
                    out.push_str(target);
                    out.push_str("\n");
                } else {
                    out.push_str("ERR set_node_paused failed\n");
                }
            } else {
                out.push_str("usage: pause|resume <node>\n");
            }
        }
        "kill" => {
            let target = parts.next().unwrap_or("");
            if let Some(idx) = graph
                .nodes
                .iter()
                .position(|n| n.active && n.name_str() == target)
            {
                let id = graph.nodes[idx].id;
                if id == client.node_id() {
                    out.push_str("ERR cannot kill supervisor shisho\n");
                } else if ctrl.destroy_node(client, id).is_ok() {
                    if matches!(
                        graph.nodes[idx].restart,
                        RestartPolicy::Always | RestartPolicy::OnCrash
                    ) {
                        if let Some(new_id) = graph.respawn_node(client, ctrl, idx) {
                            out.push_str("OK killed ");
                            out.push_str(target);
                            out.push_str("; launchd watchdog auto-restarted -> node ");
                            out.push_u64(new_id.0);
                            out.push_str(" (restarts=");
                            out.push_u64(u64::from(graph.nodes[idx].restarts));
                            out.push_str(")\n");
                        } else {
                            graph.remove_node(id);
                            out.push_str("OK killed ");
                            out.push_str(target);
                            out.push_str(" (respawn failed)\n");
                        }
                    } else {
                        graph.remove_node(id);
                        out.push_str("OK killed ");
                        out.push_str(target);
                        out.push_str("\n");
                    }
                } else {
                    out.push_str("ERR destroy_node failed\n");
                }
            } else {
                out.push_str("usage: kill <node>\n");
            }
        }
        "poweroff" | "reboot" => {
            ctrl.shutdown(client);
            out.push_str("OK shutting down...\n");
        }
        "termsize" => {
            let (wh, _) = ctrl.query_sysinfo(client, 3);
            let w = wh & 0xFFFF_FFFF;
            let h = wh >> 32;
            let cols = w.saturating_sub(32) / 8;
            let rows = h.saturating_sub(32) / 16;
            out.push_u64(cols.max(80));
            out.push_str(" ");
            out.push_u64(rows.max(24));
            out.push_str("\n");
        }
        "date" => {
            let (unix, _) = ctrl.query_sysinfo(client, 4);
            let (y, m, d, hh, mm, ss) = unix_to_utc(unix);
            out.push_u64(u64::from(y));
            out.push_str("-");
            if m < 10 { out.push_str("0"); }
            out.push_u64(u64::from(m));
            out.push_str("-");
            if d < 10 { out.push_str("0"); }
            out.push_u64(u64::from(d));
            out.push_str(" ");
            if hh < 10 { out.push_str("0"); }
            out.push_u64(u64::from(hh));
            out.push_str(":");
            if mm < 10 { out.push_str("0"); }
            out.push_u64(u64::from(mm));
            out.push_str(":");
            if ss < 10 { out.push_str("0"); }
            out.push_u64(u64::from(ss));
            out.push_str(" UTC (epoch ");
            out.push_u64(unix);
            out.push_str(")\n");
        }
        "rand" => {
            let (w0, w1) = ctrl.get_entropy(client);
            out.push_str("0x");
            out.push_hex(w0, 16);
            out.push_hex(w1, 16);
            out.push_str("\n");
        }
        "dmesg" => {
            let (_, _, total) = ctrl.read_kernel_log(client, 0);
            let start = total.saturating_sub(1800);
            let mut off = start;
            while off < total && out.len + 8 < out.buf.len() {
                let (bytes, n, _) = ctrl.read_kernel_log(client, off as u32);
                if n == 0 {
                    break;
                }
                if let Ok(s) = core::str::from_utf8(&bytes[..n]) {
                    out.push_str(s);
                } else {
                    for &b in &bytes[..n] {
                        let ch = [if b.is_ascii() { b } else { b'?' }];
                        if let Ok(s) = core::str::from_utf8(&ch) {
                            out.push_str(s);
                        }
                    }
                }
                off += n;
            }
            if !out.as_bytes().ends_with(b"\n") {
                out.push_str("\n");
            }
        }
        "uname" => {
            let (wh, bpp_k) = ctrl.query_sysinfo(client, 3);
            let w = wh & 0xFFFF_FFFF;
            let h = wh >> 32;
            let bpp = bpp_k & 0xFFFF_FFFF;
            out.push_str("Tsundoku Hon 0.1.0 x86_64 Limine-UEFI (LFB ");
            out.push_u64(w);
            out.push_str("x");
            out.push_u64(h);
            out.push_str("x");
            out.push_u64(bpp);
            out.push_str(", Shiori ABI v1)\n");
        }
        "uptime" => {
            let (up_ms, tsc_mhz) = ctrl.query_sysinfo(client, 1);
            let (_, nodes) = ctrl.query_sysinfo(client, 2);
            let secs = up_ms / 1000;
            let mins = secs / 60;
            let rem_s = secs % 60;
            let tenths = (up_ms % 1000) / 100;
            out.push_str("up ");
            out.push_u64(mins);
            out.push_str("m ");
            out.push_u64(rem_s);
            out.push_str(".");
            out.push_u64(tenths);
            out.push_str("s,  CPU ~");
            out.push_u64(tsc_mhz);
            out.push_str(" MHz,  ");
            out.push_u64(nodes);
            out.push_str(" active Ring 3 nodes\n");
        }
        "free" => {
            let (total_f, free_f) = ctrl.query_sysinfo(client, 0);
            let (zc_pages, nodes) = ctrl.query_sysinfo(client, 2);
            let (_, bpp_k) = ctrl.query_sysinfo(client, 3);
            let kernel_f = bpp_k >> 32;
            let used_f = total_f.saturating_sub(free_f);
            out.push_str("              total        used        free      kernel\n");
            out.push_str("RAM (KiB):  ");
            out.push_u64(total_f * 4);
            out.push_str("      ");
            out.push_u64(used_f * 4);
            out.push_str("      ");
            out.push_u64(free_f * 4);
            out.push_str("      ");
            out.push_u64(kernel_f * 4);
            out.push_str("\nRAM (MiB):  ");
            out.push_u64((total_f * 4) / 1024);
            out.push_str(" MiB     ");
            out.push_u64((used_f * 4) / 1024);
            out.push_str(" MiB     ");
            out.push_u64((free_f * 4) / 1024);
            out.push_str(" MiB     ");
            out.push_u64((kernel_f * 4) / 1024);
            out.push_str(" MiB\nZero-Copy:  ");
            out.push_u64(zc_pages);
            out.push_str(" pages moved (0 kernel memcpy), ");
            out.push_u64(nodes);
            out.push_str(" Ring 3 nodes\n");
        }
        "lspci" => {
            if graph.pci_scan_port.is_none()
                && let Ok(p) = ctrl.create_port(client, schema::PCI_BUS_V1, None)
                && ctrl
                    .bind_port(client, p, client.node_id(), 13, PortDirection::Input)
                    .is_ok()
            {
                graph.pci_scan_port = Some(p);
            }
            if let (Some(pci_port), Ok(pci_node)) = (
                graph.pci_scan_port,
                ctrl.spawn_node(client, "pci-bus", SpawnCapFlags::PCI_CONFIG),
            ) {
                let _ = ctrl.bind_port(client, pci_port, pci_node, 0, PortDirection::Output);
                if let Some(mut pci_in) = client.open_reader(13) {
                    out.push_str("BDF      ID         BAR0        IRQ  DEVICE\n");
                    let pci_wait = WaitMask::bit(13).unwrap();
                    for _ in 0..200 {
                        let mut done = false;
                        while let Ok(slot) = pci_in.try_pop() {
                            if slot.flags.contains(MsgFlags::END_OF_STREAM) {
                                done = true;
                                break;
                            }
                            if let Some(d) = PciDeviceMeta::from_msg_slot(&slot) {
                                out.push_hex(u64::from(d.bus), 2);
                                out.push_str(":");
                                out.push_hex(u64::from(d.dev), 2);
                                out.push_str(".");
                                out.push_u64(u64::from(d.func));
                                out.push_str("  ");
                                out.push_hex(u64::from(d.vendor_id), 4);
                                out.push_str(":");
                                out.push_hex(u64::from(d.device_id), 4);
                                out.push_str("  0x");
                                out.push_hex(d.bar0_addr, 8);
                                out.push_str("  ");
                                out.push_u64(u64::from(d.irq_line));
                                out.push_str(if d.irq_line < 10 { "    " } else { "   " });
                                out.push_str(pci_device_label(
                                    d.vendor_id,
                                    d.device_id,
                                    d.class_code,
                                    d.subclass,
                                ));
                                out.push_str("\n");
                            }
                        }
                        if done {
                            break;
                        }
                        let _ = client.sync(pci_wait, SyncFlags::WAIT_ANY, 20_000_000);
                    }
                }
                let _ = ctrl.destroy_node(client, pci_node);
            } else {
                out.push_str("ERR failed to spawn pci-bus\n");
            }
        }
        "hwinfo" | "sysinfo" | "neofetch" | "fastfetch" | "fetch" => {
            let (total_f, free_f) = ctrl.query_sysinfo(client, 0);
            let (up_ms, tsc_mhz) = ctrl.query_sysinfo(client, 1);
            let (zc_pages, nodes) = ctrl.query_sysinfo(client, 2);
            let (wh, bpp_k) = ctrl.query_sysinfo(client, 3);
            let (unix_s, _) = ctrl.query_sysinfo(client, 4);
            let (b0, b1) = ctrl.query_sysinfo(client, 5);
            let (b2, b3) = ctrl.query_sysinfo(client, 6);
            let (b4, b5) = ctrl.query_sysinfo(client, 7);
            let (v0, v1) = ctrl.query_sysinfo(client, 8);
            let (h0, h1) = ctrl.query_sysinfo(client, 9);
            let (prof_rec, _) = ctrl.query_sysinfo(client, 10);

            let mut brand_raw = [0u8; 48];
            brand_raw[0..8].copy_from_slice(&b0.to_le_bytes());
            brand_raw[8..16].copy_from_slice(&b1.to_le_bytes());
            brand_raw[16..24].copy_from_slice(&b2.to_le_bytes());
            brand_raw[24..32].copy_from_slice(&b3.to_le_bytes());
            brand_raw[32..40].copy_from_slice(&b4.to_le_bytes());
            brand_raw[40..48].copy_from_slice(&b5.to_le_bytes());
            let brand_end = brand_raw.iter().position(|&c| c == 0).unwrap_or(48);
            let cpu_brand = core::str::from_utf8(&brand_raw[..brand_end])
                .unwrap_or("x86_64")
                .trim();

            let mut vbuf = [0u8; 16];
            vbuf[0..8].copy_from_slice(&v0.to_le_bytes());
            vbuf[8..16].copy_from_slice(&v1.to_le_bytes());
            let cpu_vendor = core::str::from_utf8(&vbuf[0..12])
                .unwrap_or("unknown")
                .trim_matches('\0')
                .trim();
            let mut f4 = [0u8; 4];
            f4.copy_from_slice(&vbuf[12..16]);
            let feats = u32::from_le_bytes(f4);

            let mut hbuf = [0u8; 16];
            hbuf[0..8].copy_from_slice(&h0.to_le_bytes());
            hbuf[8..16].copy_from_slice(&h1.to_le_bytes());
            let hv_raw = core::str::from_utf8(&hbuf[0..12])
                .unwrap_or("")
                .trim_matches('\0')
                .trim();
            let hv_label = match hv_raw {
                "" => "Bare Metal",
                "TCGTCGTCGTCG" => "QEMU TCG",
                "KVMKVMKVM" => "KVM",
                "Microsoft Hv" => "Hyper-V",
                "VMwareVMware" => "VMware",
                "VBoxVBoxVBox" => "VirtualBox",
                other => other,
            };
            f4.copy_from_slice(&hbuf[12..16]);
            let cpu_meta = u32::from_le_bytes(f4);
            let logical_cpus = (cpu_meta & 0xFFFF).max(1);

            let w = wh & 0xFFFF_FFFF;
            let h = wh >> 32;
            let bpp = bpp_k & 0xFFFF_FFFF;
            let kernel_f = bpp_k >> 32;
            let used_f = total_f.saturating_sub(free_f);
            let is_release = (prof_rec >> 63) != 0;
            let active_wires = graph.wires.iter().filter(|w| w.active).count() as u64;
            let (year, month, day, hour, min, sec) = unix_to_utc(unix_s);

            if verb == "hwinfo" {
                out.push_str("cpu_brand=");
                out.push_str(cpu_brand);
                out.push_str("\ncpu_vendor=");
                out.push_str(cpu_vendor);
                out.push_str("\nhypervisor=");
                out.push_str(hv_label);
                out.push_str("\ncores=");
                out.push_u64(u64::from(logical_cpus));
                out.push_str("\ntsc_mhz=");
                out.push_u64(tsc_mhz);
                out.push_str("\nfeatures=");
                let mut first = true;
                for (bit, label) in [
                    (1u32 << 0, "SSE2"),
                    (1u32 << 1, "SSE4.2"),
                    (1u32 << 2, "AVX"),
                    (1u32 << 3, "AES"),
                    (1u32 << 4, "RDRAND"),
                    (1u32 << 5, "PCID"),
                    (1u32 << 7, "x2APIC"),
                ] {
                    if (feats & bit) != 0 {
                        if !first {
                            out.push_str(" ");
                        }
                        out.push_str(label);
                        first = false;
                    }
                }
                out.push_str("\nmem_used_kib=");
                out.push_u64(used_f * 4);
                out.push_str("\nmem_total_kib=");
                out.push_u64(total_f * 4);
                out.push_str("\nmem_kernel_kib=");
                out.push_u64(kernel_f * 4);
                out.push_str("\nlfb_w=");
                out.push_u64(w);
                out.push_str("\nlfb_h=");
                out.push_u64(h);
                out.push_str("\nlfb_bpp=");
                out.push_u64(bpp);
                out.push_str("\nuptime_ms=");
                out.push_u64(up_ms);
                out.push_str("\nnodes=");
                out.push_u64(nodes);
                out.push_str("\nwires=");
                out.push_u64(active_wires);
                out.push_str("\nzc_pages=");
                out.push_u64(zc_pages);
                out.push_str("\nprofile=");
                out.push_str(if is_release { "release" } else { "debug" });
                out.push_str("\nrtc_utc=");
                out.push_u64(u64::from(year));
                out.push_str("-");
                if month < 10 {
                    out.push_str("0");
                }
                out.push_u64(u64::from(month));
                out.push_str("-");
                if day < 10 {
                    out.push_str("0");
                }
                out.push_u64(u64::from(day));
                out.push_str(" ");
                if hour < 10 {
                    out.push_str("0");
                }
                out.push_u64(u64::from(hour));
                out.push_str(":");
                if min < 10 {
                    out.push_str("0");
                }
                out.push_u64(u64::from(min));
                out.push_str(":");
                if sec < 10 {
                    out.push_str("0");
                }
                out.push_u64(u64::from(sec));
                out.push_str(" UTC\n");
            } else {
                let used_mib = (used_f * 4) / 1024;
                let total_mib = (total_f * 4) / 1024;
                out.push_str("CPU: ");
                out.push_str(cpu_brand);
                out.push_str(" (");
                out.push_u64(u64::from(logical_cpus));
                out.push_str("t @ ");
                out.push_u64(tsc_mhz);
                out.push_str(" MHz, ");
                out.push_str(hv_label);
                out.push_str(")\nMemory: ");
                out.push_u64(used_mib);
                out.push_str(" MiB / ");
                out.push_u64(total_mib);
                out.push_str(" MiB\nDisplay: ");
                out.push_u64(w);
                out.push_str("x");
                out.push_u64(h);
                out.push_str(" @ ");
                out.push_u64(bpp);
                out.push_str("bpp\nGraph: ");
                out.push_u64(nodes);
                out.push_str(" nodes, ");
                out.push_u64(active_wires);
                out.push_str(" wires, ");
                out.push_u64(zc_pages);
                out.push_str(" ZC pages\n");
            }
        }
        _ => {
            out.push_str("shisho: unsupported command\n");
        }
    }
    out
}

/// M6 Yomi automated self-test:
/// Spawns `blk-virtio`, `bunko-fs`, and `yomi`, wires `SHISHO_SHELL_V1`, services `yomi`'s
/// live `nodes`/`wire`/`tap` Patchbay commands while `yomi` executes `/test.yomi` on `BunkoFS`.
fn run_m6_yomi_selftest(
    client: &ControlPageClient,
    ctrl: &mut ControlClient,
    graph: &mut GraphRegistry,
) {
    let self_id = client.node_id();
    let blk_node = ctrl
        .spawn_node(client, "blk-virtio", SpawnCapFlags::VIRTIO_BLK)
        .expect("M6 spawn blk-virtio");
    let bunko_node = ctrl
        .spawn_node(client, "bunko-fs", SpawnCapFlags::empty())
        .expect("M6 spawn bunko-fs");
    let yomi_node = ctrl
        .spawn_node(client, "yomi", SpawnCapFlags::empty())
        .expect("M6 spawn yomi");

    graph.add_node(blk_node, "blk-virtio", "storage");
    graph.add_node(bunko_node, "bunko-fs", "storage");
    graph.add_node(yomi_node, "yomi", "shell");

    let blk_req = ctrl
        .create_port(client, schema::BLK_IO_V1, None)
        .expect("M6 blk_req");
    let blk_rep = ctrl
        .create_port(client, schema::BLK_IO_V1, None)
        .expect("M6 blk_rep");
    let fs_req = ctrl
        .create_port(client, schema::FS_RPC_V1, None)
        .expect("M6 fs_req");
    let fs_rep = ctrl
        .create_port(client, schema::FS_RPC_V1, None)
        .expect("M6 fs_rep");
    let sh_req = ctrl
        .create_port(client, schema::SHISHO_SHELL_V1, None)
        .expect("M6 sh_req");
    let sh_rep = ctrl
        .create_port(client, schema::SHISHO_SHELL_V1, None)
        .expect("M6 sh_rep");

    ctrl.bind_port(client, blk_req, bunko_node, 0, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, blk_req, blk_node, 0, PortDirection::Input)
        .unwrap();
    ctrl.bind_port(client, blk_rep, blk_node, 1, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, blk_rep, bunko_node, 1, PortDirection::Input)
        .unwrap();

    ctrl.bind_port(client, fs_req, yomi_node, 2, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, fs_req, bunko_node, 2, PortDirection::Input)
        .unwrap();
    ctrl.bind_port(client, fs_rep, bunko_node, 3, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, fs_rep, yomi_node, 3, PortDirection::Input)
        .unwrap();

    ctrl.bind_port(client, sh_req, yomi_node, 4, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, sh_req, self_id, 11, PortDirection::Input)
        .unwrap();
    ctrl.bind_port(client, sh_rep, self_id, 12, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, sh_rep, yomi_node, 5, PortDirection::Input)
        .unwrap();

    let mut sh_in = client.open_reader(11).expect("open sh_in slot 11");
    let mut sh_out = client.open_writer(12).expect("open sh_out slot 12");
    let sh_wait = WaitMask::bit(11).unwrap();

    // Service the 13 Shisho commands sent by `yomi` (`nodes`, `wire`, `tap`, `free`, `lspci`, `top`, `qos`, `date`, `dmesg`, `hwinfo`, `termsize`, `rand` x2).
    let mut handled = 0usize;
    let mut cmd_buf = [0u8; 256];
    let mut cmd_len = 0usize;
    for _ in 0..800 {
        while let Ok(slot) = sh_in.try_pop() {
            let take = (slot.len as usize).min(48).min(cmd_buf.len() - cmd_len);
            cmd_buf[cmd_len..cmd_len + take].copy_from_slice(&slot.payload[..take]);
            cmd_len += take;
            if slot.flags.contains(MsgFlags::END_OF_STREAM) {
                let cmd_str = core::str::from_utf8(&cmd_buf[..cmd_len]).unwrap_or("");
                let reply = handle_shell_command(client, ctrl, graph, cmd_str);
                send_shell_reply(client, &mut sh_out, reply.as_bytes());
                cmd_len = 0;
                handled += 1;
            }
        }
        if handled >= 13 {
            break;
        }
        let _ = client.sync(sh_wait, SyncFlags::WAIT_ANY, 20_000_000);
    }

    // Give `yomi` a brief tick to finish logging `M6_YOMI_PATCHBAY_OK` before cleanup.
    let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 50_000_000);
    if let Some(kag_tap) = graph.find_node("kagami-tap") {
        let _ = ctrl.destroy_node(client, kag_tap);
        graph.remove_node(kag_tap);
    }
    let _ = ctrl.destroy_node(client, yomi_node);
    let _ = ctrl.destroy_node(client, bunko_node);
    let _ = ctrl.destroy_node(client, blk_node);
    graph.remove_node(yomi_node);
    graph.remove_node(bunko_node);
    graph.remove_node(blk_node);
}

fn push_key_event(client: &ControlPageClient, out: &mut RingWriter, slot_idx: u8, ev: KeyEventPayload) {
    let seq = out.next_seq();
    if let Ok(slot) = ev.to_msg_slot(seq) {
        loop {
            match out.try_push(slot) {
                Ok(()) => {
                    client.mark_notify(slot_idx);
                    let _ = client.flush_notifications();
                    return;
                }
                Err(AbiError::BufferFull | AbiError::PortPaused) => {
                    let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
                }
                Err(_) => return,
            }
        }
    }
}

/// M7 Fude end-to-end self-test:
/// Spawns `blk-virtio`, `bunko-fs`, and standalone Ring 3 `fude`, feeds a scripted sequence of
/// `KeyEvent`s (`Ctrl+W` search "Yomi" -> type "FUDE_M7_OK " -> `Ctrl+O` save -> `Ctrl+X` exit),
/// verifying persisted edit on the real VirtIO-Blk BunkoFS volume.
fn run_m7_fude_selftest(client: &ControlPageClient, ctrl: &mut ControlClient) {
    let self_id = client.node_id();
    let blk_node = ctrl
        .spawn_node(client, "blk-virtio", SpawnCapFlags::VIRTIO_BLK)
        .expect("M7 spawn blk-virtio");
    let bunko_node = ctrl
        .spawn_node(client, "bunko-fs", SpawnCapFlags::empty())
        .expect("M7 spawn bunko-fs");
    let fude_node = ctrl
        .spawn_node(client, "fude", SpawnCapFlags::empty())
        .expect("M7 spawn fude");

    let blk_req = ctrl
        .create_port(client, schema::BLK_IO_V1, None)
        .expect("M7 blk_req");
    let blk_rep = ctrl
        .create_port(client, schema::BLK_IO_V1, None)
        .expect("M7 blk_rep");
    let fs_req = ctrl
        .create_port(client, schema::FS_RPC_V1, None)
        .expect("M7 fs_req");
    let fs_rep = ctrl
        .create_port(client, schema::FS_RPC_V1, None)
        .expect("M7 fs_rep");
    let key_port = ctrl
        .create_port(client, schema::KEY_EVENT_V1, None)
        .expect("M7 key_port");

    ctrl.bind_port(client, blk_req, bunko_node, 0, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, blk_req, blk_node, 0, PortDirection::Input)
        .unwrap();
    ctrl.bind_port(client, blk_rep, blk_node, 1, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, blk_rep, bunko_node, 1, PortDirection::Input)
        .unwrap();

    ctrl.bind_port(client, fs_req, fude_node, 2, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, fs_req, bunko_node, 2, PortDirection::Input)
        .unwrap();
    ctrl.bind_port(client, fs_rep, bunko_node, 3, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, fs_rep, fude_node, 3, PortDirection::Input)
        .unwrap();

    ctrl.bind_port(client, key_port, self_id, 14, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, key_port, fude_node, 0, PortDirection::Input)
        .unwrap();

    let mut key_out = client.open_writer(14).expect("M7 key_out slot 14");

    let key = |ch: u8, mods: KeyModifiers| KeyEventPayload {
        scancode: 0,
        modifiers: mods,
        codepoint: u32::from(ch),
        pressed: 1,
        _reserved: [0; 7],
    };

    // Ctrl+W -> "Yomi" -> Enter
    push_key_event(client, &mut key_out, 14, key(b'w', KeyModifiers::CTRL));
    for &b in b"Yomi" {
        push_key_event(client, &mut key_out, 14, key(b, KeyModifiers::empty()));
    }
    push_key_event(client, &mut key_out, 14, key(0x0A, KeyModifiers::empty()));

    // Insert "FUDE_M7_OK " right before "Yomi"
    for &b in b"FUDE_M7_OK " {
        push_key_event(client, &mut key_out, 14, key(b, KeyModifiers::empty()));
    }

    // Ctrl+O -> Enter (save + sync to BunkoFS), then Ctrl+X (exit)
    push_key_event(client, &mut key_out, 14, key(b'o', KeyModifiers::CTRL));
    push_key_event(client, &mut key_out, 14, key(0x0A, KeyModifiers::empty()));
    push_key_event(client, &mut key_out, 14, key(b'x', KeyModifiers::CTRL));

    // Allow `fude` time to write & sync to `bunko-fs` and log `M7_FUDE_EXITED_OK`.
    for _ in 0..30 {
        let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 20_000_000);
    }

    let _ = ctrl.destroy_node(client, fude_node);
    let _ = ctrl.destroy_node(client, bunko_node);
    let _ = ctrl.destroy_node(client, blk_node);
}

/// M8 Networking automated self-test:
/// Spawns `nic-virtio` (`VirtIO-Net PCI`) + `net-stack` (`smoltcp`), wires Zero-Copy `NET_PACKET_V1`
/// and `NET_RPC_V1`, verifies DHCP lease (`10.0.2.15`) and real ICMP Echo Reply from gateway `10.0.2.2`.
fn run_m8_net_selftest(client: &ControlPageClient, ctrl: &mut ControlClient) {
    let self_id = client.node_id();
    let nic_node = ctrl
        .spawn_node(client, "nic-virtio", SpawnCapFlags::VIRTIO_NET)
        .expect("M8 spawn nic-virtio");
    let net_node = ctrl
        .spawn_node(client, "net-stack", SpawnCapFlags::empty())
        .expect("M8 spawn net-stack");

    let tx_port = ctrl
        .create_port(client, schema::NET_PACKET_V1, None)
        .expect("M8 tx_port");
    let rx_port = ctrl
        .create_port(client, schema::NET_PACKET_V1, None)
        .expect("M8 rx_port");
    let rpc_req = ctrl
        .create_port(client, schema::NET_RPC_V1, None)
        .expect("M8 rpc_req");
    let rpc_rep = ctrl
        .create_port(client, schema::NET_RPC_V1, None)
        .expect("M8 rpc_rep");

    ctrl.bind_port(client, tx_port, net_node, 0, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, tx_port, nic_node, 0, PortDirection::Input)
        .unwrap();
    ctrl.bind_port(client, rx_port, nic_node, 1, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, rx_port, net_node, 1, PortDirection::Input)
        .unwrap();

    ctrl.bind_port(client, rpc_req, self_id, 15, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, rpc_req, net_node, 2, PortDirection::Input)
        .unwrap();
    ctrl.bind_port(client, rpc_rep, net_node, 3, PortDirection::Output)
        .unwrap();
    ctrl.bind_port(client, rpc_rep, self_id, 16, PortDirection::Input)
        .unwrap();

    let mut rpc_out = client.open_writer(15).expect("M8 rpc_out slot 15");
    let mut rpc_in = client.open_reader(16).expect("M8 rpc_in slot 16");
    let wait_rep = WaitMask::bit(16).unwrap();

    let call_net = |cmd: &str, out: &mut RingWriter, in_r: &mut RingReader| -> StrBuf {
        let bytes = cmd.as_bytes();
        let mut off = 0usize;
        while off < bytes.len() || off == 0 {
            let end = (off + 48).min(bytes.len());
            if let Ok(mut slot) = MsgSlot::inline(schema::NET_RPC_V1, out.next_seq(), &bytes[off..end])
            {
                if end == bytes.len() {
                    slot.flags |= MsgFlags::END_OF_STREAM;
                }
                loop {
                    match out.try_push(slot) {
                        Ok(()) => {
                            client.mark_notify(15);
                            let _ = client.flush_notifications();
                            break;
                        }
                        Err(AbiError::BufferFull | AbiError::PortPaused) => {
                            let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
                        }
                        Err(_) => break,
                    }
                }
            }
            if end == bytes.len() {
                break;
            }
            off = end;
        }
        let mut resp = StrBuf::new();
        for _ in 0..400 {
            let mut done = false;
            while let Ok(rslot) = in_r.try_pop() {
                let take = (rslot.len as usize).min(48);
                if let Ok(s) = core::str::from_utf8(&rslot.payload[..take]) {
                    resp.push_str(s);
                }
                if rslot.flags.contains(MsgFlags::END_OF_STREAM) {
                    done = true;
                    break;
                }
            }
            if done {
                break;
            }
            let _ = client.sync(wait_rep, SyncFlags::WAIT_ANY, 20_000_000);
        }
        resp
    };

    let ip_resp = call_net("ip", &mut rpc_out, &mut rpc_in);
    let ip_str = core::str::from_utf8(ip_resp.as_bytes()).unwrap_or("");
    let ping_resp = call_net("ping 10.0.2.2 2 --fast", &mut rpc_out, &mut rpc_in);
    let ping_str = core::str::from_utf8(ping_resp.as_bytes()).unwrap_or("");
    // M8.5 live checks: Custom DNS override + Wi-Fi scan/connect/status!
    let dns_set = call_net("config dns 1.1.1.1 8.8.8.8", &mut rpc_out, &mut rpc_in);
    let dns_set_str = core::str::from_utf8(dns_set.as_bytes()).unwrap_or("");
    let ip_after = call_net("ip", &mut rpc_out, &mut rpc_in);
    let ip_after_str = core::str::from_utf8(ip_after.as_bytes()).unwrap_or("");
    let wifi_scan = call_net("wifi scan --raw", &mut rpc_out, &mut rpc_in);
    let wifi_scan_str = core::str::from_utf8(wifi_scan.as_bytes()).unwrap_or("");
    let wifi_conn = call_net("wifi connect Cafe-Guest-WiFi", &mut rpc_out, &mut rpc_in);
    let wifi_conn_str = core::str::from_utf8(wifi_conn.as_bytes()).unwrap_or("");

    if ip_str.contains("10.0.2.15")
        && ping_str.contains("2 received")
        && dns_set_str.contains("1.1.1.1")
        && ip_after_str.contains("1.1.1.1, 8.8.8.8")
        && ip_after_str.contains("source: custom")
        && wifi_scan_str.contains("Tsundoku-Lab-5G")
        && wifi_conn_str.contains("Connected")
    {
        sys_debug_log("M8_NET_PING_OK");
    }

    let _ = ctrl.destroy_node(client, net_node);
    let _ = ctrl.destroy_node(client, nic_node);
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let cmd_out = client.open_writer(0).expect("CONTROL_V1 cmd writer on slot 0");
    let reply_in = client.open_reader(1).expect("CONTROL_V1 reply reader on slot 1");
    let mut ctrl = ControlClient { cmd_out, reply_in };

    let config_str = client
        .boot_config_str()
        .expect("Shisho requires read-only boot.satsu.toml");
    let profile = parse_satsu(config_str).expect("valid boot.satsu.toml profile");

    sys_debug_log("shisho parsed boot.satsu.toml; instantiating Patchbay graph...");

    let mut graph = GraphRegistry::new();
    graph.add_node(client.node_id(), "shisho", "supervisor");

    let mut spawned_ids = [None::<NodeId>; MAX_SATSU_NODES];
    let has_nic_spec = profile
        .nodes()
        .iter()
        .any(|n| n.caps.contains(SpawnCapFlags::VIRTIO_NET));
    let mut nic_available = false;

    for (idx, spec) in profile.nodes().iter().enumerate() {
        if spec.binary.as_str() == "net-stack" && has_nic_spec && !nic_available {
            sys_debug_log("shisho: skipping net-stack (no NIC hardware detected)");
            continue;
        }

        match ctrl.spawn_node(&client, spec.binary.as_str(), spec.caps) {
            Ok(id) => {
                spawned_ids[idx] = Some(id);
                if spec.caps.contains(SpawnCapFlags::VIRTIO_NET) {
                    nic_available = true;
                }
                graph.add_node_full(
                    id,
                    spec.name.as_str(),
                    spec.binary.as_str(),
                    spec.subgraph.as_str(),
                    spec.caps,
                    spec.restart,
                );
            }
            Err(_) if spec.binary.as_str() == "blk-virtio" => {
                sys_debug_log(
                    "shisho: no VirtIO-Blk disk detected; falling back to Live RAM disk (blk-ram)",
                );
                let id = ctrl
                    .spawn_node(&client, "blk-ram", SpawnCapFlags::empty())
                    .expect("Shisho failed to spawn blk-ram fallback");
                spawned_ids[idx] = Some(id);
                graph.add_node_full(
                    id,
                    spec.name.as_str(),
                    "blk-ram",
                    spec.subgraph.as_str(),
                    SpawnCapFlags::empty(),
                    spec.restart,
                );
            }
            Err(_) if spec.caps.contains(SpawnCapFlags::VIRTIO_NET) => {
                sys_debug_log("shisho: no VirtIO-Net adapter detected; booting in offline mode");
            }
            Err(_) => {
                panic!("Shisho failed to spawn boot node");
            }
        }
    }

    let find_spawned = |name: &str| -> Option<NodeId> {
        for (idx, spec) in profile.nodes().iter().enumerate() {
            if spec.name.as_str() == name {
                return spawned_ids[idx];
            }
        }
        None
    };

    for wire in profile.wires() {
        let Some(to_id) = find_spawned(wire.to_node.as_str()) else {
            continue;
        };
        match wire.from {
            WireSource::Irq(gsi) => {
                let port = ctrl
                    .create_port(&client, wire.schema_id, Some(gsi))
                    .expect("create IRQ port");
                ctrl.bind_port(&client, port, to_id, wire.to_slot, PortDirection::Input)
                    .expect("bind IRQ consumer");
                graph.add_wire(port, NodeId(0), gsi as u8, to_id, wire.to_slot);
            }
            WireSource::NodePort { node, slot } => {
                let Some(from_id) = find_spawned(node.as_str()) else {
                    continue;
                };
                let port = ctrl
                    .create_port(&client, wire.schema_id, None)
                    .expect("create typed port");
                ctrl.bind_port(&client, port, from_id, slot, PortDirection::Output)
                    .expect("bind producer");
                ctrl.bind_port(&client, port, to_id, wire.to_slot, PortDirection::Input)
                    .expect("bind consumer");
                graph.add_wire(port, from_id, slot, to_id, wire.to_slot);
            }
            WireSource::None => {}
        }
    }

    // If `yomi` is in the boot profile (interactive mode), attach live SHISHO_SHELL_V1 ports.
    let mut shell_in = None;
    let mut shell_out = None;
    if let Some(yomi_id) = graph.find_node("yomi") {
        let sh_req = ctrl
            .create_port(&client, schema::SHISHO_SHELL_V1, None)
            .expect("create interactive sh_req");
        let sh_rep = ctrl
            .create_port(&client, schema::SHISHO_SHELL_V1, None)
            .expect("create interactive sh_rep");
        ctrl.bind_port(&client, sh_req, yomi_id, 4, PortDirection::Output)
            .unwrap();
        ctrl.bind_port(&client, sh_req, client.node_id(), 11, PortDirection::Input)
            .unwrap();
        ctrl.bind_port(&client, sh_rep, client.node_id(), 12, PortDirection::Output)
            .unwrap();
        ctrl.bind_port(&client, sh_rep, yomi_id, 5, PortDirection::Input)
            .unwrap();
        graph.add_wire(sh_req, yomi_id, 4, client.node_id(), 11);
        graph.add_wire(sh_rep, client.node_id(), 12, yomi_id, 5);
        shell_in = client.open_reader(11);
        shell_out = client.open_writer(12);
    }

    // In QEMU self-test mode, run M2/M3 probes + M4 Hot-Swap/Kagami + M5 BunkoFS + M6 Yomi tests.
    if client.is_self_test_mode() {
        let _ = ctrl.spawn_node(&client, "fault-probe", SpawnCapFlags::empty());

        if let Ok(uam_id) = ctrl.spawn_node(&client, "uam-probe", SpawnCapFlags::empty())
            && let Some(fb_id) = find_spawned("fb-console")
            && let Ok(uam_port) = ctrl.create_port(&client, schema::FRAMEBUFFER_V1, None)
        {
            let _ = ctrl.bind_port(&client, uam_port, uam_id, 0, PortDirection::Output);
            let _ = ctrl.bind_port(&client, uam_port, fb_id, 3, PortDirection::Input);
        }

        sys_debug_log("SHISHO_BOOT_GRAPH_READY");
        run_hotswap_selftest(&client, &mut ctrl);
        run_kagami_selftest(&client, &mut ctrl);
        run_m5_storage_selftest(&client, &mut ctrl);
        run_m6_yomi_selftest(&client, &mut ctrl, &mut graph);
        run_m7_fude_selftest(&client, &mut ctrl);
        run_m8_net_selftest(&client, &mut ctrl);
    } else {
        sys_debug_log("SHISHO_BOOT_GRAPH_READY");
    }

    // Supervisor steady-state loop: service live Yomi Patchbay commands & monitor node liveness.
    let wait_mask = if shell_in.is_some() {
        WaitMask::bit(11).unwrap()
    } else {
        WaitMask::EMPTY
    };
    let mut cmd_buf = [0u8; 256];
    let mut cmd_len = 0usize;

    loop {
        if let (Some(sh_in), Some(sh_out)) = (shell_in.as_mut(), shell_out.as_mut()) {
            while let Ok(slot) = sh_in.try_pop() {
                let take = (slot.len as usize).min(48).min(cmd_buf.len() - cmd_len);
                cmd_buf[cmd_len..cmd_len + take].copy_from_slice(&slot.payload[..take]);
                cmd_len += take;
                if slot.flags.contains(MsgFlags::END_OF_STREAM) {
                    let cmd_str = core::str::from_utf8(&cmd_buf[..cmd_len]).unwrap_or("");
                    let reply = handle_shell_command(&client, &mut ctrl, &mut graph, cmd_str);
                    send_shell_reply(&client, sh_out, reply.as_bytes());
                    cmd_len = 0;
                }
            }
        }
        let _ = client.sync(wait_mask, SyncFlags::WAIT_ANY, 200_000_000);
        graph.poll_watchdog(&client, &mut ctrl);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("shisho panic");
    loop {
        core::hint::spin_loop();
    }
}
