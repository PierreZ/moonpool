//! Dungeon workload for fork-based exploration testing.
//!
//! The example `sim-dungeon-explore` of `moonpool-sim-examples` explores it
//! with forked workers; the site's dungeon page explores the same code in a
//! browser, in process ([`crate::explore`]). [`record`] keeps what each run
//! did for that page.
//!
//! 10-floor roguelike with keys, monsters, rooms, health.
//! Each floor has a hidden key behind a P=0.02 probability gate, and enemy
//! count grows with depth.
//! Without exploration: P(reach floor 10) ~ (0.02)^9 ~ 5e-16 ~ impossible.
//! With exploration: continuations anchored at each floor's discoveries
//! climb the dungeon incrementally.

use async_trait::async_trait;
use moonpool_sim::{SimContext, SimulationResult, Workload};

// ============================================================================
// Inlined dungeon game engine
// ============================================================================

mod dungeon_game {
    use rand::RngExt;

    /// Grid width in tiles.
    pub const WIDTH: usize = 35;
    /// Grid height in tiles.
    pub const HEIGHT: usize = 20;

    const MIN_ROOMS: usize = 4;
    const MAX_ROOMS: usize = 6;
    const MIN_ROOM_W: usize = 3;
    const MAX_ROOM_W: usize = 6;
    const MIN_ROOM_H: usize = 3;
    const MAX_ROOM_H: usize = 5;
    const MIN_ENEMIES: usize = 2;
    const MAX_ENEMIES: usize = 5;

