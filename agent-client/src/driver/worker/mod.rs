//! Rule-based workers: deterministic, LLM-free engines that drive a
//! character toward one purpose (fighting, fishing, scavenging).
//!
//! A worker reuses everything the LLM driver has — the action executor,
//! combat ticks, pathfinding, auto-respawn, the spectator mirror — and
//! replaces the prompt loop with fixed rules over the world state. Every
//! decision below is a plain function of `SharedState` plus config, so it
//! is unit-testable without a server.

mod dungeoneer;
mod fighter;
pub(super) mod fisher;
mod labels;

use std::sync::Arc;
use std::time::{Duration, Instant};

use onlinerpg_shared::{Position, ServerMessage};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::{info, warn};

use super::combat::{load_attack_cooldown, tick_combat};
use super::execute::handle_response;
use super::movement::{coverage_positions, fetch_no_spawn_zones_around};
use crate::session::fetch_furniture_around;
use crate::state::SharedState;

/// Which rule engine drives Automatic play, or `none` for the LLM agent.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WorkerKind {
    #[default]
    None,
    Fighter,
    Fisher,
    Dungeoneer,
}

/// Worker settings from the `[npcs.worker]` config table.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkerConfig {
    #[serde(default)]
    pub kind: WorkerKind,
    /// Fight monsters up to `own level + margin`. Zero keeps the worker off
    /// anything above its own level.
    #[serde(default = "default_level_margin")]
    pub level_margin: u32,
    /// Health percentage below which the worker drinks (then flees).
    #[serde(default = "default_low_health_pct")]
    pub low_health_pct: u32,
    /// How many meals a town trip stocks up to. Passive healing is
    /// hunger-gated server-side, so a worker with no food stops regenerating.
    #[serde(default = "default_food_stock")]
    pub food_stock: u32,
    /// Which food `food_stock` restocks. Empty takes whatever food the
    /// nearby merchant's catalog offers first.
    #[serde(default)]
    pub food_item: Option<String>,
    /// How many healing potions a town trip stocks up to.
    #[serde(default = "default_potion_stock")]
    pub potion_stock: u32,
    /// Which potion `potion_stock` restocks and a low-health drink reaches
    /// for. Empty keeps `healing_potion`.
    #[serde(default)]
    pub potion_item: Option<String>,
    /// How many return scrolls a town trip stocks up to. A scroll is the ride
    /// home from the hunting ring, so a worker that runs out walks it.
    #[serde(default = "default_scroll_stock")]
    pub scroll_stock: u32,
    /// Which scroll `scroll_stock` restocks and the town/escape trip reads.
    /// Empty keeps `scroll_of_return`.
    #[serde(default)]
    pub scroll_item: Option<String>,
    /// Carry-weight percentage that sends the worker to town.
    #[serde(default = "default_bag_full_pct")]
    pub bag_full_pct: u32,
    /// Where the fighter works. Unset falls back to the world's spawn point.
    #[serde(default)]
    pub anchor_x: Option<f32>,
    #[serde(default)]
    pub anchor_z: Option<f32>,
    /// How far from the anchor the fighter roams: how far a patrol leg may end
    /// from it, and how far out a monster is still worth walking to.
    #[serde(default = "default_patrol_radius")]
    pub patrol_radius: u32,
    /// Which dungeon the dungeoneer works, by registry id or name
    /// (data/dungeons.json). Empty takes the shallowest one there is.
    #[serde(default)]
    pub dungeon_id: Option<String>,
    /// Deaths in one nightly cycle before the dungeoneer stops and says so.
    /// A character that cannot survive the section is not made to grind the
    /// XP penalty down all night.
    #[serde(default = "default_death_limit")]
    pub death_limit: u32,
    /// Once a meal has started, keep eating until satiation reaches this.
    /// One meal lifts satiation by its nutrition alone — a raw fish is 40 of
    /// the 1000 — so stopping at the first bite meant eating again a minute
    /// later, forever.
    #[serde(default = "default_satiation_target")]
    pub satiation_target: u32,
    /// Where the fisher works: it walks here first and looks for water from
    /// here. Unset fishes from wherever it stands.
    #[serde(default)]
    pub fishing_x: Option<f32>,
    #[serde(default)]
    pub fishing_z: Option<f32>,
}

fn default_level_margin() -> u32 {
    0
}
fn default_low_health_pct() -> u32 {
    70
}
fn default_food_stock() -> u32 {
    10
}
fn default_potion_stock() -> u32 {
    10
}
fn default_scroll_stock() -> u32 {
    5
}
fn default_bag_full_pct() -> u32 {
    90
}
fn default_patrol_radius() -> u32 {
    100
}
fn default_death_limit() -> u32 {
    3
}
fn default_satiation_target() -> u32 {
    onlinerpg_shared::hunger::SATIATION_START
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            kind: WorkerKind::None,
            level_margin: default_level_margin(),
            low_health_pct: default_low_health_pct(),
            food_stock: default_food_stock(),
            food_item: None,
            potion_stock: default_potion_stock(),
            potion_item: None,
            scroll_stock: default_scroll_stock(),
            scroll_item: None,
            bag_full_pct: default_bag_full_pct(),
            anchor_x: None,
            anchor_z: None,
            patrol_radius: default_patrol_radius(),
            dungeon_id: None,
            death_limit: default_death_limit(),
            satiation_target: default_satiation_target(),
            fishing_x: None,
            fishing_z: None,
        }
    }
}

/// What a worker does next. Rendered into the same action JSON the LLM
/// emits, so the executor, the toasts and the log all stay as they are.
#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    Attack(String),
    Pickup(u64),
    Use(String),
    Sell(String, Option<u32>),
    Drop(String),
    Buy(String),
    Fish {
        x: f32,
        z: f32,
    },
    Walk {
        x: f32,
        z: f32,
    },
    /// Walk to a ground-level spot from indoors upstairs, taking the stairs
    /// down on the way. `floor: 0` is the only thing that leaves a storey —
    /// a plain walk is refused up there, and so is a descent.
    ToGround {
        x: f32,
        z: f32,
    },
    /// Walk to a dungeon floor. Depth 0 is the way back up to the surface.
    /// The executor handles the whole trip: the surface leg to the entrance,
    /// then the stair shafts, opening every door it holds a key for.
    Descend {
        dungeon: String,
        depth: u8,
    },
    /// Climb out of whichever dungeon we are standing in. A depth with no
    /// dungeon named is the executor's own "leave where you are", which is
    /// the one leg a worker that does not know a dungeon's name can walk.
    Surface,
    OpenChest,
    Idle,
}

impl Step {
    /// Walks and fight openers settle on our own side, so the next decision
    /// need not wait; uses, pickups and casts wait for the server's answer.
    fn ends_in_place(&self) -> bool {
        matches!(
            self,
            Step::Attack(_)
                | Step::Walk { .. }
                | Step::ToGround { .. }
                | Step::Descend { .. }
                | Step::Surface
        )
    }

    fn action(&self) -> Option<Value> {
        Some(match self {
            Step::Attack(id) => json!({"type": "attack", "monster_id": id}),
            Step::Pickup(id) => json!({"type": "pickup", "item": id}),
            Step::Use(item) => json!({"type": "use", "item": item}),
            Step::Sell(item, qty) => json!({
                "type": "sell",
                "item": item,
                "qty": qty.map_or_else(|| json!("all"), |n| json!(n)),
            }),
            Step::Drop(item) => json!({"type": "drop", "item": item, "qty": "all"}),
            Step::Buy(item) => json!({"type": "buy", "item": item}),
            Step::Fish { x, z } => json!({"type": "fish", "x": x, "z": z}),
            // Always sprint: the hunger gate is the only governor a worker needs.
            Step::Walk { x, z } => json!({"type": "move", "x": x, "z": z, "sprint": true}),
            Step::ToGround { x, z } => {
                json!({"type": "move", "x": x, "z": z, "floor": 0, "sprint": true})
            }
            Step::Descend { dungeon, depth } => {
                json!({"type": "move", "target": dungeon, "depth": depth, "sprint": true})
            }
            Step::Surface => json!({"type": "move", "depth": 0, "sprint": true}),
            // "great" is what picks the treasure chest out of a room that
            // also holds clutter chests; the dungeoneer never opens those.
            Step::OpenChest => json!({"type": "open_chest", "target": "great", "sprint": true}),
            Step::Idle => return None,
        })
    }
}

