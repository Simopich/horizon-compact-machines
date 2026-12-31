//! Compact Machines for Horizon (`MIT`, pure `horizon-mod-api`).
//!
//! Provides pocket-dimension machine rooms (`3x3x3`, `5x5x5`, `7x7x7`) inside a
//! dedicated void dimension (`compact_machines:compact_world`), a Personal
//! Shrinking Device for entry/exit, persistent block-entity + world-index +
//! per-player return state, `/cm exit` & `/cm info` commands, and tunnel blocks
//! with cross-dimension item/fluid/energy forwarding and chunk ticket management.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

static CM_SERVER_TICK: AtomicU64 = AtomicU64::new(0);
static ROOM_GEN_RETRY: OnceLock<Mutex<BTreeMap<u32, (u64, u32)>>> = OnceLock::new();
const GEN_RETRY_COOLDOWN_TICKS: u64 = 20;
const GEN_RETRY_MAX_ATTEMPTS: u32 = 10;

fn room_gen_retry_map() -> &'static Mutex<BTreeMap<u32, (u64, u32)>> {
    ROOM_GEN_RETRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

use mod_api::{
    Block, BlockEntityPart, BlockEntityTickEvent, BlockEntityTickReply, BlockEntityTicksEvent,
    BlockPart, BlocksEvent, Command, CommandSource, Compound, DimensionSettings, Direction, FlatGenerator, Flow,
    Hooks, Host, HostSide, HostTransaction, InteractionResult, Item, ItemPart, ItemsEvent,
    LevelRef, PlayerRef, Rarity, RegisterCommandsEvent, Registrar, RegistrationContext,
    RunModCommandEvent, ServerHost, ServerTickEvent, ServerTickPhase, Tag, Text, TicketController,
    TicketOwner, UseItemEvent, UseItemOnEvent, UseWithoutItemEvent, ValidateTicketsEvent, ENERGY,
    FLAT_GENERATOR, FLUIDS, ITEMS, move_energy, move_resources,
};

pub const MOD_ID: &str = "compact_machines";
pub const COMPACT_DIMENSION: &str = "compact_machines:compact_world";
pub const MACHINE_WALL_ID: &str = "compact_machines:machine_wall";
pub const MACHINE_TUNNEL_ID: &str = "compact_machines:machine_tunnel";
pub const SHRINKING_DEVICE_ID: &str = "compact_machines:shrinking_device";

/// Cell spacing between room origins in `compact_machines:compact_world`.
pub const CELL_STRIDE: i32 = 1024;
/// Number of cells per row along the X axis before advancing Z.
pub const GRID_COLUMNS: u32 = 64;
/// Floor-shell Y coordinate of every generated room.
pub const BASE_Y: i32 = 64;

/// Supported Compact Machine tiers: `(path, display_name, interior_size, hardness)`.
pub const TIERS: &[(&str, &str, i32, f32)] = &[
    ("machine_tiny", "Tiny Compact Machine", 3, 3.0),
    ("machine_small", "Small Compact Machine", 5, 3.5),
    ("machine_normal", "Normal Compact Machine", 7, 4.0),
];

/// Valid tunnel binding face names cycled on right-click.
pub const TUNNEL_FACES: &[&str] = &["north", "south", "east", "west", "up", "down"];

/// Ticks between cross-dimension tunnel transfer cycles.
pub const TUNNEL_TICK_INTERVAL: i64 = 5;
/// Maximum items forwarded per tunnel cycle.
pub const MAX_ITEMS_PER_CYCLE: u32 = 8;
/// Maximum fluid millibuckets forwarded per tunnel cycle.
pub const MAX_FLUID_MB_PER_CYCLE: u32 = 1000;
/// Maximum FE energy forwarded per tunnel cycle.
pub const MAX_ENERGY_PER_CYCLE: u32 = 4000;

/// Ticket controller name (becomes `compact_machines:tunnel_loader`).
pub const TICKET_CONTROLLER_NAME: &str = "tunnel_loader";

/// Registered handle for the mod's chunk ticket controller.
static TUNNEL_TICKET_CONTROLLER: OnceLock<TicketController> = OnceLock::new();

// Machine block entity NBT keys
const NBT_ROOM_ID: &str = "cm_room_id";
const NBT_TIER: &str = "cm_tier";
const NBT_SIZE: &str = "cm_size";
const NBT_GENERATED: &str = "cm_generated";
const NBT_ORIGIN_X: &str = "cm_origin_x";
const NBT_ORIGIN_Y: &str = "cm_origin_y";
const NBT_ORIGIN_Z: &str = "cm_origin_z";

// Tunnel block entity NBT keys
const NBT_FACE: &str = "cm_face";
const NBT_MODE: &str = "cm_mode";
const NBT_EXT_DIM: &str = "cm_ext_dim";
const NBT_EXT_X: &str = "cm_ext_x";
const NBT_EXT_Y: &str = "cm_ext_y";
const NBT_EXT_Z: &str = "cm_ext_z";

// Player persistent data keys (nested under compound `compact_machines`)
const PLAYER_DATA_ROOT: &str = "compact_machines";
const PD_IN_ROOM: &str = "in_room";
const PD_ROOM_ID: &str = "room_id";
const PD_TIER: &str = "tier";
const PD_RET_DIM: &str = "return_dim";
const PD_RET_X: &str = "return_x";
const PD_RET_Y: &str = "return_y";
const PD_RET_Z: &str = "return_z";
const PD_RET_YAW: &str = "return_yaw";
const PD_RET_PITCH: &str = "return_pitch";
const PD_MACH_X: &str = "machine_x";
const PD_MACH_Y: &str = "machine_y";
const PD_MACH_Z: &str = "machine_z";

// World-scoped index file under `<world>/horizon-mod-data/compact_machines/`
const INDEX_FILE: &str = "rooms.dat";

/// Metadata for a single machine tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TierSpec {
    pub path: &'static str,
    pub display_name: &'static str,
    pub interior_size: i32,
}

/// Returns the [`TierSpec`] for a full block id such as `compact_machines:machine_tiny`.
pub fn tier_spec(block_id: &str) -> Option<TierSpec> {
    let short = block_id.strip_prefix("compact_machines:")?;
    TIERS
        .iter()
        .find(|(path, _, _, _)| *path == short)
        .map(|(path, display_name, interior_size, _)| TierSpec {
            path,
            display_name,
            interior_size: *interior_size,
        })
}

/// Computes the interior minimum-corner origin `[x, y, z]` for a 1-based room ID.
pub fn room_origin(room_id: u32) -> [i32; 3] {
    let index = room_id.saturating_sub(1);
    let col = (index % GRID_COLUMNS) as i32;
    let row = (index / GRID_COLUMNS) as i32;
    [col * CELL_STRIDE, BASE_Y + 1, row * CELL_STRIDE]
}

/// Exact integer bounds and key positions for a generated machine room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoomBounds {
    pub interior_min: [i32; 3],
    pub interior_max: [i32; 3],
    pub shell_min: [i32; 3],
    pub shell_max: [i32; 3],
    pub tunnel_pos: [i32; 3],
    pub spawn_block: [i32; 3],
}

impl RoomBounds {
    /// Builds the bounds for `origin` (interior min corner) and `size` (3, 5, or 7).
    pub fn from_origin(origin: [i32; 3], size: i32) -> Self {
        let [ox, oy, oz] = origin;
        let max_off = size - 1;
        let mid = size / 2;
        Self {
            interior_min: [ox, oy, oz],
            interior_max: [ox + max_off, oy + max_off, oz + max_off],
            shell_min: [ox - 1, oy - 1, oz - 1],
            shell_max: [ox + size, oy + size, oz + size],
            // Embedded in the center of the north wall at floor-eye height.
            tunnel_pos: [ox + mid, oy, oz - 1],
            spawn_block: [ox + mid, oy, oz + mid],
        }
    }

    /// Floating-point player spawn position centered on the room floor.
    pub fn spawn_pos(&self) -> [f64; 3] {
        let size_x = (self.interior_max[0] - self.interior_min[0] + 1) as f64;
        let size_z = (self.interior_max[2] - self.interior_min[2] + 1) as f64;
        [
            self.interior_min[0] as f64 + size_x / 2.0,
            self.interior_min[1] as f64,
            self.interior_min[2] as f64 + size_z / 2.0,
        ]
    }
}

