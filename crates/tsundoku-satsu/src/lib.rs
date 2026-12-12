#![no_std]
#![deny(unsafe_code)]

//! Zero-allocation `#![no_std]` parser and validator for Tsundoku OS `Satsu` (`*.satsu.toml`)
//! declarative Patchbay graph profiles.

use tsundoku_abi::{MAX_BOUND_PORTS, SchemaId, SpawnCapFlags};

pub const MAX_SATSU_NODES: usize = 16;
pub const MAX_SATSU_WIRES: usize = 32;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RestartPolicy {
    Never,
    OnCrash,
    Always,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ShortStr<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> ShortStr<N> {
    pub const EMPTY: Self = Self {
        buf: [0u8; N],
        len: 0,
    };

    pub fn try_from_str(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() > N {
            return None;
        }
        let mut buf = [0u8; N];
        buf[..b.len()].copy_from_slice(b);
        Some(Self { buf, len: b.len() })
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct NodeSpec {
    pub name: ShortStr<24>,
    pub binary: ShortStr<24>,
    pub subgraph: ShortStr<24>,
    pub restart: RestartPolicy,
    pub caps: SpawnCapFlags,
}

impl NodeSpec {
    pub const EMPTY: Self = Self {
        name: ShortStr::EMPTY,
        binary: ShortStr::EMPTY,
        subgraph: ShortStr::EMPTY,
        restart: RestartPolicy::Never,
        caps: SpawnCapFlags::empty(),
    };
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WireSource {
    None,
    Irq(u32),
    NodePort { node: ShortStr<24>, slot: u8 },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct WireSpec {
    pub from: WireSource,
    pub to_node: ShortStr<24>,
    pub to_slot: u8,
    pub schema_id: SchemaId,
}

impl WireSpec {
    pub const EMPTY: Self = Self {
        from: WireSource::None,
        to_node: ShortStr::EMPTY,
        to_slot: 0,
        schema_id: SchemaId(0),
    };
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SatsuProfile {
    pub name: ShortStr<32>,
    pub nodes: [NodeSpec; MAX_SATSU_NODES],
    pub node_count: usize,
    pub wires: [WireSpec; MAX_SATSU_WIRES],
    pub wire_count: usize,
}

impl SatsuProfile {
    pub const fn empty() -> Self {
        Self {
            name: ShortStr::EMPTY,
            nodes: [NodeSpec::EMPTY; MAX_SATSU_NODES],
            node_count: 0,
            wires: [WireSpec::EMPTY; MAX_SATSU_WIRES],
            wire_count: 0,
        }
    }

    pub fn nodes(&self) -> &[NodeSpec] {
        &self.nodes[..self.node_count]
    }

    pub fn wires(&self) -> &[WireSpec] {
        &self.wires[..self.wire_count]
    }

    pub fn find_node(&self, name: &str) -> Option<&NodeSpec> {
        self.nodes().iter().find(|n| n.name.as_str() == name)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SatsuError {
    TooManyNodes,
    TooManyWires,
    InvalidSyntax(usize),
    InvalidValue(usize),
    UnknownNode(usize),
    DuplicateNode(usize),
    MissingField(usize),
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Section {
    Root,
    Profile,
    Node(usize),
    Wire(usize),
}

/// Parses and validates a `*.satsu.toml` profile string without heap allocation.
pub fn parse_satsu(input: &str) -> Result<SatsuProfile, SatsuError> {
    let mut profile = SatsuProfile::empty();
    let mut section = Section::Root;

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if line == "[profile]" {
            section = Section::Profile;
            continue;
        }
        if line == "[[node]]" {
            if profile.node_count >= MAX_SATSU_NODES {
                return Err(SatsuError::TooManyNodes);
            }
            let slot = profile.node_count;
            profile.node_count += 1;
            section = Section::Node(slot);
            continue;
        }
        if line == "[[wire]]" {
            if profile.wire_count >= MAX_SATSU_WIRES {
                return Err(SatsuError::TooManyWires);
            }
            let slot = profile.wire_count;
            profile.wire_count += 1;
            section = Section::Wire(slot);
            continue;
        }

        let Some((k, v)) = line.split_once('=') else {
            return Err(SatsuError::InvalidSyntax(line_no));
        };
        let key = k.trim();
        let val = v.trim();

        match section {
            Section::Root => return Err(SatsuError::InvalidSyntax(line_no)),
            Section::Profile => {
                if key == "name" {
                    let s = unquote(val).ok_or(SatsuError::InvalidValue(line_no))?;
                    profile.name =
                        ShortStr::try_from_str(s).ok_or(SatsuError::InvalidValue(line_no))?;
                }
            }
            Section::Node(i) => {
                let node = &mut profile.nodes[i];
                match key {
                    "name" => {
                        let s = unquote(val).ok_or(SatsuError::InvalidValue(line_no))?;
                        node.name =
                            ShortStr::try_from_str(s).ok_or(SatsuError::InvalidValue(line_no))?;
                    }
                    "binary" => {
                        let s = unquote(val).ok_or(SatsuError::InvalidValue(line_no))?;
                        node.binary =
                            ShortStr::try_from_str(s).ok_or(SatsuError::InvalidValue(line_no))?;
                    }
                    "subgraph" => {
                        let s = unquote(val).ok_or(SatsuError::InvalidValue(line_no))?;
                        node.subgraph =
                            ShortStr::try_from_str(s).ok_or(SatsuError::InvalidValue(line_no))?;
                    }
                    "restart" => {
                        let s = unquote(val).ok_or(SatsuError::InvalidValue(line_no))?;
                        node.restart = match s {
                            "always" => RestartPolicy::Always,
                            "on-crash" => RestartPolicy::OnCrash,
                            "never" => RestartPolicy::Never,
                            _ => return Err(SatsuError::InvalidValue(line_no)),
                        };
                    }
                    "caps" => {
                        node.caps =
                            parse_caps_list(val).ok_or(SatsuError::InvalidValue(line_no))?;
                    }
                    _ => return Err(SatsuError::InvalidSyntax(line_no)),
                }
            }
            Section::Wire(i) => {
                let wire = &mut profile.wires[i];
                match key {
                    "from" => {
                        let s = unquote(val).ok_or(SatsuError::InvalidValue(line_no))?;
                        wire.from = parse_wire_source(s).ok_or(SatsuError::InvalidValue(line_no))?;
                    }
                    "to" => {
                        let s = unquote(val).ok_or(SatsuError::InvalidValue(line_no))?;
                        let (node, slot) =
                            parse_endpoint(s).ok_or(SatsuError::InvalidValue(line_no))?;
                        wire.to_node = node;
                        wire.to_slot = slot;
                    }
                    "schema" => {
                        let s = unquote(val).ok_or(SatsuError::InvalidValue(line_no))?;
                        if s.is_empty() {
                            return Err(SatsuError::InvalidValue(line_no));
                        }
                        wire.schema_id = SchemaId::from_name(s);
                    }
                    _ => return Err(SatsuError::InvalidSyntax(line_no)),
                }
            }
        }
    }

    // Validate nodes (unique names, required binary).
    for i in 0..profile.node_count {
        if profile.nodes[i].name.is_empty() {
            return Err(SatsuError::MissingField(i));
        }
        if profile.nodes[i].binary.is_empty() {
            profile.nodes[i].binary = profile.nodes[i].name;
        }
        for j in 0..i {
            if profile.nodes[i].name.as_str() == profile.nodes[j].name.as_str() {
                return Err(SatsuError::DuplicateNode(i));
            }
        }
    }

    // Validate wires reference declared nodes and valid schemas.
    for i in 0..profile.wire_count {
        let wire = &profile.wires[i];
        if wire.schema_id.0 == 0 || wire.to_node.is_empty() {
            return Err(SatsuError::MissingField(i));
        }
        if profile.find_node(wire.to_node.as_str()).is_none() {
            return Err(SatsuError::UnknownNode(i));
        }
        match &wire.from {
            WireSource::None => return Err(SatsuError::MissingField(i)),
            WireSource::Irq(_) => {}
            WireSource::NodePort { node, .. } => {
                if profile.find_node(node.as_str()).is_none() {
                    return Err(SatsuError::UnknownNode(i));
                }
            }
        }
    }

    Ok(profile)
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..i],
            _ => {}
        }
    }
    line
}

fn unquote(val: &str) -> Option<&str> {
    let bytes = val.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
        Some(&val[1..val.len() - 1])
    } else {
        None
    }
}

fn parse_caps_list(val: &str) -> Option<SpawnCapFlags> {
    let inner = val.strip_prefix('[')?.strip_suffix(']')?.trim();
    let mut flags = SpawnCapFlags::empty();
    if inner.is_empty() {
        return Some(flags);
    }
    for item in inner.split(',') {
        let token = unquote(item.trim())?;
        match token {
            "ps2" => flags |= SpawnCapFlags::PS2_IOPORTS,
            "framebuffer" => flags |= SpawnCapFlags::FRAMEBUFFER_MMIO,
            "pci_config" => flags |= SpawnCapFlags::PCI_CONFIG,
            "virtio_blk" => flags |= SpawnCapFlags::VIRTIO_BLK,
            "virtio_net" => flags |= SpawnCapFlags::VIRTIO_NET,
            "dma_buffer" => flags |= SpawnCapFlags::DMA_BUFFER,
            _ => return None,
        }
    }
    Some(flags)
}

fn parse_wire_source(s: &str) -> Option<WireSource> {
    if let Some(gsi_str) = s.strip_prefix("irq:") {
        let gsi = parse_u32(gsi_str)?;
        return Some(WireSource::Irq(gsi));
    }
    let (node, slot) = parse_endpoint(s)?;
    Some(WireSource::NodePort { node, slot })
}

fn parse_endpoint(s: &str) -> Option<(ShortStr<24>, u8)> {
    let (node_str, slot_str) = s.split_once(':')?;
    let slot_u32 = parse_u32(slot_str)?;
    if slot_u32 as usize >= MAX_BOUND_PORTS {
        return None;
    }
    let node = ShortStr::try_from_str(node_str.trim())?;
    if node.is_empty() {
        return None;
    }
    Some((node, slot_u32 as u8))
}

fn parse_u32(s: &str) -> Option<u32> {
    let bytes = s.trim().as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut acc = 0u32;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(acc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tsundoku_abi::schema;

    #[test]
    fn parses_boot_satsu_profile_cleanly() {
        let toml = r#"
# Tsundoku OS default boot profile
[profile]
name = "boot-default"

[[node]]
name = "kbd-ps2"
binary = "kbd-ps2"
subgraph = "input"
restart = "always"
caps = ["ps2"]

[[node]]
name = "router-demo"
binary = "router-demo"
subgraph = "console"
restart = "on-crash"

[[node]]
name = "fb-console"
binary = "fb-console"
subgraph = "display"
restart = "always"
caps = ["framebuffer"]

[[wire]]
from = "irq:1"
to = "kbd-ps2:0"
schema = "tsundoku.hw.irq.v1"

[[wire]]
from = "kbd-ps2:1"
to = "router-demo:0"
schema = "tsundoku.input.key.v1"

[[wire]]
from = "router-demo:1"
to = "fb-console:0"
schema = "tsundoku.console.text.v1"
"#;

        let parsed = parse_satsu(toml).unwrap();
        assert_eq!(parsed.name.as_str(), "boot-default");
        assert_eq!(parsed.nodes().len(), 3);
        assert_eq!(parsed.wires().len(), 3);
        assert_eq!(parsed.nodes()[0].caps, SpawnCapFlags::PS2_IOPORTS);
        assert_eq!(parsed.nodes()[0].restart, RestartPolicy::Always);
        assert_eq!(parsed.nodes()[1].restart, RestartPolicy::OnCrash);
        assert_eq!(parsed.nodes()[2].caps, SpawnCapFlags::FRAMEBUFFER_MMIO);
        assert_eq!(parsed.wires()[0].from, WireSource::Irq(1));
        assert_eq!(parsed.wires()[0].schema_id, schema::IRQ_EVENT_V1);
        assert_eq!(parsed.wires()[1].schema_id, schema::KEY_EVENT_V1);
        assert_eq!(parsed.wires()[2].schema_id, schema::CONSOLE_TEXT_V1);
    }

    #[test]
    fn rejects_unknown_wire_target_and_duplicate_nodes() {
        let bad_wire = r#"
[profile]
name = "bad"
[[node]]
name = "a"
[[wire]]
from = "a:0"
to = "missing:0"
schema = "tsundoku.input.key.v1"
"#;
        assert_eq!(parse_satsu(bad_wire), Err(SatsuError::UnknownNode(0)));

        let dup_node = r#"
[profile]
name = "dup"
[[node]]
name = "a"
[[node]]
name = "a"
"#;
        assert_eq!(parse_satsu(dup_node), Err(SatsuError::DuplicateNode(1)));
    }
}