/// Why the town errand is paused, and until when.
///
/// A pause after a visit that achieved something is a breather — whatever
/// sent us there may still read as unfixed for a tick or two. A pause after a
/// town that could *not* help is a verdict, and the difference matters: a
/// fighter with an empty purse stays where it is — walking out would earn
/// gold it cannot spend, and the field is the worst place for a worker that
/// could not even stock food — while one that merely could not find anything
/// goes back to hunting, which is how it earns the gold a later trip needs.
/// Either way the retry is the same five minutes.
#[derive(Debug, Clone, Copy)]
struct TownPause {
    until: Instant,
    /// The town had nothing that would fix what sent us there.
    useless: bool,
    /// Useless *and* broke: the purse cannot buy anything, so the fighter
    /// stands in town instead of walking out to hunt.
    broke: bool,
}

/// Where the worker is in the town round trip.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Errand {
    Work,
    ToTown,
    InTown,
}

// --- Decisions (pure over state + config) ---

/// Our health as a percentage of maximum; 100 when we are not in the world.
pub(crate) fn health_pct(s: &SharedState) -> u32 {
    match s.self_player.as_ref() {
        Some(p) if p.max_health > 0 => (p.health * 100 / p.max_health).min(100),
        _ => 100,
    }
}

fn category(def_id: &str) -> Option<&'static str> {
    crate::item_defs::get(def_id).and_then(|d| d.category.as_deref())
}

/// How many units of a category are carried, whichever specific items they
/// are — a restock that fell back off the configured item still counts.
fn bag_units_in_category(s: &SharedState, cat: &str) -> u32 {
    s.self_bag
        .iter()
        .filter(|i| category(&i.item_def_id) == Some(cat))
        .map(|i| i.quantity)
        .sum()
}

/// One carried item of a category, to drink or read — whatever is actually
/// in the bag, not necessarily the id configured to buy.
fn bag_item_in_category(s: &SharedState, cat: &str) -> Option<String> {
    s.self_bag
        .iter()
        .find(|i| category(&i.item_def_id) == Some(cat))
        .map(|i| i.item_def_id.clone())
}

/// Drink at low health while a potion is left — the fight continues.
pub(crate) fn should_drink_potion(s: &SharedState, cfg: &WorkerConfig) -> bool {
    health_pct(s) < cfg.low_health_pct && bag_units_in_category(s, "healing_potion") > 0
}

/// A dungeoneer standing on the surface with no healing potion left, while
/// its config says to carry some. Every other worker that runs short just
/// fights more carefully; a dungeon has a floor the character cannot heal
/// its way back off, so this one is a trip of its own — and, below, a reason
/// not to walk in at all.
///
/// Underground it is deliberately not asked: the answer down there is the
/// run already in progress, and the scroll it would spend is the low-health
/// escape.
pub(crate) fn needs_potions(s: &SharedState, cfg: &WorkerConfig) -> bool {
    cfg.kind == WorkerKind::Dungeoneer
        && cfg.potion_stock > 0
        && s.self_floor_level >= 0
        && bag_units_in_category(s, "healing_potion") == 0
        && can_afford_a_potion(s)
}

/// Whether the purse could cover the cheapest healing potion in the game.
/// The base price is a floor — merchants mark up — which is the forgiving
/// direction for the only question this answers: whether waiting for a shop
/// can ever help.
///
/// It is what keeps `needs_potions` from becoming a deadlock. A dungeoneer
/// earns through the chest, so "no potions and no gold" has only one way out
/// and it is downward; holding at the door there would park the worker
/// forever over a trip that can never succeed. Unknown gold counts as
/// affordable: the first `GoldUpdate` lands seconds into a session, and a few
/// seconds of waiting beats diving on an assumption.
fn can_afford_a_potion(s: &SharedState) -> bool {
    let Some(gold) = s.self_gold else {
        return true;
    };
    let cheapest = crate::item_defs::all_ids()
        .into_iter()
        .filter(|id| category(id) == Some("healing_potion"))
        .filter_map(|id| crate::item_defs::get(id).and_then(|d| d.base_price))
        .min();
    cheapest.is_some_and(|price| gold >= price)
}

/// Out of potions at low health: read the scroll and take the town trip.
pub(crate) fn should_use_return_scroll(s: &SharedState, cfg: &WorkerConfig) -> bool {
    health_pct(s) < cfg.low_health_pct
        && bag_units_in_category(s, "healing_potion") == 0
        && bag_units_in_category(s, "return_scroll") > 0
}

/// Kit the worker lives on — never sold, never dropped. The reins are the
/// dearest thing in the bag; a Sellable mark on them is a slip, not an order.
/// Dungeon keys are here for the same reason and a sharper one: the descent
/// is what they are for, and `key_owed` sends the worker back to farm a key
/// it no longer holds — so acting on a mark there is not one lost item, it is
/// a run that drops the key, re-farms it, and drops it again.
fn is_keeper(def_id: &str) -> bool {
    matches!(
        category(def_id),
        Some("healing_potion")
            | Some("return_scroll")
            | Some("food")
            | Some("fishing_rod")
            | Some("horse_reins")
            | Some("dungeon_key")
    )
}

/// Where a meal stops: the configured target, never below the bite that
/// starts one (or a meal would end the tick it began) and never past full.
pub(crate) fn satiation_target(cfg: &WorkerConfig) -> u32 {
    use onlinerpg_shared::hunger::{NORMAL_MIN, SATIATION_MAX};
    cfg.satiation_target.clamp(NORMAL_MIN + 1, SATIATION_MAX)
}

/// Food in the bag, once hunger has cost us the sprint. Passive HP regen is
/// hunger-gated server-side, so an unfed worker never heals out of combat.
/// A raw catch counts: it is worth less nutrition than a grilled one, but a
/// fisher standing in its own supply should not walk to town starving. The
/// cheapest meal goes first — every fish feeds the same, and a trophy
/// sturgeon is a purse, not a lunch.
///
/// `eating` says a meal is under way: then the bar is the configured target
/// rather than the first bite's, so one sitting takes the worker back up to
/// fed instead of one fish past hungry.
pub(crate) fn should_eat(s: &SharedState, cfg: &WorkerConfig, eating: bool) -> Option<String> {
    let (satiation, _) = s.self_hunger?;
    // The sprint threshold, not the hunger band: losing the run is the first
    // thing a worker feels, and it happens one point before Hungry begins.
    let bar = if eating {
        satiation_target(cfg)
    } else {
        onlinerpg_shared::hunger::NORMAL_MIN + 1
    };
    if satiation >= bar {
        return None;
    }
    cheapest_food(s).map(|i| i.item_def_id.clone())
}

fn cheapest_food(s: &SharedState) -> Option<&onlinerpg_shared::inventory::ItemInstance> {
    s.self_bag
        .iter()
        .filter(|i| matches!(category(&i.item_def_id), Some("food") | Some("fish")))
        .min_by_key(|i| {
            crate::item_defs::get(&i.item_def_id)
                .and_then(|d| d.base_price)
                .unwrap_or(0)
        })
}