/// Persistent world-level room registry stored in `rooms.dat`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomRecord {
    pub id: u32,
    pub tier: String,
    pub size: i32,
    pub generated: bool,
    pub ext_dim: String,
    pub ext_pos: [i32; 3],
    pub origin: [i32; 3],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomIndex {
    pub next_id: u32,
    pub rooms: BTreeMap<u32, RoomRecord>,
}

impl Default for RoomIndex {
    fn default() -> Self {
        Self {
            next_id: 1,
            rooms: BTreeMap::new(),
        }
    }
}

impl RoomIndex {
    /// Allocates a new unique room ID and records its metadata.
    pub fn allocate(
        &mut self,
        tier: &str,
        size: i32,
        ext_dim: String,
        ext_pos: [i32; 3],
    ) -> RoomRecord {
        let id = self.next_id.max(1);
        self.next_id = id.saturating_add(1);
        let record = RoomRecord {
            id,
            tier: tier.to_owned(),
            size,
            generated: false,
            ext_dim,
            ext_pos,
            origin: room_origin(id),
        };
        self.rooms.insert(id, record.clone());
        record
    }

    /// Encodes the registry in a deterministic, dependency-free UTF-8 format.
    pub fn encode(&self) -> String {
        let mut out = format!("next_id={}\n", self.next_id.max(1));
        for r in self.rooms.values() {
            let gen_flag = if r.generated { 1 } else { 0 };
            out.push_str(&format!(
                "room={}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}\n",
                r.id,
                r.tier,
                r.size,
                gen_flag,
                r.ext_dim,
                r.ext_pos[0],
                r.ext_pos[1],
                r.ext_pos[2],
                r.origin[0],
                r.origin[1],
                r.origin[2],
            ));
        }
        out
    }

    /// Decodes a registry previously written by [`Self::encode`].
    pub fn decode(raw: &str) -> Self {
        let mut index = Self::default();
        for line in raw.lines() {
            let line = line.trim();
            if let Some(val) = line.strip_prefix("next_id=") {
                if let Ok(parsed) = val.parse::<u32>() {
                    index.next_id = parsed.max(1);
                }
            } else if let Some(val) = line.strip_prefix("room=") {
                let parts: Vec<&str> = val.split('|').collect();
                if parts.len() != 11 {
                    continue;
                }
                let (
                    Ok(id),
                    Ok(size),
                    Ok(gen_flag),
                    Ok(ex),
                    Ok(ey),
                    Ok(ez),
                    Ok(ox),
                    Ok(oy),
                    Ok(oz),
                ) = (
                    parts[0].parse::<u32>(),
                    parts[2].parse::<i32>(),
                    parts[3].parse::<u8>(),
                    parts[5].parse::<i32>(),
                    parts[6].parse::<i32>(),
                    parts[7].parse::<i32>(),
                    parts[8].parse::<i32>(),
                    parts[9].parse::<i32>(),
                    parts[10].parse::<i32>(),
                )
                else {
                    continue;
                };
                index.rooms.insert(
                    id,
                    RoomRecord {
                        id,
                        tier: parts[1].to_owned(),
                        size,
                        generated: gen_flag != 0,
                        ext_dim: parts[4].to_owned(),
                        ext_pos: [ex, ey, ez],
                        origin: [ox, oy, oz],
                    },
                );
                if id >= index.next_id {
                    index.next_id = id.saturating_add(1);
                }
            }
        }
        index
    }
}

/// Tunnel transfer mode persisted in NBT under `cm_mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TunnelMode {
    #[default]
    All,
    Items,
    Fluids,
    Energy,
    Off,
}

impl TunnelMode {
    /// Parses a persisted mode name (case-insensitive); defaults to [`TunnelMode::All`].
    pub fn from_nbt(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "items" => Self::Items,
            "fluids" => Self::Fluids,
            "energy" => Self::Energy,
            "off" => Self::Off,
            _ => Self::All,
        }
    }

    /// Canonical lowercase NBT string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Items => "items",
            Self::Fluids => "fluids",
            Self::Energy => "energy",
            Self::Off => "off",
        }
    }

    /// Human-readable display label.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Items => "Items",
            Self::Fluids => "Fluids",
            Self::Energy => "Energy",
            Self::Off => "Off",
        }
    }

    /// Cycles `All -> Items -> Fluids -> Energy -> Off -> All`.
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Items,
            Self::Items => Self::Fluids,
            Self::Fluids => Self::Energy,
            Self::Energy => Self::Off,
            Self::Off => Self::All,
        }
    }

    pub fn allows_items(self) -> bool {
        matches!(self, Self::All | Self::Items)
    }

    pub fn allows_fluids(self) -> bool {
        matches!(self, Self::All | Self::Fluids)
    }

    pub fn allows_energy(self) -> bool {
        matches!(self, Self::All | Self::Energy)
    }
}

/// Cycles a tunnel face binding to the next cardinal/vertical direction.
pub fn next_tunnel_face(current: &str) -> &'static str {
    let idx = TUNNEL_FACES
        .iter()
        .position(|f| *f == current)
        .map_or(0, |i| (i + 1) % TUNNEL_FACES.len());
    TUNNEL_FACES[idx]
}

/// Maps a tunnel face name to a [`Direction`], defaulting to [`Direction::North`].
pub fn face_direction(face: &str) -> Direction {
    match face {
        "south" => Direction::South,
        "east" => Direction::East,
        "west" => Direction::West,
        "up" => Direction::Up,
        "down" => Direction::Down,
        _ => Direction::North,
    }
}

/// Opposite [`Direction`] for querying the face of an adjacent block facing toward the source.
pub fn opposite_direction(dir: Direction) -> Direction {
    match dir {
        Direction::North => Direction::South,
        Direction::South => Direction::North,
        Direction::East => Direction::West,
        Direction::West => Direction::East,
        Direction::Up => Direction::Down,
        Direction::Down => Direction::Up,
    }
}

/// Unit integer offset `[dx, dy, dz]` for a tunnel face name.
pub fn face_offset(face: &str) -> [i32; 3] {
    match face_direction(face) {
        Direction::North => [0, 0, -1],
        Direction::South => [0, 0, 1],
        Direction::East => [1, 0, 0],
        Direction::West => [-1, 0, 0],
        Direction::Up => [0, 1, 0],
        Direction::Down => [0, -1, 0],
    }
}

/// Computes the exterior adjacent block position (`ext_pos + dir(face)`).
pub fn exterior_neighbor_pos(ext_pos: [i32; 3], face: &str) -> [i32; 3] {
    let [dx, dy, dz] = face_offset(face);
    [ext_pos[0] + dx, ext_pos[1] + dy, ext_pos[2] + dz]
}

/// Primary interior neighbor position for an embedded north-wall tunnel (`pos + [0, 0, 1]`).
pub fn interior_neighbor_pos(tunnel_pos: [i32; 3]) -> [i32; 3] {
    [tunnel_pos[0], tunnel_pos[1], tunnel_pos[2] + 1]
}

/// All 6 candidate interior neighbor positions ordered with the north-wall inward face first.
pub fn interior_neighbor_candidates(tunnel_pos: [i32; 3]) -> [([i32; 3], Direction); 6] {
    let [x, y, z] = tunnel_pos;
    [
        ([x, y, z + 1], Direction::North),
        ([x, y, z - 1], Direction::South),
        ([x + 1, y, z], Direction::West),
        ([x - 1, y, z], Direction::East),
        ([x, y + 1, z], Direction::Down),
        ([x, y - 1, z], Direction::Up),
    ]
}

/// Converts block coordinates `[x, _, z]` into chunk coordinates `[cx, cz]`.
pub fn chunk_coords_for_block(pos: [i32; 3]) -> [i32; 2] {
    [pos[0].div_euclid(16), pos[2].div_euclid(16)]
}

fn force_chunk_ticket(
    host: &mut dyn ServerHost,
    level: LevelRef,
    owner_pos: [i32; 3],
    target_pos: [i32; 3],
    forced: bool,
) -> bool {
    let Some(controller) = TUNNEL_TICKET_CONTROLLER.get().copied() else {
        return false;
    };
    let chunk_pos = chunk_coords_for_block(target_pos);
    let Some(chunk) = level.chunk_ref(host, chunk_pos) else {
        return false;
    };
    chunk.set_mod_forced(host, controller, TicketOwner::Block(owner_pos), forced, false)
}

