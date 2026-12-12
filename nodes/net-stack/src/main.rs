#![no_std]
#![no_main]

//! Ring 3 TCP/IP networking stack node (`net-stack`) powered by `#![no_std]` **`smoltcp`**.
//!
//! Capabilities: ZERO hardware capabilities (`IoPortCap` / `MmioCap` / `DmaCap` = none!).
//! Talks exclusively to `nic-virtio` via typed Zero-Copy `schema::NET_PACKET_V1` rings and
//! serves high-level networking commands (`ip`, `ping`, `dns`, `curl`) over `schema::NET_RPC_V1`.
//!
//! Port layout:
//! - Slot 0 (out): `schema::NET_PACKET_V1` TX Ethernet frames (`PAGE_TRANSFER`) -> `nic-virtio[0]`
//! - Slot 1 (in):  `schema::NET_PACKET_V1` RX Ethernet frames (`PAGE_TRANSFER`) + MAC announce <- `nic-virtio[1]`
//! - Slot 2 (in):  `schema::NET_RPC_V1` command stream from `yomi` / `shisho`
//! - Slot 3 (out): `schema::NET_RPC_V1` reply stream back to `yomi` / `shisho`

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::panic::PanicInfo;

use linked_list_allocator::LockedHeap;
use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{dhcpv4, dns, icmp, tcp};
use smoltcp::time::Instant;
use smoltcp::wire::{
    DnsQueryType, EthernetAddress, HardwareAddress, Icmpv4Packet, Icmpv4Repr, IpAddress, IpCidr,
    Ipv4Address, Ipv4Cidr,
};
use tsundoku_node::{
    AbiError, ControlPage, ControlPageClient, MsgFlags, MsgSlot, NetPacketMeta, OwnedPagePool,
    OwnedPageSpan, PAGE_SIZE, PagePerms, RingReader, RingWriter, SyncFlags, WaitMask, schema,
    send_pages, sys_debug_log,
};

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

const USER_HEAP_SIZE: usize = 512 * 1024; // 512 KiB Ring 3 heap for smoltcp sockets & HTTP buffers
#[repr(align(16))]
#[allow(dead_code)]
struct HeapSpace([u8; USER_HEAP_SIZE]);
static mut USER_HEAP: HeapSpace = HeapSpace([0; USER_HEAP_SIZE]);

struct PatchbayNic {
    client: ControlPageClient,
    tx_out: RingWriter,
    rx_in: RingReader,
    pages: Vec<OwnedPageSpan>,
    rx_queue: VecDeque<Vec<u8>>,
    mac: [u8; 6],
    tx_packets: u64,
    rx_packets: u64,
    tx_bytes: u64,
    rx_bytes: u64,
}

impl PatchbayNic {
    fn drain_rx(&mut self) {
        while let Ok(slot) = self.rx_in.try_pop() {
            if let Some(desc) = slot.as_page_transfer() {
                let meta = NetPacketMeta::from_bytes(&desc.inline_meta);
                let span = OwnedPageSpan {
                    vaddr: desc.dst_hint_vaddr,
                    page_count: desc.page_count,
                };
                if (meta.flags & NetPacketMeta::FLAG_RX) != 0 && meta.frame_len > 0 {
                    let len = (meta.frame_len as usize).min(PAGE_SIZE);
                    let bytes = unsafe { &span.as_slice()[..len] };
                    self.rx_queue.push_back(bytes.to_vec());
                    self.rx_packets = self.rx_packets.saturating_add(1);
                    self.rx_bytes = self.rx_bytes.saturating_add(len as u64);
                }
                self.pages.push(span);
            } else if let Some(meta) = NetPacketMeta::from_msg_slot(&slot)
                && (meta.flags & NetPacketMeta::FLAG_MAC_ANNOUNCE) != 0
            {
                self.mac = meta.mac;
            }
        }

        // Recycle excess pages back to `nic-virtio` so it always has RX pages available.
        while self.pages.len() > 40 {
            if let Some(span) = self.pages.pop() {
                let meta = NetPacketMeta {
                    frame_len: 0,
                    flags: NetPacketMeta::FLAG_RECYCLE,
                    mac: self.mac,
                    _pad: [0; 2],
                };
                if send_pages(
                    &self.client,
                    &mut self.tx_out,
                    0,
                    schema::NET_PACKET_V1,
                    span,
                    0,
                    PagePerms::READ | PagePerms::WRITE,
                    &meta.to_bytes(),
                )
                .is_err()
                {
                    break;
                }
            }
        }
    }