/// The bite to take mid-walk: a worker that has lost the sprint to hunger,
/// and not while an earlier bite is still unanswered.
pub(crate) fn snack(s: &SharedState) -> Option<u64> {
    let (satiation, _) = s.self_hunger?;
    if !s.eats_on_the_move
        || onlinerpg_shared::hunger::can_sprint(satiation)
        || s.snacked_at == Some(satiation)
    {
        return None;
    }
    cheapest_food(s).map(|i| i.instance_id)
}

/// Supply carried past its cap, and how many units of it to sell. No label is
/// needed: writing `potion_stock = 10` is already saying ten is all we want.
pub(crate) fn surplus_list(s: &SharedState, cfg: &WorkerConfig) -> Vec<(String, Option<u32>)> {
    let mut out = Vec::new();
    for (cat, cap) in [
        ("healing_potion", cfg.potion_stock),
        ("food", cfg.food_stock),
        ("return_scroll", cfg.scroll_stock),
    ] {
        let of_cat = || {
            s.self_bag
                .iter()
                .filter(|i| category(&i.item_def_id) == Some(cat))
        };
        let mut carried: u32 = of_cat().map(|i| i.quantity).sum();
        for item in of_cat() {
            if carried <= cap {
                break;
            }
            let paid_for = crate::item_defs::get(&item.item_def_id)
                .is_some_and(|d| d.base_price.unwrap_or(0) > 0);
            if !paid_for {
                continue;
            }
            let units = item.quantity.min(carried - cap);
            carried -= units;
            out.push((item.item_def_id.clone(), Some(units)));
        }
    }
    out
}

/// Everything in the bag a merchant pays for. When the app has marked items
/// with the sell label, only those are sold — a fighter keeps everything it
/// did not get the ok to sell.
pub(crate) fn sell_list(s: &SharedState, labels: &labels::BagLabels) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for item in &s.self_bag {
        let id = &item.item_def_id;
        let sellable = crate::item_defs::get(id).is_some_and(|d| d.base_price.unwrap_or(0) > 0);
        if sellable && !is_keeper(id) && !ids.contains(id) && labels.sellable.contains(id) {
            ids.push(id.clone());
        }
    }
    ids
}

/// What the player marked Drop and the worker may actually throw away. An
/// empty mark list drops nothing, which is the default.
///
/// `category == "junk"` used to gate this too, and that made the mark a
/// near-no-op: the game calls exactly three items junk — `old_boot`,
/// `clump_of_kelp`, `message_in_a_bottle` — and all three are fishing catch.
/// So a Drop mark on anything a dungeon or a fight produces did nothing at
/// all, silently, which is the worst way for a checkbox to behave.
///
/// Two things the mark cannot override. `is_keeper`, because a Drop on the
/// potions the same config restocks every town trip, or on the keys the
/// descent is for, is a slip whose cost is the run. And an item that will
/// sell: selling beats dropping outright — it pays — so a double mark is
/// read as Sell and the drop step is not queued behind a sale that already
/// emptied the bag of it.
pub(crate) fn junk_list(s: &SharedState, labels: &labels::BagLabels) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for item in &s.self_bag {
        let id = &item.item_def_id;
        let will_sell = labels.sellable.contains(id)
            && crate::item_defs::get(id).is_some_and(|d| d.base_price.unwrap_or(0) > 0);
        if !is_keeper(id) && !will_sell && !ids.contains(id) && labels.dropable.contains(id) {
            ids.push(id.clone());
        }
    }
    ids
}

/// What a town trip should buy for one category, and how many: the gap to
/// the stock cap, never more than the purse can plausibly cover. The server
/// prices the sale (a merchant's markup is its own), so this is a bound, not
/// a quote — it only keeps a broke worker from firing refused purchases
/// every trip.
///
/// The item comes from the merchant in front of us, not a fixed id — bread
/// is Wick's, not Rica's, and Rica herself is not always around (she sleeps
/// at night, per `merchant_defs.rs`). The configured item is preferred when
/// this merchant carries it; otherwise whatever else of the category is on
/// the shelf, the same way an unset config always worked. Ordering what a
/// shop does not stock burns a turn on a refusal, so a category the nearby
/// merchant has none of at all buys nothing this trip.
fn restock_buy(
    s: &SharedState,
    cat: &str,
    preferred: Option<&str>,
    stock: u32,
) -> Option<(String, u32)> {
    let merchant = s.nearest_merchant()?;
    let name = &s.nearby_players.get(&merchant)?.name;
    let (catalog, _) = crate::shop_info::merchant_shop(name)?;
    let preferred = preferred.filter(|id| !id.is_empty());
    let id = preferred
        .filter(|id| catalog.contains(id))
        .or_else(|| catalog.into_iter().find(|id| category(id) == Some(cat)))?
        .to_string();
    let wanted = stock.saturating_sub(bag_units_in_category(s, cat));
    let price = crate::item_defs::get(&id)
        .and_then(|d| d.base_price)
        .unwrap_or(1)
        .max(1);
    let affordable = s
        .self_gold
        .map_or(wanted, |g| wanted.min((g / price).max(0) as u32));
    (affordable > 0).then_some((id, affordable))
}

pub(crate) fn food_to_buy(s: &SharedState, cfg: &WorkerConfig) -> Option<(String, u32)> {
    restock_buy(s, "food", cfg.food_item.as_deref(), cfg.food_stock)
}

pub(crate) fn potions_to_buy(s: &SharedState, cfg: &WorkerConfig) -> Option<(String, u32)> {
    restock_buy(
        s,
        "healing_potion",
        cfg.potion_item.as_deref(),
        cfg.potion_stock,
    )
}

pub(crate) fn scrolls_to_buy(s: &SharedState, cfg: &WorkerConfig) -> Option<(String, u32)> {
    restock_buy(
        s,
        "return_scroll",
        cfg.scroll_item.as_deref(),
        cfg.scroll_stock,
    )
}

/// The fisher's rod, when it has none in hand or in the bag. One is all it
/// ever needs: the rod is a tool, not a stock.
pub(crate) fn rod_to_buy(s: &SharedState, cfg: &WorkerConfig) -> Option<(String, u32)> {
    if cfg.kind != WorkerKind::Fisher || fisher::has_rod(s) {
        return None;
    }
    restock_buy(s, "fishing_rod", Some(fisher::ROD), 1)
}

/// How full the bag is, as a percentage of the carry cap.
pub(crate) fn bag_load_pct(s: &SharedState) -> u32 {
    let Some((carried, cap)) = s.carry_load() else {
        return 0;
    };
    if cap <= 0.0 {
        return 0;
    }
    (carried / cap * 100.0).round().max(0.0) as u32
}

/// Head to town when the bag is nearly full, or when starving with nothing
/// to eat — the two states the field cannot fix.
pub(crate) fn should_town_trip(s: &SharedState, cfg: &WorkerConfig) -> bool {
    // Underground there is no merchant to reach, and no way to reach one that
    // does not throw the descent away. The dungeoneer drops its marked junk
    // where it stands and shops on the way back out.
    if s.self_floor_level < 0 {
        return false;
    }
    if bag_load_pct(s) >= cfg.bag_full_pct {
        return true;
    }
    // A fisher without its one tool has nothing to do but buy one.
    if cfg.kind == WorkerKind::Fisher && !fisher::has_rod(s) {
        return true;
    }
    // Out of food and already past the point where the run is gone — not
    // `Weak`, which is two thirds of the way further down. Waiting for that
    // meant starting the walk home from as far out as the ring goes at
    // `WEAK_MOVE_MULT` (0.75x), and `WEAK_CARRY_MULT` shrinks the bag on the
    // way, so the trip that finally fired often read as a full-bag trip
    // instead. `should_eat` uses the same threshold for the same reason:
    // losing the sprint is the first thing a worker actually feels.
    let hungry = s
        .self_hunger
        .is_some_and(|(satiation, _)| satiation <= onlinerpg_shared::hunger::NORMAL_MIN);
    hungry && should_eat(s, cfg, false).is_none()
}