fn ensure_room_chunk_tickets(host: &mut dyn ServerHost, record: &RoomRecord) {
    let bounds = RoomBounds::from_origin(record.origin, record.size);
    if let Some(ext_level) = host.level(&record.ext_dim) {
        force_chunk_ticket(host, ext_level, record.ext_pos, record.ext_pos, true);
    }
    if let Some(compact_level) = host.level(COMPACT_DIMENSION) {
        force_chunk_ticket(
            host,
            compact_level,
            bounds.tunnel_pos,
            bounds.tunnel_pos,
            true,
        );
        // Also cover the opposite corner if a room straddles a chunk boundary.
        let min_chunk = chunk_coords_for_block(bounds.shell_min);
        let max_chunk = chunk_coords_for_block(bounds.shell_max);
        if max_chunk != min_chunk {
            force_chunk_ticket(host, compact_level, bounds.tunnel_pos, bounds.shell_max, true);
        }
    }
}

fn load_index(host: &dyn ServerHost) -> RoomIndex {
    let Ok(path) = mod_api::ConfigPath::new(INDEX_FILE) else {
        return RoomIndex::default();
    };
    match host.world_data_files().read(&path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(|s| RoomIndex::decode(&s))
            .unwrap_or_default(),
        Err(_) => RoomIndex::default(),
    }
}

fn save_index(host: &dyn ServerHost, index: &RoomIndex) {
    if let Ok(path) = mod_api::ConfigPath::new(INDEX_FILE) {
        let _ = host
            .world_data_files()
            .write(&path, index.encode().as_bytes());
    }
}

fn get_int(nbt: &Compound, key: &str) -> Option<i32> {
    match nbt.get(&key.into()) {
        Some(Tag::Int(n)) => Some(*n),
        _ => None,
    }
}

fn get_byte(nbt: &Compound, key: &str) -> Option<i8> {
    match nbt.get(&key.into()) {
        Some(Tag::Byte(b)) => Some(*b),
        _ => None,
    }
}

fn get_double(nbt: &Compound, key: &str) -> Option<f64> {
    match nbt.get(&key.into()) {
        Some(Tag::Double(d)) => Some(f64::from_bits(*d)),
        _ => None,
    }
}

fn get_float(nbt: &Compound, key: &str) -> Option<f32> {
    match nbt.get(&key.into()) {
        Some(Tag::Float(f)) => Some(f32::from_bits(*f)),
        _ => None,
    }
}

fn get_string(nbt: &Compound, key: &str) -> Option<String> {
    match nbt.get(&key.into()) {
        Some(Tag::String(s)) => s.to_string().ok(),
        _ => None,
    }
}

fn write_machine_open_waila_nbt(nbt: &mut Compound, room_id: u32, tier: &str, size: i32) {
    let mut ow = Compound::new();
    ow.insert(
        "lines".into(),
        Tag::List(vec![
            Tag::String(format!("Room: #{room_id}").as_str().into()),
            Tag::String(format!("Tier: {tier} ({size}x{size}x{size})").as_str().into()),
        ]),
    );
    nbt.insert("open_waila".into(), Tag::Compound(ow));
}

fn write_tunnel_open_waila_nbt(nbt: &mut Compound, face: &str, mode: &str, ext_dim: &str) {
    let mut ow = Compound::new();
    ow.insert(
        "lines".into(),
        Tag::List(vec![
            Tag::String(format!("Face: {face}").as_str().into()),
            Tag::String(format!("Mode: {mode}").as_str().into()),
            Tag::String(format!("Exterior: {ext_dim}").as_str().into()),
        ]),
    );
    nbt.insert("open_waila".into(), Tag::Compound(ow));
}

fn send_msg(host: &mut dyn ServerHost, player: PlayerRef, text: impl Into<String>) {
    let _ = player.tell(host, Text::literal(text.into()));
}

fn send_action_bar(host: &mut dyn ServerHost, player: PlayerRef, text: impl Into<String>) {
    let _ = player.action_bar(host, Text::literal(text.into()));
}

#[derive(Clone, Debug)]
struct SavedReturn {
    in_room: bool,
    room_id: u32,
    tier: String,
    return_dim: String,
    return_pos: [f64; 3],
    return_rot: [f32; 2],
    machine_pos: [i32; 3],
}

fn read_saved_return(host: &dyn ServerHost, player: PlayerRef) -> Option<SavedReturn> {
    let root = player.persistent_data(host)?;
    let Tag::Compound(data) = root.get(&PLAYER_DATA_ROOT.into())? else {
        return None;
    };
    let in_room = get_byte(data, PD_IN_ROOM).unwrap_or(0) != 0;
    let room_id = get_int(data, PD_ROOM_ID).unwrap_or(0).max(0) as u32;
    let tier = get_string(data, PD_TIER).unwrap_or_else(|| "tiny".to_owned());
    let return_dim =
        get_string(data, PD_RET_DIM).unwrap_or_else(|| "minecraft:overworld".to_owned());
    let rx = get_double(data, PD_RET_X)?;
    let ry = get_double(data, PD_RET_Y)?;
    let rz = get_double(data, PD_RET_Z)?;
    let yaw = get_float(data, PD_RET_YAW).unwrap_or(0.0);
    let pitch = get_float(data, PD_RET_PITCH).unwrap_or(0.0);
    let mx = get_int(data, PD_MACH_X).unwrap_or(0);
    let my = get_int(data, PD_MACH_Y).unwrap_or(0);
    let mz = get_int(data, PD_MACH_Z).unwrap_or(0);
    Some(SavedReturn {
        in_room,
        room_id,
        tier,
        return_dim,
        return_pos: [rx, ry, rz],
        return_rot: [yaw, pitch],
        machine_pos: [mx, my, mz],
    })
}

fn write_saved_return(host: &mut dyn ServerHost, player: PlayerRef, state: &SavedReturn) {
    let mut root = player.persistent_data(host).unwrap_or_default();
    let mut data = Compound::new();
    data.insert(
        PD_IN_ROOM.into(),
        Tag::Byte(if state.in_room { 1 } else { 0 }),
    );
    data.insert(PD_ROOM_ID.into(), Tag::Int(state.room_id as i32));
    data.insert(PD_TIER.into(), Tag::String(state.tier.as_str().into()));
    data.insert(
        PD_RET_DIM.into(),
        Tag::String(state.return_dim.as_str().into()),
    );
    data.insert(PD_RET_X.into(), Tag::Double(state.return_pos[0].to_bits()));
    data.insert(PD_RET_Y.into(), Tag::Double(state.return_pos[1].to_bits()));
    data.insert(PD_RET_Z.into(), Tag::Double(state.return_pos[2].to_bits()));
    data.insert(PD_RET_YAW.into(), Tag::Float(state.return_rot[0].to_bits()));
    data.insert(
        PD_RET_PITCH.into(),
        Tag::Float(state.return_rot[1].to_bits()),
    );
    data.insert(PD_MACH_X.into(), Tag::Int(state.machine_pos[0]));
    data.insert(PD_MACH_Y.into(), Tag::Int(state.machine_pos[1]));
    data.insert(PD_MACH_Z.into(), Tag::Int(state.machine_pos[2]));
    root.insert(PLAYER_DATA_ROOT.into(), Tag::Compound(data));
    let _ = player.set_persistent_data(host, root);
}

/// Floor block position directly underneath the player's spawn point.
pub fn floor_check_pos(bounds: RoomBounds) -> [i32; 3] {
    [bounds.spawn_block[0], bounds.shell_min[1], bounds.spawn_block[2]]
}

fn is_machine_wall(host: &dyn ServerHost, level: LevelRef, pos: [i32; 3]) -> bool {
    level
        .block(host, pos)
        .is_some_and(|b| b.id(host) == MACHINE_WALL_ID)
}

fn hold_player_at_spawn(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    dest: [f64; 3],
    rot: Option<[f32; 2]>,
) {
    let entity = player.entity();
    let _ = player.set_velocity(host, [0.0, 0.0, 0.0]);
    let _ = entity.set_velocity(host, [0.0, 0.0, 0.0]);
    let _ = entity.reset_fall_distance(host);
    let _ = entity.teleport_to(host, dest, rot);
}