    fn send_frame(&mut self, frame: &[u8]) {
        if frame.is_empty() || frame.len() > PAGE_SIZE {
            return;
        }
        let Some(mut span) = self.pages.pop() else {
            return;
        };
        unsafe {
            span.as_mut_slice()[..frame.len()].copy_from_slice(frame);
        }
        let meta = NetPacketMeta {
            frame_len: frame.len() as u32,
            flags: NetPacketMeta::FLAG_TX,
            mac: self.mac,
            _pad: [0; 2],
        };
        if send_pages(
            &self.client,
            &mut self.tx_out,
            0,
            schema::NET_PACKET_V1,
            span,
            0,
            PagePerms::READ | PagePerms::WRITE,
            &meta.to_bytes(),
        )
        .is_ok()
        {
            self.tx_packets = self.tx_packets.saturating_add(1);
            self.tx_bytes = self.tx_bytes.saturating_add(frame.len() as u64);
        }
    }
}

struct PatchbayRxToken(Vec<u8>);

impl RxToken for PatchbayRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct PatchbayTxToken<'a>(&'a mut PatchbayNic);

impl<'a> TxToken for PatchbayTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let res = f(&mut buf);
        self.0.send_frame(&buf);
        res
    }
}

impl Device for PatchbayNic {
    type RxToken<'a> = PatchbayRxToken where Self: 'a;
    type TxToken<'a> = PatchbayTxToken<'a> where Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.rx_queue.pop_front()?;
        Some((PatchbayRxToken(pkt), PatchbayTxToken(self)))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if self.pages.is_empty() {
            return None;
        }
        Some(PatchbayTxToken(self))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(4);
        caps
    }
}

struct WifiAp {
    ssid: &'static str,
    rssi: &'static str,
    band: &'static str,
    security: &'static str,
}

const VIRTUAL_WIFI_APS: &[WifiAp] = &[
    WifiAp {
        ssid: "Tsundoku-Lab-5G",
        rssi: "-42 dBm",
        band: "5GHz",
        security: "WPA3-SAE",
    },
    WifiAp {
        ssid: "Home-Fiber-5G",
        rssi: "-51 dBm",
        band: "5GHz",
        security: "WPA2-PSK",
    },
    WifiAp {
        ssid: "Cafe-Guest-WiFi",
        rssi: "-63 dBm",
        band: "2.4GHz",
        security: "Open",
    },
    WifiAp {
        ssid: "QEMU-SLIRP-Net",
        rssi: "-38 dBm",
        band: "5GHz",
        security: "Open",
    },
];

struct NetState {
    iface: Interface,
    sockets: SocketSet<'static>,
    dhcp_handle: smoltcp::iface::SocketHandle,
    dns_handle: smoltcp::iface::SocketHandle,
    icmp_handle: smoltcp::iface::SocketHandle,
    dhcp_ready: bool,
    mode_static: bool,
    dns_override: bool,
    ipv4: Option<Ipv4Cidr>,
    gateway: Option<Ipv4Address>,
    dhcp_dns_servers: Vec<Ipv4Address>,
    dns_servers: Vec<Ipv4Address>,
    wifi_ssid: Option<String>,
    wifi_security: String,
    wifi_rssi: String,
    now_ms: i64,
    next_ephemeral_port: u16,
}

impl NetState {
    fn apply_dns_to_socket(&mut self) {
        let ips: Vec<IpAddress> = self.dns_servers.iter().map(|&d| IpAddress::Ipv4(d)).collect();
        self.sockets
            .get_mut::<dns::Socket>(self.dns_handle)
            .update_servers(&ips);
    }

    fn poll(&mut self, nic: &mut PatchbayNic) {
        nic.drain_rx();
        let now = Instant::from_millis(self.now_ms);
        self.iface.poll(now, nic, &mut self.sockets);

        let event = self
            .sockets
            .get_mut::<dhcpv4::Socket>(self.dhcp_handle)
            .poll();
        if let Some(ev) = event {
            match ev {
                dhcpv4::Event::Configured(cfg) => {
                    self.dhcp_dns_servers.clear();
                    for s in cfg.dns_servers.iter() {
                        self.dhcp_dns_servers.push(*s);
                    }
                    if !self.mode_static {
                        self.iface.update_ip_addrs(|addrs| {
                            addrs.clear();
                            let _ = addrs.push(IpCidr::Ipv4(cfg.address));
                        });
                        self.ipv4 = Some(cfg.address);
                        self.gateway = cfg.router;
                        if let Some(gw) = cfg.router {
                            let _ = self.iface.routes_mut().add_default_ipv4_route(gw);
                        }
                    }
                    if !self.dns_override {
                        self.dns_servers = self.dhcp_dns_servers.clone();
                        self.apply_dns_to_socket();
                    }
                    if !self.dhcp_ready {
                        self.dhcp_ready = true;
                        sys_debug_log("M8_NET_DHCP_OK");
                    }
                }
                dhcpv4::Event::Deconfigured => {
                    if !self.mode_static {
                        self.ipv4 = None;
                        self.gateway = None;
                    }
                    self.dhcp_ready = false;
                }
            }
        }
    }