/// Something worth abandoning a walk for.
///
/// Read by `movement::walk_waypoints` between steps, and deliberately the
/// same question `fighter::free_kill` answers: a leg is only thrown away when
/// the very next decision really would be an attack. Sharing the predicate is
/// what keeps the two in step — a walk that stopped for prey the fighter then
/// declined to swing at would stutter in place beside it.
pub(super) fn prey_in_reach(s: &SharedState, level_margin: u32) -> bool {
    fighter::free_kill(
        s,
        &WorkerConfig {
            level_margin,
            ..WorkerConfig::default()
        },
    )
    .is_some()
}

/// Loot lying within `radius` of a point, closest to us first. The caller
/// passes the kill site, so a distant pile never pulls the worker off course.
///
/// Items marked Drop are left where they lie. The mark already meant this for
/// loot found lying around (`sellable_on_ground`), and nowhere else: a kill's
/// own drops and a chest's burst came up regardless, so the one thing the
/// player said they did not want was the one thing they were guaranteed to
/// carry. Not picking it up is strictly better than picking it up and
/// dropping it — it costs no turn, and the weight is never carried at all.
pub(crate) fn loot_candidates(
    s: &SharedState,
    labels: &labels::BagLabels,
    near: Position,
    radius: f32,
) -> Vec<u64> {
    s.ground_items_in_sight()
        .into_iter()
        .filter(|(_, item)| item.position.dist_xz_sq(&near) <= radius * radius)
        .filter(|(_, item)| !s.loot_given_up.contains(&item.instance_id))
        .filter(|(_, item)| !labels.dropable.contains(&item.item_def_id))
        .map(|(_, item)| item.instance_id)
        .collect()
}

/// The nearest sellable item within [`SWEEP_RADIUS`] that no player dropped
/// and the app has not marked as junk.
pub(crate) fn sellable_on_ground<'a>(
    s: &'a SharedState,
    labels: &labels::BagLabels,
) -> Option<&'a onlinerpg_shared::inventory::GroundItem> {
    s.ground_items_in_sight()
        .into_iter()
        .take_while(|(dist_sq, _)| *dist_sq <= SWEEP_RADIUS * SWEEP_RADIUS)
        .map(|(_, item)| item)
        .find(|item| {
            item.dropped_by.is_none()
                && !s.loot_given_up.contains(&item.instance_id)
                && !labels.dropable.contains(&item.item_def_id)
                && crate::item_defs::get(&item.item_def_id)
                    .is_some_and(|d| d.base_price.unwrap_or(0) > 0)
        })
}

/// Where town is: the centre of the nearest no-spawn zone. Towns are the
/// zones monsters may not spawn in, so the server's own data says where to
/// walk — no hardcoded coordinates.
/// Zones smaller than this on either side are map-editor slivers, not towns —
/// a stray drag in the zone editor leaves 7m boxes, and walking to the centre
/// of one is a trip to nowhere.
const MIN_TOWN_SPAN: f32 = 20.0;

fn nearest_town(s: &SharedState) -> Option<&onlinerpg_shared::NoSpawnZone> {
    let me = s.self_player.as_ref()?.position;
    s.no_spawn_zones
        .iter()
        .filter(|z| z.max_x - z.min_x >= MIN_TOWN_SPAN && z.max_z - z.min_z >= MIN_TOWN_SPAN)
        .min_by(|a, b| {
            let d = |z: &onlinerpg_shared::NoSpawnZone| {
                ((z.min_x + z.max_x) / 2.0 - me.x).powi(2)
                    + ((z.min_z + z.max_z) / 2.0 - me.z).powi(2)
            };
            d(a).total_cmp(&d(b))
        })
}

/// Where to stand while looking for a merchant: the town's centre, then its
/// four quarters. One look from the centre is not a search — sight reaches
/// EVENT_DELIVERY_RADIUS, and a town is wider than that, so a merchant on the far
/// side stayed invisible and every trip was written off as "no merchant".
pub(crate) fn town_stops(s: &SharedState) -> Vec<(f32, f32)> {
    let Some(z) = nearest_town(s) else {
        return Vec::new();
    };
    let (cx, cz) = ((z.min_x + z.max_x) / 2.0, (z.min_z + z.max_z) / 2.0);
    let (qw, qd) = ((z.max_x - z.min_x) / 4.0, (z.max_z - z.min_z) / 4.0);
    vec![
        (cx, cz),
        (cx - qw, cz - qd),
        (cx + qw, cz - qd),
        (cx - qw, cz + qd),
        (cx + qw, cz + qd),
    ]
}

/// Every monster that swung at us in these events, first swing first — a
/// miss counts the same as a hit, it is the same monster on us. Self-defence
/// ignores every eligibility rule, the level margin included.
pub(crate) fn attackers_in(
    events: &[ServerMessage],
    me: Option<&onlinerpg_shared::PlayerId>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in events {
        if let ServerMessage::MonsterAttackedPlayer {
            monster_id,
            player_id,
            ..
        } = e
        {
            if Some(player_id) == me && !out.contains(monster_id) {
                out.push(monster_id.clone());
            }
        }
    }
    out
}

/// The monsters that have hit us and still stand. A surrounded worker
/// answers them one at a time — switching mid-fight leaves the whole pack
/// alive and swinging — but the next one is taken up the moment the last
/// one drops, not after a loot sweep and a fresh decision while it keeps
/// hitting us.
#[derive(Debug, Default)]
pub(crate) struct Pack {
    ids: Vec<String>,
}

impl Pack {
    pub(crate) fn hit_by(
        &mut self,
        events: &[ServerMessage],
        me: Option<&onlinerpg_shared::PlayerId>,
    ) {
        for id in attackers_in(events, me) {
            if !self.ids.contains(&id) {
                self.ids.push(id);
            }
        }
    }

    /// Forget what is dead or out of sight.
    pub(crate) fn prune(&mut self, s: &SharedState) {
        self.ids
            .retain(|id| s.nearby_monsters.get(id).is_some_and(|m| m.health > 0));
    }

    pub(crate) fn drop(&mut self, id: &str) {
        self.ids.retain(|i| i != id);
    }

    pub(crate) fn clear(&mut self) {
        self.ids.clear();
    }

    /// The attacker to answer next: the nearest one still standing, since it
    /// is the one already in reach.
    pub(crate) fn next(&self, s: &SharedState) -> Option<String> {
        let me = s.self_player.as_ref()?.position;
        self.ids
            .iter()
            .filter_map(|id| {
                let m = s.nearby_monsters.get(id)?;
                (m.health > 0).then(|| {
                    let d = (m.position.x - me.x).hypot(m.position.z - me.z);
                    (id.clone(), d)
                })
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, _)| id)
    }
}

// --- Driver loop ---