fn finalize_generated_room(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    index: &mut RoomIndex,
    record: &RoomRecord,
    dest: [f64; 3],
) {
    let mut updated = record.clone();
    updated.generated = true;
    index.rooms.insert(updated.id, updated.clone());
    save_index(host, index);

    if let Some(ext_level) = host.level(&updated.ext_dim)
        && let Some(be) = host.block_entity(ext_level, updated.ext_pos)
    {
        let mut nbt = be.data(host).unwrap_or_default();
        nbt.insert(NBT_GENERATED.into(), Tag::Byte(1));
        let _ = be.merge_data(host, nbt);
        let _ = be.set_changed(host);
    }

    hold_player_at_spawn(host, player, dest, None);
    send_msg(
        host,
        player,
        format!("[Compact Machines] Room #{} ready!", updated.id),
    );
}

fn ensure_compact_rooms_for_online_players(host: &mut dyn ServerHost) {
    let tick = CM_SERVER_TICK.fetch_add(1, Ordering::Relaxed) + 1;
    let Some(compact_level) = host.level(COMPACT_DIMENSION) else {
        return;
    };
    let Some(players) = compact_level.online_players(host) else {
        return;
    };
    if players.is_empty() {
        return;
    }

    let mut index = load_index(host);
    for player in players {
        let Some(saved) = read_saved_return(host, player) else {
            continue;
        };
        if saved.room_id == 0 {
            continue;
        }
        let Some(record) = index.rooms.get(&saved.room_id).cloned() else {
            continue;
        };

        let bounds = RoomBounds::from_origin(record.origin, record.size);
        let floor_pos = floor_check_pos(bounds);
        let floor_block = compact_level.block(host, floor_pos);
        let floor_is_wall = floor_block
            .as_ref()
            .is_some_and(|b| b.id(host) == MACHINE_WALL_ID);
        if floor_is_wall && record.generated {
            if let Ok(mut map) = room_gen_retry_map().lock() {
                map.remove(&record.id);
            }
            continue;
        }
        // Chunk still loading: never spam teleport_to() / forceload() every tick!
        if record.generated && floor_block.is_none() {
            continue;
        }

        let dest = bounds.spawn_pos();
        // Safety net only if the player actually dropped below the room floor.
        if let Some(pos) = player.entity().position(host)
            && pos[1] < (bounds.shell_min[1] as f64)
        {
            hold_player_at_spawn(host, player, dest, None);
        }

        if floor_is_wall && !record.generated {
            finalize_generated_room(host, player, &mut index, &record, dest);
            if let Ok(mut map) = room_gen_retry_map().lock() {
                map.remove(&record.id);
            }
            continue;
        }

        // Throttle shell generation retries so clients never hit a Loading Terrain loop.
        let allow_retry = match room_gen_retry_map().lock() {
            Ok(mut map) => {
                let entry = map.entry(record.id).or_insert((0, 0));
                if entry.1 >= GEN_RETRY_MAX_ATTEMPTS {
                    false
                } else if entry.0 == 0 || tick.saturating_sub(entry.0) >= GEN_RETRY_COOLDOWN_TICKS {
                    entry.0 = tick;
                    entry.1 = entry.1.saturating_add(1);
                    true
                } else {
                    false
                }
            }
            Err(_) => false,
        };
        if !allow_retry {
            continue;
        }

        let generated_now = generate_room_shell(host, compact_level, &record);
        if generated_now {
            finalize_generated_room(host, player, &mut index, &record, dest);
            if let Ok(mut map) = room_gen_retry_map().lock() {
                map.remove(&record.id);
            }
        }
    }
}

/// Builds the walled interior cube and embedded tunnel block for a room.
fn generate_room_shell(
    host: &mut dyn ServerHost,
    compact_level: LevelRef,
    room: &RoomRecord,
) -> bool {
    let bounds = RoomBounds::from_origin(room.origin, room.size);
    let [x0, y0, z0] = bounds.shell_min;
    let [x1, y1, z1] = bounds.shell_max;
    let [tx, ty, tz] = bounds.tunnel_pos;

    let _ = host.commands().run_command(&format!(
        "execute in {COMPACT_DIMENSION} run forceload add {x0} {z0} {x1} {z1}"
    ));
    let filled = host.commands().run_command(&format!(
        "execute in {COMPACT_DIMENSION} run fill {x0} {y0} {z0} {x1} {y1} {z1} {MACHINE_WALL_ID} hollow"
    ));
    let [lx, ly, lz] = [
        bounds.spawn_block[0],
        bounds.interior_max[1],
        bounds.spawn_block[2],
    ];
    let _ = host.commands().run_command(&format!(
        "execute in {COMPACT_DIMENSION} run setblock {tx} {ty} {tz} {MACHINE_TUNNEL_ID} replace"
    ));
    let _ = host.commands().run_command(&format!(
        "execute in {COMPACT_DIMENSION} run setblock {lx} {ly} {lz} minecraft:lantern[hanging=true] replace"
    ));

    let floor_pos = floor_check_pos(bounds);
    if !filled && !is_machine_wall(host, compact_level, floor_pos) {
        return false;
    }

    // Bind the embedded tunnel block entity to this room and exterior machine.
    if let Some(tunnel_be) = host.block_entity(compact_level, bounds.tunnel_pos) {
        let mut nbt = tunnel_be.data(host).unwrap_or_default();
        nbt.insert(NBT_ROOM_ID.into(), Tag::Int(room.id as i32));
        nbt.insert(NBT_FACE.into(), Tag::String("north".into()));
        nbt.insert(NBT_MODE.into(), Tag::String(TunnelMode::All.as_str().into()));
        nbt.insert(NBT_EXT_DIM.into(), Tag::String(room.ext_dim.as_str().into()));
        nbt.insert(NBT_EXT_X.into(), Tag::Int(room.ext_pos[0]));
        nbt.insert(NBT_EXT_Y.into(), Tag::Int(room.ext_pos[1]));
        nbt.insert(NBT_EXT_Z.into(), Tag::Int(room.ext_pos[2]));
        write_tunnel_open_waila_nbt(&mut nbt, "north", TunnelMode::All.as_str(), &room.ext_dim);
        let _ = tunnel_be.merge_data(host, nbt);
        let _ = tunnel_be.set_changed(host);
    }

    ensure_room_chunk_tickets(host, room);
    true
}

fn ensure_machine_room(
    host: &mut dyn ServerHost,
    ext_level: LevelRef,
    pos: [i32; 3],
    spec: TierSpec,
) -> Option<RoomRecord> {
    let be = host.block_entity(ext_level, pos)?;
    let mut nbt = be.data(host).unwrap_or_default();
    let ext_dim = ext_level.dimension_id().to_owned();

    let mut index = load_index(host);
    let existing_id = get_int(&nbt, NBT_ROOM_ID).filter(|&n| n > 0).map(|n| n as u32);

    let mut record = if let Some(id) = existing_id {
        if let Some(found) = index.rooms.get(&id).cloned() {
            found
        } else {
            let origin = [
                get_int(&nbt, NBT_ORIGIN_X).unwrap_or_else(|| room_origin(id)[0]),
                get_int(&nbt, NBT_ORIGIN_Y).unwrap_or_else(|| room_origin(id)[1]),
                get_int(&nbt, NBT_ORIGIN_Z).unwrap_or_else(|| room_origin(id)[2]),
            ];
            let rec = RoomRecord {
                id,
                tier: spec.path.to_owned(),
                size: spec.interior_size,
                generated: get_byte(&nbt, NBT_GENERATED).unwrap_or(0) != 0,
                ext_dim: ext_dim.clone(),
                ext_pos: pos,
                origin,
            };
            index.rooms.insert(id, rec.clone());
            if id >= index.next_id {
                index.next_id = id.saturating_add(1);
            }
            rec
        }
    } else {
        index.allocate(spec.path, spec.interior_size, ext_dim.clone(), pos)
    };

    // Keep exterior coordinates synced if moved/re-indexed.
    record.ext_dim = ext_dim;
    record.ext_pos = pos;
    record.tier = spec.path.to_owned();
    record.size = spec.interior_size;

    // Generate the walled cube on first entry.
    if !record.generated
        && let Some(compact_level) = host.level(COMPACT_DIMENSION)
        && generate_room_shell(host, compact_level, &record)
    {
        record.generated = true;
    }

    index.rooms.insert(record.id, record.clone());
    save_index(host, &index);
    ensure_room_chunk_tickets(host, &record);

    nbt.insert(NBT_ROOM_ID.into(), Tag::Int(record.id as i32));
    nbt.insert(NBT_TIER.into(), Tag::String(record.tier.as_str().into()));
    nbt.insert(NBT_SIZE.into(), Tag::Int(record.size));
    nbt.insert(
        NBT_GENERATED.into(),
        Tag::Byte(if record.generated { 1 } else { 0 }),
    );
    nbt.insert(NBT_ORIGIN_X.into(), Tag::Int(record.origin[0]));
    nbt.insert(NBT_ORIGIN_Y.into(), Tag::Int(record.origin[1]));
    nbt.insert(NBT_ORIGIN_Z.into(), Tag::Int(record.origin[2]));
    write_machine_open_waila_nbt(&mut nbt, record.id, &record.tier, record.size);
    let _ = be.merge_data(host, nbt);
    let _ = be.set_changed(host);

    Some(record)
}