    fn step_wait(&mut self, nic: &mut PatchbayNic, wait_mask: WaitMask, step_ms: i64) {
        let _ = nic
            .client
            .sync(wait_mask, SyncFlags::WAIT_ANY, (step_ms as u64) * 1_000_000);
        self.now_ms += step_ms;
        self.poll(nic);
    }

    fn ensure_dhcp(&mut self, nic: &mut PatchbayNic, max_ms: i64) {
        let wait_rx = WaitMask::bit(1).unwrap();
        let start = self.now_ms;
        while !self.dhcp_ready && (self.now_ms - start) < max_ms {
            self.step_wait(nic, wait_rx, 5);
        }
    }

    fn resolve_host(&mut self, nic: &mut PatchbayNic, host: &str) -> Result<Ipv4Address, String> {
        if let Some(ip) = parse_ipv4(host) {
            return Ok(ip);
        }
        self.ensure_dhcp(nic, 3000);
        if self.dns_servers.is_empty() {
            return Err("DNS server unavailable (DHCP not configured yet)".into());
        }
        let cx = self.iface.context();
        let query = self
            .sockets
            .get_mut::<dns::Socket>(self.dns_handle)
            .start_query(cx, host, DnsQueryType::A)
            .map_err(|e| format!("dns query start failed: {e:?}"))?;

        let wait_rx = WaitMask::bit(1).unwrap();
        let start = self.now_ms;
        while (self.now_ms - start) < 4000 {
            self.step_wait(nic, wait_rx, 5);
            match self
                .sockets
                .get_mut::<dns::Socket>(self.dns_handle)
                .get_query_result(query)
            {
                Ok(addrs) => {
                    for addr in addrs {
                        let IpAddress::Ipv4(v4) = addr;
                        return Ok(v4);
                    }
                    return Err(format!("dns: no A record found for '{host}'"));
                }
                Err(dns::GetQueryResultError::Pending) => {}
                Err(dns::GetQueryResultError::Failed) => {
                    return Err(format!("dns: lookup failed for '{host}'"));
                }
            }
        }
        self.sockets
            .get_mut::<dns::Socket>(self.dns_handle)
            .cancel_query(query);
        Err(format!("dns: timed out resolving '{host}'"))
    }