/// Run one rule-based worker until the connection drops. Mirrors
/// `llm_driver`'s housekeeping (respawn, lapsed trades, housing prefetch)
/// without any of its prompt machinery.
pub async fn worker_driver(
    state: Arc<Mutex<SharedState>>,
    cfg: WorkerConfig,
    label: String,
    api_base_url: String,
    watch: Option<Arc<crate::watch::NpcWatch>>,
    instance_prompt: Option<String>,
) {
    while !state.lock().await.in_game {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    info!("[{label}] Worker ({:?}) in game, ready.", cfg.kind);
    state.lock().await.eats_on_the_move = true;

    // Houses arrive automatically via the server's interest-set push; only
    // furniture and no-spawn zones still need an explicit fetch.
    let mut world_data_at = {
        let (world_cache, around) = {
            let s = state.lock().await;
            (
                Arc::clone(&s.world_cache),
                s.self_player.as_ref().map(|p| p.position),
            )
        };
        let area = coverage_positions(&[], around);
        tokio::join!(
            fetch_furniture_around(&world_cache, &area, &api_base_url, &label),
            // Before the first decision, not after: the fighter's very first
            // tick asks whether it is standing in a town, and an empty answer
            // is indistinguishable from "no towns exist".
            fetch_no_spawn_zones_around(&state, &area, &api_base_url, &label),
        );
        around.map(|p| (p.x, p.z))
    };

    let attack_cooldown = load_attack_cooldown();
    let mut attack_target: Option<String> = None;
    // Whatever has hit us and still stands, answered one after another.
    let mut pack = Pack::default();
    let mut last_attack_at = Instant::now() - attack_cooldown;
    let mut dead_since: Option<Instant> = None;
    let mut errand = Errand::Work;
    // The meal in progress, so one sitting runs up to the target.
    let mut meal = Meal::default();
    // Where the last patrol leg was issued from, so a leg that failed to move
    // us reaches further round the arc instead of being reissued unchanged.
    let mut patrol = fighter::Patrol::default();
    // The dungeon run: which nightfall it belongs to, the keys owed, the
    // deaths spent on it.
    let mut run = dungeoneer::Run::default();
    // The shore the fisher last cast from, walked back to after any errand.
    let mut fishing = fisher::Fishing::default();
    // Where the last kill fell (and how many pickups we have tried there), so
    // its drops are the only loot we detour for.
    let mut loot_at: Option<(Position, u32)> = None;
    let mut town_blocked_until: Option<TownPause> = None;
    // How far through the town's stops this trip has looked for a merchant.
    let mut town_stop = 0usize;
    // Where the current target stood the last time we could see it.
    let mut target_last_seen: Option<Position> = None;
    // The last turn mirrored to the spectator feed, so a repeated decision is
    // reported once instead of five times a second.
    let mut last_turn = String::new();
    // The last failure mirrored to the spectator feed; a retried turn that
    // fails the same way is reported once.
    let mut last_failure = String::new();
    // Re-read the app's sell/drop marks on every trip so a label change while
    // the worker runs is picked up without a restart.
    let mut labels = labels::labels_from_prompt(instance_prompt.as_deref());
    // Whether the last turn walked or opened a fight; the next decision then follows at once.
    let mut acted = false;
    loop {
        refresh_world_data(&state, &mut world_data_at, &api_base_url, &label).await;

        let tick = if attack_target.is_some() {
            attack_cooldown.saturating_sub(last_attack_at.elapsed())
        } else if acted {
            Duration::ZERO
        } else {
            DECISION_TICK
        };
        let target_down = wait_tick(&state, attack_target.as_deref(), tick).await;

        super::decline_lapsed_trade(&state, &label).await;

        let (self_dead, next_attacker) = {
            let mut s = state.lock().await;
            let events = s.drain_events();
            report_failures(&s.drain_agent_events(), &watch, &mut last_failure);
            if let (Some(report), Some(w)) = (s.walk_diagnostic.take(), watch.as_ref()) {
                w.push("progress", report);
            }
            let me = s.self_player_id;
            let dead = s.in_game && s.self_player.as_ref().is_some_and(|p| p.health == 0);
            pack.hit_by(&events, me.as_ref());
            pack.prune(&s);
            (dead, pack.next(&s))
        };

        if super::respawn_due(self_dead, &mut dead_since, Instant::now()) {
            run.died();
            super::request_respawn(&state, &None, &label).await;
        }
        if self_dead {
            attack_target = None;
            pack.clear();
            continue;
        }

        // Anything that hits us becomes the target, whatever the rules say —
        // but only while nothing else is being fought. Switching mid-fight is
        // what a surrounded worker does all the time, and it leaves the whole
        // pack alive and swinging instead of one corpse and one fight left.
        if attack_target.is_none() {
            if let Some(id) = next_attacker {
                info!("[{label}] Worker: fighting back against {id}");
                attack_target = Some(id);
            }
        }

        // Staying alive comes before the next swing: health only ever drops
        // mid-fight, so a potion rule that waited for the fight to end would
        // never fire when it matters.
        if let Some(rescue) = self_rescue(&state, &cfg, &mut errand, &mut meal, &label).await {
            take_turn(&state, rescue, &watch, &mut last_turn).await;
            // An escape leaves the pack behind; the next tick must not turn
            // round and take it up again.
            if errand != Errand::Work {
                attack_target = None;
                pack.clear();
            }
            continue;
        }

        if let Some(target) = attack_target.clone() {
            if target_down || last_attack_at.elapsed() >= attack_cooldown {
                // Remember where the target stands while we can still see it.
                // A kill is only noticed on the tick *after* the killing blow,
                // by which time the corpse is out of `nearby_monsters` — read
                // the position then and every kill site comes back None.
                {
                    let s = state.lock().await;
                    if let Some(p) = s.nearby_monsters.get(&target).map(|m| m.position) {
                        target_last_seen = Some(p);
                    } else if let Some(p) = s.self_player.as_ref().map(|p| p.position) {
                        // Never saw it: we are in melee range of whatever it
                        // was, so where we stand is close enough.
                        target_last_seen.get_or_insert(p);
                    }
                }
                // Always sprint: the hunger gate is the only governor a worker needs.
                let keep_fighting = !target_down && tick_combat(&state, &target, Some(true)).await;
                attack_target = keep_fighting.then_some(target.clone());
                last_attack_at = Instant::now();
                if attack_target.is_none() {
                    // The rest of the pack comes before the loot: it is still
                    // hitting us, and the drops are not going anywhere. One
                    // site covers a melee's worth of corpses.
                    loot_at = target_last_seen.take().map(|p| (p, 0));
                    pack.drop(&target);
                    let next = {
                        let s = state.lock().await;
                        pack.prune(&s);
                        pack.next(&s)
                    };
                    if let Some(id) = next {
                        info!("[{label}] Worker: {target} down, turning on {id}");
                        attack_target = Some(id);
                    }
                }
            }
            continue;
        }

        // Re-read the sell/drop marks while on a town errand, so a label
        // change made while the worker runs is picked up on this trip. The
        // fisher drops where it stands, so it reads them every tick.
        if errand != Errand::Work || cfg.kind == WorkerKind::Fisher {
            labels = labels::labels_from_prompt(instance_prompt.as_deref());
        }
        run.observe_epoch(state.lock().await.night_epoch);
        let step = next_step(
            &state,
            &cfg,
            &mut errand,
            &mut loot_at,
            &mut town_blocked_until,
            &mut town_stop,
            &label,
            &labels,
            &mut patrol,
            &mut run,
            &mut fishing,
        )
        .await;
        // What the panel reads to tell a working descent from a stuck one.
        // The action JSON alone cannot say which key is owed or how far the
        // sweep has got.
        if let Some(note) = run.take_note() {
            // The log first: a headless run has no spectator attached, and
            // that is exactly the run whose only account of itself is this.
            info!("[{label}] {note}");
            if let Some(w) = watch.as_ref() {
                w.push("progress", note);
            }
        }
        acted = step.iter().any(Step::ends_in_place);
        prefetch_route(&state, &step, &api_base_url, &label).await;
        if let Some(target) = take_turn(&state, step, &watch, &mut last_turn).await {
            attack_target = Some(target);
            last_attack_at = Instant::now() - attack_cooldown;
        }
    }
}

/// Spacing of the points a long walk loads objects around; well under a
/// region's width, so no region the line crosses is skipped.
const PREFETCH_SPACING_M: f32 = 256.0;

/// Load the objects between us and a step's destination before walking there.
/// The route is only planned around what is loaded, and a walk into a region
/// never fetched ran into fences and props it could not see.
async fn prefetch_route(
    state: &Arc<Mutex<SharedState>>,
    steps: &[Step],
    api_base_url: &str,
    label: &str,
) {
    let (world_cache, from, to) = {
        let s = state.lock().await;
        let Some(me) = s.self_player.as_ref().map(|p| p.position) else {
            return;
        };
        let world_cache = Arc::clone(&s.world_cache);
        let to = steps.iter().find_map(|step| match step {
            Step::Walk { x, z } | Step::ToGround { x, z } => Some((*x, *z)),
            Step::Descend { dungeon, .. } => world_cache
                .read()
                .ok()?
                .dungeon_by_id(dungeon)
                .map(|d| (d.entrance.x, d.entrance.z)),
            _ => None,
        });
        let Some(to) = to else { return };
        (world_cache, (me.x, me.z), to)
    };
    let (dx, dz) = (to.0 - from.0, to.1 - from.1);
    let n = (dx.hypot(dz) / PREFETCH_SPACING_M).ceil() as u32;
    let points: Vec<(f32, f32)> = (0..=n)
        .map(|i| {
            let t = if n == 0 { 1.0 } else { i as f32 / n as f32 };
            (from.0 + dx * t, from.1 + dz * t)
        })
        .collect();
    fetch_furniture_around(&world_cache, &points, api_base_url, label).await;
}

/// Sleep up to `tick` in short slices, returning early with `true` once the
/// target is dead or out of sight so a kill is not followed by a full swing
/// cooldown of standing still.
async fn wait_tick(state: &Arc<Mutex<SharedState>>, target: Option<&str>, tick: Duration) -> bool {
    const SLICE: Duration = Duration::from_millis(50);
    let until = Instant::now() + tick.max(SLICE);
    loop {
        tokio::time::sleep(until.saturating_duration_since(Instant::now()).min(SLICE)).await;
        if let Some(id) = target {
            if target_is_down(&*state.lock().await, id) {
                return true;
            }
        }
        if Instant::now() >= until {
            return false;
        }
    }
}

pub(crate) fn target_is_down(s: &SharedState, id: &str) -> bool {
    s.nearby_monsters
        .get(id)
        .is_none_or(|m| m.health == 0 || m.state == onlinerpg_shared::MonsterState::Dead)
}

/// Refetch houses/furniture/towns once we have walked a chunk away, the same
/// rule the LLM driver uses — otherwise buildings vanish from pathfinding and
/// a town walked into from a fresh region is invisible.
async fn refresh_world_data(
    state: &Arc<Mutex<SharedState>>,
    world_data_at: &mut Option<(f32, f32)>,
    api_base_url: &str,
    label: &str,
) {
    let (world_cache, pos) = {
        let s = state.lock().await;
        (
            Arc::clone(&s.world_cache),
            s.self_player.as_ref().map(|p| p.position),
        )
    };
    let Some(p) = pos else { return };
    let moved_a_chunk = world_data_at.is_none_or(|(x, z)| {
        let (dx, dz) = (p.x - x, p.z - z);
        dx * dx + dz * dz > 64.0 * 64.0
    });
    if !moved_a_chunk {
        return;
    }
    let area = [(p.x, p.z)];
    tokio::join!(
        fetch_furniture_around(&world_cache, &area, api_base_url, label),
        fetch_no_spawn_zones_around(state, &area, api_base_url, label),
    );
    *world_data_at = Some((p.x, p.z));
}

/// A meal under way: it started when the sprint went and ends when satiation
/// reaches the target. `seen` is the satiation the last bite was taken at —
/// the server's `HungerUpdate` lands a tick or two after the `Use`, and a
/// second bite taken on the stale number is one fish too many.
#[derive(Debug, Default)]
pub(crate) struct Meal {
    pub(crate) eating: bool,
    seen: Option<u32>,
}

impl Meal {
    /// The bite to take this tick, if any; keeps the latch in step with it.
    pub(crate) fn bite(&mut self, s: &SharedState, cfg: &WorkerConfig) -> Option<String> {
        let satiation = s.self_hunger.map(|(v, _)| v);
        let food = should_eat(s, cfg, self.eating);
        if food.is_none() {
            self.eating = false;
            self.seen = None;
            return None;
        }
        if self.eating && self.seen == satiation {
            return None;
        }
        self.eating = true;
        self.seen = satiation;
        food
    }
}

/// One tick's decision: survival first, then the town round trip, then the
/// worker's own purpose.
/// Drink, flee or eat — checked every tick, fight or no fight. `None` means
/// nothing needs saving right now.
async fn self_rescue(
    state: &Arc<Mutex<SharedState>>,
    cfg: &WorkerConfig,
    errand: &mut Errand,
    meal: &mut Meal,
    label: &str,
) -> Option<Vec<Step>> {
    let s = state.lock().await;
    if should_drink_potion(&s, cfg) {
        if let Some(potion) = bag_item_in_category(&s, "healing_potion") {
            return Some(vec![Step::Use(potion)]);
        }
    }
    // Only ever one scroll: reading it teleports but does not heal, so the
    // trigger is still true on the next tick and a whole stack would burn.
    // The town errand is what says the escape already happened.
    if *errand == Errand::Work && should_use_return_scroll(&s, cfg) {
        if let Some(scroll) = bag_item_in_category(&s, "return_scroll") {
            info!("[{label}] Worker: reading a return scroll to escape");
            *errand = Errand::InTown;
            return Some(vec![Step::Use(scroll)]);
        }
    }
    meal.bite(&s, cfg).map(|food| vec![Step::Use(food)])
}

#[allow(clippy::too_many_arguments)] // one call site; a params struct would just relocate the noise
async fn next_step(
    state: &Arc<Mutex<SharedState>>,
    cfg: &WorkerConfig,
    errand: &mut Errand,
    loot_at: &mut Option<(Position, u32)>,
    town_blocked_until: &mut Option<TownPause>,
    town_stop: &mut usize,
    label: &str,
    labels: &labels::BagLabels,
    patrol: &mut fighter::Patrol,
    run: &mut dungeoneer::Run,
    fishing: &mut fisher::Fishing,
) -> Vec<Step> {
    let mut s = state.lock().await;
    // Cleared before any decision is taken. Everything below this can return
    // early — the town errand, the loot sweep — and a leg walked to reach a
    // merchant must not inherit the arming from the tick that was hunting.
    // Only the fighter's own hunting legs re-arm it.
    s.abandon_leg_for = None;

    // A worker whose whole errand is on the surface, stranded off it. Nothing
    // it would ask for from there is even pathed: `resolve_goal_floor` refuses
    // a goal outside the dungeon we stand in, and one off the storey we stand
    // on, before a route is looked for — so the anchor, the town and the water
    // are all equally unreachable, and the worker fights whatever wanders past
    // while never once moving toward what it is for. The usual way in is a
    // worker switched while the dungeoneer was three floors down, and the
    // other is dying: a respawn wakes the character in a bed upstairs.
    if let Some(out) = back_to_the_surface(&s, cfg) {
        return out;
    }
    let pause = town_blocked_until.filter(|p| Instant::now() < p.until);
    let waiting_out_a_failed_trip = pause.is_some();
    // The dungeoneer adds one trigger of its own: an emptied chest is a haul
    // to sell and a descent's worth of potions to replace, however light the
    // bag reads.
    let town_wanted = should_town_trip(&s, cfg) || run.resupply_due() || needs_potions(&s, cfg);
    // A scroll teleports; it does not path. So it can answer a finished run
    // from the bottom floor, where walking to a merchant cannot. Without this
    // the only way to the scroll was `resupply_due()`, which waits until the
    // climb out has already succeeded — and when it could not be pathed the
    // run halted as Stuck and stood beside the chest indefinitely.
    let scroll_can_end_the_run = run.resupply_wanted() && !town_wanted;
    if *errand == Errand::Work
        && !waiting_out_a_failed_trip
        && (town_wanted || scroll_can_end_the_run)
    {
        let load = bag_load_pct(&s);
        // A scroll spends the walk home for one item. The last one is not
        // spent commuting: that is the low-health escape, and stranded at the
        // far end of the map is survivable in a way stranded at 10% is not.
        // `InTown` is what stops the next tick reading the same trigger and
        // burning the rest of the stack.
        //
        // And never from inside the town itself: it teleports to where we are
        // standing. That was always a little wasteful and is now worse than
        // that — a trip wanted because the belt is empty retries every five
        // minutes while the shops are shut, and one scroll per retry is the
        // whole stack gone by morning, including the one held back for the
        // low-health escape.
        if !in_town(&s) && bag_units_in_category(&s, "return_scroll") > 1 {
            if let Some(scroll) = bag_item_in_category(&s, "return_scroll") {
                run.town_trip_started();
                info!("[{label}] Worker: reading a return scroll to town (bag {load}%)");
                *errand = Errand::InTown;
                return vec![Step::Use(scroll)];
            }
        }
        // No scroll to spare. Walking is only an answer from the surface, so
        // underground this falls through and leaves the climb to the
        // dungeoneer, which keeps trying and reports the halt if it cannot.
        if town_wanted {
            run.town_trip_started();
            info!("[{label}] Worker: heading to town (bag {load}%)");
            *errand = Errand::ToTown;
        }
    }

    if *errand != Errand::Work {
        // A merchant in sight is what "in town" means — sell/buy walk the
        // last stretch themselves.
        if s.nearest_merchant().is_some() {
            *errand = Errand::Work;
            *town_stop = 0;
            let business = town_business(&s, cfg, labels);
            if business.is_empty() {
                // Nothing the shop can fix — starving with no gold for food,
                // say. Coming straight back would be an endless commute.
                let broke = broke(&s);
                warn!(
                    "[{label}] Worker: {}. {}",
                    why_nothing(&s, cfg, labels),
                    if broke {
                        "No money to buy anything — staying in town."
                    } else {
                        "Back to work."
                    }
                );
                *town_blocked_until = Some(TownPause {
                    until: Instant::now() + TOWN_RETRY_DELAY,
                    useless: true,
                    broke,
                });
                return leave_a_useless_town(&s, cfg, broke);
            }
            // Same reason as the fisher's: a dropped item does not come back,
            // so the log names what this trip is about to throw away.
            let shed = junk_list(&s, labels);
            if !shed.is_empty() {
                info!("[{label}] Worker: dropping {} in town", shed.join(", "));
            }
            // Even a productive trip earns a pause: whatever sent us here may
            // still read as unfixed for a tick or two, and the answer to that
            // is work, not a second lap of the same shop.
            *town_blocked_until = Some(TownPause {
                until: Instant::now() + TOWN_VISIT_DELAY,
                useless: false,
                broke: false,
            });
            return business;
        }
        // No merchant in view: walk the town's stops until one is in sight.
        *errand = Errand::ToTown;
        let arrived = |x: f32, z: f32| {
            s.self_player
                .as_ref()
                .is_some_and(|p| (p.position.x - x).hypot(p.position.z - z) <= TOWN_ARRIVE_RANGE)
        };
        let stops = town_stops(&s);
        while let Some(&(x, z)) = stops.get(*town_stop) {
            if !arrived(x, z) {
                return vec![Step::Walk { x, z }];
            }
            // Standing on this one with nobody in sight: try the next quarter.
            *town_stop += 1;
        }
        match s.sleeping_merchant_nearby() {
            // Worth telling apart: this town has a shop and it is shut, so
            // the retry delay is the whole fix and nothing needs changing.
            Some(name) => warn!(
                "[{label}] Worker: {name} is asleep and no other merchant is open — trying again                  later"
            ),
            None => warn!("[{label}] Worker: no merchant anywhere in town, back to work"),
        }
        *errand = Errand::Work;
        *town_stop = 0;
        *town_blocked_until = Some(TownPause {
            until: Instant::now() + TOWN_RETRY_DELAY,
            useless: true,
            broke: false,
        });
        return leave_a_useless_town(&s, cfg, false);
    }

    // Fresh drops from our own kill, before anything else. Bounded: an item
    // that will not come up (unreachable, too heavy) must not hold the worker
    // at the corpse forever.
    if let Some((site, tries)) = *loot_at {
        let loot = loot_candidates(&s, labels, site, LOOT_RADIUS);
        match loot.first() {
            Some(id) if tries < MAX_LOOT_TRIES => {
                *loot_at = Some((site, tries + 1));
                return vec![Step::Pickup(*id)];
            }
            Some(id) => {
                info!("[{label}] Worker: giving up on the loot here");
                s.loot_given_up.insert(*id);
            }
            None => {}
        }
        *loot_at = None;
    }
    if let Some(item) = sellable_on_ground(&s, labels) {
        *loot_at = Some((item.position, 1));
        return vec![Step::Pickup(item.instance_id)];
    }

    // A sunken purse pays out when opened and is dead weight until then.
    if let Some(pouch) = bag_item_in_category(&s, "coin_catch") {
        return vec![Step::Use(pouch)];
    }
    // The fisher drops its marked junk where it stands: a boot off the line
    // is dead weight the moment it lands, and the shore is a long way from
    // town. The fighter keeps its town-trip drop — it is walking there anyway.
    if cfg.kind == WorkerKind::Fisher {
        if let Some(junk) = junk_list(&s, labels).into_iter().next() {
            // Named in the log, because the item is gone for good and an
            // action caption scrolls away. One line per kind, not per unit:
            // a drop clears the whole stack.
            info!("[{label}] Worker: dropping {junk} where it stands");
            return vec![Step::Drop(junk)];
        }
    }

    match cfg.kind {
        WorkerKind::Fighter => {
            // Town-bound while the trip is wanted, except through a verdict
            // that sent us hunting again. The one exception is a broke pause:
            // there the field is not the fix, so the fighter stands in town
            // for the whole window instead of walking out.
            let town_bound = if pause.is_some_and(|p| p.broke) {
                true
            } else {
                should_town_trip(&s, cfg) && !pause.is_some_and(|p| p.useless)
            };
            // Armed only for a leg walked to find a fight, which is worth
            // dropping the moment one turns up. A leg walked to reach a
            // merchant is not — abandoning that one every time something
            // wanders past is how a town trip never finishes — and neither is
            // the commute back to the anchor, where nothing is fought unless
            // it strikes first.
            s.abandon_leg_for =
                (!town_bound && !fighter::beyond_circle(&s, cfg)).then_some(cfg.level_margin);
            fighter::step(&s, cfg, town_bound, patrol)
        }
        WorkerKind::Fisher => {
            let job = fisher::water_job(&s, cfg);
            drop(s);
            fisher::step(job, fishing).await
        }
        // Which legs are worth abandoning for prey is the dungeoneer's own
        // question — it depends on the phase, and it sets the flag itself so
        // the answer can never drift from what it does next.
        WorkerKind::Dungeoneer => dungeoneer::step(&mut s, cfg, run, labels),
        WorkerKind::None => vec![Step::Idle],
    }
}

/// The leg back to ground level for a worker that has no business off it, or
/// `None` when it is already there. The dungeoneer is exempt: being below
/// ground is its errand, and it has its own way back up.
fn back_to_the_surface(s: &SharedState, cfg: &WorkerConfig) -> Option<Vec<Step>> {
    if cfg.kind == WorkerKind::Dungeoneer {
        return None;
    }
    match s.self_floor_level {
        0 => None,
        level if level < 0 => Some(vec![Step::Surface]),
        // Indoors upstairs, where a plain walk is refused outright. The spawn
        // point rather than the anchor: it is the one outdoor cell the world
        // guarantees is standable, and from ground level the ordinary rules
        // walk the rest.
        _ => {
            let (x, z) = fighter::spawn_point();
            Some(vec![Step::ToGround { x, z }])
        }
    }
}

/// How long a worker waits between decisions when nothing is being fought.
/// One decision is one lock of the state and a handful of comparisons —
/// cheap enough that the wait is about not flooding the executor, not about
/// CPU — and the walk's own idle tick is the same 200 ms.
const DECISION_TICK: Duration = Duration::from_millis(200);
/// How far from a kill its drops count as ours to collect.
const LOOT_RADIUS: f32 = 6.0;
/// Pickups attempted at one kill site before writing the loot off.
const MAX_LOOT_TRIES: u32 = 3;
/// How far off a worker walks for sellable loot it did not kill for.
const SWEEP_RADIUS: f32 = 20.0;
/// Close enough to the town anchor to count as having arrived.
const TOWN_ARRIVE_RANGE: f32 = 10.0;
/// How long a town trip that achieved nothing stops being retried.
const TOWN_RETRY_DELAY: Duration = Duration::from_secs(300);
/// Breathing room after a trip that did do business.
const TOWN_VISIT_DELAY: Duration = Duration::from_secs(60);

/// A town that cannot help is not worth standing in: nothing spawns inside a
/// no-spawn zone, so a fighter waiting out the retry delay there does nothing
/// at all — which is what "parked at the town boundary" looked like from the
/// outside. The fisher stays put; a town pond is a legitimate fishing hole.
///
/// A broke fighter is the exception: its trip was useless because the purse
/// cannot buy anything, and the field is not the fix either — it would earn
/// gold it cannot spend. So it stands in town rather than walking out.
fn leave_a_useless_town(s: &SharedState, cfg: &WorkerConfig, broke: bool) -> Vec<Step> {
    if cfg.kind != WorkerKind::Fighter {
        return vec![Step::Idle];
    }
    if broke {
        return vec![Step::Idle];
    }
    let Some(me) = s.self_player.as_ref().map(|p| p.position) else {
        return vec![Step::Idle];
    };
    match fighter::escape_target(&s.no_spawn_zones, me) {
        Some((x, z)) => vec![Step::Walk { x, z }],
        None => vec![Step::Idle],
    }
}

/// Standing inside the town, where a return scroll has nothing left to do:
/// it teleports to the town, and we are in it. The town is a no-spawn zone,
/// which is the same fact `leave_a_useless_town` reads to decide a fighter is
/// wasting its time standing here.
fn in_town(s: &SharedState) -> bool {
    let Some(me) = s.self_player.as_ref().map(|p| p.position) else {
        return false;
    };
    s.self_floor_level >= 0
        && s.no_spawn_zones
            .iter()
            .any(|zone| zone.contains(me.x, me.z))
}

/// The purse is empty: known gold, none to spend. Only a *known* empty purse
/// keeps a fighter in town — before the first GoldUpdate the purse is unknown,
/// and parking a fresh session at its first useless stop is not the ask.
fn broke(s: &SharedState) -> bool {
    matches!(s.self_gold, Some(gold) if gold <= 0)
}

/// Why a trip found nothing to do, in the words of the thing the player can
/// change. A full bag reaching a merchant and coming home just as heavy reads
/// as a broken worker, when what it means is that nothing in the bag carries
/// the app's Sellable mark — the one gate `sell_list` applies.
fn why_nothing(s: &SharedState, cfg: &WorkerConfig, labels: &labels::BagLabels) -> String {
    let load = bag_load_pct(s);
    if cfg.kind == WorkerKind::Fisher && !fisher::has_rod(s) {
        return "no fishing rod, and this merchant has none to sell or the purse cannot cover one"
            .to_string();
    }
    if load < cfg.bag_full_pct {
        return "nothing to do in town".to_string();
    }
    if labels.sellable.is_empty() {
        format!("bag {load}% full and nothing in it is marked Sellable — mark items in the bag drawer, then Apply labels")
    } else {
        format!(
            "bag {load}% full but nothing marked Sellable is in it (marked: {})",
            labels.sellable.join(", ")
        )
    }
}

/// Everything the town trip does in one turn: sell the marked loot and the
/// surplus supply, drop the marked junk, restock, eat.
/// Empty when the shop has nothing to offer this trip.
pub(crate) fn town_business(
    s: &SharedState,
    cfg: &WorkerConfig,
    labels: &labels::BagLabels,
) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    for id in sell_list(s, labels) {
        steps.push(Step::Sell(id, None));
    }
    for (id, units) in surplus_list(s, cfg) {
        steps.push(Step::Sell(id, units));
    }
    for id in junk_list(s, labels) {
        steps.push(Step::Drop(id));
    }
    if let Some((food, count)) = food_to_buy(s, cfg) {
        for _ in 0..count {
            steps.push(Step::Buy(food.clone()));
        }
    }
    if let Some((potion, count)) = potions_to_buy(s, cfg) {
        for _ in 0..count {
            steps.push(Step::Buy(potion.clone()));
        }
    }
    if let Some((scroll, count)) = scrolls_to_buy(s, cfg) {
        for _ in 0..count {
            steps.push(Step::Buy(scroll.clone()));
        }
    }
    if let Some((rod, _)) = rod_to_buy(s, cfg) {
        steps.push(Step::Buy(rod));
    }
    if let Some(food) = should_eat(s, cfg, false) {
        steps.push(Step::Use(food));
    }
    steps
}

