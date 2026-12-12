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

use tsundoku_node::{
    AbiError, ControlPage, ControlPageClient, KeyEventPayload, KeyModifiers, MsgFlags, MsgSlot,
    NodeId, PortDirection, PortId, PortState, RingReader, RingWriter, SchemaId, ShishoControlCmd,
    ShishoControlReply, SpawnCapFlags, SyncFlags, WaitMask, schema, sys_debug_log,
};
use tsundoku_satsu::{MAX_SATSU_NODES, WireSource, parse_satsu};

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

    let mut spawned_ids = [NodeId(0); MAX_SATSU_NODES];
    for (idx, spec) in profile.nodes().iter().enumerate() {
        let id = ctrl
            .spawn_node(&client, spec.binary.as_str(), spec.caps)
            .expect("Shisho failed to spawn boot node");
        spawned_ids[idx] = id;
    }

    let find_spawned = |name: &str| -> NodeId {
        for (idx, spec) in profile.nodes().iter().enumerate() {
            if spec.name.as_str() == name {
                return spawned_ids[idx];
            }
        }
        panic!("node missing from spawned table");
    };

    for wire in profile.wires() {
        let to_id = find_spawned(wire.to_node.as_str());
        match wire.from {
            WireSource::Irq(gsi) => {
                let port = ctrl
                    .create_port(&client, wire.schema_id, Some(gsi))
                    .expect("create IRQ port");
                ctrl.bind_port(&client, port, to_id, wire.to_slot, PortDirection::Input)
                    .expect("bind IRQ consumer");
            }
            WireSource::NodePort { node, slot } => {
                let from_id = find_spawned(node.as_str());
                let port = ctrl
                    .create_port(&client, wire.schema_id, None)
                    .expect("create typed port");
                ctrl.bind_port(&client, port, from_id, slot, PortDirection::Output)
                    .expect("bind producer");
                ctrl.bind_port(&client, port, to_id, wire.to_slot, PortDirection::Input)
                    .expect("bind consumer");
            }
            WireSource::None => {}
        }
    }

    // In QEMU self-test mode, spawn M2/M3 security probes and run M4 Hot-Swap + Kagami tests.
    if client.is_self_test_mode() {
        let _ = ctrl.spawn_node(&client, "fault-probe", SpawnCapFlags::empty());

        if let Ok(uam_id) = ctrl.spawn_node(&client, "uam-probe", SpawnCapFlags::empty()) {
            let fb_id = find_spawned("fb-console");
            if let Ok(uam_port) = ctrl.create_port(&client, schema::FRAMEBUFFER_V1, None) {
                let _ = ctrl.bind_port(&client, uam_port, uam_id, 0, PortDirection::Output);
                let _ = ctrl.bind_port(&client, uam_port, fb_id, 3, PortDirection::Input);
            }
        }

        sys_debug_log("SHISHO_BOOT_GRAPH_READY");
        run_hotswap_selftest(&client, &mut ctrl);
        run_kagami_selftest(&client, &mut ctrl);
    } else {
        sys_debug_log("SHISHO_BOOT_GRAPH_READY");
    }

    // Supervisor steady-state loop: periodically monitor node liveness.
    loop {
        let _ = client.sync(WaitMask::EMPTY, SyncFlags::WAIT_ANY, 200_000_000);
        for &id in &spawned_ids[..profile.node_count] {
            let _ = ctrl.is_node_alive(&client, id);
        }
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("shisho panic");
    loop {
        core::hint::spin_loop();
    }
}