    fn cmd_ip(&self, nic: &PatchbayNic) -> String {
        let m = nic.mac;
        let ip_s = match self.ipv4 {
            Some(c) => format!("{c}"),
            None => "unassigned (DHCP pending)".into(),
        };
        let gw_s = match self.gateway {
            Some(g) => format!("{g}"),
            None => "none".into(),
        };
        let dns_s = if self.dns_servers.is_empty() {
            "none".into()
        } else {
            self.dns_servers
                .iter()
                .map(|d| format!("{d}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mode_s = if self.mode_static {
            "static"
        } else if self.dhcp_ready {
            "dhcp"
        } else {
            "dhcp (pending)"
        };
        let dns_mode_s = if self.dns_override { "custom" } else { "dhcp" };
        let wifi_line = match &self.wifi_ssid {
            Some(ssid) => format!(
                "wlan0: <UP,CONNECTED> ssid=\"{ssid}\" ({}, {}) [virtual 802.11 -> eth0]\n",
                self.wifi_rssi, self.wifi_security
            ),
            None => "wlan0: <DOWN,DISCONNECTED> (use 'nmtui' or 'wifi scan' to connect)\n".into(),
        };
        format!(
            "eth0: <UP,BROADCAST,RUNNING> mtu 1500 (VirtIO-Net PCI, Zero-Copy NET_PACKET_V1)\n\
             \x20 ether   {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n\
             \x20 inet    {ip_s}  (mode: {mode_s})\n\
             \x20 gateway {gw_s}\n\
             \x20 dns     {dns_s}  (source: {dns_mode_s})\n\
             \x20 RX      {} packets ({} bytes)\n\
             \x20 TX      {} packets ({} bytes)\n\
             {wifi_line}",
            m[0],
            m[1],
            m[2],
            m[3],
            m[4],
            m[5],
            nic.rx_packets,
            nic.rx_bytes,
            nic.tx_packets,
            nic.tx_bytes
        )
    }

    fn cmd_ping_streaming(
        &mut self,
        nic: &mut PatchbayNic,
        rpc_out: &mut Option<RingWriter>,
        target: &str,
        count: usize,
        fast: bool,
    ) {
        let mut emit = |client: &ControlPageClient, text: &str, is_final: bool| {
            if let Some(rout) = rpc_out.as_mut() {
                send_rpc_chunk(client, rout, text.as_bytes(), is_final);
            }
        };

        self.ensure_dhcp(nic, 3000);
        let dst = match self.resolve_host(nic, target) {
            Ok(ip) => ip,
            Err(e) => {
                emit(&nic.client, &format!("ping: {e}\n"), true);
                return;
            }
        };

        let ident: u16 = 0x5453; // "TS"
        {
            let sock = self.sockets.get_mut::<icmp::Socket>(self.icmp_handle);
            if !sock.is_open() {
                let _ = sock.bind(icmp::Endpoint::Ident(ident));
            }
            while sock.can_recv() {
                let _ = sock.recv();
            }
        }

        let header = format!("PING {target} ({dst}): 32 data bytes\n");
        emit(&nic.client, &header, false);

        let wait_rx = WaitMask::bit(1).unwrap();
        let mut received = 0usize;
        let payload = *b"tsundoku-os-icmp-echo-payload-64";
        let total = count.clamp(1, 16);

        for seq in 1..=(total as u16) {
            let repr = Icmpv4Repr::EchoRequest {
                ident,
                seq_no: seq,
                data: &payload,
            };

            let send_tsc = unsafe { core::arch::x86_64::_rdtsc() };
            let send_ms = self.now_ms;
            let sent = {
                let sock = self.sockets.get_mut::<icmp::Socket>(self.icmp_handle);
                if let Ok(buf) = sock.send(repr.buffer_len(), IpAddress::Ipv4(dst)) {
                    let mut pkt = Icmpv4Packet::new_unchecked(buf);
                    repr.emit(&mut pkt, &ChecksumCapabilities::default());
                    true
                } else {
                    false
                }
            };
            if !sent {
                emit(
                    &nic.client,
                    &format!("icmp_seq={seq}: send buffer full\n"),
                    false,
                );
                continue;
            }
            self.poll(nic);

            let mut got_reply = false;
            while (self.now_ms - send_ms) < 1500 {
                self.step_wait(nic, wait_rx, 2);
                let sock = self.sockets.get_mut::<icmp::Socket>(self.icmp_handle);
                while let Ok((data, from)) = sock.recv() {
                    if let Ok(pkt) = Icmpv4Packet::new_checked(data)
                        && let Ok(Icmpv4Repr::EchoReply {
                            ident: r_id,
                            seq_no: r_seq,
                            data: r_data,
                        }) = Icmpv4Repr::parse(&pkt, &ChecksumCapabilities::default())
                        && r_id == ident
                        && r_seq == seq
                    {
                        let now_tsc = unsafe { core::arch::x86_64::_rdtsc() };
                        // Approximate real ms from TSC (~2.5 GHz) with fallback to logical step ms.
                        let tsc_ms = now_tsc.saturating_sub(send_tsc) / 2_500_000;
                        let rtt = if tsc_ms > 0 {
                            tsc_ms
                        } else {
                            ((self.now_ms - send_ms).max(1)) as u64
                        };
                        let line = format!(
                            "{} bytes from {from}: icmp_seq={seq} time={rtt}ms\n",
                            r_data.len() + 8
                        );
                        emit(&nic.client, &line, false);
                        received += 1;
                        got_reply = true;
                        break;
                    }
                }
                if got_reply {
                    break;
                }
            }
            if !got_reply {
                emit(
                    &nic.client,
                    &format!("Request timeout for icmp_seq={seq}\n"),
                    false,
                );
            }

            // Pace interactive pings at ~1 packet per second like real Linux/macOS `ping`.
            if !fast && usize::from(seq) < total {
                let wait_start_tsc = unsafe { core::arch::x86_64::_rdtsc() };
                // ~900 ms interval while continuing to service background ARP/RX traffic.
                for _ in 0..90 {
                    self.step_wait(nic, wait_rx, 10);
                    let elapsed_ms =
                        unsafe { core::arch::x86_64::_rdtsc() }.saturating_sub(wait_start_tsc)
                            / 2_500_000;
                    if elapsed_ms >= 900 {
                        break;
                    }
                }
            }
        }

        let loss = ((total - received) * 100) / total.max(1);
        let summary = format!(
            "--- {target} ping statistics ---\n{total} packets transmitted, {received} received, {loss}% packet loss\n"
        );
        emit(&nic.client, &summary, true);
    }

    fn cmd_dns(&mut self, nic: &mut PatchbayNic, host: &str) -> String {
        match self.resolve_host(nic, host) {
            Ok(ip) => format!("{host} -> {ip}\n"),
            Err(e) => format!("{e}\n"),
        }
    }

    fn cmd_curl(&mut self, nic: &mut PatchbayNic, url: &str) -> String {
        self.ensure_dhcp(nic, 3000);
        let stripped = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("HTTP://"))
            .unwrap_or(url);
        if url.starts_with("https://") {
            return "curl: HTTPS/TLS is not enabled yet (use plain http:// URL)\n".into();
        }
        let (host_port, path) = match stripped.find('/') {
            Some(pos) => (&stripped[..pos], &stripped[pos..]),
            None => (stripped, "/"),
        };
        let (host, port) = match host_port.split_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().unwrap_or(80)),
            None => (host_port, 80u16),
        };
        if host.is_empty() {
            return "usage: curl <http://host[:port][/path]>\n".into();
        }