/// Run the chosen steps through the LLM driver's own action executor, and
/// mirror the turn to the spectator feed so action captions keep appearing.
/// Returns a monster id when the turn ended in an attack.
/// Mirror why a turn failed to the spectator feed. Without it a worker whose
/// every walk is refused just stands there with nothing to say why.
fn report_failures(
    notes: &[String],
    watch: &Option<Arc<crate::watch::NpcWatch>>,
    last_failure: &mut String,
) {
    for note in notes {
        if !(note.starts_with("[MoveFailed]") || note.starts_with("[Unreachable]")) {
            continue;
        }
        if *note != *last_failure {
            warn!("{note}");
            if let Some(w) = watch {
                w.push("progress", note.clone());
            }
            last_failure.clone_from(note);
        }
    }
}

async fn take_turn(
    state: &Arc<Mutex<SharedState>>,
    steps: Vec<Step>,
    watch: &Option<Arc<crate::watch::NpcWatch>>,
    last_turn: &mut String,
) -> Option<String> {
    // An idle tick is reported as a turn too — a caption left reading
    // "Attack→orc" while the worker stands in an empty field is a lie — but
    // only when it is news, or a waiting worker would flood the feed twice a
    // second.
    let actions: Vec<Value> = match steps.iter().filter_map(Step::action).collect::<Vec<_>>() {
        actions if actions.is_empty() => vec![json!({"type": "wait"})],
        actions => actions,
    };
    let turn = json!({ "actions": actions }).to_string();
    if let Some(w) = watch {
        if *last_turn != turn {
            w.push("worker", turn.clone());
            last_turn.clone_from(&turn);
        }
    }
    if steps.iter().all(|s| *s == Step::Idle) {
        return None;
    }
    handle_response(state, &turn, &None, &None, false)
        .await
        .map(|(monster_id, _)| monster_id)
}

#[cfg(test)]
mod tests;