    pub type Pos = (usize, usize);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Tile {
        Wall,
        Floor,
        StairsDown,
        Treasure,
        Potion,
        Trap,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Action {
        Move(i8, i8),
        DownStairs,
        Search,
    }

    impl Action {
        pub fn from_index(i: u8) -> Self {
            match i {
                0 => Action::Move(0, -1),  // N
                1 => Action::Move(1, -1),  // NE
                2 => Action::Move(1, 0),   // E
                3 => Action::Move(1, 1),   // SE
                4 => Action::Move(0, 1),   // S
                5 => Action::Move(-1, 1),  // SW
                6 => Action::Move(-1, 0),  // W
                7 => Action::Move(-1, -1), // NW
                8 => Action::DownStairs,
                _ => Action::Search,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum StepOutcome {
        Alive,
        Dead,
        Descended,
        Won,
        MissingKey,
        Damaged,
        EnteredRoom,
    }

    #[derive(Clone, Debug)]
    pub struct Status {
        pub level: u32,
    }

    struct Room {
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    }

    impl Room {
        fn center(&self) -> Pos {
            (self.x + self.w / 2, self.y + self.h / 2)
        }
    }

    fn generate_level(
        rng: &mut impl rand::Rng,
        level: u32,
        target_level: u32,
    ) -> (Vec<Tile>, Pos, Vec<Pos>, Option<Pos>, Vec<u8>, u8) {
        let mut grid = vec![Tile::Wall; WIDTH * HEIGHT];
        let mut room_map = vec![u8::MAX; WIDTH * HEIGHT];

        let num_rooms = rng.random_range(MIN_ROOMS..=MAX_ROOMS);
        let mut rooms = Vec::with_capacity(num_rooms);

        for _ in 0..num_rooms {
            let w = rng.random_range(MIN_ROOM_W..=MAX_ROOM_W);
            let h = rng.random_range(MIN_ROOM_H..=MAX_ROOM_H);
            let x = rng.random_range(1..WIDTH.saturating_sub(w + 1).max(2));
            let y = rng.random_range(1..HEIGHT.saturating_sub(h + 1).max(2));

            for ry in y..y + h {
                for rx in x..x + w {
                    if rx < WIDTH && ry < HEIGHT {
                        grid[ry * WIDTH + rx] = Tile::Floor;
                    }
                }
            }
            rooms.push(Room { x, y, w, h });
        }

        rooms.sort_by_key(|r| r.center().0);

        for (room_idx, room) in rooms.iter().enumerate() {
            for ry in room.y..room.y + room.h {
                for rx in room.x..room.x + room.w {
                    if rx < WIDTH && ry < HEIGHT {
                        room_map[ry * WIDTH + rx] =
                            u8::try_from(room_idx).expect("room_idx fits in u8 (MAX_ROOMS = 6)");
                    }
                }
            }
        }

        for i in 0..rooms.len() - 1 {
            let (x1, y1) = rooms[i].center();
            let (x2, y2) = rooms[i + 1].center();

            let (lx, rx) = if x1 < x2 { (x1, x2) } else { (x2, x1) };
            for x in lx..=rx {
                grid[y1 * WIDTH + x] = Tile::Floor;
            }
            let (ly, ry) = if y1 < y2 { (y1, y2) } else { (y2, y1) };
            for y in ly..=ry {
                grid[y * WIDTH + x2] = Tile::Floor;
            }
        }

        let player = rooms[0].center();

        if level < target_level {
            let stairs = rooms[rooms.len() - 1].center();
            grid[stairs.1 * WIDTH + stairs.0] = Tile::StairsDown;
        }

        if level == target_level {
            let treasure = rooms[rooms.len() - 1].center();
            grid[treasure.1 * WIDTH + treasure.0] = Tile::Treasure;
        }

        let key_pos = if level < target_level && rooms.len() > 2 {
            let key_room_idx = rng.random_range(1..rooms.len() - 1);
            Some(rooms[key_room_idx].center())
        } else if level < target_level {
            Some(rooms[0].center())
        } else {
            None
        };

        if level < target_level && rooms.len() > 2 {
            let potion_room_idx = rng.random_range(1..rooms.len() - 1);
            let potion_pos = rooms[potion_room_idx].center();
            let potion = potion_pos.1 * WIDTH + potion_pos.0;
            // Rooms overlap, so this center can be the one of the last room:
            // a potion on the stairs would leave a floor with no way down.
            if key_pos != Some(potion_pos) && grid[potion] == Tile::Floor {
                grid[potion] = Tile::Potion;
            }
        }

        let num_traps = rng.random_range(2..=3);
        for _ in 0..num_traps {
            for _ in 0..100 {
                let tx = rng.random_range(0..WIDTH);
                let ty = rng.random_range(0..HEIGHT);
                if grid[ty * WIDTH + tx] == Tile::Floor && (tx, ty) != player {
                    grid[ty * WIDTH + tx] = Tile::Trap;
                    break;
                }
            }
        }

        let min_enemies = MIN_ENEMIES + (level as usize) / 2;
        let max_enemies = MAX_ENEMIES + (level as usize) / 2;
        let num_enemies = rng.random_range(min_enemies..=max_enemies);
        let mut enemies = Vec::with_capacity(num_enemies);
        for _ in 0..num_enemies {
            for _ in 0..100 {
                let ex = rng.random_range(0..WIDTH);
                let ey = rng.random_range(0..HEIGHT);
                if grid[ey * WIDTH + ex] == Tile::Floor && (ex, ey) != player {
                    enemies.push((ex, ey));
                    break;
                }
            }
        }

        let num_rooms_u8 = u8::try_from(rooms.len()).expect("rooms.len() <= MAX_ROOMS = 6");
        (grid, player, enemies, key_pos, room_map, num_rooms_u8)
    }

    /// Result of an action handler indicating whether the player entered a
    /// new room and whether the action produced a terminal `StepOutcome`.
    struct ActionOutcome {
        entered_room: bool,
        terminal: Option<StepOutcome>,
    }

    /// Dungeon game state.
    pub struct Game {
        grid: Vec<Tile>,
        room_map: Vec<u8>,
        num_rooms: u8,
        current_room: u8,
        pub player: Pos,
        enemies: Vec<Pos>,
        alive: bool,
        level: u32,
        target_level: u32,
        has_key: bool,
        key_pos: Option<Pos>,
        hp: i32,
        max_hp: i32,
    }

    impl Game {
        pub fn new(rng: &mut impl rand::Rng, target_level: u32) -> Self {
            let (grid, player, enemies, key_pos, room_map, num_rooms) =
                generate_level(rng, 1, target_level);
            let current_room = room_map[player.1 * WIDTH + player.0];
            Game {
                grid,
                room_map,
                num_rooms,
                current_room,
                player,
                enemies,
                alive: true,
                level: 1,
                target_level,
                has_key: false,
                key_pos,
                hp: 5,
                max_hp: 5,
            }
        }

        pub fn act(&mut self, action: Action, rng: &mut impl rand::Rng) -> StepOutcome {
            if !self.alive {
                return StepOutcome::Dead;
            }

            let action_outcome = match action {
                Action::Move(dx, dy) => self.handle_move(dx, dy),
                Action::DownStairs => self.handle_down_stairs(rng),
                Action::Search => self.handle_search(),
            };

            if let Some(outcome) = action_outcome.terminal {
                return outcome;
            }

            self.move_enemies(rng);

            if let Some(outcome) = self.check_enemy_contact(rng) {
                return outcome;
            }

            if action_outcome.entered_room {
                StepOutcome::EnteredRoom
            } else {
                StepOutcome::Alive
            }
        }

        /// Try moving the player by (dx, dy). Applies tile effects (potion/trap)
        /// and tracks room transitions. Returns whether the player entered a new
        /// room and an optional terminal `StepOutcome`.
        fn handle_move(&mut self, dx: i8, dy: i8) -> ActionOutcome {
            let mut entered_room = false;
            let nx = i32::try_from(self.player.0).expect("player.0 < WIDTH = 35 fits in i32")
                + i32::from(dx);
            let ny = i32::try_from(self.player.1).expect("player.1 < HEIGHT = 20 fits in i32")
                + i32::from(dy);
            let width_i32 = i32::try_from(WIDTH).expect("WIDTH = 35 fits in i32");
            let height_i32 = i32::try_from(HEIGHT).expect("HEIGHT = 20 fits in i32");
            if nx >= 0 && nx < width_i32 && ny >= 0 && ny < height_i32 {
                let nu = (
                    usize::try_from(nx).expect("nx is non-negative, checked above"),
                    usize::try_from(ny).expect("ny is non-negative, checked above"),
                );
                if self.grid[nu.1 * WIDTH + nu.0] != Tile::Wall {
                    self.player = nu;
                }
            }

            let new_room = self.room_map[self.player.1 * WIDTH + self.player.0];
            if new_room != self.current_room && new_room < self.num_rooms {
                entered_room = true;
            }
            self.current_room = new_room;

            let tile = self.grid[self.player.1 * WIDTH + self.player.0];
            match tile {
                Tile::Potion => {
                    self.hp = (self.hp + 2).min(self.max_hp);
                    self.grid[self.player.1 * WIDTH + self.player.0] = Tile::Floor;
                }
                Tile::Trap => {
                    self.hp -= 1;
                    self.grid[self.player.1 * WIDTH + self.player.0] = Tile::Floor;
                    if self.hp <= 0 {
                        self.alive = false;
                        return ActionOutcome {
                            entered_room,
                            terminal: Some(StepOutcome::Dead),
                        };
                    }
                }
                _ => {}
            }

            ActionOutcome {
                entered_room,
                terminal: None,
            }
        }

        /// Attempt to descend stairs. Regenerates the next level on success.
        fn handle_down_stairs(&mut self, rng: &mut impl rand::Rng) -> ActionOutcome {
            if self.grid[self.player.1 * WIDTH + self.player.0] == Tile::StairsDown {
                if !self.has_key {
                    return ActionOutcome {
                        entered_room: false,
                        terminal: Some(StepOutcome::MissingKey),
                    };
                }
                self.level += 1;
                self.has_key = false;
                let (grid, player, enemies, key_pos, room_map, num_rooms) =
                    generate_level(rng, self.level, self.target_level);
                self.grid = grid;
                self.room_map = room_map;
                self.num_rooms = num_rooms;
                self.current_room = self.room_map[player.1 * WIDTH + player.0];
                self.player = player;
                self.enemies = enemies;
                self.key_pos = key_pos;
                return ActionOutcome {
                    entered_room: false,
                    terminal: Some(StepOutcome::Descended),
                };
            }
            ActionOutcome {
                entered_room: false,
                terminal: None,
            }
        }

        /// Handle the search action: if standing on treasure, win the game.
        fn handle_search(&mut self) -> ActionOutcome {
            if self.grid[self.player.1 * WIDTH + self.player.0] == Tile::Treasure {
                self.alive = false;
                return ActionOutcome {
                    entered_room: false,
                    terminal: Some(StepOutcome::Won),
                };
            }
            ActionOutcome {
                entered_room: false,
                terminal: None,
            }
        }

        /// Move each enemy by a random direction (8 directions or stay).
        fn move_enemies(&mut self, rng: &mut impl rand::Rng) {
            let width_i32 = i32::try_from(WIDTH).expect("WIDTH = 35 fits in i32");
            let height_i32 = i32::try_from(HEIGHT).expect("HEIGHT = 20 fits in i32");
            for i in 0..self.enemies.len() {
                let (ex, ey) = self.enemies[i];
                let dir: u8 = rng.random_range(0..9);
                let (dx, dy): (i32, i32) = match dir {
                    0 => (0, -1),
                    1 => (1, -1),
                    2 => (1, 0),
                    3 => (1, 1),
                    4 => (0, 1),
                    5 => (-1, 1),
                    6 => (-1, 0),
                    7 => (-1, -1),
                    _ => (0, 0),
                };
                let nx = i32::try_from(ex).expect("ex < WIDTH = 35 fits in i32") + dx;
                let ny = i32::try_from(ey).expect("ey < HEIGHT = 20 fits in i32") + dy;
                if nx >= 0 && nx < width_i32 && ny >= 0 && ny < height_i32 {
                    let nu = (
                        usize::try_from(nx).expect("nx is non-negative, checked above"),
                        usize::try_from(ny).expect("ny is non-negative, checked above"),
                    );
                    if self.grid[nu.1 * WIDTH + nu.0] != Tile::Wall {
                        self.enemies[i] = nu;
                    }
                }
            }
        }

        /// Check if any enemy is on the player's tile; if so, apply damage.
        fn check_enemy_contact(&mut self, rng: &mut impl rand::Rng) -> Option<StepOutcome> {
            for &(ex, ey) in &self.enemies {
                if (ex, ey) == self.player {
                    let damage = rng.random_range(1..=2_i32);
                    self.hp -= damage;
                    if self.hp <= 0 {
                        self.alive = false;
                        return Some(StepOutcome::Dead);
                    }
                    return Some(StepOutcome::Damaged);
                }
            }
            None
        }

        pub fn player_tile(&self) -> Tile {
            self.grid[self.player.1 * WIDTH + self.player.0]
        }

        pub fn on_key_tile(&self) -> bool {
            matches!(self.key_pos, Some(kp) if kp == self.player)
        }

        pub fn has_key(&self) -> bool {
            self.has_key
        }

        pub fn grant_key(&mut self) {
            self.has_key = true;
        }

        pub fn hp(&self) -> i32 {
            self.hp
        }

        pub fn player_room(&self) -> Option<u8> {
            if self.current_room < self.num_rooms {
                Some(self.current_room)
            } else {
                None
            }
        }

        pub fn num_rooms(&self) -> u8 {
            self.num_rooms
        }

        pub fn status(&self) -> Status {
            Status { level: self.level }
        }

        /// The tiles of the floor, one string per row: `#` wall, `.` floor,
        /// `>` stairs down, `$` treasure, `!` potion, `^` trap.
        pub fn rows(&self) -> Vec<String> {
            self.grid
                .chunks(WIDTH)
                .map(|row| {
                    row.iter()
                        .map(|tile| match tile {
                            Tile::Wall => '#',
                            Tile::Floor => '.',
                            Tile::StairsDown => '>',
                            Tile::Treasure => '$',
                            Tile::Potion => '!',
                            Tile::Trap => '^',
                        })
                        .collect()
                })
                .collect()
        }

        /// Where the hidden key of this floor is, if it has one.
        pub fn key_pos(&self) -> Option<Pos> {
            self.key_pos
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::SimRngAdapter;
        use super::{Tile, generate_level};

        /// Every floor above the last has stairs down, and the last one has
        /// the treasure: a floor without them ends the exploration there.
        #[test]
        fn every_floor_has_its_way_on() {
            for seed in 0..5_000 {
                moonpool_sim::set_sim_seed(seed);
                for (level, way_on) in [(1, Tile::StairsDown), (2, Tile::Treasure)] {
                    let (grid, ..) = generate_level(&mut SimRngAdapter, level, 2);
                    assert!(
                        grid.contains(&way_on),
                        "seed {seed}: floor {level} has no {way_on:?}"
                    );
                }
            }
        }
    }
}

// ============================================================================
// SimRngAdapter -- routes randomness through moonpool-sim's tracked RNG
// ============================================================================

/// RNG adapter that delegates to moonpool-sim's thread-local simulation RNG.
/// This ensures all randomness (including level generation and enemy movement)
/// goes through the tracked RNG, making replay via breakpoints work.
struct SimRngAdapter;

impl rand::TryRng for SimRngAdapter {
    type Error = core::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(moonpool_sim::sim_random::<u32>())
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(moonpool_sim::sim_random::<u64>())
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        for chunk in dest.chunks_mut(8) {
            let val = moonpool_sim::sim_random::<u64>().to_le_bytes();
            let len = chunk.len();
            chunk.copy_from_slice(&val[..len]);
        }
        Ok(())
    }
}

// ============================================================================
// Dungeon wrapper -- adapts Game to step-based execution with assertions
// ============================================================================

use dungeon_game::{Action, StepOutcome, Tile};

/// Default maximum steps per run.
pub const DEFAULT_MAX_STEPS: u64 = 10000;
/// Default target level (floor to reach for bug).
pub const DEFAULT_TARGET_LEVEL: u32 = 10;

/// Level-dependent assertion messages for key discovery events.
const KEY_FOUND_MSGS: [&str; 11] = [
    "key found L0",
    "key found L1",
    "key found L2",
    "key found L3",
    "key found L4",
    "key found L5",
    "key found L6",
    "key found L7",
    "key found L8",
    "key found L9",
    "key found L10",
];

/// Probability of finding the hidden key when on the key tile.
const KEY_FIND_P: f64 = 0.02;

/// Probability of repeating the previous action (structured rollout).
const REPEAT_ACTION_P: f64 = 0.70;

/// Size of the action alphabet (see [`dungeon_game::Action::from_index`]):
/// indices 0..8 are `Move` directions, 8 is `DownStairs`, 9 is `Search`.
const NUM_ACTIONS: u8 = 10;

/// Number of leading action indices that are `Move` directions. The remaining
/// actions (`DownStairs`, `Search`) cannot change the player's position.
const NUM_MOVE_ACTIONS: u8 = 8;

/// Result of a single dungeon step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepResult {
    /// Keep running.
    Continue,
    /// Bug found (treasure reached).
    BugFound,
    /// Reached step/death limit.
    Done,
}

/// Dungeon game wrapper with assertion instrumentation.
pub struct Dungeon {
    step_count: u64,
    max_steps: u64,
    game: dungeon_game::Game,
    last_action_index: Option<u8>,
    /// Per-seed enabled subset of the action alphabet (swarm testing). Without
    /// `.swarm_operations()` this is the full alphabet, so behavior is unchanged.
    enabled_actions: Vec<u8>,
}

impl Dungeon {
    /// Create a new dungeon with the given step limit and target level.
    #[must_use]
    pub fn new(max_steps: u64, target_level: u32) -> Self {
        let mut rng = SimRngAdapter;
        let dungeon = Dungeon {
            step_count: 0,
            max_steps,
            game: dungeon_game::Game::new(&mut rng, target_level),
            last_action_index: None,
            enabled_actions: Self::swarm_enabled_actions(),
        };
        record::start(&dungeon.game);
        dungeon
    }

    /// Compute this seed's enabled action subset for operation-alphabet swarm
    /// testing. Each action is independently enabled ~50% of the time (derived
    /// from the per-seed swarm state via [`moonpool_sim::swarm_op_enabled`]).
    /// If a seed would disable every action we fall back to the full alphabet so
    /// the workload always has something to do (the empty-mask guard).
    fn swarm_enabled_actions() -> Vec<u8> {
        let enabled: Vec<u8> = (0..NUM_ACTIONS)
            .filter(|&i| moonpool_sim::swarm_op_enabled(i))
            .collect();
        if enabled.is_empty() {
            (0..NUM_ACTIONS).collect()
        } else {
            enabled
        }
    }

    fn random_bool(p: f64) -> bool {
        moonpool_sim::sim_random::<f64>() < p
    }

    /// Bucket HP into 4 coarse classes for assertion fanout.
    fn hp_bucket(hp: i32) -> u8 {
        match hp {
            ..=1 => 0,
            2 => 1,
            3..=4 => 2,
            _ => 3,
        }
    }

    /// Pick the next action index using a structured rollout. Always consumes
    /// exactly two `SIM_RNG` values per step for a deterministic call count
    /// (preserved across swarm on/off so fork-explorer replay is unperturbed):
    /// one `u64` for the fresh action, one `f64` for the repeat decision.
    ///
    /// The fresh `u64` draw is remapped into the per-seed enabled subset rather
    /// than the full alphabet. With swarm disabled the subset is the full
    /// alphabet, so `enabled_actions[raw % 10] == raw % 10` — byte-identical to
    /// the previous behavior.
    fn pick_action_index(&mut self) -> u8 {
        let raw = moonpool_sim::sim_random::<u64>();
        let span = u64::try_from(self.enabled_actions.len()).expect("alphabet size fits in u64");
        let idx = usize::try_from(raw % span).expect("modulo result fits in usize");
        let fresh_action_index = self.enabled_actions[idx];
        let repeat = Self::random_bool(REPEAT_ACTION_P);
        let action_index = match (repeat, self.last_action_index) {
            (true, Some(last)) => last,
            _ => fresh_action_index,
        };
        self.last_action_index = Some(action_index);
        action_index
    }

    /// Emit assertions for the player's current tile (key, stairs, treasure).
    fn assert_position_events(&mut self, level: u8, hp_bucket: u8) {
        if self.game.on_key_tile() && !self.game.has_key() {
            moonpool_sim::assert_sometimes_each!(
                "on key tile",
                [("floor", i64::from(level))],
                [("health", i64::from(hp_bucket))]
            );
            if Self::random_bool(KEY_FIND_P) {
                self.game.grant_key();
                record::mark("key", u32::from(level));
                let lvl = usize::from(level);
                if lvl < KEY_FOUND_MSGS.len() {
                    moonpool_sim::assert_sometimes!(true, KEY_FOUND_MSGS[lvl]);
                }
            }
        }

        if self.game.player_tile() == Tile::StairsDown && self.game.has_key() {
            moonpool_sim::assert_sometimes_each!(
                "stairs with key",
                [("floor", i64::from(level))],
                [("health", i64::from(hp_bucket))]
            );
        }

        if self.game.player_tile() == Tile::Treasure {
            moonpool_sim::assert_sometimes!(true, "near treasure");
        }
    }

    /// Emit outcome-specific assertions after the action has executed.
    fn assert_outcome_events(
        &self,
        outcome: StepOutcome,
        level: u8,
        has_key: u8,
        hp_bucket_after: u8,
    ) {
        match outcome {
            StepOutcome::Descended => {
                let new_level = self.game.status().level;
                let hp_bucket_desc = Self::hp_bucket(self.game.hp());
                moonpool_sim::assert_sometimes_each!(
                    "descended",
                    [("to_floor", i64::from(new_level))],
                    [("health", i64::from(hp_bucket_desc))]
                );
            }
            StepOutcome::Won => {
                moonpool_sim::assert_sometimes!(true, "treasure found");
            }
            StepOutcome::MissingKey => {
                moonpool_sim::assert_sometimes!(true, "stairs without key");
            }
            StepOutcome::Damaged => {
                moonpool_sim::assert_sometimes!(true, "survived monster hit");
            }
            StepOutcome::EnteredRoom => {
                if let Some(room_idx) = self.game.player_room() {
                    moonpool_sim::assert_sometimes_each!(
                        "room explored",
                        [("floor", i64::from(level)), ("room", i64::from(room_idx))],
                        [
                            ("has_key", i64::from(has_key)),
                            ("health", i64::from(hp_bucket_after))
                        ]
                    );
                    if room_idx == self.game.num_rooms() - 1 {
                        moonpool_sim::assert_sometimes_each!(
                            "goal room",
                            [("floor", i64::from(level))],
                            [
                                ("has_key", i64::from(has_key)),
                                ("health", i64::from(hp_bucket_after))
                            ]
                        );
                    }
                }
            }
            StepOutcome::Dead | StepOutcome::Alive => {}
        }
    }

    /// Execute one step of the dungeon.
    ///
    /// # Panics
    ///
    /// Panics if the current dungeon level exceeds `u8::MAX`, which the
    /// configured target levels (default 8) cannot reach.
    pub fn step(&mut self) -> StepResult {
        self.step_count += 1;

        let action_index = self.pick_action_index();
        let action = Action::from_index(action_index);
        let level = u8::try_from(self.game.status().level)
            .expect("dungeon level fits in u8 (target_level <= 255)");
        let has_key = u8::from(self.game.has_key());
        let hp_bucket = Self::hp_bucket(self.game.hp());

        // Execute the action.
        let mut rng = SimRngAdapter;
        let outcome = self.game.act(action, &mut rng);

        let hp_after = self.game.hp();
        let hp_bucket_after = Self::hp_bucket(hp_after);

        self.assert_position_events(level, hp_bucket);
        self.assert_outcome_events(outcome, level, has_key, hp_bucket_after);
        record::step(&self.game, outcome);

        // Track level and HP watermarks for guidance.
        moonpool_sim::assert_sometimes_greater_than!(
            i64::from(self.game.status().level),
            0,
            "dungeon level reached"
        );
        moonpool_sim::assert_sometimes_greater_than!(i64::from(hp_after), 0, "health remaining");

        match outcome {
            StepOutcome::Won => StepResult::BugFound,
            StepOutcome::Dead => StepResult::Done,
            StepOutcome::Alive
            | StepOutcome::Descended
            | StepOutcome::MissingKey
            | StepOutcome::Damaged
            | StepOutcome::EnteredRoom => {
                if self.step_count >= self.max_steps {
                    StepResult::Done
                } else {
                    StepResult::Continue
                }
            }
        }
    }

    /// Run the dungeon until bug, death, or step limit.
    pub fn run(&mut self) -> StepResult {
        // Swarm-testing demonstrator: this seed masked off every `Move` action,
        // so the player can never change position. Reachable only under
        // operation-alphabet swarm (~(1/2)^8 per seed); under all-on mixing the
        // full alphabet is always enabled, so it is unreachable.
        if !self.enabled_actions.iter().any(|&i| i < NUM_MOVE_ACTIONS) {
            moonpool_sim::assert_sometimes!(true, "movement suppressed by swarm");
        }
        loop {
            match self.step() {
                StepResult::Continue => {}
                result => {
                    record::finish(self.game.status().level, self.step_count);
                    return result;
                }
            }
        }
    }
}

/// What the site's dungeon page keeps of each run: the floors it reached, the
/// keys it found and how it ended ([`record::Journey`]), and for one replayed timeline
/// the map of each floor with the player's path ([`record::FloorMap`]).
///
/// Off by default: [`record::journeys`] keeps one [`record::Journey`] per run (an
/// exploration runs many), [`record::detail`] keeps the maps too. The marks
/// carry the RNG draws, the clock of an exploration: a child timeline is its
/// parent up to a draw, then other draws. Recording draws no random number,
/// so a recorded run is the same run.
pub mod record {
    use std::cell::RefCell;

    use serde::Serialize;

    use super::StepOutcome;
    use super::dungeon_game::Game;

    /// One thing that happened in a run.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct Mark {
        /// The RNG draws when it happened (`moonpool_sim::rng_draws`: one
        /// axis across the segments of a replayed recipe).
        pub at: u64,
        /// `floor` (the player arrived on a floor), `key` (found the hidden
        /// key), `dead` (the monsters won), `treasure` (the planted bug) or
        /// `steps` (the step limit ended the run).
        pub what: &'static str,
        /// The floor it happened on.
        pub floor: u32,
    }

    /// One run of the dungeon.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
    pub struct Journey {
        /// What happened, in order. The first mark is floor 1.
        pub marks: Vec<Mark>,
        /// The RNG draws at the end of the run (`rng_draws`).
        pub end: u64,
        /// The deepest floor reached.
        pub floor: u32,
        /// The steps the player took.
        pub steps: u64,
    }

    /// One floor of a replayed timeline.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    pub struct FloorMap {
        /// The floor number, from 1.
        pub floor: u32,
        /// The tiles, one string per row (`Game::rows`).
        pub rows: Vec<String>,
        /// The hidden key, as `[x, y]`.
        pub key: Option<[usize; 2]>,
        /// The player's position after each step on this floor, from where
        /// the player arrived, as `[x, y]`.
        pub path: Vec<[usize; 2]>,
    }

    /// Called after each run while [`journeys`] records: the runs so far and
    /// the journey of the last one.
    pub type Progress = fn(usize, &Journey);

    enum Recording {
        Journeys(Vec<Journey>, Option<Progress>),
        Detail(Option<Journey>, Vec<FloorMap>),
    }

    thread_local! {
        static RECORDING: RefCell<Option<Recording>> = const { RefCell::new(None) };
    }

    /// Keep one [`Journey`] per run from now on, until [`take_journeys`],
    /// and call `progress` after each run.
    pub fn journeys(progress: Option<Progress>) {
        RECORDING.with_borrow_mut(|r| *r = Some(Recording::Journeys(Vec::new(), progress)));
    }

    /// The journeys of the runs since [`journeys`], in the order they ran;
    /// recording stops.
    pub fn take_journeys() -> Vec<Journey> {
        match RECORDING.with_borrow_mut(Option::take) {
            Some(Recording::Journeys(all, _)) => all,
            _ => Vec::new(),
        }
    }

    /// Keep the journey and the maps of the next run, until [`take_detail`].
    pub fn detail() {
        RECORDING.with_borrow_mut(|r| *r = Some(Recording::Detail(None, Vec::new())));
    }

    /// The journey and the floor maps of the run since [`detail`]; recording
    /// stops.
    pub fn take_detail() -> Option<(Journey, Vec<FloorMap>)> {
        match RECORDING.with_borrow_mut(Option::take) {
            Some(Recording::Detail(Some(journey), maps)) => Some((journey, maps)),
            _ => None,
        }
    }

    fn with_journey(f: impl FnOnce(&mut Journey)) {
        RECORDING.with_borrow_mut(|r| match r {
            Some(Recording::Journeys(all, _)) => {
                if let Some(j) = all.last_mut() {
                    f(j);
                }
            }
            Some(Recording::Detail(Some(j), _)) => f(j),
            _ => {}
        });
    }

    fn floor_map(game: &Game) -> FloorMap {
        FloorMap {
            floor: game.status().level,
            rows: game.rows(),
            key: game.key_pos().map(|(x, y)| [x, y]),
            path: vec![[game.player.0, game.player.1]],
        }
    }

    pub(super) fn start(game: &Game) {
        let first = Journey {
            marks: vec![Mark {
                at: moonpool_sim::rng_draws(),
                what: "floor",
                floor: 1,
            }],
            floor: 1,
            ..Journey::default()
        };
        RECORDING.with_borrow_mut(|r| match r {
            Some(Recording::Journeys(all, _)) => all.push(first),
            Some(Recording::Detail(journey, maps)) => {
                *journey = Some(first);
                *maps = vec![floor_map(game)];
            }
            None => {}
        });
    }

    pub(super) fn mark(what: &'static str, floor: u32) {
        let at = moonpool_sim::rng_draws();
        with_journey(|j| j.marks.push(Mark { at, what, floor }));
    }

    pub(super) fn step(game: &Game, outcome: StepOutcome) {
        let floor = game.status().level;
        match outcome {
            StepOutcome::Descended => mark("floor", floor),
            StepOutcome::Dead => mark("dead", floor),
            StepOutcome::Won => mark("treasure", floor),
            StepOutcome::Alive
            | StepOutcome::Damaged
            | StepOutcome::MissingKey
            | StepOutcome::EnteredRoom => {}
        }
        RECORDING.with_borrow_mut(|r| {
            if let Some(Recording::Detail(_, maps)) = r {
                if outcome == StepOutcome::Descended {
                    maps.push(floor_map(game));
                } else if let Some(map) = maps.last_mut() {
                    map.path.push([game.player.0, game.player.1]);
                }
            }
        });
    }

    pub(super) fn finish(floor: u32, steps: u64) {
        let end = moonpool_sim::rng_draws();
        with_journey(|j| {
            if !j
                .marks
                .iter()
                .any(|m| matches!(m.what, "dead" | "treasure"))
            {
                j.marks.push(Mark {
                    at: end,
                    what: "steps",
                    floor,
                });
            }
            j.end = end;
            j.floor = floor;
            j.steps = steps;
        });
        // Out of the borrow: the callback may call into the page.
        let progress = RECORDING.with_borrow(|r| match r {
            Some(Recording::Journeys(all, Some(progress))) => {
                all.last().map(|j| (*progress, all.len(), j.clone()))
            }
            _ => None,
        });
        if let Some((progress, runs, journey)) = progress {
            progress(runs, &journey);
        }
    }
}

/// Workload that runs the dungeon and reports bugs via error return.
pub struct DungeonWorkload {
    /// Maximum steps per run.
    pub max_steps: u64,
    /// Target level (floor to reach for bug).
    pub target_level: u32,
}

impl Default for DungeonWorkload {
    fn default() -> Self {
        DungeonWorkload {
            max_steps: DEFAULT_MAX_STEPS,
            target_level: DEFAULT_TARGET_LEVEL,
        }
    }
}

#[async_trait]
impl Workload for DungeonWorkload {
    fn name(&self) -> &'static str {
        "dungeon"
    }