        let ip = match self.resolve_host(nic, host) {
            Ok(v) => v,
            Err(e) => return format!("curl: {e}\n"),
        };

        let rx_buf = tcp::SocketBuffer::new(vec![0u8; 8192]);
        let tx_buf = tcp::SocketBuffer::new(vec![0u8; 2048]);
        let tcp_sock = tcp::Socket::new(rx_buf, tx_buf);
        let handle = self.sockets.add(tcp_sock);

        let local_port = self.next_ephemeral_port;
        self.next_ephemeral_port = if self.next_ephemeral_port >= 60000 {
            49152
        } else {
            self.next_ephemeral_port + 1
        };

        let connect_res = self
            .sockets
            .get_mut::<tcp::Socket>(handle)
            .connect(self.iface.context(), (IpAddress::Ipv4(ip), port), local_port);
        if let Err(e) = connect_res {
            self.sockets.remove(handle);
            return format!("curl: connect failed: {e:?}\n");
        }

        let req = format!(
            "GET {path} HTTP/1.0\r\nHost: {host}\r\nUser-Agent: Tsundoku-OS/0.1\r\nConnection: close\r\n\r\n"
        );
        let mut req_sent = false;
        let mut resp = Vec::<u8>::new();
        let wait_rx = WaitMask::bit(1).unwrap();
        let start = self.now_ms;

        while (self.now_ms - start) < 6000 {
            self.step_wait(nic, wait_rx, 5);
            let sock = self.sockets.get_mut::<tcp::Socket>(handle);
            if !req_sent && sock.may_send() {
                if sock.send_slice(req.as_bytes()).is_ok() {
                    req_sent = true;
                }
            }
            if sock.can_recv() {
                let mut tmp = [0u8; 1024];
                while let Ok(n) = sock.recv_slice(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    let take = n.min(8192usize.saturating_sub(resp.len()));
                    resp.extend_from_slice(&tmp[..take]);
                    if resp.len() >= 8192 {
                        break;
                    }
                }
            }
            if req_sent
                && (!sock.may_recv() || sock.state() == tcp::State::Closed || resp.len() >= 8192)
            {
                break;
            }
        }

        self.sockets.get_mut::<tcp::Socket>(handle).abort();
        self.poll(nic);
        self.sockets.remove(handle);