fn show_machine_info(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    level: LevelRef,
    pos: [i32; 3],
    spec: TierSpec,
) {
    let nbt = host
        .block_entity(level, pos)
        .and_then(|be| be.data(host))
        .unwrap_or_default();
    let room_id = get_int(&nbt, NBT_ROOM_ID).unwrap_or(0);
    let generated = get_byte(&nbt, NBT_GENERATED).unwrap_or(0) != 0;
    let size = spec.interior_size;

    if room_id > 0 {
        let origin = [
            get_int(&nbt, NBT_ORIGIN_X).unwrap_or_else(|| room_origin(room_id as u32)[0]),
            get_int(&nbt, NBT_ORIGIN_Y).unwrap_or_else(|| room_origin(room_id as u32)[1]),
            get_int(&nbt, NBT_ORIGIN_Z).unwrap_or_else(|| room_origin(room_id as u32)[2]),
        ];
        send_msg(
            host,
            player,
            format!(
                "[Compact Machines] {} | Room #{room_id} ({size}x{size}x{size}) | Generated: {} | Origin: ({}, {}, {})",
                spec.display_name,
                if generated { "yes" } else { "pending" },
                origin[0],
                origin[1],
                origin[2]
            ),
        );
    } else {
        send_msg(
            host,
            player,
            format!(
                "[Compact Machines] {} ({size}x{size}x{size}) | Unassigned — right-click with a Personal Shrinking Device to enter.",
                spec.display_name
            ),
        );
    }
}

fn enter_machine(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    ext_level: LevelRef,
    pos: [i32; 3],
    spec: TierSpec,
) {
    let Some(mut record) = ensure_machine_room(host, ext_level, pos, spec) else {
        send_msg(
            host,
            player,
            "[Compact Machines] Failed to initialize machine room.",
        );
        return;
    };

    let entity = player.entity();
    let cur_pos = entity
        .position(host)
        .unwrap_or([pos[0] as f64 + 0.5, pos[1] as f64 + 1.0, pos[2] as f64 + 0.5]);
    let cur_rot = entity.rotation(host).unwrap_or([0.0, 0.0]);
    let cur_dim = player
        .dimension(host)
        .map_or_else(|| ext_level.dimension_id().to_owned(), |d| d.to_string());

    let saved = SavedReturn {
        in_room: true,
        room_id: record.id,
        tier: record.tier.clone(),
        return_dim: cur_dim,
        return_pos: cur_pos,
        return_rot: cur_rot,
        machine_pos: pos,
    };
    write_saved_return(host, player, &saved);

    let bounds = RoomBounds::from_origin(record.origin, record.size);
    let dest = bounds.spawn_pos();

    // Pre-generate the room shell BEFORE teleporting so the chunk, floor, tunnel,
    // and lantern are already in place when the client switches dimensions.
    if !record.generated
        && let Some(compact_level) = host.level(COMPACT_DIMENSION)
        && generate_room_shell(host, compact_level, &record)
    {
        let mut index = load_index(host);
        record.generated = true;
        index.rooms.insert(record.id, record.clone());
        save_index(host, &index);
        if let Some(ext_be) = host.block_entity(ext_level, pos) {
            let mut nbt = ext_be.data(host).unwrap_or_default();
            nbt.insert(NBT_GENERATED.into(), Tag::Byte(1));
            let _ = ext_be.merge_data(host, nbt);
            let _ = ext_be.set_changed(host);
        }
    }

    if entity.teleport_to_level(host, COMPACT_DIMENSION, dest, Some([180.0, 0.0])) {
        if let Ok(mut map) = room_gen_retry_map().lock() {
            map.remove(&record.id);
        }
        send_action_bar(
            host,
            player,
            format!(
                "Entered {} #{} ({}x{}x{}) — /cm exit to leave",
                spec.display_name, record.id, record.size, record.size, record.size
            ),
        );
    } else {
        send_msg(
            host,
            player,
            "[Compact Machines] Could not teleport into compact dimension.",
        );
    }
}

fn exit_machine(host: &mut dyn ServerHost, player: PlayerRef) -> bool {
    let Some(mut saved) = read_saved_return(host, player) else {
        send_msg(
            host,
            player,
            "[Compact Machines] No saved exterior return position found.",
        );
        return false;
    };
    let entity = player.entity();
    let target_dim = if saved.return_dim == COMPACT_DIMENSION {
        "minecraft:overworld"
    } else {
        saved.return_dim.as_str()
    };
    let moved = entity.teleport_to_level(
        host,
        target_dim,
        saved.return_pos,
        Some(saved.return_rot),
    );
    if moved {
        let _ = player.set_velocity(host, [0.0, 0.0, 0.0]);
        let _ = entity.set_velocity(host, [0.0, 0.0, 0.0]);
        let _ = entity.reset_fall_distance(host);
        saved.in_room = false;
        write_saved_return(host, player, &saved);
        send_action_bar(
            host,
            player,
            format!("Exited Compact Machine #{}", saved.room_id),
        );
        true
    } else {
        send_msg(
            host,
            player,
            format!(
                "[Compact Machines] Failed to return to {} ({:.1}, {:.1}, {:.1}).",
                target_dim, saved.return_pos[0], saved.return_pos[1], saved.return_pos[2]
            ),
        );
        false
    }
}

fn player_is_in_compact_dim(host: &dyn ServerHost, player: PlayerRef) -> bool {
    player
        .dimension(host)
        .is_some_and(|d| d.to_string() == COMPACT_DIMENSION)
}

pub struct CompactMachinePart;

#[mod_api::horizon_part]
impl BlockPart for CompactMachinePart {
    fn use_without_item(
        &self,
        host: &mut dyn ServerHost,
        event: &mut UseWithoutItemEvent<'_>,
    ) -> Option<InteractionResult> {
        let player = host.player(event.click.player)?;
        let level = player.level(host)?;
        let block_id = level.block(host, event.click.pos)?.id(host);
        let spec = tier_spec(&block_id)?;
        show_machine_info(host, player, level, event.click.pos, spec);
        Some(InteractionResult::Consume)
    }

    fn use_item_on(
        &self,
        host: &mut dyn ServerHost,
        event: &mut UseItemOnEvent<'_>,
    ) -> Option<InteractionResult> {
        let player = host.player(event.click.player)?;
        let level = player.level(host)?;
        let block_id = level.block(host, event.click.pos)?.id(host);
        let spec = tier_spec(&block_id)?;

        let held_id = event.click.stack.map(|s| s.item().id(host));
        let sneaking = player.entity().is_shift_key_down(host).unwrap_or(false);

        if held_id.as_deref() == Some(SHRINKING_DEVICE_ID) && !sneaking {
            enter_machine(host, player, level, event.click.pos, spec);
            return Some(InteractionResult::SuccessServer);
        }

        show_machine_info(host, player, level, event.click.pos, spec);
        Some(InteractionResult::Consume)
    }
}

#[mod_api::horizon_part]
impl BlockEntityPart for CompactMachinePart {}

pub struct TunnelPart;