    async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
        let mut dungeon = Dungeon::new(self.max_steps, self.target_level);
        let result = dungeon.run();

        moonpool_sim::assert_always!(
            result != StepResult::BugFound,
            "dungeon bug: treasure found on the last floor"
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_action_consumes_two_sim_rng_draws() {
        // The two-draw-per-step discipline must hold whether or not swarm masks
        // the alphabet, so fork-explorer replay (keyed on the SIM_RNG call
        // count) is never perturbed by operation-alphabet swarm.
        for swarm in [false, true] {
            moonpool_sim::reset_sim_rng();
            moonpool_sim::set_sim_seed(1234);
            if swarm {
                moonpool_sim::draw_swarm_op_mask();
            }
            let mut dungeon = Dungeon::new(100, 8);
            let before = moonpool_sim::rng_call_count();
            let _ = dungeon.pick_action_index();
            let after = moonpool_sim::rng_call_count();
            assert_eq!(
                after - before,
                2,
                "pick_action_index must consume exactly two SIM_RNG draws (swarm={swarm})"
            );
        }
        moonpool_sim::clear_swarm_op_mask();
    }

    #[test]
    fn swarm_off_uses_full_action_alphabet() {
        moonpool_sim::clear_swarm_op_mask();
        assert_eq!(
            Dungeon::swarm_enabled_actions(),
            (0..NUM_ACTIONS).collect::<Vec<_>>()
        );
    }

    #[test]
    fn enabled_actions_never_empty() {
        for seed in 0..2000u64 {
            moonpool_sim::reset_sim_rng();
            moonpool_sim::set_sim_seed(seed);
            moonpool_sim::draw_swarm_op_mask();
            assert!(
                !Dungeon::swarm_enabled_actions().is_empty(),
                "empty-mask fallback failed for seed {seed}"
            );
        }
        moonpool_sim::clear_swarm_op_mask();
    }

    #[test]
    fn swarm_can_suppress_all_movement() {
        // The demonstrator condition: a seed that disables every Move action
        // while keeping a non-move action enabled. Exists across seeds under
        // swarm; impossible when the full alphabet is always on.
        let found = (0..4000u64).any(|seed| {
            moonpool_sim::reset_sim_rng();
            moonpool_sim::set_sim_seed(seed);
            moonpool_sim::draw_swarm_op_mask();
            let actions = Dungeon::swarm_enabled_actions();
            !actions.iter().any(|&i| i < NUM_MOVE_ACTIONS)
                && actions.iter().any(|&i| i >= NUM_MOVE_ACTIONS)
        });
        assert!(found, "expected a seed that masks off all movement actions");
        moonpool_sim::clear_swarm_op_mask();
    }
}