        if resp.is_empty() {
            return format!("curl: timed out or empty response from {host} ({ip}:{port})\n");
        }
        let mut text = String::from_utf8_lossy(&resp).into_owned();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text
    }

    fn handle_rpc(
        &mut self,
        nic: &mut PatchbayNic,
        rpc_out: &mut Option<RingWriter>,
        cmd: &str,
    ) {
        let mut parts = cmd.split_whitespace();
        let verb = parts.next().unwrap_or("");
        if verb == "ping" {
            let rest: Vec<&str> = parts.collect();
            let fast = rest.iter().any(|&a| a == "--fast" || a == "-f");
            let positional: Vec<&str> = rest
                .into_iter()
                .filter(|&a| !a.starts_with('-'))
                .collect();
            let Some(&target) = positional.first() else {
                if let Some(rout) = rpc_out.as_mut() {
                    send_rpc_reply(&nic.client, rout, b"usage: ping <ip_or_host> [count]\n");
                }
                return;
            };
            let count = positional
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(4);
            self.cmd_ping_streaming(nic, rpc_out, target, count, fast);
            return;
        }

        let reply = match verb {
            "ip" | "ifconfig" => {
                self.ensure_dhcp(nic, 2500);
                self.cmd_ip(nic)
            }
            "dns" | "nslookup" => {
                let Some(host) = parts.next() else {
                    return send_if_some(&nic.client, rpc_out, b"usage: dns <hostname>\n");
                };
                self.cmd_dns(nic, host)
            }
            "curl" | "wget" => {
                let Some(url) = parts.next() else {
                    return send_if_some(&nic.client, rpc_out, b"usage: curl <http://host[:port][/path]>\n");
                };
                self.cmd_curl(nic, url)
            }
            "config" => self.cmd_config(nic, parts.collect()),
            "wifi" => self.cmd_wifi(parts.collect()),
            _ => format!("net-stack: unknown command '{verb}' (try ip, ping, dns, curl, config, wifi)\n"),
        };
        send_if_some(&nic.client, rpc_out, reply.as_bytes());
    }

    fn cmd_config(&mut self, nic: &mut PatchbayNic, args: Vec<&str>) -> String {
        match args.as_slice() {
            ["show"] | [] => {
                let dns_list = self
                    .dns_servers
                    .iter()
                    .map(|d| format!("{d}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "mode={}\nip={}\ngateway={}\ndns_source={}\ndns={}\n",
                    if self.mode_static { "static" } else { "dhcp" },
                    self.ipv4.map_or_else(|| "none".into(), |c| format!("{c}")),
                    self.gateway.map_or_else(|| "none".into(), |g| format!("{g}")),
                    if self.dns_override { "custom" } else { "dhcp" },
                    if dns_list.is_empty() { "none".into() } else { dns_list }
                )
            }
            ["mode", "dhcp"] => {
                self.mode_static = false;
                self.sockets
                    .get_mut::<dhcpv4::Socket>(self.dhcp_handle)
                    .reset();
                self.dhcp_ready = false;
                self.ensure_dhcp(nic, 2500);
                format!(
                    "OK IPv4 mode set to DHCP ({})\n",
                    self.ipv4.map_or_else(|| "pending".into(), |c| format!("{c}"))
                )
            }
            ["static", cidr_str, gw_str] => {
                let Some((ip_s, pfx_s)) = cidr_str.split_once('/') else {
                    return "ERR expected CIDR format A.B.C.D/prefix (e.g. 10.0.2.15/24)\n".into();
                };
                let (Some(ip), Ok(pfx), Some(gw)) =
                    (parse_ipv4(ip_s), pfx_s.parse::<u8>(), parse_ipv4(gw_str))
                else {
                    return "ERR invalid IPv4 CIDR or gateway address\n".into();
                };
                if pfx > 32 {
                    return "ERR prefix length must be 0..=32\n".into();
                }
                let cidr = Ipv4Cidr::new(ip, pfx);
                self.mode_static = true;
                self.ipv4 = Some(cidr);
                self.gateway = Some(gw);
                self.iface.update_ip_addrs(|addrs| {
                    addrs.clear();
                    let _ = addrs.push(IpCidr::Ipv4(cidr));
                });
                let _ = self.iface.routes_mut().add_default_ipv4_route(gw);
                format!("OK static IPv4 applied: {cidr} via {gw}\n")
            }
            ["dns", "auto"] => {
                self.dns_override = false;
                self.dns_servers = self.dhcp_dns_servers.clone();
                self.apply_dns_to_socket();
                let list = self
                    .dns_servers
                    .iter()
                    .map(|d| format!("{d}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "OK DNS switched to Auto DHCP ({})\n",
                    if list.is_empty() { "pending".into() } else { list }
                )
            }
            ["dns", rest @ ..] if !rest.is_empty() => {
                let mut parsed = Vec::new();
                for s in rest.iter().take(3) {
                    let Some(ip) = parse_ipv4(s) else {
                        return format!("ERR invalid DNS IPv4 address '{s}'\n");
                    };
                    parsed.push(ip);
                }
                self.dns_override = true;
                self.dns_servers = parsed;
                self.apply_dns_to_socket();
                let list = self
                    .dns_servers
                    .iter()
                    .map(|d| format!("{d}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("OK Custom DNS applied live: {list}\n")
            }
            _ => "usage: config <show | mode dhcp | static <ip/pfx> <gw> | dns auto | dns <ip1> [ip2]>\n".into(),
        }
    }

    fn cmd_wifi(&mut self, args: Vec<&str>) -> String {
        match args.as_slice() {
            ["scan", "--raw"] => {
                let mut out = String::new();
                for ap in VIRTUAL_WIFI_APS {
                    let mark = if self.wifi_ssid.as_deref() == Some(ap.ssid) {
                        "*"
                    } else {
                        " "
                    };
                    out.push_str(&format!(
                        "SCAN\t{mark}\t{}\t{}\t{}\t{}\n",
                        ap.ssid, ap.rssi, ap.band, ap.security
                    ));
                }
                out
            }
            ["scan"] | ["list"] => {
                let mut out = String::from(
                    "ST  SSID                     SIGNAL    BAND   SECURITY   RADIO\n",
                );
                for ap in VIRTUAL_WIFI_APS {
                    let mark = if self.wifi_ssid.as_deref() == Some(ap.ssid) {
                        "*"
                    } else {
                        " "
                    };
                    out.push_str(&format!(
                        " {mark}  {:<24} {:<9} {:<6} {:<10} virtual-802.11\n",
                        ap.ssid, ap.rssi, ap.band, ap.security
                    ));
                }
                out
            }
            ["connect", ssid, rest @ ..] => {
                let pass = rest.join(" ");
                let known = VIRTUAL_WIFI_APS.iter().find(|a| a.ssid == *ssid);
                let (sec, rssi) = match known {
                    Some(ap) => (ap.security, ap.rssi),
                    None => ("WPA2-PSK", "-55 dBm"),
                };
                if !sec.eq_ignore_ascii_case("Open") && pass.len() < 8 {
                    return format!(
                        "ERR Wi-Fi '{ssid}' ({sec}) requires a passphrase of at least 8 characters\n"
                    );
                }
                self.wifi_ssid = Some((*ssid).to_string());
                self.wifi_security = sec.to_string();
                self.wifi_rssi = rssi.to_string();
                format!("OK Connected wlan0 -> '{ssid}' ({sec}, {rssi}, uplink eth0)\n")
            }
            ["disconnect"] => {
                self.wifi_ssid = None;
                self.wifi_security.clear();
                self.wifi_rssi.clear();
                "OK Disconnected wlan0\n".into()
            }
            ["status"] | [] => match &self.wifi_ssid {
                Some(ssid) => format!(
                    "wlan0: CONNECTED to '{ssid}' ({}, {}, bridged -> eth0 VirtIO-Net)\n",
                    self.wifi_rssi, self.wifi_security
                ),
                None => "wlan0: DISCONNECTED (virtual 802.11 radio ready; run 'nmtui' or 'wifi scan')\n".into(),
            },
            _ => "usage: wifi <scan | connect <ssid> [password] | disconnect | status>\n".into(),
        }
    }
}

fn parse_ipv4(s: &str) -> Option<Ipv4Address> {
    let mut octets = [0u8; 4];
    let mut count = 0usize;
    for part in s.split('.') {
        if count >= 4 {
            return None;
        }
        octets[count] = part.parse::<u8>().ok()?;
        count += 1;
    }
    if count == 4 {
        Some(Ipv4Address::new(octets[0], octets[1], octets[2], octets[3]))
    } else {
        None
    }
}

fn send_if_some(client: &ControlPageClient, out: &mut Option<RingWriter>, data: &[u8]) {
    if let Some(rout) = out.as_mut() {
        send_rpc_reply(client, rout, data);
    }
}

fn send_rpc_chunk(client: &ControlPageClient, out: &mut RingWriter, data: &[u8], is_final: bool) {
    let mut off = 0usize;
    while off < data.len() || (off == 0 && is_final) {
        let end = (off + 48).min(data.len());
        let mut slot = match MsgSlot::inline(schema::NET_RPC_V1, out.next_seq(), &data[off..end]) {
            Ok(s) => s,
            Err(_) => return,
        };
        if is_final && end >= data.len() {
            slot.flags |= MsgFlags::END_OF_STREAM;
        }
        loop {
            match out.try_push(slot) {
                Ok(()) => {
                    client.mark_notify(3);
                    let _ = client.flush_notifications();
                    break;
                }
                Err(AbiError::BufferFull | AbiError::PortPaused) => {
                    let _ = client.sync(WaitMask::EMPTY, SyncFlags::empty(), 2_000_000);
                }
                Err(_) => return,
            }
        }
        if end >= data.len() {
            break;
        }
        off = end;
    }
}

fn send_rpc_reply(client: &ControlPageClient, out: &mut RingWriter, data: &[u8]) {
    send_rpc_chunk(client, out, data, true);
}

#[unsafe(no_mangle)]
pub extern "C" fn _start(cp_ptr: *const ControlPage) -> ! {
    unsafe {
        let heap_ptr = (&raw mut USER_HEAP) as *mut u8;
        ALLOCATOR.lock().init(heap_ptr, USER_HEAP_SIZE);
    }

    let client = unsafe { ControlPageClient::from_raw(cp_ptr) }.expect("valid ControlPage");
    let tx_out = client.wait_open_writer(0);
    let rx_in = client.wait_open_reader(1);
    let mut rpc_in = client.open_reader(2);
    let mut rpc_out = client.open_writer(3);

    let mut pool = OwnedPagePool::from_control_page(&client).expect("net-stack page arena");
    let mut pages = Vec::new();
    for _ in 0..32 {
        if let Some(span) = pool.take_span(1) {
            pages.push(span);
        }
    }

    let mut nic = PatchbayNic {
        client,
        tx_out,
        rx_in,
        pages,
        rx_queue: VecDeque::new(),
        mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
        tx_packets: 0,
        rx_packets: 0,
        tx_bytes: 0,
        rx_bytes: 0,
    };

    // Wait briefly for `nic-virtio` to announce its real PCI hardware MAC address.
    let wait_rx = WaitMask::bit(1).unwrap();
    for _ in 0..50 {
        nic.drain_rx();
        if nic.mac != [0x52, 0x54, 0x00, 0x12, 0x34, 0x56] {
            break;
        }
        let _ = nic.client.sync(wait_rx, SyncFlags::WAIT_ANY, 5_000_000);
    }

    let config = Config::new(HardwareAddress::Ethernet(EthernetAddress(nic.mac)));
    let iface = Interface::new(config, &mut nic, Instant::from_millis(0));

    let mut sockets = SocketSet::new(vec![]);
    let dhcp_handle = sockets.add(dhcpv4::Socket::new());
    let dns_handle = sockets.add(dns::Socket::new(&[], vec![]));
    let icmp_rx = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0u8; 512]);
    let icmp_tx = icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0u8; 512]);
    let icmp_handle = sockets.add(icmp::Socket::new(icmp_rx, icmp_tx));

    let mut state = NetState {
        iface,
        sockets,
        dhcp_handle,
        dns_handle,
        icmp_handle,
        dhcp_ready: false,
        mode_static: false,
        dns_override: false,
        ipv4: None,
        gateway: None,
        dhcp_dns_servers: Vec::new(),
        dns_servers: Vec::new(),
        wifi_ssid: None,
        wifi_security: String::new(),
        wifi_rssi: String::new(),
        now_ms: 0,
        next_ephemeral_port: 49152,
    };

    sys_debug_log("M8_NET_STACK_READY");
    // Kick initial DHCP Discover immediately!
    state.poll(&mut nic);

    let wait_mask = WaitMask::bit(1)
        .unwrap()
        .union(WaitMask::bit(2).unwrap());
    let mut cmd_buf = Vec::<u8>::new();

    loop {
        state.poll(&mut nic);

        if rpc_in.is_none() {
            rpc_in = nic.client.open_reader(2);
        }
        if rpc_out.is_none() {
            rpc_out = nic.client.open_writer(3);
        }

        if let Some(rin) = rpc_in.as_mut() {
            while let Ok(slot) = rin.try_pop() {
                let len = (slot.len as usize).min(48);
                cmd_buf.extend_from_slice(&slot.payload[..len]);
                if slot.flags.contains(MsgFlags::END_OF_STREAM) {
                    let cmd_str = core::str::from_utf8(&cmd_buf).unwrap_or("").to_string();
                    cmd_buf.clear();
                    state.handle_rpc(&mut nic, &mut rpc_out, &cmd_str);
                }
            }
        }

        state.step_wait(&mut nic, wait_mask, 5);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    sys_debug_log("net-stack panic");
    loop {
        core::hint::spin_loop();
    }
}