fn format_tunnel_status(
    face: &str,
    mode: TunnelMode,
    room_id: i32,
    ext_dim: &str,
    ext_pos: [i32; 3],
) -> String {
    if room_id > 0 {
        format!(
            "[Compact Machines] Tunnel face: {face} | Mode: {} | Room #{room_id} | Exterior: {ext_dim} ({}, {}, {})",
            mode.display_name(),
            ext_pos[0],
            ext_pos[1],
            ext_pos[2]
        )
    } else {
        format!(
            "[Compact Machines] Tunnel face: {face} | Mode: {} (unlinked)",
            mode.display_name()
        )
    }
}

fn cycle_tunnel_face(host: &mut dyn ServerHost, player: PlayerRef, level: LevelRef, pos: [i32; 3]) {
    let Some(be) = host.block_entity(level, pos) else {
        return;
    };
    let mut nbt = be.data(host).unwrap_or_default();
    let cur_face = get_string(&nbt, NBT_FACE).unwrap_or_else(|| "north".to_owned());
    let next_face = next_tunnel_face(&cur_face);
    let mode = get_string(&nbt, NBT_MODE)
        .map(|s| TunnelMode::from_nbt(&s))
        .unwrap_or_default();
    let room_id = get_int(&nbt, NBT_ROOM_ID).unwrap_or(0);
    let ext_dim = get_string(&nbt, NBT_EXT_DIM).unwrap_or_else(|| "unlinked".to_owned());
    let ext_pos = [
        get_int(&nbt, NBT_EXT_X).unwrap_or(0),
        get_int(&nbt, NBT_EXT_Y).unwrap_or(0),
        get_int(&nbt, NBT_EXT_Z).unwrap_or(0),
    ];

    nbt.insert(NBT_FACE.into(), Tag::String(next_face.into()));
    write_tunnel_open_waila_nbt(&mut nbt, next_face, mode.as_str(), &ext_dim);
    let _ = be.merge_data(host, nbt);
    let _ = be.set_changed(host);

    send_msg(
        host,
        player,
        format_tunnel_status(next_face, mode, room_id, &ext_dim, ext_pos),
    );
}

fn cycle_tunnel_mode(host: &mut dyn ServerHost, player: PlayerRef, level: LevelRef, pos: [i32; 3]) {
    let Some(be) = host.block_entity(level, pos) else {
        return;
    };
    let mut nbt = be.data(host).unwrap_or_default();
    let face = get_string(&nbt, NBT_FACE).unwrap_or_else(|| "north".to_owned());
    let cur_mode = get_string(&nbt, NBT_MODE)
        .map(|s| TunnelMode::from_nbt(&s))
        .unwrap_or_default();
    let next_mode = cur_mode.next();
    let room_id = get_int(&nbt, NBT_ROOM_ID).unwrap_or(0);
    let ext_dim = get_string(&nbt, NBT_EXT_DIM).unwrap_or_else(|| "unlinked".to_owned());
    let ext_pos = [
        get_int(&nbt, NBT_EXT_X).unwrap_or(0),
        get_int(&nbt, NBT_EXT_Y).unwrap_or(0),
        get_int(&nbt, NBT_EXT_Z).unwrap_or(0),
    ];

    nbt.insert(NBT_MODE.into(), Tag::String(next_mode.as_str().into()));
    write_tunnel_open_waila_nbt(&mut nbt, &face, next_mode.as_str(), &ext_dim);
    let _ = be.merge_data(host, nbt);
    let _ = be.set_changed(host);

    send_msg(
        host,
        player,
        format_tunnel_status(&face, next_mode, room_id, &ext_dim, ext_pos),
    );
}

fn transfer_items_through_tunnel(
    host: &mut dyn ServerHost,
    compact_level: LevelRef,
    tunnel_pos: [i32; 3],
    ext_level: LevelRef,
    ext_adj_pos: [i32; 3],
    ext_side: Direction,
) -> bool {
    let Some(ext_items) = ext_level.capability(host, &ITEMS, ext_adj_pos, Some(ext_side)) else {
        return false;
    };
    for (int_pos, int_side) in interior_neighbor_candidates(tunnel_pos) {
        let Some(int_items) = compact_level.capability(host, &ITEMS, int_pos, Some(int_side))
        else {
            continue;
        };
        // Export interior -> exterior first; only pull exterior -> interior if nothing exported.
        let exported = host
            .transaction(|host, tx| {
                move_resources(host, &int_items, &ext_items, |_| true, MAX_ITEMS_PER_CYCLE, tx)
            })
            .unwrap_or(0);
        if exported > 0 {
            return true;
        }
        let imported = host
            .transaction(|host, tx| {
                move_resources(host, &ext_items, &int_items, |_| true, MAX_ITEMS_PER_CYCLE, tx)
            })
            .unwrap_or(0);
        if imported > 0 {
            return true;
        }
    }
    false
}

fn transfer_fluids_through_tunnel(
    host: &mut dyn ServerHost,
    compact_level: LevelRef,
    tunnel_pos: [i32; 3],
    ext_level: LevelRef,
    ext_adj_pos: [i32; 3],
    ext_side: Direction,
) -> bool {
    let Some(ext_fluids) = ext_level.capability(host, &FLUIDS, ext_adj_pos, Some(ext_side)) else {
        return false;
    };
    for (int_pos, int_side) in interior_neighbor_candidates(tunnel_pos) {
        let Some(int_fluids) = compact_level.capability(host, &FLUIDS, int_pos, Some(int_side))
        else {
            continue;
        };
        let exported = host
            .transaction(|host, tx| {
                move_resources(
                    host,
                    &int_fluids,
                    &ext_fluids,
                    |_| true,
                    MAX_FLUID_MB_PER_CYCLE,
                    tx,
                )
            })
            .unwrap_or(0);
        if exported > 0 {
            return true;
        }
        let imported = host
            .transaction(|host, tx| {
                move_resources(
                    host,
                    &ext_fluids,
                    &int_fluids,
                    |_| true,
                    MAX_FLUID_MB_PER_CYCLE,
                    tx,
                )
            })
            .unwrap_or(0);
        if imported > 0 {
            return true;
        }
    }
    false
}

fn transfer_energy_through_tunnel(
    host: &mut dyn ServerHost,
    compact_level: LevelRef,
    tunnel_pos: [i32; 3],
    ext_level: LevelRef,
    ext_adj_pos: [i32; 3],
    ext_side: Direction,
) -> bool {
    let Some(ext_energy) = ext_level.capability(host, &ENERGY, ext_adj_pos, Some(ext_side)) else {
        return false;
    };
    for (int_pos, int_side) in interior_neighbor_candidates(tunnel_pos) {
        let Some(int_energy) = compact_level.capability(host, &ENERGY, int_pos, Some(int_side))
        else {
            continue;
        };
        let ext_amt = ext_energy.amount(host);
        let int_amt = int_energy.amount(host);
        // Equalize toward the lower side so FE never oscillates back and forth.
        let moved = if ext_amt > int_amt {
            let max = (ext_amt - int_amt).div_ceil(2).min(MAX_ENERGY_PER_CYCLE);
            host.transaction(|host, tx| move_energy(host, &ext_energy, &int_energy, max, tx))
                .unwrap_or(0)
        } else if int_amt > ext_amt {
            let max = (int_amt - ext_amt).div_ceil(2).min(MAX_ENERGY_PER_CYCLE);
            host.transaction(|host, tx| move_energy(host, &int_energy, &ext_energy, max, tx))
                .unwrap_or(0)
        } else {
            0
        };
        if moved > 0 {
            return true;
        }
    }
    false
}

