# Compact Machines (Horizon)

A standalone, original, MIT-licensed Rust/WebAssembly mod for **Horizon** (`api = "0.2"`, `side = "both"`, pure `horizon-mod-api` SDK `32847fd831fbc510add5a2596e3350a8df2d0790`).

Shrink yourself into dedicated pocket-dimension rooms inside a void dimension (`compact_machines:compact_world`) with persistent room indexing, safe return teleportation, and tunnel face binding.

## Features

### Compact Machine Tiers
Each placed machine allocates a unique room ID and lazily builds an enclosed reinforced cube in the dedicated void dimension `compact_machines:compact_world` on first entry:

| Block ID | Display Name | Interior Size | Hardness |
| --- | --- | --- | --- |
| `compact_machines:machine_tiny` | Tiny Compact Machine | `3×3×3` | `3.0` |
| `compact_machines:machine_small` | Small Compact Machine | `5×5×5` | `3.5` |
| `compact_machines:machine_normal` | Normal Compact Machine | `7×7×7` | `4.0` |

### Blocks & Items
- **`compact_machines:machine_wall`**: Dark reinforced shell blocks (`hardness = -1.0`, `explosion_resistance = 3,600,000`) forming each room's unbreakable-in-survival enclosure.
- **`compact_machines:machine_tunnel`**: Unbreakable interface block embedded in the north wall of every generated room (and craftable separately). Right-click to cycle its bound face (`north` → `south` → `east` → `west` → `up` → `down`) and inspect its linked room ID and exterior coordinates.
- **`compact_machines:shrinking_device`**: Personal Shrinking Device (`max_stack_size = 1`, `uncommon`).
  - **Right-click a Compact Machine block** (not sneaking): Allocates/loads the room, builds the walled interior on first entry, saves your exact exterior position/dimension/rotation, and teleports you inside `compact_machines:compact_world`.
  - **Sneak-right-click or right-click with an empty hand**: Displays room info (tier, room ID, interior size, generation status, and origin coordinates).
  - **Right-click in air while inside `compact_machines:compact_world`**: Safely returns you to your saved exterior position next to the machine.

### Commands
- `/cm exit` (alias `/leave`): Safely returns you to your saved exterior position even if you no longer hold a Personal Shrinking Device.
- `/cm info`: Displays your current/last room ID, saved return coordinates, and total allocated rooms.

## Dedicated Void Dimension & Coordinate Grid
- Dimension ID: `compact_machines:compact_world`
- Generator: `minecraft:flat` with zero layers (empty void), no features, no lakes, no structures.
- Fixed time (`6000`), `ambient_light = 1.0`, dark void sky/fog (`#11131a`), no monster spawning, beds disabled.
- Room layout: deterministic 2D cell grid with `CELL_STRIDE = 1024` blocks, `GRID_COLUMNS = 64`, and floor-shell `BASE_Y = 64` so rooms never overlap or collide across view distance.

## Persistence
1. **Block Entity NBT (`machine`)**: stores `cm_room_id`, `cm_tier`, `cm_size`, `cm_generated`, and `cm_origin_{x,y,z}`.
2. **Block Entity NBT (`tunnel`)**: stores `cm_room_id`, `cm_face`, `cm_ext_dim`, and `cm_ext_{x,y,z}`.
3. **World Data File (`rooms.dat`)**: stored via `ServerHost::world_data_files()` under `<world>/horizon-mod-data/compact_machines/rooms.dat`, tracking `next_id` and every allocated room record.
4. **Player Persistent Data (`compact_machines`)**: stored via `player_persistent_data` / `player_set_persistent_data`, saving `in_room`, `room_id`, `tier`, `return_dim`, `return_{x,y,z}`, `return_{yaw,pitch}`, and `machine_{x,y,z}` so players never get stranded across server restarts.

## Tunnel Capabilities & SDK Limitations
In `horizon-mod-api` SDK `32847fd831fbc510add5a2596e3350a8df2d0790`:
- The SDK exposes block entity capability keys `ITEMS`, `FLUIDS`, `ENERGY`, and `ENERGY_LONG` alongside transactional helpers (`move_resources`, `move_energy`) and chunk ticket registration (`register_ticket_controller`).
- In `0.1.0`, `compact_machines:machine_tunnel` persists its room link, exterior machine coordinates, and bound face direction (`north`/`south`/`east`/`west`/`up`/`down`) and displays status info on right-click.
- Live automated cross-dimension item/fluid/energy forwarding requires keeping both the exterior machine chunk and interior room chunk loaded simultaneously via chunk tickets; that forwarding bridge is intentionally left for a future `0.2.0` release.

## Original Pixel Art
All 16×16 block and item textures in `assets/compact_machines/textures/` are original hand-crafted pixel art authored specifically for this repository under the MIT license.

## Development & Verification
```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo horizon-mod build --wasm
cargo horizon-mod check target/horizon-mod/compact_machines.hmod
```

## License
[MIT](LICENSE) © 2026 Simopich