fn tick_tunnel(
    host: &mut dyn ServerHost,
    tunnel_pos: [i32; 3],
    nbt: &Compound,
) {
    let room_id = get_int(nbt, NBT_ROOM_ID).unwrap_or(0);
    if room_id <= 0 {
        return;
    }
    let mode = get_string(nbt, NBT_MODE)
        .map(|s| TunnelMode::from_nbt(&s))
        .unwrap_or_default();
    if mode == TunnelMode::Off {
        return;
    }
    let Some(compact_level) = host.level(COMPACT_DIMENSION) else {
        return;
    };
    let stagger = (tunnel_pos[0].wrapping_mul(31) ^ tunnel_pos[2]).rem_euclid(TUNNEL_TICK_INTERVAL as i32) as i64;
    if let Some(time) = compact_level.game_time(host)
        && (time + stagger).rem_euclid(TUNNEL_TICK_INTERVAL) != 0
    {
        return;
    }

    let Some(ext_dim) = get_string(nbt, NBT_EXT_DIM) else {
        return;
    };
    let (Some(ex), Some(ey), Some(ez)) = (
        get_int(nbt, NBT_EXT_X),
        get_int(nbt, NBT_EXT_Y),
        get_int(nbt, NBT_EXT_Z),
    ) else {
        return;
    };
    let ext_pos = [ex, ey, ez];
    let face = get_string(nbt, NBT_FACE).unwrap_or_else(|| "north".to_owned());

    let Some(ext_level) = host.level(&ext_dim) else {
        return;
    };

    // Keep linked exterior & room chunks forced while the tunnel is active.
    force_chunk_ticket(host, ext_level, ext_pos, ext_pos, true);
    force_chunk_ticket(host, compact_level, tunnel_pos, tunnel_pos, true);

    let ext_adj_pos = exterior_neighbor_pos(ext_pos, &face);
    let ext_side = opposite_direction(face_direction(&face));

    if mode.allows_items() {
        let _ = transfer_items_through_tunnel(
            host,
            compact_level,
            tunnel_pos,
            ext_level,
            ext_adj_pos,
            ext_side,
        );
    }
    if mode.allows_fluids() {
        let _ = transfer_fluids_through_tunnel(
            host,
            compact_level,
            tunnel_pos,
            ext_level,
            ext_adj_pos,
            ext_side,
        );
    }
    if mode.allows_energy() {
        let _ = transfer_energy_through_tunnel(
            host,
            compact_level,
            tunnel_pos,
            ext_level,
            ext_adj_pos,
            ext_side,
        );
    }
}

#[mod_api::horizon_part]
impl BlockPart for TunnelPart {
    fn use_without_item(
        &self,
        host: &mut dyn ServerHost,
        event: &mut UseWithoutItemEvent<'_>,
    ) -> Option<InteractionResult> {
        let player = host.player(event.click.player)?;
        let level = player.level(host)?;
        let sneaking = player.entity().is_shift_key_down(host).unwrap_or(false);
        if sneaking {
            cycle_tunnel_mode(host, player, level, event.click.pos);
        } else {
            cycle_tunnel_face(host, player, level, event.click.pos);
        }
        Some(InteractionResult::Consume)
    }

    fn use_item_on(
        &self,
        host: &mut dyn ServerHost,
        event: &mut UseItemOnEvent<'_>,
    ) -> Option<InteractionResult> {
        let player = host.player(event.click.player)?;
        let level = player.level(host)?;
        let sneaking = player.entity().is_shift_key_down(host).unwrap_or(false);
        if sneaking {
            cycle_tunnel_mode(host, player, level, event.click.pos);
        } else {
            cycle_tunnel_face(host, player, level, event.click.pos);
        }
        Some(InteractionResult::Consume)
    }
}

#[mod_api::horizon_part]
impl BlockEntityPart for TunnelPart {
    fn block_entity_ticks(&self, _host: &dyn Host, event: &mut BlockEntityTicksEvent<'_>) {
        if event.block == MACHINE_TUNNEL_ID {
            event.ticks = true;
        }
    }

    fn block_entity_tick(
        &self,
        host: &mut dyn ServerHost,
        event: &mut BlockEntityTickEvent<'_>,
    ) {
        // Tunnel state is read-only during ticking so we never dirty idle chunks.
        *event.reply = BlockEntityTickReply::Unchanged;
        let nbt = event.entity.nbt.clone();
        tick_tunnel(host, event.pos, &nbt);
    }
}

pub struct ShrinkingDevicePart;

#[mod_api::horizon_part]
impl ItemPart for ShrinkingDevicePart {
    fn use_item(
        &self,
        host: HostSide<'_>,
        event: &mut UseItemEvent<'_>,
    ) -> Option<InteractionResult> {
        let HostSide::Server(host) = host else {
            return None;
        };
        let player = host.player(event.player)?;
        if player_is_in_compact_dim(host, player) {
            exit_machine(host, player);
            Some(InteractionResult::SuccessServer)
        } else {
            send_action_bar(
                host,
                player,
                "Right-click a Compact Machine block to enter",
            );
            Some(InteractionResult::Consume)
        }
    }
}

fn compact_dimension_settings() -> DimensionSettings {
    DimensionSettings {
        min_y: 0,
        height: 256,
        logical_height: 256,
        has_skylight: true,
        has_ceiling: false,
        generator: FLAT_GENERATOR.into(),
        flat: FlatGenerator::default(),
        ambient_light: 1.0,
        has_fixed_time: true,
        coordinate_scale: 1.0,
        monster_spawn_light_level: (0, 0),
        monster_spawn_block_light_limit: 0,
        skybox: "none".into(),
        can_start_raid: false,
        bed_can_sleep: "never".into(),
        bed_can_set_spawn: "never".into(),
        sky_color: Some("#11131a".into()),
        fog_color: Some("#11131a".into()),
        day_cycle: "none".into(),
        ..DimensionSettings::default()
    }
}

fn command_player(event: &RunModCommandEvent<'_>) -> Option<PlayerRef> {
    event.command.player().or(match event.source {
        CommandSource::Player { player, .. } => Some(*player),
        _ => None,
    })
}

#[derive(Default)]
pub struct CompactMachines;

#[mod_api::horizon_mod]
impl Hooks for CompactMachines {
    fn register(&self, r: &mut dyn Registrar, _cx: &RegistrationContext) {
        r.register_dimension("compact_world", compact_dimension_settings());
        r.dimension_fixed_time("compact_world", 6000);

        let controller = r.register_ticket_controller(TICKET_CONTROLLER_NAME, true);
        let _ = TUNNEL_TICKET_CONTROLLER.set(controller);

        let machine_ids: Vec<String> = TIERS
            .iter()
            .map(|(p, _, _, _)| format!("{MOD_ID}:{p}"))
            .collect();
        let machine_refs: Vec<&str> = machine_ids.iter().map(String::as_str).collect();
        let machine_be = r.block_entity_type("machine").blocks(&machine_refs).build();
        let _ = r.block_entity_part(&machine_be, CompactMachinePart);

        let tunnel_be = r
            .block_entity_type("tunnel")
            .blocks(&[MACHINE_TUNNEL_ID])
            .build();
        let _ = r.block_entity_part(&tunnel_be, TunnelPart);

        let device_key = r.item_key(SHRINKING_DEVICE_ID);
        r.item_part(device_key, ShrinkingDevicePart);
    }

    fn blocks(&self, _cx: &RegistrationContext, event: &mut BlocksEvent<'_>) {
        for (path, _, _, hardness) in TIERS {
            let mut block = Block::new(format!("{MOD_ID}:{path}"), "minecraft:iron_block");
            block.properties.hardness = Some(*hardness);
            block.properties.explosion_resistance = Some(1200.0);
            event.blocks.push(block);
        }

        let mut wall = Block::new(MACHINE_WALL_ID, "minecraft:bedrock");
        wall.properties.hardness = Some(-1.0);
        wall.properties.explosion_resistance = Some(3_600_000.0);
        event.blocks.push(wall);

        let mut tunnel = Block::new(MACHINE_TUNNEL_ID, "minecraft:bedrock");
        tunnel.properties.hardness = Some(-1.0);
        tunnel.properties.explosion_resistance = Some(3_600_000.0);
        event.blocks.push(tunnel);
    }

    fn items(&self, _cx: &RegistrationContext, event: &mut ItemsEvent<'_>) {
        let mut device = Item::new(SHRINKING_DEVICE_ID, "minecraft:stick");
        device.max_stack_size = Some(1);
        device.rarity = Some(Rarity::Uncommon);
        event.items.push(device);
    }

    fn register_commands(
        &self,
        _host: &mut dyn ServerHost,
        event: &mut RegisterCommandsEvent<'_>,
    ) {
        event.commands.push(Command::new("cm exit").alias("leave"));
        event.commands.push(Command::new("cm info"));
    }

    fn server_tick(&self, host: &mut dyn ServerHost, event: &mut ServerTickEvent<'_>) {
        if matches!(event.phase, ServerTickPhase::ServerTickStart { .. }) {
            ensure_compact_rooms_for_online_players(host);
        }
    }

    fn validate_tickets(
        &self,
        host: &mut dyn ServerHost,
        event: &mut ValidateTicketsEvent<'_>,
    ) {
        if TUNNEL_TICKET_CONTROLLER.get().copied() != Some(event.controller) {
            return;
        }
        let index = load_index(host);
        let dim = event.dimension;
        for (pos, _set) in event.validation.block_tickets() {
            let valid = if dim == COMPACT_DIMENSION {
                index.rooms.values().any(|r| {
                    let b = RoomBounds::from_origin(r.origin, r.size);
                    b.tunnel_pos == pos
                })
            } else {
                index
                    .rooms
                    .values()
                    .any(|r| r.ext_dim == dim && r.ext_pos == pos)
            };
            if !valid {
                let _ = event.validation.remove_block_tickets(pos);
            }
        }
    }

    fn run_mod_command(
        &self,
        host: &mut dyn ServerHost,
        event: &mut RunModCommandEvent<'_>,
    ) -> Flow {
        let literals: Vec<&str> = event.command.literals.iter().map(String::as_str).collect();
        match literals.as_slice() {
            ["cm", "exit"] | ["leave"] => {
                if let Some(player) = command_player(event) {
                    exit_machine(host, player);
                }
                Flow::Cancel
            }
            ["cm", "info"] => {
                if let Some(player) = command_player(event) {
                    let index = load_index(host);
                    let in_dim = player_is_in_compact_dim(host, player);
                    let saved = read_saved_return(host, player);
                    let summary = match saved {
                        Some(s) if in_dim => format!(
                            "[Compact Machines] Inside Room #{} ({}) | Return: {} ({:.1}, {:.1}, {:.1}) | Total rooms: {}",
                            s.room_id,
                            s.tier,
                            s.return_dim,
                            s.return_pos[0],
                            s.return_pos[1],
                            s.return_pos[2],
                            index.rooms.len()
                        ),
                        Some(s) => format!(
                            "[Compact Machines] Outside compact dimension | Last Room #{} ({}) | Total rooms: {}",
                            s.room_id,
                            s.tier,
                            index.rooms.len()
                        ),
                        None => format!(
                            "[Compact Machines] No room visited yet | Total rooms: {}",
                            index.rooms.len()
                        ),
                    };
                    send_msg(host, player, summary);
                }
                Flow::Cancel
            }
            _ => Flow::Continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_specs_match_required_sizes() {
        assert_eq!(
            tier_spec("compact_machines:machine_tiny").map(|t| t.interior_size),
            Some(3)
        );
        assert_eq!(
            tier_spec("compact_machines:machine_small").map(|t| t.interior_size),
            Some(5)
        );
        assert_eq!(
            tier_spec("compact_machines:machine_normal").map(|t| t.interior_size),
            Some(7)
        );
        assert!(tier_spec("minecraft:stone").is_none());
    }

    #[test]
    fn room_origins_are_spaced_without_overlap() {
        let r1 = room_origin(1);
        let r2 = room_origin(2);
        let r65 = room_origin(65);
        assert_eq!(r1, [0, BASE_Y + 1, 0]);
        assert_eq!(r2, [CELL_STRIDE, BASE_Y + 1, 0]);
        assert_eq!(r65, [0, BASE_Y + 1, CELL_STRIDE]);
    }

    #[test]
    fn room_bounds_match_interior_and_shell() {
        for size in [3, 5, 7] {
            let origin = room_origin(1);
            let b = RoomBounds::from_origin(origin, size);
            assert_eq!(b.interior_max[0] - b.interior_min[0] + 1, size);
            assert_eq!(b.interior_max[1] - b.interior_min[1] + 1, size);
            assert_eq!(b.interior_max[2] - b.interior_min[2] + 1, size);
            assert_eq!(b.shell_max[0] - b.shell_min[0] + 1, size + 2);
            assert_eq!(b.tunnel_pos[2], b.shell_min[2]);
            let spawn = b.spawn_pos();
            assert!((spawn[1] - origin[1] as f64).abs() < f64::EPSILON);
            let floor = floor_check_pos(b);
            assert_eq!(floor, [b.spawn_block[0], BASE_Y, b.spawn_block[2]]);
        }
    }

    #[test]
    fn room_index_round_trips_encoding() {
        let mut idx = RoomIndex::default();
        let mut r1 = idx.allocate("machine_tiny", 3, "minecraft:overworld".to_owned(), [10, 64, -5]);
        r1.generated = true;
        idx.rooms.insert(r1.id, r1.clone());
        let r2 = idx.allocate("machine_normal", 7, "minecraft:the_nether".to_owned(), [-3, 70, 88]);

        let decoded = RoomIndex::decode(&idx.encode());
        assert_eq!(decoded.next_id, 3);
        assert_eq!(decoded.rooms.len(), 2);
        assert_eq!(decoded.rooms.get(&r1.id), Some(&r1));
        assert_eq!(decoded.rooms.get(&r2.id), Some(&r2));
    }

    #[test]
    fn tunnel_face_cycles_all_six_directions() {
        let mut face = "north";
        let mut seen = Vec::new();
        for _ in 0..6 {
            face = next_tunnel_face(face);
            seen.push(face);
        }
        assert_eq!(seen, vec!["south", "east", "west", "up", "down", "north"]);
    }

    #[test]
    fn tunnel_mode_cycles_and_round_trips_nbt_names() {
        let mut mode = TunnelMode::All;
        let mut seen = Vec::new();
        for _ in 0..5 {
            mode = mode.next();
            seen.push(mode);
        }
        assert_eq!(
            seen,
            vec![
                TunnelMode::Items,
                TunnelMode::Fluids,
                TunnelMode::Energy,
                TunnelMode::Off,
                TunnelMode::All,
            ]
        );
        for m in seen {
            assert_eq!(TunnelMode::from_nbt(m.as_str()), m);
        }
        assert_eq!(TunnelMode::from_nbt("unknown"), TunnelMode::All);
        assert!(TunnelMode::All.allows_items() && TunnelMode::All.allows_fluids() && TunnelMode::All.allows_energy());
        assert!(TunnelMode::Items.allows_items() && !TunnelMode::Items.allows_fluids() && !TunnelMode::Items.allows_energy());
        assert!(!TunnelMode::Off.allows_items() && !TunnelMode::Off.allows_fluids() && !TunnelMode::Off.allows_energy());
    }

    #[test]
    fn interior_and_exterior_neighbor_direction_math() {
        let ext = [10, 64, -5];
        assert_eq!(exterior_neighbor_pos(ext, "north"), [10, 64, -6]);
        assert_eq!(exterior_neighbor_pos(ext, "south"), [10, 64, -4]);
        assert_eq!(exterior_neighbor_pos(ext, "east"), [11, 64, -5]);
        assert_eq!(exterior_neighbor_pos(ext, "west"), [9, 64, -5]);
        assert_eq!(exterior_neighbor_pos(ext, "up"), [10, 65, -5]);
        assert_eq!(exterior_neighbor_pos(ext, "down"), [10, 63, -5]);

        assert_eq!(opposite_direction(face_direction("north")), Direction::South);
        assert_eq!(opposite_direction(face_direction("up")), Direction::Down);
        assert_eq!(opposite_direction(face_direction("east")), Direction::West);

        let tunnel = [1, 65, -1];
        assert_eq!(interior_neighbor_pos(tunnel), [1, 65, 0]);
        let candidates = interior_neighbor_candidates(tunnel);
        assert_eq!(candidates[0], ([1, 65, 0], Direction::North));
    }

    #[test]
    fn room_bounds_v02_include_interior_tunnel_neighbor() {
        for size in [3, 5, 7] {
            let b = RoomBounds::from_origin(room_origin(2), size);
            let adj = interior_neighbor_pos(b.tunnel_pos);
            assert!(adj[0] >= b.interior_min[0] && adj[0] <= b.interior_max[0]);
            assert!(adj[1] >= b.interior_min[1] && adj[1] <= b.interior_max[1]);
            assert!(adj[2] >= b.interior_min[2] && adj[2] <= b.interior_max[2]);
            assert_eq!(chunk_coords_for_block([-1, 64, -17]), [-1, -2]);
            assert_eq!(chunk_coords_for_block([16, 64, 31]), [1, 1]);
        }
    }
}
