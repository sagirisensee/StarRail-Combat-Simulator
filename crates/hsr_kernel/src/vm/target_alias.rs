//! Official `TargetAlias` / `TargetType` compound expression evaluator (Phase 2).
//!
//! 1-to-1 parity with `simulator/vm/target_alias.py`:
//! - Atomic anchors (`Caster`, `ModifierOwnerEntity`, `ParamEntity`, `AllLightTeam`, `AllEnemy`, etc.)
//! - Compound set operators: `+` (order-preserving union), `-` (set difference), `|` (fallback if empty)
//! - Chained dot-modifiers: `.GetServant`, `.GetSummoner`, `.RemoveBattleEvent`, `.RemoveUnselectable`,
//!   `.GetAliveOnly`, `.GetAliveOrLimbo`, `.RemoveServant`, `.WithSummoner`, `.WithServant`,
//!   `.SortByHP`, `.SortByHPRatio`, `.Reverse`, `.SortByFormation`, `.SelectFirst`, `.SelectLast`, `.Select<N>`
//! - Structured `TargetType` JSON (`TargetAlias`, `TargetConcat`, `TargetFetchPartner`, `TargetSequence`, `TargetQuery`, etc.)

use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::sync::Arc;

/// Runtime context for executing an Ability, Modifier callback, Task, or Predicate.
#[derive(Debug, Clone, Default)]
pub struct ExecutionContext {
    pub caster_id: String,
    pub ability_name: String,
    pub modifier_owner_id: Option<String>,
    pub modifier_uid: Option<u64>,
    pub ability_target_ids: Vec<String>,
    pub skill_target_ids: Vec<String>,
    pub attack_target_ids: Vec<String>,
    pub param_entity_id: Option<String>,
    pub param_entity2_id: Option<String>,
    pub param_skill_targets: Vec<String>,
    pub template_param_targets: Vec<String>,
    pub template_param_target_spec: Option<Arc<Value>>,
    pub local_dynamics: FxHashMap<i32, f64>,
    pub template_dynamics: Option<Arc<FxHashMap<i32, f64>>>,
    pub damage_data: Option<FxHashMap<String, f64>>,
    pub damage_meta: Option<FxHashMap<String, String>>,
    /// Defender whose damage resolution is currently active. Post-hit-all
    /// callbacks observe the final defender processed by the enclosing damage.
    pub current_damage_defender: Option<String>,
    pub damage_tags: Vec<String>,
    pub heal_data: Option<FxHashMap<String, f64>>,
    pub callback_modifier_name: String,
    pub set_delay_zero_batch: Vec<String>,
    pub set_delay_zero_prev_av: FxHashMap<String, f64>,
    pub callback_behavior_flags: Vec<String>,
    pub callback_status_type: String,
    pub callback_modifier_uid: Option<u64>,
    pub change_value: f64,
    pub change_value2: f64,
    pub param_flags: Vec<String>,
    pub current_skill_type: String,
    pub current_attack_type: String,
    pub custom_strings: FxHashMap<String, String>,
    pub param_strings: Vec<String>,
    pub sp_change_tags: Vec<(i32, i32)>,
    pub change_reason: String,
    pub custom_event_type: (i32, i32),
    pub change_raw_delta: f64,
    pub change_clamped_add: f64,
    pub attack_attacker_id: Option<String>,
    pub param_entity_stack: Vec<Option<String>>,
    pub template_param_sequences: Option<Arc<FxHashMap<String, Arc<[Value]>>>>,
    pub suppress_damage_retarget_oracle: bool,
    pub stack_property_force_refresh: bool,
}

impl ExecutionContext {
    pub fn new(caster_id: impl Into<String>, ability_name: impl Into<String>) -> Self {
        Self {
            caster_id: caster_id.into(),
            ability_name: ability_name.into(),
            ..Default::default()
        }
    }

    pub fn clone_with_param(&self, param_entity_id: Option<String>) -> Self {
        let mut next = self.clone();
        next.param_entity_stack.push(self.param_entity_id.clone());
        next.param_entity_id = param_entity_id;
        next
    }
}

/// Lightweight snapshot view of an entity needed by `TargetAlias` & `Predicate` evaluation.
#[derive(Debug, Clone, Default)]
pub struct TargetEntityView {
    pub name: String,
    pub avatar_id: i32,
    pub monster_id: i32,
    pub monster_template_id: i32,
    pub monster_rank: String,
    pub monster_phase: i32,
    pub max_phase: i32,
    pub avatar_base_type: String,
    pub damaging_control_skills: FxHashSet<String>,
    pub is_enemy: bool,
    pub is_memosprite: bool,
    pub is_countdown: bool,
    pub is_battle_event: bool,
    pub is_unselectable: bool,
    pub not_in_formation: bool,
    pub is_departed: bool,
    pub negative_hp_enabled: bool,
    pub is_proxy: bool,
    pub is_dummy: bool,
    pub is_backup: bool,
    pub is_avatar_change_target: bool,
    pub avatar_change_source_id: Option<String>,
    pub avatar_change_target_id: Option<String>,
    pub is_infinite_hp: bool,
    pub is_boss: bool,
    pub current_hp: f64,
    pub max_hp: f64,
    pub current_toughness: f64,
    pub max_toughness: f64,
    pub is_broken: bool,
    pub current_stance_count: i32,
    pub max_red_stance: f64,
    pub current_red_stance: f64,
    pub red_stance_count: i32,
    pub red_stance_active: bool,
    pub energy: f64,
    pub max_energy: f64,
    pub remaining_av: f64,
    pub speed: f64,
    pub element: String,
    pub weaknesses: Vec<String>,
    pub protected_weaknesses: Vec<String>,
    pub master_name: Option<String>,
    pub summoner_name: Option<String>,
    pub in_deathrattle_limbo: bool,
    pub in_servant_init: bool,
    pub vm_limbo_pending: bool,
    pub spawn_seq: usize,
    pub formation_index: Option<f64>,
    pub custom_value_tags: Vec<String>,
    pub custom_value_tag_hashes: FxHashSet<i32>,
    pub skill_tags: FxHashMap<String, Vec<(i32, i32)>>,
    pub unique_name: String,
    pub unselectable_by_teams: Vec<String>,
}

impl TargetEntityView {
    #[inline]
    pub fn is_battle_event_entity(&self) -> bool {
        self.is_countdown || self.is_battle_event
    }

    #[inline]
    pub fn is_alive(&self) -> bool {
        if self.vm_limbo_pending {
            return false;
        }
        self.current_hp > 0.0
            || self.is_infinite_hp
            || self.in_deathrattle_limbo
            || self.in_servant_init
    }

    #[inline]
    pub fn is_unselectable_for(&self, viewer_is_enemy: Option<bool>) -> bool {
        if self.is_unselectable || self.is_departed {
            return true;
        }
        if !self.unselectable_by_teams.is_empty() {
            if let Some(is_en) = viewer_is_enemy {
                let team = if is_en { "TeamDark" } else { "TeamLight" };
                return self.unselectable_by_teams.iter().any(|t| t == team);
            }
        }
        false
    }
}

/// Read-only world interface consumed by `resolve_target_alias` & `resolve_target_type`.
pub trait TargetWorld {
    fn entities(&self) -> &[TargetEntityView];
    #[inline]
    fn get_entity(&self, id: &str) -> Option<&TargetEntityView> {
        let nb = id.as_bytes();
        self.entities()
            .iter()
            .find(|e| e.name.len() == nb.len() && e.name.as_bytes() == nb)
    }
    fn current_turn_entity(&self) -> Option<&str> {
        None
    }
    fn override_turn_action_entity(&self) -> Option<&str> {
        None
    }
    fn current_turn_skill_targets(&self) -> &[String] {
        &[]
    }
    fn named_targets(&self, name: &str) -> Option<&[String]> {
        let _ = name;
        None
    }
    fn dynamic_entity_params(&self, owner_id: &str, key: &str) -> Option<&[String]> {
        let _ = (owner_id, key);
        None
    }
    fn modifier_caster_id(&self, mod_uid: u64) -> Option<&str> {
        let _ = mod_uid;
        None
    }
    fn elation_time_units(&self) -> &[String] {
        &[]
    }
    fn pick_enemy_retarget(&self, _caster_id: &str, _candidates: &[String]) -> Option<String> {
        None
    }
    fn pick_ally_retarget(&self, _caster_id: &str, _candidates: &[String]) -> Option<String> {
        None
    }
    fn enemy_blast_adjoin(&self, _caster_id: &str, _primary_id: &str) -> Option<Vec<String>> {
        None
    }
    fn entity_elation_priority(&self, entity_id: &str) -> i32 {
        let _ = entity_id;
        9999
    }
    fn entity_property(&self, entity_id: &str, prop_name: &str) -> f64 {
        let Some(e) = self.get_entity(entity_id) else {
            return 0.0;
        };
        match prop_name {
            "CurrentHP" => e.current_hp,
            "MaxHP" => e.max_hp,
            "HPRatio" => {
                if e.max_hp > 0.0 {
                    e.current_hp / e.max_hp
                } else {
                    1.0
                }
            }
            "SPRatio" => {
                if e.max_energy > 0.0 {
                    e.energy / e.max_energy
                } else {
                    0.0
                }
            }
            "Speed" => e.speed,
            "CurrentStance" => {
                if e.current_toughness <= 0.0 && e.red_stance_active {
                    e.current_red_stance
                } else {
                    e.current_toughness
                }
            }
            "MaxStance" => e.max_toughness,
            "ActionDelay" => e.remaining_av / 10.0,
            _ => 0.0,
        }
    }
    fn eval_dynamic_num(&self, spec: &Value, ctx: &ExecutionContext, default: f64) -> f64 {
        let _ = ctx;
        match spec {
            Value::Number(n) => n.as_f64().unwrap_or(default),
            Value::Object(m) => m
                .get("FixedValue")
                .and_then(|fv| fv.as_f64().or_else(|| fv.get("Value").and_then(Value::as_f64)))
                .or_else(|| m.get("Value").and_then(Value::as_f64))
                .unwrap_or(default),
            _ => default,
        }
    }
    fn eval_filter_predicate(&self, pred: &Value, ctx: &ExecutionContext) -> bool {
        let _ = (pred, ctx);
        true
    }
    fn include_limbo(&self) -> bool {
        false
    }
    fn include_phase_limbo(&self) -> bool {
        false
    }
    fn include_pending_dead_enemies(&self) -> bool {
        false
    }
    fn has_any_modifier(&self, entity_id: &str) -> bool {
        let _ = entity_id;
        false
    }
    fn is_pending_dead_enemy(&self, entity_id: &str) -> bool {
        let _ = entity_id;
        false
    }
    fn has_pending_deathrattle_action(&self, entity_id: &str) -> bool {
        let _ = entity_id;
        false
    }
    fn resolve_global_target_alias(&self, name: &str) -> Option<&Value> {
        let _ = name;
        None
    }
    fn relation_group_map(&self, rel: &str) -> Option<&FxHashMap<String, String>> {
        let _ = rel;
        None
    }
    fn modifier_value_for_entity(
        &self,
        _entity_id: &str,
        _mod_name: &str,
        _value_type: &str,
    ) -> f64 {
        0.0
    }
    fn modifier_status_count(&self, _entity_id: &str, _status_type: &str) -> usize {
        0
    }
    fn entity_dynamic_value(&self, _entity_id: &str, _key_hash: i32) -> f64 {
        0.0
    }
}

/// Thin wrapper over a `&dyn TargetWorld` that temporarily enables `include_limbo() == true`
/// for `TargetSequence` retry when a `TargetFilter` carries `Predicate.AddedOrAlive == true`
/// (matching Python `simulator/vm/executor.py::_resolve_targets` `TargetSequence` parity).
struct LimboOverrideWorld<'a>(&'a dyn TargetWorld);

impl<'a> TargetWorld for LimboOverrideWorld<'a> {
    fn entities(&self) -> &[TargetEntityView] {
        self.0.entities()
    }
    fn get_entity(&self, id: &str) -> Option<&TargetEntityView> {
        self.0.get_entity(id)
    }
    fn current_turn_entity(&self) -> Option<&str> {
        self.0.current_turn_entity()
    }
    fn override_turn_action_entity(&self) -> Option<&str> {
        self.0.override_turn_action_entity()
    }
    fn named_targets(&self, name: &str) -> Option<&[String]> {
        self.0.named_targets(name)
    }
    fn dynamic_entity_params(&self, owner_id: &str, key: &str) -> Option<&[String]> {
        self.0.dynamic_entity_params(owner_id, key)
    }
    fn modifier_caster_id(&self, mod_uid: u64) -> Option<&str> {
        self.0.modifier_caster_id(mod_uid)
    }
    fn elation_time_units(&self) -> &[String] {
        self.0.elation_time_units()
    }
    fn pick_enemy_retarget(&self, caster_id: &str, candidates: &[String]) -> Option<String> {
        self.0.pick_enemy_retarget(caster_id, candidates)
    }
    fn pick_ally_retarget(&self, caster_id: &str, candidates: &[String]) -> Option<String> {
        self.0.pick_ally_retarget(caster_id, candidates)
    }
    fn enemy_blast_adjoin(&self, caster_id: &str, primary_id: &str) -> Option<Vec<String>> {
        self.0.enemy_blast_adjoin(caster_id, primary_id)
    }
    fn entity_elation_priority(&self, entity_id: &str) -> i32 {
        self.0.entity_elation_priority(entity_id)
    }
    fn entity_property(&self, entity_id: &str, prop_name: &str) -> f64 {
        self.0.entity_property(entity_id, prop_name)
    }
    fn eval_dynamic_num(&self, spec: &Value, ctx: &ExecutionContext, default: f64) -> f64 {
        self.0.eval_dynamic_num(spec, ctx, default)
    }
    fn eval_filter_predicate(&self, pred: &Value, ctx: &ExecutionContext) -> bool {
        self.0.eval_filter_predicate(pred, ctx)
    }
    fn include_limbo(&self) -> bool {
        true
    }
    fn include_phase_limbo(&self) -> bool {
        self.0.include_phase_limbo()
    }
    fn include_pending_dead_enemies(&self) -> bool {
        self.0.include_pending_dead_enemies()
    }
    fn has_any_modifier(&self, entity_id: &str) -> bool {
        self.0.has_any_modifier(entity_id)
    }
    fn is_pending_dead_enemy(&self, entity_id: &str) -> bool {
        self.0.is_pending_dead_enemy(entity_id)
    }
    fn has_pending_deathrattle_action(&self, entity_id: &str) -> bool {
        self.0.has_pending_deathrattle_action(entity_id)
    }
    fn resolve_global_target_alias(&self, name: &str) -> Option<&Value> {
        self.0.resolve_global_target_alias(name)
    }
    fn relation_group_map(&self, rel: &str) -> Option<&FxHashMap<String, String>> {
        self.0.relation_group_map(rel)
    }
    fn modifier_value_for_entity(
        &self,
        entity_id: &str,
        mod_name: &str,
        value_type: &str,
    ) -> f64 {
        self.0.modifier_value_for_entity(entity_id, mod_name, value_type)
    }
    fn modifier_status_count(&self, entity_id: &str, status_type: &str) -> usize {
        self.0.modifier_status_count(entity_id, status_type)
    }
    fn entity_dynamic_value(&self, entity_id: &str, key_hash: i32) -> f64 {
        self.0.entity_dynamic_value(entity_id, key_hash)
    }
}

pub fn dedup_preserve(mut items: Vec<String>) -> Vec<String> {
    if items.len() <= 1 {
        if items.len() == 1 && items[0].is_empty() {
            items.clear();
        }
        return items;
    }
    if items.len() <= 16 {
        let mut write = 0;
        for read in 0..items.len() {
            if items[read].is_empty() {
                continue;
            }
            let dup = items[..write].iter().any(|prev| prev == &items[read]);
            if !dup {
                if write != read {
                    items.swap(write, read);
                }
                write += 1;
            }
        }
        items.truncate(write);
        return items;
    }
    let mut seen = FxHashSet::with_capacity_and_hasher(items.len(), Default::default());
    let mut out = Vec::with_capacity(items.len());
    for s in items {
        if !s.is_empty() && seen.insert(s.clone()) {
            out.push(s);
        }
    }
    out
}

fn viewer_is_enemy(world: &dyn TargetWorld, ctx: &ExecutionContext) -> Option<bool> {
    let vid = if !ctx.caster_id.is_empty() && ctx.caster_id != "__LEVEL__" {
        ctx.caster_id.as_str()
    } else if let Some(oid) = ctx.modifier_owner_id.as_deref() {
        if !oid.is_empty() && oid != "__LEVEL__" {
            oid
        } else {
            return None;
        }
    } else {
        return None;
    };
    world.get_entity(vid).map(|e| e.is_enemy)
}

fn alive_avatars(world: &dyn TargetWorld, ctx: &ExecutionContext, include_unselectable: bool) -> Vec<String> {
    let vie = viewer_is_enemy(world, ctx);
    world
        .entities()
        .iter()
        .filter(|e| {
            !e.is_enemy
                && !e.is_memosprite
                && !e.is_battle_event_entity()
                && e.is_alive()
                && (include_unselectable || (!e.is_unselectable_for(vie) && !e.is_proxy))
        })
        .map(|e| e.name.clone())
        .collect()
}

fn alive_allies(
    world: &dyn TargetWorld,
    ctx: &ExecutionContext,
    include_unselectable: bool,
    include_countdown: bool,
) -> Vec<String> {
    let vie = viewer_is_enemy(world, ctx);
    world
        .entities()
        .iter()
        .filter(|e| {
            !e.is_enemy
                && e.is_alive()
                && (include_countdown || !e.is_battle_event_entity())
                && (include_unselectable || (!e.is_unselectable_for(vie) && !e.is_proxy))
        })
        .map(|e| e.name.clone())
        .collect()
}

fn alive_enemies(
    world: &dyn TargetWorld,
    ctx: &ExecutionContext,
    include_unselectable: bool,
    include_countdown: bool,
    spatial_order: bool,
) -> Vec<String> {
    alive_enemies_ext(world, ctx, include_unselectable, include_countdown, spatial_order, false)
}

fn alive_enemies_ext(
    world: &dyn TargetWorld,
    ctx: &ExecutionContext,
    include_unselectable: bool,
    include_countdown: bool,
    spatial_order: bool,
    has_limbo_suffix: bool,
) -> Vec<String> {
    alive_enemies_full(
        world,
        ctx,
        include_unselectable,
        include_countdown,
        spatial_order,
        has_limbo_suffix,
        world.include_pending_dead_enemies(),
    )
}

fn alive_enemies_full(
    world: &dyn TargetWorld,
    ctx: &ExecutionContext,
    include_unselectable: bool,
    include_countdown: bool,
    spatial_order: bool,
    has_limbo_suffix: bool,
    include_pending_dead: bool,
) -> Vec<String> {
    let vie = viewer_is_enemy(world, ctx);
    let include_limbo = world.include_limbo();
    let include_phase_limbo = world.include_phase_limbo() || has_limbo_suffix;
    let has_living_wave_enemy = include_limbo
        && world
            .entities()
            .iter()
            .any(|x| x.is_enemy && !x.is_battle_event_entity() && x.is_alive());
    let mut matched: Vec<(usize, &TargetEntityView)> = world
        .entities()
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            if !e.is_enemy {
                return false;
            }
            if !e.is_alive() {
                let pending_dead_ok = include_pending_dead
                    && (world.is_pending_dead_enemy(&e.name)
                        || e.vm_limbo_pending
                        || (e.in_deathrattle_limbo && world.has_pending_deathrattle_action(&e.name)))
                    && !e.not_in_formation;
                let limbo_ok = pending_dead_ok
                    || ((has_living_wave_enemy
                        || (include_limbo
                            && (world.is_pending_dead_enemy(&e.name) || e.in_deathrattle_limbo))
                        || (include_phase_limbo
                            && (e.vm_limbo_pending
                                || (has_limbo_suffix && e.in_deathrattle_limbo))))
                        && world.has_any_modifier(&e.name));
                if !limbo_ok {
                    return false;
                }
            }
            (include_countdown || !e.is_battle_event_entity())
                && (include_unselectable || !e.is_unselectable_for(vie))
        })
        .collect();
    if !spatial_order {
        matched.sort_by_key(|(idx, e)| (e.spawn_seq, *idx));
    } else if matched.iter().any(|(_, e)| e.formation_index.is_some()) {
        matched.sort_by(|(ia, a), (ib, b)| {
            let fa = a.formation_index.unwrap_or(2.0);
            let fb = b.formation_index.unwrap_or(2.0);
            fa.total_cmp(&fb).then_with(|| ia.cmp(ib))
        });
    }
    matched.into_iter().map(|(_, e)| e.name.clone()).collect()
}

fn servants_of(world: &dyn TargetWorld, eid: &str) -> Vec<String> {
    world
        .entities()
        .iter()
        .filter(|e| e.is_memosprite && e.master_name.as_deref() == Some(eid) && e.is_alive())
        .map(|e| e.name.clone())
        .collect()
}

fn dummies_of(world: &dyn TargetWorld, eid: &str) -> Vec<String> {
    world
        .entities()
        .iter()
        .filter(|e| {
            e.is_dummy
                && e.is_alive()
                && (e.summoner_name.as_deref() == Some(eid)
                    || e.master_name.as_deref() == Some(eid))
        })
        .map(|e| e.name.clone())
        .collect()
}

fn battle_events_of(world: &dyn TargetWorld, eid: &str) -> Vec<String> {
    world
        .entities()
        .iter()
        .filter(|e| {
            e.is_battle_event
                && e.is_alive()
                && (e.summoner_name.as_deref() == Some(eid)
                    || e.master_name.as_deref() == Some(eid))
        })
        .map(|e| e.name.clone())
        .collect()
}

fn summoner_of(world: &dyn TargetWorld, eid: &str) -> Vec<String> {
    if let Some(ent) = world.get_entity(eid) {
        let owner = ent.master_name.as_deref().or(ent.summoner_name.as_deref());
        if let Some(oname) = owner {
            if let Some(m) = world.get_entity(oname) {
                return vec![m.name.clone()];
            }
        }
    }
    Vec::new()
}

fn actual_owner_of(world: &dyn TargetWorld, eid: &str) -> String {
    if let Some(ent) = world.get_entity(eid) {
        if !ent.is_memosprite {
            if let Some(mname) = ent.master_name.as_deref() {
                if world.get_entity(mname).is_some() {
                    return mname.to_string();
                }
            }
        }
    }
    eid.to_string()
}

fn adjoin_of(world: &dyn TargetWorld, ctx: &ExecutionContext, anchor_id: &str, dir: &str) -> Vec<String> {
    let Some(anchor) = world.get_entity(anchor_id) else {
        return Vec::new();
    };
    let pool = if anchor.is_enemy {
        alive_enemies_full(world, ctx, false, false, true, false, true)
    } else {
        alive_allies(world, ctx, false, false)
    };
    if !anchor.is_enemy && caster_is_enemy(world, ctx) {
        if let Some(provided) = world.enemy_blast_adjoin(&ctx.caster_id, &anchor.name) {
            let adjoin: Vec<String> = provided
                .into_iter()
                .filter(|n| world.get_entity(n).is_some_and(|e| !e.is_enemy && e.current_hp > 0.0))
                .collect();
            if dir == "both" {
                return adjoin;
            }
            if let Some(idx) = pool.iter().position(|n| n == &anchor.name) {
                return adjoin
                    .into_iter()
                    .filter(|n| {
                        pool.iter()
                            .position(|p| p == n)
                            .is_some_and(|ni| if dir == "left" { ni < idx } else { ni > idx })
                    })
                    .collect();
            }
            return adjoin;
        }
    }
    let Some(idx) = pool.iter().position(|n| n == &anchor.name) else {
        return Vec::new();
    };
    let left = if idx > 0 { Some(pool[idx - 1].clone()) } else { None };
    let right = if idx + 1 < pool.len() { Some(pool[idx + 1].clone()) } else { None };
    match dir {
        "left" => left.into_iter().collect(),
        "right" => right.into_iter().collect(),
        _ => left.into_iter().chain(right).collect(),
    }
}

fn caster_is_enemy(world: &dyn TargetWorld, ctx: &ExecutionContext) -> bool {
    !ctx.caster_id.is_empty()
        && world
            .get_entity(&ctx.caster_id)
            .is_some_and(|e| e.is_enemy)
}

#[inline]
pub(crate) fn fast_trim(s: &str) -> &str {
    let b = s.as_bytes();
    if b.is_empty() {
        return s;
    }
    let first = b[0];
    let last = b[b.len() - 1];
    if first > b' ' && first < 0x80 && last > b' ' && last < 0x80 {
        s
    } else {
        s.trim()
    }
}

fn resolve_single_token(world: &dyn TargetWorld, token: &str, ctx: &ExecutionContext) -> Vec<String> {
    let trimmed = fast_trim(token);
    if trimmed.is_empty() {
        return Vec::new();
    }
    let parts_buf: Vec<&str>;
    let parts: &[&str] = if !trimmed.as_bytes().contains(&b'.') {
        std::slice::from_ref(&trimmed)
    } else {
        parts_buf = trimmed
            .split('.')
            .map(fast_trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts_buf.is_empty() {
            return Vec::new();
        }
        parts_buf.as_slice()
    };
    let base = parts[0];
    let has_limbo_suffix = parts[1..].contains(&"GetAliveOrLimbo");
    let vie = viewer_is_enemy(world, ctx);

    let mut cur: Vec<String> = match base {
        "Caster" => {
            if ctx.caster_id.is_empty() {
                Vec::new()
            } else {
                vec![ctx.caster_id.clone()]
            }
        }
        "SnapshotPropertyEntity" => {
            let eid = ctx
                .modifier_uid
                .and_then(|u| world.modifier_caster_id(u))
                .unwrap_or(&ctx.caster_id);
            if eid.is_empty() { Vec::new() } else { vec![eid.to_string()] }
        }
        "SnapshotEntityActualOwner" => {
            let eid = ctx
                .modifier_uid
                .and_then(|u| world.modifier_caster_id(u))
                .unwrap_or(&ctx.caster_id);
            if eid.is_empty() {
                Vec::new()
            } else {
                vec![actual_owner_of(world, eid)]
            }
        }
        "ModifierOwnerEntity" => {
            let eid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
            if eid.is_empty() { Vec::new() } else { vec![eid.to_string()] }
        }
        "ModifierOwnerSummoner" => {
            let eid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
            if eid.is_empty() { Vec::new() } else { summoner_of(world, eid) }
        }
        "CasterSummoner" => {
            if ctx.caster_id.is_empty() { Vec::new() } else { summoner_of(world, &ctx.caster_id) }
        }
        "CasterServant" => {
            if ctx.caster_id.is_empty() { Vec::new() } else { servants_of(world, &ctx.caster_id) }
        }
        "CasterSummonedMinions" | "CasterSummonMonster" => {
            if ctx.caster_id.is_empty() {
                Vec::new()
            } else {
                let inc_limbo = world.include_limbo();
                let mut minions: Vec<(usize, &TargetEntityView)> = world
                    .entities()
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        e.is_enemy
                            && !e.is_battle_event_entity()
                            && (e.summoner_name.as_deref() == Some(ctx.caster_id.as_str())
                                || e.master_name.as_deref() == Some(ctx.caster_id.as_str()))
                            && (e.is_alive() || (inc_limbo && world.has_any_modifier(&e.name)))
                    })
                    .collect();
                minions.sort_by_key(|(idx, e)| (e.spawn_seq, *idx));
                minions.into_iter().map(|(_, e)| e.name.clone()).collect()
            }
        }
        "ModifierOwnerSummonedMinions" => {
            let own_id = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
            if own_id.is_empty() {
                Vec::new()
            } else {
                let mut minions: Vec<(usize, &TargetEntityView)> = world
                    .entities()
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        e.is_enemy
                            && !e.is_battle_event_entity()
                            && (e.summoner_name.as_deref() == Some(own_id)
                                || e.master_name.as_deref() == Some(own_id))
                            && e.is_alive()
                    })
                    .collect();
                minions.sort_by_key(|(idx, e)| (e.spawn_seq, *idx));
                minions.into_iter().map(|(_, e)| e.name.clone()).collect()
            }
        }
        "ParamEntity" => ctx.param_entity_id.clone().into_iter().collect(),
        "ParamEntitySummoner" => {
            let from_param = ctx
                .param_entity_id
                .as_deref()
                .filter(|eid| !eid.is_empty())
                .map(|eid| summoner_of(world, eid))
                .unwrap_or_default();
            if !from_param.is_empty() {
                from_param
            } else {
                let owner = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
                if owner.is_empty() {
                    Vec::new()
                } else {
                    summoner_of(world, owner)
                }
            }
        }
        "ProjectileHitEntity" => {
            if let Some(pid) = &ctx.param_entity_id {
                vec![pid.clone()]
            } else {
                ctx.ability_target_ids.clone()
            }
        }
        "ParamEntity2" => ctx.param_entity2_id.clone().into_iter().collect(),
        "AbilityTargetEntity" | "InherentTargetEntity" => {
            if !ctx.ability_target_ids.is_empty() {
                ctx.ability_target_ids.clone()
            } else if !ctx.caster_id.is_empty() {
                vec![ctx.caster_id.clone()]
            } else {
                Vec::new()
            }
        }
        "AbilityTargetServantOrSummoner" => {
            let base_targets: Vec<String> = if !ctx.ability_target_ids.is_empty() {
                ctx.ability_target_ids.clone()
            } else if !ctx.caster_id.is_empty() {
                vec![ctx.caster_id.clone()]
            } else {
                Vec::new()
            };
            let mut related = Vec::new();
            for eid in &base_targets {
                if world.get_entity(eid).is_some_and(|e| e.is_memosprite) {
                    related.extend(summoner_of(world, eid));
                } else {
                    related.extend(servants_of(world, eid));
                }
            }
            dedup_preserve(related)
        }
        "AbilityTargetGroup" => ctx.ability_target_ids.clone(),
        "AbilityTargetAdjoinEntity" => ctx
            .ability_target_ids
            .first()
            .map(|id| adjoin_of(world, ctx, id, "both"))
            .unwrap_or_default(),
        "AbilityTargetLeftEntity" => ctx
            .ability_target_ids
            .first()
            .map(|id| adjoin_of(world, ctx, id, "left"))
            .unwrap_or_default(),
        "AbilityTargetRightEntity" => ctx
            .ability_target_ids
            .first()
            .map(|id| adjoin_of(world, ctx, id, "right"))
            .unwrap_or_default(),
        "AbilityTargetAndAdjoinEntity" => {
            let mut prim = resolve_single_token(world, "AbilityTargetEntity", ctx);
            prim.extend(resolve_single_token(world, "AbilityTargetAdjoinEntity", ctx));
            dedup_preserve(prim)
        }
        "SkillTargetEntityList" => {
            if !ctx.skill_target_ids.is_empty() {
                ctx.skill_target_ids.clone()
            } else {
                ctx.ability_target_ids.clone()
            }
        }
        "SkillSubTargetEntityList" => {
            if ctx.skill_target_ids.len() > 1 {
                ctx.skill_target_ids[1..].to_vec()
            } else {
                Vec::new()
            }
        }
        "ParamEntitySkillTargetEntityList" => {
            if !ctx.param_skill_targets.is_empty() {
                ctx.param_skill_targets.clone()
            } else {
                ctx.skill_target_ids.clone()
            }
        }
        "TemplateParamEntityList" => {
            if !ctx.template_param_targets.is_empty() {
                ctx.template_param_targets.clone()
            } else {
                ctx.param_entity_id.clone().into_iter().collect()
            }
        }
        "ParamEntityList" => {
            if !ctx.template_param_targets.is_empty() {
                ctx.template_param_targets.clone()
            } else if !ctx.param_skill_targets.is_empty() {
                ctx.param_skill_targets.clone()
            } else if !ctx.skill_target_ids.is_empty() {
                ctx.skill_target_ids.clone()
            } else if !ctx.attack_target_ids.is_empty() {
                ctx.attack_target_ids.clone()
            } else {
                ctx.param_entity_id.clone().into_iter().collect()
            }
        }
        "AttackTargetList" | "ParamEntityAttackTargetList" | "AbilityAttackTargetList" => {
            if !ctx.attack_target_ids.is_empty() {
                ctx.attack_target_ids.clone()
            } else {
                ctx.ability_target_ids.clone()
            }
        }
        "CurrentTurnOwnerEntity" => {
            world.current_turn_entity().map(str::to_string).into_iter().collect()
        }
        "CurrentTurnActionEntity" => {
            world
                .current_turn_entity()
                .or_else(|| world.override_turn_action_entity())
                .map(str::to_string)
                .into_iter()
                .collect()
        }
        "TurnActionEntitySkillTarget" => {
            let tgts = world.current_turn_skill_targets();
            if !tgts.is_empty() {
                tgts.to_vec()
            } else if !ctx.skill_target_ids.is_empty() {
                ctx.skill_target_ids.clone()
            } else if !ctx.attack_target_ids.is_empty() {
                ctx.attack_target_ids.clone()
            } else {
                ctx.ability_target_ids.clone()
            }
        }
        "SkillPointEntity" => {
            let tgts = world.current_turn_skill_targets();
            tgts.first()
                .or_else(|| ctx.skill_target_ids.first())
                .or_else(|| ctx.attack_target_ids.first())
                .or_else(|| ctx.ability_target_ids.first())
                .cloned()
                .into_iter()
                .collect()
        }
        "CurrentAimAtTarget" => ctx.ability_target_ids.first().cloned().into_iter().collect(),
        "AllLightTeam" | "AllLightMember" => alive_allies(world, ctx, false, false),
        "AllLightTeamIgnoreServant" => alive_avatars(world, ctx, false),
        "AllDarkTeamDyingCharacter" => {
            let mut pairs: Vec<(usize, &TargetEntityView)> = world
                .entities()
                .iter()
                .enumerate()
                .filter(|(_, e)| e.is_enemy && (e.in_deathrattle_limbo || e.vm_limbo_pending))
                .collect();
            pairs.sort_by_key(|(idx, e)| (e.spawn_seq, *idx));
            pairs.into_iter().map(|(_, e)| e.name.clone()).collect()
        }
        "DamageAttackerEntity" => {
            if ctx.caster_id.is_empty() { Vec::new() } else { vec![ctx.caster_id.clone()] }
        }
        "CurrentDamageAttackerEntity" => {
            let aid = ctx
                .damage_meta
                .as_ref()
                .and_then(|m| m.get("AttackerID").cloned())
                .or_else(|| {
                    if ctx.param_entity_id.is_some()
                        && ctx.param_entity_id != ctx.modifier_owner_id
                    {
                        ctx.param_entity_id.clone()
                    } else {
                        None
                    }
                })
                .or_else(|| ctx.attack_attacker_id.clone())
                .or_else(|| {
                    if ctx.caster_id.is_empty() { None } else { Some(ctx.caster_id.clone()) }
                });
            aid.into_iter().collect()
        }
        "DamageDefenderEntity" => {
            if let Some(pid) = &ctx.param_entity_id {
                vec![pid.clone()]
            } else if let Some(a) = ctx.attack_target_ids.first() {
                vec![a.clone()]
            } else {
                ctx.ability_target_ids.first().cloned().into_iter().collect()
            }
        }
        "DarkTeamEntity" => alive_enemies(world, ctx, false, false, false)
            .into_iter()
            .take(1)
            .collect(),
        "LightTeamEntity" => vec!["__LIGHT_TEAM__".to_string()],
        "BattleAllEntity" => {
            let mut all = alive_allies(world, ctx, true, true);
            all.extend(alive_enemies_ext(world, ctx, true, true, false, has_limbo_suffix));
            dedup_preserve(all)
        }
        "LightTeamLeftWithoutServant" => alive_avatars(world, ctx, false)
            .into_iter()
            .take(1)
            .collect(),
        "DarkTeamLeft" => alive_enemies(world, ctx, false, false, true)
            .into_iter()
            .take(1)
            .collect(),
        "DarkTeamRight" => alive_enemies(world, ctx, false, false, true)
            .into_iter()
            .last()
            .into_iter()
            .collect(),
        "ParamEntityActualOwner" => ctx
            .param_entity_id
            .as_deref()
            .map(|p| actual_owner_of(world, p))
            .into_iter()
            .collect(),
        "CasterAdjoinEntity" => adjoin_of(world, ctx, &ctx.caster_id, "both"),
        "CasterLeftEntity" => adjoin_of(world, ctx, &ctx.caster_id, "left"),
        "CasterRightEntity" => adjoin_of(world, ctx, &ctx.caster_id, "right"),
        "ModifierOwnerAdjoinEntity" | "ModifierOwnerEntityAdjoinEntity" => {
            let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
            adjoin_of(world, ctx, oid, "both")
        }
        "ModifierOwnerEntityAndAdjoinEntity" => {
            let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
            let mut out = if oid.is_empty() { Vec::new() } else { vec![oid.to_string()] };
            out.extend(adjoin_of(world, ctx, oid, "both"));
            dedup_preserve(out)
        }
        "ParamEntityAdjoinEntity" | "ProjectileHitEntityAdjoinEntity" => ctx
            .param_entity_id
            .as_deref()
            .map(|p| adjoin_of(world, ctx, p, "both"))
            .unwrap_or_default(),
        "AllTeamMember" => {
            if caster_is_enemy(world, ctx) {
                alive_enemies(world, ctx, false, false, false)
            } else {
                alive_allies(world, ctx, false, false)
            }
        }
        "AllTeammate" | "AllTeammateOnlyAddSPOnceForServant" => {
            let list = if caster_is_enemy(world, ctx) {
                alive_enemies(world, ctx, false, false, false)
            } else {
                alive_allies(world, ctx, false, false)
            };
            let filtered: Vec<String> = list
                .into_iter()
                .filter(|id| id != &ctx.caster_id)
                .collect();
            if base == "AllTeammateOnlyAddSPOnceForServant" {
                let mut seen_masters: FxHashSet<String> = FxHashSet::default();
                let mut deduped: Vec<String> = Vec::with_capacity(filtered.len());
                for eid in &filtered {
                    if let Some(ent) = world.get_entity(eid) {
                        if ent.is_memosprite {
                            if let Some(master) = ent.master_name.as_deref() {
                                if master == ctx.caster_id
                                    || seen_masters.contains(master)
                                    || filtered.iter().any(|x| x == master)
                                {
                                    continue;
                                }
                                seen_masters.insert(master.to_string());
                                deduped.push(eid.clone());
                                continue;
                            }
                        }
                    }
                    seen_masters.insert(eid.clone());
                    deduped.push(eid.clone());
                }
                deduped
            } else {
                filtered
            }
        }
        "AllTeammateWithUnselectable" => {
            let list = if caster_is_enemy(world, ctx) {
                alive_enemies(world, ctx, true, false, false)
            } else {
                alive_allies(world, ctx, true, false)
            };
            let self_id = if !ctx.caster_id.is_empty() && ctx.caster_id != "__LEVEL__" {
                ctx.caster_id.as_str()
            } else {
                ctx.modifier_owner_id.as_deref().unwrap_or("")
            };
            list.into_iter().filter(|id| id != self_id).collect()
        }
        "AllLightTeamWithAllLightTeamUnselectable"
        | "AllLightTeamWithAllUnselectableLightTeam"
        | "AllTeamMemberWithUnselectable"
        | "TeamFormation" => alive_allies(world, ctx, true, false),
        "AllDarkTeam" => alive_enemies_ext(world, ctx, false, false, false, has_limbo_suffix),
        "AllEnemy" | "TauntOrRandomEnemy" => {
            if caster_is_enemy(world, ctx) {
                alive_allies(world, ctx, false, false)
            } else {
                alive_enemies_ext(world, ctx, false, false, false, has_limbo_suffix)
            }
        }
        "AllEnemyIgnoreServant" | "TauntOrRandomEnemyWithoutServant" => {
            if caster_is_enemy(world, ctx) {
                alive_avatars(world, ctx, false)
            } else {
                alive_enemies_ext(world, ctx, false, false, false, has_limbo_suffix)
                    .into_iter()
                    .filter(|id| !world.get_entity(id).is_some_and(|e| e.is_memosprite))
                    .collect()
            }
        }
        "AllDarkTeamWithAllDarkTeamUnselectable" => alive_enemies_ext(world, ctx, true, false, false, has_limbo_suffix),
        "AllEnemyWithUnSelectable" => {
            if caster_is_enemy(world, ctx) {
                alive_allies(world, ctx, true, false)
            } else {
                alive_enemies_ext(world, ctx, true, false, false, has_limbo_suffix)
            }
        }
        "AllEnemyWithUnSelectableIgnoreServant" => {
            if caster_is_enemy(world, ctx) {
                alive_avatars(world, ctx, true)
            } else {
                alive_enemies_ext(world, ctx, true, false, false, has_limbo_suffix)
                    .into_iter()
                    .filter(|id| !world.get_entity(id).is_some_and(|e| e.is_memosprite))
                    .collect()
            }
        }
        "ServantEntityList" => world
            .entities()
            .iter()
            .filter(|e| e.is_memosprite && !e.is_enemy && e.is_alive())
            .map(|e| e.name.clone())
            .collect(),
        "LeftToRightLightTeamTarget" | "RightToLeftLightTeamTarget" => {
            let allies = alive_allies(world, ctx, false, false);
            let mut avatars = Vec::new();
            let mut memos = Vec::new();
            for n in allies {
                if world.get_entity(&n).is_some_and(|e| e.is_memosprite) {
                    memos.push(n);
                } else {
                    avatars.push(n);
                }
            }
            let av_rank: FxHashMap<&str, usize> = avatars
                .iter()
                .enumerate()
                .map(|(i, n)| (n.as_str(), i))
                .collect();
            memos.sort_by_key(|m| {
                world
                    .get_entity(m)
                    .and_then(|e| e.master_name.as_deref())
                    .and_then(|mn| av_rank.get(mn).copied())
                    .unwrap_or(99)
            });
            let mut ordered = Vec::with_capacity(avatars.len() + memos.len());
            ordered.extend(avatars);
            ordered.extend(memos);
            if base == "LeftToRightLightTeamTarget" {
                ordered.reverse();
            }
            ordered
        }
        "LeftToRightDarkTeamTarget" => alive_enemies(world, ctx, false, false, true),
        "RightToLeftDarkTeamTarget" => {
            let mut v = alive_enemies(world, ctx, false, false, true);
            v.reverse();
            v
        }
        "LightTeamCenter" | "DarkTeamCenter" | "AllTeamCenter" | "LevelEntity" => {
            vec!["__LEVEL__".to_string()]
        }
        "RobinS_Rank01_HighestHPEnemy" => {
            let enemies = alive_enemies(world, ctx, false, false, false);
            enemies
                .into_iter()
                .filter_map(|n| world.get_entity(&n).map(|e| (n, e.current_hp)))
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(n, _)| vec![n])
                .unwrap_or_default()
        }
        "BattleEventCaster" => {
            let mut owner_id: Option<String> = None;
            for cand_id in [ctx.modifier_owner_id.as_deref(), Some(ctx.caster_id.as_str())]
                .into_iter()
                .flatten()
            {
                if cand_id.is_empty() {
                    continue;
                }
                if let Some(cand_ent) = world.get_entity(cand_id) {
                    if cand_ent.is_battle_event_entity() {
                        if let Some(mname) = cand_ent.master_name.as_deref() {
                            if !mname.is_empty() && world.get_entity(mname).is_some() {
                                owner_id = Some(mname.to_string());
                                break;
                            }
                        }
                    }
                }
            }
            if let Some(oid) = owner_id {
                vec![oid]
            } else if let Some(named) = world.named_targets("BattleEventCaster") {
                named
                    .iter()
                    .filter(|n| world.get_entity(n).is_some())
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            }
        }
        other => {
            if let Some(g_spec) = world.resolve_global_target_alias(other) {
                resolve_target_type(world, Some(g_spec), ctx)
            } else if let Some(named) = world.named_targets(other) {
                named
                    .iter()
                    .filter(|n| world.get_entity(n).is_some())
                    .cloned()
                    .collect()
            } else if let Some(ent) = world.get_entity(other) {
                vec![ent.name.clone()]
            } else {
                let other_hash = crate::expr::dotnet_hash(other);
                world
                    .entities()
                    .iter()
                    .filter(|e| {
                        (e.unique_name == other
                            || e.custom_value_tags.iter().any(|t| t == other)
                            || e.custom_value_tag_hashes.contains(&other_hash))
                            && (e.is_alive()
                                || e.in_deathrattle_limbo
                                || e.vm_limbo_pending
                                || world.current_turn_entity() == Some(e.name.as_str()))
                    })
                    .map(|e| e.name.clone())
                    .collect()
            }
        }
    };

    // Chained dot-modifiers
    for &m in &parts[1..] {
        match m {
            "GetServant" => {
                let mut nxt = Vec::new();
                for eid in &cur {
                    nxt.extend(servants_of(world, eid));
                }
                cur = dedup_preserve(nxt);
            }
            "GetSummoner" | "GetCreator" => {
                let mut nxt = Vec::new();
                for eid in &cur {
                    nxt.extend(summoner_of(world, eid));
                }
                cur = dedup_preserve(nxt);
            }
            "GetBattleEvent" => {
                let mut nxt = Vec::new();
                for eid in &cur {
                    nxt.extend(battle_events_of(world, eid));
                }
                cur = dedup_preserve(nxt);
            }
            "RemoveBattleEvent" => {
                cur.retain(|eid| {
                    eid != "__LEVEL__"
                        && !world
                            .get_entity(eid)
                            .is_some_and(TargetEntityView::is_battle_event_entity)
                });
            }
            "RemoveUnselectable" => {
                cur.retain(|eid| {
                    !world
                        .get_entity(eid)
                        .is_some_and(|e| e.is_unselectable_for(vie))
                });
            }
            "GetCharacterChangeTarget" => {
                let mut nxt = Vec::new();
                for eid in &cur {
                    if let Some(tid) = world
                        .get_entity(eid)
                        .and_then(|e| e.avatar_change_target_id.as_deref())
                    {
                        if world.get_entity(tid).is_some() {
                            nxt.push(tid.to_string());
                        }
                    }
                }
                cur = dedup_preserve(nxt);
            }
            "GetCharacterChangeSource" => {
                let mut nxt = Vec::new();
                for eid in &cur {
                    if let Some(sid) = world
                        .get_entity(eid)
                        .and_then(|e| e.avatar_change_source_id.as_deref())
                    {
                        if world.get_entity(sid).is_some() {
                            nxt.push(sid.to_string());
                        }
                    }
                }
                cur = dedup_preserve(nxt);
            }
            "GetAliveOnly" => {
                cur.retain(|eid| {
                    world.get_entity(eid).is_some_and(|e| {
                        !e.vm_limbo_pending
                            && !e.in_deathrattle_limbo
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                    })
                });
            }
            "GetAliveOrLimbo" => {
                cur.retain(|eid| {
                    world.get_entity(eid).is_some_and(|e| {
                        e.current_hp > 0.0
                            || e.is_infinite_hp
                            || e.vm_limbo_pending
                            || e.in_deathrattle_limbo
                    })
                });
            }
            "RemoveServant" | "RemoveBackupServant" => {
                cur.retain(|eid| {
                    !world
                        .get_entity(eid)
                        .is_some_and(|e| e.is_memosprite || e.is_backup)
                });
            }
            "WithBattleEvent" => {}
            "GetActualOwner" => {
                let mapped: Vec<String> = cur.iter().map(|id| actual_owner_of(world, id)).collect();
                cur = dedup_preserve(mapped);
            }
            "GetDummyCharacter" => {
                let mut nxt = Vec::new();
                for eid in &cur {
                    if world.get_entity(eid).is_some_and(|e| e.is_dummy) {
                        nxt.push(eid.clone());
                    } else {
                        nxt.extend(dummies_of(world, eid));
                    }
                }
                cur = dedup_preserve(nxt);
            }
            "GetServantAndDummyCharacter" => {
                let mut nxt = Vec::new();
                for eid in &cur {
                    nxt.extend(servants_of(world, eid));
                    nxt.extend(dummies_of(world, eid));
                }
                cur = dedup_preserve(nxt);
            }
            "RemoveNonSelfCreateBattleEvent" => {
                cur.retain(|eid| {
                    let Some(e) = world.get_entity(eid) else {
                        return true;
                    };
                    if !e.is_battle_event_entity() {
                        return true;
                    }
                    let creator = e.master_name.as_deref();
                    let owner = e.summoner_name.as_deref().or(e.master_name.as_deref());
                    match (creator, owner) {
                        (Some(c), Some(o)) if !c.is_empty() && !o.is_empty() => c == o,
                        _ => true,
                    }
                });
            }
            "WithSummoner" => {
                let mut nxt = cur.clone();
                for eid in &cur {
                    nxt.extend(summoner_of(world, eid));
                }
                cur = dedup_preserve(nxt);
            }
            "WithServant" => {
                let mut nxt = cur.clone();
                for eid in &cur {
                    nxt.extend(servants_of(world, eid));
                }
                cur = dedup_preserve(nxt);
            }
            "GetSkillAllTarget" => {
                let raw = if !ctx.skill_target_ids.is_empty() {
                    ctx.skill_target_ids.clone()
                } else if !ctx.param_skill_targets.is_empty() {
                    ctx.param_skill_targets.clone()
                } else {
                    ctx.ability_target_ids.clone()
                };
                cur = dedup_preserve(raw);
            }
            "SortByHP" => {
                cur.sort_by(|a, b| {
                    let ha = world.get_entity(a).map(|e| e.current_hp).unwrap_or(0.0);
                    let hb = world.get_entity(b).map(|e| e.current_hp).unwrap_or(0.0);
                    ha.total_cmp(&hb)
                });
            }
            "SortByHPRatio" => {
                cur.sort_by(|a, b| {
                    let ra = world.entity_property(a, "HPRatio");
                    let rb = world.entity_property(b, "HPRatio");
                    ra.total_cmp(&rb)
                });
            }
            "Reverse" => cur.reverse(),
            "SortByFormation" => {
                let pos_map: FxHashMap<&str, usize> = world
                    .entities()
                    .iter()
                    .enumerate()
                    .map(|(i, e)| (e.name.as_str(), i))
                    .collect();
                cur.sort_by(|a, b| {
                    let pa = pos_map.get(a.as_str()).copied().unwrap_or(9999);
                    let pb = pos_map.get(b.as_str()).copied().unwrap_or(9999);
                    let fa = world.get_entity(a).and_then(|e| e.formation_index);
                    let fb = world.get_entity(b).and_then(|e| e.formation_index);
                    let ka = (if fa.is_some() { 0 } else { 1 }, fa.unwrap_or(pa as f64), pa);
                    let kb = (if fb.is_some() { 0 } else { 1 }, fb.unwrap_or(pb as f64), pb);
                    ka.0.cmp(&kb.0)
                        .then_with(|| ka.1.total_cmp(&kb.1))
                        .then_with(|| ka.2.cmp(&kb.2))
                });
            }
            "SelectFirst" => {
                if cur.len() > 1 {
                    cur.truncate(1);
                }
            }
            "SelectLast" => {
                cur = cur.into_iter().last().into_iter().collect();
            }
            "GetAllTeamMember" => {
                let mut nxt = Vec::new();
                for eid in &cur {
                    if eid == "__LEVEL__" {
                        continue;
                    }
                    if let Some(ent) = world.get_entity(eid) {
                        if ent.is_enemy {
                            nxt.extend(alive_enemies(world, ctx, true, true, false));
                        } else {
                            nxt.extend(alive_allies(world, ctx, true, true));
                        }
                    }
                }
                cur = dedup_preserve(nxt);
            }
            other => {
                if let Some(num_s) = other.strip_prefix("Select") {
                    if let Ok(n) = num_s.parse::<usize>() {
                        if n >= 1 && n <= cur.len() {
                            cur = vec![cur[n - 1].clone()];
                        } else {
                            cur.clear();
                        }
                    }
                }
            }
        }
    }

    cur
}

/// Evaluate a compound `TargetAlias` expression supporting `+`, `-`, and `|`.
pub fn resolve_target_alias(world: &dyn TargetWorld, alias: &str, ctx: &ExecutionContext) -> Vec<String> {
    let s = fast_trim(alias);
    if s.is_empty() {
        return Vec::new();
    }
    // Fast paths for the hottest atomic aliases
    match s {
        "Caster" => return if ctx.caster_id.is_empty() { Vec::new() } else { vec![ctx.caster_id.clone()] },
        "ParamEntity" => return ctx.param_entity_id.clone().into_iter().collect(),
        "ModifierOwnerEntity" => {
            let eid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
            return if eid.is_empty() { Vec::new() } else { vec![eid.to_string()] };
        }
        "ParamEntity2" => return ctx.param_entity2_id.clone().into_iter().collect(),
        _ => {}
    }

    if !s.contains('+') && !s.contains('-') && !s.contains('|') {
        return dedup_preserve(resolve_single_token(world, s, ctx));
    }

    let mut result: Vec<String> = Vec::new();
    let mut cur_op = '+';
    let mut start = 0usize;
    let bytes = s.as_bytes();
    for i in 0..=bytes.len() {
        let is_sep = i == bytes.len() || matches!(bytes[i], b'+' | b'-' | b'|');
        if is_sep {
            let term = s[start..i].trim();
            if !term.is_empty() {
                let items = resolve_single_token(world, term, ctx);
                match cur_op {
                    '|' => {
                        if result.is_empty() {
                            result = dedup_preserve(items);
                        }
                    }
                    '+' => {
                        result.extend(items);
                        result = dedup_preserve(result);
                    }
                    '-' => {
                        let drop_set: FxHashSet<String> = items.into_iter().collect();
                        result.retain(|x| !drop_set.contains(x));
                    }
                    _ => {}
                }
            }
            if i < bytes.len() {
                cur_op = bytes[i] as char;
                start = i + 1;
            }
        }
    }
    result
}

/// Evaluate any official `TargetType` JSON node (`TargetAlias`, `TargetConcat`, `TargetSequence`, `TargetQuery`, etc.).
pub fn resolve_target_type(
    world: &dyn TargetWorld,
    spec: Option<&Value>,
    ctx: &ExecutionContext,
) -> Vec<String> {
    let Some(val) = spec else {
        return if ctx.caster_id.is_empty() {
            Vec::new()
        } else {
            vec![ctx.caster_id.clone()]
        };
    };
    match val {
        Value::Null => {
            if ctx.caster_id.is_empty() {
                Vec::new()
            } else {
                vec![ctx.caster_id.clone()]
            }
        }
        Value::String(s) => {
            let trimmed = fast_trim(s);
            if let Some(g_spec) = world.resolve_global_target_alias(trimmed) {
                return resolve_target_type(world, Some(g_spec), ctx);
            }
            resolve_target_alias(world, trimmed, ctx)
        }
        Value::Object(map) => {
            let t = map.get("$type").and_then(Value::as_str).unwrap_or("");
            if t == "RPG.GameCore.TargetAlias" || (t.is_empty() && map.contains_key("Alias")) {
                let alias = fast_trim(map.get("Alias").and_then(Value::as_str).unwrap_or(""));
                if let Some(g_spec) = world.resolve_global_target_alias(alias) {
                    return resolve_target_type(world, Some(g_spec), ctx);
                }
                return resolve_target_alias(world, alias, ctx);
            }
            if t == "RPG.GameCore.TargetConcat" {
                let mut acc = Vec::new();
                if let Some(Value::Array(arr)) = map.get("Targets") {
                    for sub in arr {
                        acc.extend(resolve_target_type(world, Some(sub), ctx));
                    }
                }
                return dedup_preserve(acc);
            }
            if t == "RPG.GameCore.TargetCompute" {
                let ctype = map
                    .get("ComputeType")
                    .and_then(Value::as_str)
                    .unwrap_or("Union");
                let Some(Value::Array(arr)) = map.get("Targets") else {
                    return Vec::new();
                };
                if arr.is_empty() {
                    return Vec::new();
                }
                let mut acc = dedup_preserve(resolve_target_type(world, Some(&arr[0]), ctx));
                for sub in &arr[1..] {
                    let rhs = resolve_target_type(world, Some(sub), ctx);
                    match ctype {
                        "Minus" => {
                            let rm: FxHashSet<&str> = rhs.iter().map(String::as_str).collect();
                            acc.retain(|id| !rm.contains(id.as_str()));
                        }
                        "Intersect" | "Intersection" => {
                            let keep: FxHashSet<&str> = rhs.iter().map(String::as_str).collect();
                            acc.retain(|id| keep.contains(id.as_str()));
                        }
                        _ => {
                            acc.extend(rhs);
                            acc = dedup_preserve(acc);
                        }
                    }
                }
                return acc;
            }
            if t == "RPG.GameCore.TargetFetchParamEntityList" {
                if !ctx.param_skill_targets.is_empty() {
                    return dedup_preserve(ctx.param_skill_targets.clone());
                }
                if !ctx.ability_target_ids.is_empty() {
                    return dedup_preserve(ctx.ability_target_ids.clone());
                }
                if let Some(pid) = &ctx.param_entity_id {
                    return vec![pid.clone()];
                }
                return Vec::new();
            }
            if t == "RPG.GameCore.TargetFetchCurrentDamageDefender" {
                return ctx.current_damage_defender.clone().into_iter().collect();
            }
            if t == "RPG.GameCore.TargetFetchElationTimeAllTargets" {
                return world.elation_time_units().to_vec();
            }
            if t == "RPG.GameCore.TargetFetchUniqueNameEntity" {
                let uname = match map.get("UniqueName") {
                    Some(Value::Object(o)) => o
                        .get("RawString")
                        .or_else(|| o.get("Value"))
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    Some(Value::String(s)) => s.as_str(),
                    _ => "",
                };
                if uname.is_empty() {
                    return Vec::new();
                }
                let mut out = Vec::new();
                if let Some(named) = world.named_targets(uname) {
                    for tid in named {
                        if world.get_entity(tid).is_some() {
                            out.push(tid.clone());
                        }
                    }
                }
                if out.is_empty() {
                    for e in world.entities() {
                        if e.unique_name == uname {
                            out.push(e.name.clone());
                        }
                    }
                }
                return dedup_preserve(out);
            }
            if t == "RPG.GameCore.TargetFetchCaster" || t == "RPG.GameCore.TargetFetchCurrentInsertTurnSource" {
                return if ctx.caster_id.is_empty() {
                    Vec::new()
                } else {
                    vec![ctx.caster_id.clone()]
                };
            }
            if t == "RPG.GameCore.TargetFetchParamEntityByIndex" {
                let idx = map.get("Index").and_then(Value::as_i64).unwrap_or(0) as usize;
                if idx == 0 {
                    return ctx.param_entity_id.clone().into_iter().collect();
                }
                if ctx.param_entity_stack.len() >= idx {
                    return ctx.param_entity_stack[ctx.param_entity_stack.len() - idx]
                        .clone()
                        .into_iter()
                        .collect();
                }
                if idx == 1 {
                    return ctx.param_entity2_id.clone().into_iter().collect();
                }
                return Vec::new();
            }
            if t == "RPG.GameCore.TargetFetchPartner" {
                let partner_id = map
                    .get("PartnerID")
                    .or_else(|| map.get("AvatarID"))
                    .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                    .unwrap_or(0) as i32;
                if partner_id <= 0 {
                    return Vec::new();
                }
                return dedup_preserve(
                    world
                        .entities()
                        .iter()
                        .filter(|e| !e.is_enemy && e.avatar_id == partner_id)
                        .map(|e| e.name.clone())
                        .collect(),
                );
            }
            if t == "RPG.GameCore.TargetFetchMonsterByID" {
                let mid = map
                    .get("MonsterID")
                    .map(|v| world.eval_dynamic_num(v, ctx, 0.0).round_ties_even() as i32)
                    .unwrap_or(0);
                if mid <= 0 {
                    return Vec::new();
                }
                let alive_only = map.get("AliveOnly").and_then(Value::as_bool).unwrap_or(true);
                let vie = viewer_is_enemy(world, ctx);
                return dedup_preserve(
                    world
                        .entities()
                        .iter()
                        .filter(|e| {
                            e.is_enemy
                                && !e.is_battle_event_entity()
                                && e.monster_id == mid
                                && (!alive_only || (e.is_alive() && !e.is_unselectable_for(vie)))
                        })
                        .map(|e| e.name.clone())
                        .collect(),
                );
            }
            if t == "RPG.GameCore.TargetQuery" {
                let team_mask = map.get("TeamTypeMask").and_then(Value::as_str).unwrap_or("");
                let alive_mask = map.get("AliveStateMask").and_then(Value::as_str).unwrap_or("");
                let want_enemy = if team_mask.is_empty() {
                    None
                } else {
                    Some(team_mask.contains("TeamDark"))
                };
                let dying = alive_mask.contains("Bit_Dying")
                    || alive_mask.contains("Bit_Deathrattle")
                    || alive_mask == "Dead";
                let vie = viewer_is_enemy(world, ctx);
                let mut matched: Vec<(usize, &TargetEntityView)> = world
                    .entities()
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        if e.is_battle_event_entity() {
                            return false;
                        }
                        if let Some(we) = want_enemy {
                            if e.is_enemy != we {
                                return false;
                            }
                        }
                        if dying {
                            e.current_hp <= 0.0 && (e.in_deathrattle_limbo || e.vm_limbo_pending)
                        } else {
                            (e.current_hp > 0.0 || e.is_infinite_hp) && !e.is_unselectable_for(vie)
                        }
                    })
                    .collect();
                if dying && matched.len() >= 2 {
                    matched.sort_by_key(|(i, e)| (e.spawn_seq, *i));
                }
                return matched.into_iter().map(|(_, e)| e.name.clone()).collect();
            }
            if t == "RPG.GameCore.TargetFetchRelationGroupMember" {
                let rel = map
                    .get("Relation")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("HPShare");
                let Some(rel_map) = world.relation_group_map(rel) else {
                    return Vec::new();
                };
                if rel_map.is_empty() {
                    return Vec::new();
                }
                let anchor = ctx
                    .modifier_owner_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(ctx.caster_id.as_str());
                if anchor.is_empty() {
                    return Vec::new();
                }
                let main_id = if let Some(mid) = rel_map.get(anchor) {
                    mid.as_str()
                } else if rel_map.values().any(|v| v == anchor) {
                    anchor
                } else {
                    return Vec::new();
                };
                let mtype = map.get("MemberType").and_then(Value::as_str).unwrap_or("");
                if mtype == "Main" {
                    return vec![main_id.to_string()];
                }
                if mtype == "Sub" {
                    let mut subs: Vec<String> = Vec::new();
                    for e in world.entities() {
                        if rel_map.get(&e.name).is_some_and(|mid| mid == main_id) {
                            subs.push(e.name.clone());
                        }
                    }
                    let mut extra: Vec<String> = rel_map
                        .iter()
                        .filter(|(sid, mid)| {
                            mid.as_str() == main_id && !subs.iter().any(|x| x == *sid)
                        })
                        .map(|(sid, _)| sid.clone())
                        .collect();
                    extra.sort();
                    subs.extend(extra);
                    return subs;
                }
                return Vec::new();
            }
            if t == "RPG.GameCore.TargetSelector" {
                let matched = map
                    .get("Predicate")
                    .map(|pred| world.eval_filter_predicate(pred, ctx))
                    .unwrap_or(false);
                let branch = if matched {
                    map.get("SuccTarget")
                } else {
                    map.get("FailTarget")
                };
                return match branch {
                    Some(b) => resolve_target_type(world, Some(b), ctx),
                    None => Vec::new(),
                };
            }
            if t == "RPG.GameCore.TargetSequence" {
                if let Some(Value::Array(steps)) = map.get("Sequence") {
                    if steps.is_empty() {
                        return Vec::new();
                    }
                    let mut cur = resolve_target_type(world, Some(&steps[0]), ctx);
                    for step in &steps[1..] {
                        let Some(sm) = step.as_object() else { continue };
                        let st = sm.get("$type").and_then(Value::as_str).unwrap_or("");
                        match st {
                            "RPG.GameCore.TargetFilter" => {
                                if let Some(pred) = sm.get("Predicate") {
                                    cur.retain(|tid| {
                                        let sub = ctx.clone_with_param(Some(tid.clone()));
                                        world.eval_filter_predicate(pred, &sub)
                                    });
                                }
                            }
                            "RPG.GameCore.TargetReverse" => cur.reverse(),
                            "RPG.GameCore.TargetMapDynamicEntityParam" => {
                                let dkey = sm
                                    .get("DynamicKey")
                                    .and_then(|v| {
                                        v.as_str().or_else(|| v.get("Value").and_then(Value::as_str))
                                    })
                                    .unwrap_or("");
                                let mut nxt_dp = Vec::new();
                                let mut seen_dp = FxHashSet::default();
                                if !dkey.is_empty() {
                                    for oid in &cur {
                                        if let Some(mapped) = world.dynamic_entity_params(oid, dkey) {
                                            for mid in mapped {
                                                if !mid.is_empty() && seen_dp.insert(mid.clone()) {
                                                    nxt_dp.push(mid.clone());
                                                }
                                            }
                                        }
                                    }
                                }
                                cur = nxt_dp;
                            }
                            "RPG.GameCore.TargetTake" => {
                                let cnt = sm
                                    .get("Count")
                                    .map(|v| world.eval_dynamic_num(v, ctx, 1.0).round_ties_even().max(0.0) as usize)
                                    .unwrap_or(1);
                                cur.truncate(cnt);
                            }
                            "RPG.GameCore.TargetIndex" => {
                                let spec_i = sm.get("IndexValue").or_else(|| sm.get("Index"));
                                let idx = spec_i
                                    .map(|v| world.eval_dynamic_num(v, ctx, 0.0).round_ties_even() as isize)
                                    .unwrap_or(0);
                                if idx >= 0 && (idx as usize) < cur.len() {
                                    cur = vec![cur[idx as usize].clone()];
                                } else {
                                    cur.clear();
                                }
                            }
                            "RPG.GameCore.TargetSortByProperty" | "RPG.GameCore.TargetSortByPropertyRatio" => {
                                let (prop, highest) = if st == "RPG.GameCore.TargetSortByPropertyRatio" {
                                    (
                                        sm.get("PropertyRatioType").and_then(Value::as_str).unwrap_or("HPRatio"),
                                        sm.get("HighestFirst").and_then(Value::as_bool).unwrap_or(false),
                                    )
                                } else {
                                    (
                                        sm.get("PropertyType").and_then(Value::as_str).unwrap_or("CurrentHP"),
                                        sm.get("HighestFirst").and_then(Value::as_bool).unwrap_or(false),
                                    )
                                };
                                if sm.get("AliveOnly").and_then(Value::as_bool).unwrap_or(true) {
                                    cur.retain(|tid| {
                                        world.get_entity(tid).is_some_and(|e| {
                                            !e.vm_limbo_pending
                                                && !e.in_deathrattle_limbo
                                                && (e.current_hp > 0.0 || e.is_infinite_hp)
                                        })
                                    });
                                }
                                cur.sort_by(|a, b| {
                                    let va = world.entity_property(a, prop);
                                    let vb = world.entity_property(b, prop);
                                    if highest {
                                        vb.total_cmp(&va)
                                    } else {
                                        va.total_cmp(&vb)
                                    }
                                });
                            }
                            "RPG.GameCore.TargetSortByFormation" => {
                                let highest = sm
                                    .get("HighestFirst")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let all_light = !cur.is_empty()
                                    && cur.iter().all(|tid| {
                                        !world.get_entity(tid).is_some_and(|e| e.is_enemy)
                                    });
                                if all_light {
                                    let av_idx: FxHashMap<&str, usize> = world
                                        .entities()
                                        .iter()
                                        .filter(|e| {
                                            !e.is_enemy
                                                && !e.is_memosprite
                                                && !e.is_battle_event_entity()
                                        })
                                        .enumerate()
                                        .map(|(i, e)| (e.name.as_str(), i))
                                        .collect();
                                    let n_av = av_idx.len();
                                    let light_key = |tid: &str| -> f64 {
                                        let Some(e) = world.get_entity(tid) else {
                                            return 0.0;
                                        };
                                        if let Some(&idx) = av_idx.get(tid) {
                                            return idx as f64;
                                        }
                                        if e.is_memosprite {
                                            let m_idx = e
                                                .master_name
                                                .as_deref()
                                                .and_then(|m| av_idx.get(m).copied())
                                                .unwrap_or_else(|| n_av.saturating_sub(1));
                                            if (m_idx as f64) < (n_av as f64) / 2.0 {
                                                return -1.0 - (n_av.saturating_sub(m_idx) as f64) * 0.01;
                                            }
                                            return (n_av as f64) + (m_idx as f64) * 0.01;
                                        }
                                        (n_av as f64) + 1.0
                                    };
                                    let reverse = !highest;
                                    cur.sort_by(|a, b| {
                                        let ka = light_key(a);
                                        let kb = light_key(b);
                                        if reverse {
                                            kb.total_cmp(&ka)
                                        } else {
                                            ka.total_cmp(&kb)
                                        }
                                    });
                                } else if highest {
                                    cur.reverse();
                                }
                            }
                            "RPG.GameCore.TargetSortByElationPriority" => {
                                cur.sort_by_key(|tid| world.entity_elation_priority(tid));
                            }
                            "RPG.GameCore.TargetSortMonsterRank" => {
                                let highest = sm.get("HighestFirst").and_then(Value::as_bool).unwrap_or(true);
                                cur.sort_by(|a, b| {
                                    let va = world.get_entity(a).map(|e| e.max_hp).unwrap_or(0.0);
                                    let vb = world.get_entity(b).map(|e| e.max_hp).unwrap_or(0.0);
                                    if highest { vb.total_cmp(&va) } else { va.total_cmp(&vb) }
                                });
                            }
                            "RPG.GameCore.TargetFilterAliveState" => {
                                let mask = sm.get("Mask").and_then(Value::as_str).unwrap_or("Mask_AliveOnly");
                                if mask.contains("Dead") || mask.contains("Died") {
                                    cur.retain(|tid| world.get_entity(tid).is_some_and(|e| e.current_hp <= 0.0));
                                } else {
                                    cur.retain(|tid| {
                                        world.get_entity(tid).is_some_and(|e| {
                                            !e.vm_limbo_pending && (e.current_hp > 0.0 || e.is_infinite_hp)
                                        })
                                    });
                                }
                            }
                            "RPG.GameCore.TargetFetchActualOwner" => {
                                cur = dedup_preserve(
                                    cur.iter().map(|tid| actual_owner_of(world, tid)).collect(),
                                );
                            }
                            "RPG.GameCore.TargetShuffle" => {
                                if !ctx.suppress_damage_retarget_oracle {
                                    let dark_cands: Vec<String> = cur
                                        .iter()
                                        .filter(|cid| {
                                            world.get_entity(cid).is_some_and(|e| e.is_enemy)
                                        })
                                        .cloned()
                                        .collect();
                                    if dark_cands.len() >= 2 {
                                        if let Some(picked) =
                                            world.pick_enemy_retarget(&ctx.caster_id, &dark_cands)
                                        {
                                            if let Some(pos) = cur.iter().position(|c| c == &picked)
                                            {
                                                if pos > 0 {
                                                    let v = cur.remove(pos);
                                                    cur.insert(0, v);
                                                }
                                            }
                                        }
                                    } else if dark_cands.is_empty() {
                                        let light_cands: Vec<String> = cur
                                            .iter()
                                            .filter(|cid| {
                                                world.get_entity(cid).is_some_and(|e| !e.is_enemy)
                                            })
                                            .cloned()
                                            .collect();
                                        if light_cands.len() >= 2 {
                                            if let Some(picked) = world
                                                .pick_ally_retarget(&ctx.caster_id, &light_cands)
                                            {
                                                if let Some(pos) =
                                                    cur.iter().position(|c| c == &picked)
                                                {
                                                    if pos > 0 {
                                                        let v = cur.remove(pos);
                                                        cur.insert(0, v);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            "RPG.GameCore.TargetFetchRelationGroupMember" => {
                                let rel = sm
                                    .get("Relation")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("HPShare");
                                let mtype = sm
                                    .get("MemberType")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("Sub");
                                let mut nxt = Vec::new();
                                if let Some(rel_map) = world.relation_group_map(rel) {
                                    for tid in &cur {
                                        if mtype == "Main" {
                                            if let Some(mid) = rel_map.get(tid) {
                                                nxt.push(mid.clone());
                                            }
                                        } else {
                                            for e in world.entities() {
                                                if rel_map.get(&e.name).is_some_and(|mid| mid == tid) {
                                                    nxt.push(e.name.clone());
                                                }
                                            }
                                            let mut extra: Vec<String> = rel_map
                                                .iter()
                                                .filter(|(sid, mid)| {
                                                    mid.as_str() == tid.as_str()
                                                        && !nxt.iter().any(|x| x == *sid)
                                                })
                                                .map(|(sid, _)| sid.clone())
                                                .collect();
                                            extra.sort();
                                            nxt.extend(extra);
                                        }
                                    }
                                }
                                cur = dedup_preserve(nxt);
                            }
                            "RPG.GameCore.TargetMapTeamFormation" => {}
                            "RPG.GameCore.TargetMapAllTeamMember" => {
                                let mut nxt = Vec::new();
                                for tid in &cur {
                                    let want_enemy = if tid == "__LIGHT_TEAM__" {
                                        Some(false)
                                    } else if tid == "__DARK_TEAM__" {
                                        Some(true)
                                    } else if tid == "__LEVEL__" {
                                        None
                                    } else {
                                        world.get_entity(tid).map(|e| e.is_enemy)
                                    };
                                    if let Some(we) = want_enemy {
                                        for e in world.entities() {
                                            if !e.is_battle_event_entity() && e.is_enemy == we {
                                                nxt.push(e.name.clone());
                                            }
                                        }
                                    }
                                }
                                cur = dedup_preserve(nxt);
                            }
                            "RPG.GameCore.TargetSortByModifierValue" => {
                                let mod_name = match step.get("ModifierName") {
                                    Some(Value::String(s)) => s.as_str(),
                                    Some(Value::Object(o)) => {
                                        o.get("Value").and_then(Value::as_str).unwrap_or("")
                                    }
                                    _ => "",
                                };
                                let value_type = step
                                    .get("ValueType")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Layer");
                                let highest_first = step
                                    .get("HighestFirst")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true);
                                cur.sort_by(|a, b| {
                                    let va = world.modifier_value_for_entity(a, mod_name, value_type);
                                    let vb = world.modifier_value_for_entity(b, mod_name, value_type);
                                    let ord = va
                                        .partial_cmp(&vb)
                                        .unwrap_or(std::cmp::Ordering::Equal);
                                    if highest_first { ord.reverse() } else { ord }
                                });
                            }
                            "RPG.GameCore.TargetSortByModifierStatusCount" => {
                                let status_type = sm
                                    .get("BuffStatus")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Debuff");
                                let highest_first = sm
                                    .get("HighestFirst")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true);
                                cur.sort_by(|a, b| {
                                    let ca = world.modifier_status_count(a, status_type);
                                    let cb = world.modifier_status_count(b, status_type);
                                    let ord = ca.cmp(&cb);
                                    if highest_first { ord.reverse() } else { ord }
                                });
                            }
                            "RPG.GameCore.TargetMapSkillPointEntity" => {
                                if !cur.is_empty() {
                                    cur = world
                                        .current_turn_skill_targets()
                                        .first()
                                        .or_else(|| ctx.skill_target_ids.first())
                                        .or_else(|| ctx.attack_target_ids.first())
                                        .or_else(|| ctx.ability_target_ids.first())
                                        .cloned()
                                        .into_iter()
                                        .collect();
                                }
                            }
                            "RPG.GameCore.TargetMapActionBarAdjoinEntityList" => {
                                let contains_src = step
                                    .get("ContainsSource")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let parse_cnt = |k: &str, def: usize| -> usize {
                                    match step.get(k) {
                                        Some(Value::Object(o)) => o
                                            .get("FixedValue")
                                            .and_then(|fv| fv.get("Value"))
                                            .and_then(Value::as_f64)
                                            .map(|v| v.max(0.0).round() as usize)
                                            .unwrap_or(def),
                                        Some(Value::Number(n)) => {
                                            n.as_f64().map(|v| v.max(0.0).round() as usize).unwrap_or(def)
                                        }
                                        _ => def,
                                    }
                                };
                                let less_max = parse_cnt("LessMaxCount", 1);
                                let greater_max = parse_cnt("GreaterMaxCount", 1);
                                let mut bar: Vec<&TargetEntityView> = world
                                    .entities()
                                    .iter()
                                    .filter(|e| {
                                        e.is_alive()
                                            && !e.is_departed
                                            && e.speed > 0.0
                                            && e.remaining_av < 1e11
                                    })
                                    .collect();
                                bar.sort_by(|a, b| {
                                    a.remaining_av
                                        .partial_cmp(&b.remaining_av)
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                        .then_with(|| a.spawn_seq.cmp(&b.spawn_seq))
                                });
                                let mut nxt = Vec::new();
                                for tid in &cur {
                                    let Some(pos) = bar.iter().position(|e| e.name == *tid) else {
                                        continue;
                                    };
                                    let lo = pos.saturating_sub(less_max);
                                    for item in &bar[lo..pos] {
                                        nxt.push(item.name.clone());
                                    }
                                    if contains_src {
                                        nxt.push(bar[pos].name.clone());
                                    }
                                    let hi = (pos + 1 + greater_max).min(bar.len());
                                    for item in &bar[(pos + 1)..hi] {
                                        nxt.push(item.name.clone());
                                    }
                                }
                                cur = dedup_preserve(nxt);
                            }
                            "RPG.GameCore.TargetMapAttackTargetList" => {
                                let fallback = if !ctx.skill_target_ids.is_empty() {
                                    &ctx.skill_target_ids
                                } else if !ctx.param_skill_targets.is_empty() {
                                    &ctx.param_skill_targets
                                } else {
                                    &ctx.ability_target_ids
                                };
                                let mut nxt = Vec::new();
                                for tid in &cur {
                                    if !ctx.attack_target_ids.is_empty()
                                        && (ctx.caster_id.is_empty() || ctx.caster_id == *tid)
                                    {
                                        nxt.extend(ctx.attack_target_ids.iter().cloned());
                                    } else {
                                        nxt.extend(fallback.iter().cloned());
                                    }
                                }
                                cur = dedup_preserve(nxt);
                            }
                            "RPG.GameCore.TargetFilterTargetType" => {
                                if let Some(excl) = sm.get("ExcludeTargetType") {
                                    let rm: FxHashSet<String> =
                                        resolve_target_type(world, Some(excl), ctx)
                                            .into_iter()
                                            .collect();
                                    cur.retain(|id| !rm.contains(id));
                                }
                                if let Some(incl) = sm.get("IncludeTargetType") {
                                    let keep: FxHashSet<String> =
                                        resolve_target_type(world, Some(incl), ctx)
                                            .into_iter()
                                            .collect();
                                    cur.retain(|id| keep.contains(id));
                                }
                            }
                            "RPG.GameCore.TargetSortByActionOrder" => {
                                cur.sort_by(|a, b| {
                                    let ea = world.get_entity(a);
                                    let eb = world.get_entity(b);
                                    let ava = ea
                                        .filter(|e| e.speed > 0.0)
                                        .map(|e| e.remaining_av)
                                        .unwrap_or(f64::INFINITY);
                                    let avb = eb
                                        .filter(|e| e.speed > 0.0)
                                        .map(|e| e.remaining_av)
                                        .unwrap_or(f64::INFINITY);
                                    ava.partial_cmp(&avb)
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                        .then_with(|| {
                                            ea.map_or(usize::MAX, |e| e.spawn_seq)
                                                .cmp(&eb.map_or(usize::MAX, |e| e.spawn_seq))
                                        })
                                });
                            }
                            "RPG.GameCore.TargetSortByAITag" => {
                                let key = sm
                                    .get("AITagKey")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let key_hash = crate::expr::dotnet_hash(key);
                                let highest_first = sm
                                    .get("HighestFirst")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true);
                                let max_clamp = sm
                                    .get("MaxClamp")
                                    .map(|v| world.eval_dynamic_num(v, ctx, f64::INFINITY));
                                cur.sort_by(|a, b| {
                                    let mut va = world.entity_dynamic_value(a, key_hash);
                                    let mut vb = world.entity_dynamic_value(b, key_hash);
                                    if let Some(mc) = max_clamp {
                                        va = va.min(mc);
                                        vb = vb.min(mc);
                                    }
                                    let ord = va
                                        .partial_cmp(&vb)
                                        .unwrap_or(std::cmp::Ordering::Equal);
                                    if highest_first { ord.reverse() } else { ord }
                                });
                            }
                            "RPG.GameCore.TargetSortByWeaknessMatch" => {
                                let match_first = sm
                                    .get("MatchFirst")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true);
                                let defenders = resolve_target_type(world, sm.get("Defenders"), ctx);
                                let mut weak_set: FxHashSet<&str> = FxHashSet::default();
                                for did in &defenders {
                                    if let Some(de) = world.get_entity(did) {
                                        for w in &de.weaknesses {
                                            weak_set.insert(w.as_str());
                                        }
                                    }
                                }
                                cur.sort_by(|a, b| {
                                    let ma = world
                                        .get_entity(a)
                                        .map(|e| weak_set.contains(e.element.as_str()))
                                        .unwrap_or(false);
                                    let mb = world
                                        .get_entity(b)
                                        .map(|e| weak_set.contains(e.element.as_str()))
                                        .unwrap_or(false);
                                    let ord = ma.cmp(&mb);
                                    if match_first { ord.reverse() } else { ord }
                                });
                            }
                            "RPG.GameCore.TargetSortSequence" => {
                                if let Some(Value::Array(sort_steps)) = sm.get("SortSequence") {
                                    let pre_def_weaks: Vec<FxHashSet<String>> = sort_steps
                                        .iter()
                                        .map(|ss| {
                                            if ss.get("$type").and_then(Value::as_str)
                                                == Some("RPG.GameCore.TargetSortByWeaknessMatch")
                                            {
                                                let mut ws = FxHashSet::default();
                                                for did in
                                                    resolve_target_type(world, ss.get("Defenders"), ctx)
                                                {
                                                    if let Some(de) = world.get_entity(&did) {
                                                        for w in &de.weaknesses {
                                                            ws.insert(w.clone());
                                                        }
                                                    }
                                                }
                                                ws
                                            } else {
                                                FxHashSet::default()
                                            }
                                        })
                                        .collect();
                                    cur.sort_by(|a, b| {
                                        for (idx, ss) in sort_steps.iter().enumerate() {
                                            let Some(ssm) = ss.as_object() else { continue };
                                            let sst = ssm
                                                .get("$type")
                                                .and_then(Value::as_str)
                                                .unwrap_or("");
                                            let ord = match sst {
                                                "RPG.GameCore.TargetSortByAITag" => {
                                                    let key = ssm
                                                        .get("AITagKey")
                                                        .and_then(Value::as_str)
                                                        .unwrap_or("");
                                                    let kh = crate::expr::dotnet_hash(key);
                                                    let hi = ssm
                                                        .get("HighestFirst")
                                                        .and_then(Value::as_bool)
                                                        .unwrap_or(true);
                                                    let mc = ssm.get("MaxClamp").map(|v| {
                                                        world.eval_dynamic_num(v, ctx, f64::INFINITY)
                                                    });
                                                    let mut va = world.entity_dynamic_value(a, kh);
                                                    let mut vb = world.entity_dynamic_value(b, kh);
                                                    if let Some(m) = mc {
                                                        va = va.min(m);
                                                        vb = vb.min(m);
                                                    }
                                                    let o = va
                                                        .partial_cmp(&vb)
                                                        .unwrap_or(std::cmp::Ordering::Equal);
                                                    if hi { o.reverse() } else { o }
                                                }
                                                "RPG.GameCore.TargetSortByWeaknessMatch" => {
                                                    let mf = ssm
                                                        .get("MatchFirst")
                                                        .and_then(Value::as_bool)
                                                        .unwrap_or(true);
                                                    let ws = &pre_def_weaks[idx];
                                                    let ma = world
                                                        .get_entity(a)
                                                        .map(|e| ws.contains(&e.element))
                                                        .unwrap_or(false);
                                                    let mb = world
                                                        .get_entity(b)
                                                        .map(|e| ws.contains(&e.element))
                                                        .unwrap_or(false);
                                                    let o = ma.cmp(&mb);
                                                    if mf { o.reverse() } else { o }
                                                }
                                                "RPG.GameCore.TargetSortByActionOrder" => {
                                                    let ava = world
                                                        .get_entity(a)
                                                        .filter(|e| e.speed > 0.0)
                                                        .map(|e| e.remaining_av)
                                                        .unwrap_or(f64::INFINITY);
                                                    let avb = world
                                                        .get_entity(b)
                                                        .filter(|e| e.speed > 0.0)
                                                        .map(|e| e.remaining_av)
                                                        .unwrap_or(f64::INFINITY);
                                                    ava.partial_cmp(&avb)
                                                        .unwrap_or(std::cmp::Ordering::Equal)
                                                }
                                                "RPG.GameCore.TargetSortByModifierValue" => {
                                                    let mn = match ssm.get("ModifierName") {
                                                        Some(Value::String(s)) => s.as_str(),
                                                        Some(Value::Object(o)) => o
                                                            .get("Value")
                                                            .and_then(Value::as_str)
                                                            .unwrap_or(""),
                                                        _ => "",
                                                    };
                                                    let vt = ssm
                                                        .get("ValueType")
                                                        .and_then(Value::as_str)
                                                        .unwrap_or("Layer");
                                                    let hi = ssm
                                                        .get("HighestFirst")
                                                        .and_then(Value::as_bool)
                                                        .unwrap_or(true);
                                                    let va = world.modifier_value_for_entity(a, mn, vt);
                                                    let vb = world.modifier_value_for_entity(b, mn, vt);
                                                    let o = va
                                                        .partial_cmp(&vb)
                                                        .unwrap_or(std::cmp::Ordering::Equal);
                                                    if hi { o.reverse() } else { o }
                                                }
                                                "RPG.GameCore.TargetSortByProperty" => {
                                                    let prop = ssm
                                                        .get("PropertyType")
                                                        .or_else(|| ssm.get("Property"))
                                                        .and_then(Value::as_str)
                                                        .unwrap_or("CurrentHP");
                                                    let hi = ssm
                                                        .get("HighestFirst")
                                                        .and_then(Value::as_bool)
                                                        .unwrap_or(false);
                                                    let va = world.entity_property(a, prop);
                                                    let vb = world.entity_property(b, prop);
                                                    let o = va
                                                        .partial_cmp(&vb)
                                                        .unwrap_or(std::cmp::Ordering::Equal);
                                                    if hi { o.reverse() } else { o }
                                                }
                                                _ => std::cmp::Ordering::Equal,
                                            };
                                            if ord != std::cmp::Ordering::Equal {
                                                return ord;
                                            }
                                        }
                                        std::cmp::Ordering::Equal
                                    });
                                }
                            }
                            "RPG.GameCore.TargetFetchUnstageTarget" => {
                                let mut found: Vec<String> = cur
                                    .iter()
                                    .filter(|tid| {
                                        world
                                            .get_entity(tid)
                                            .map(|e| e.is_departed)
                                            .unwrap_or(false)
                                    })
                                    .cloned()
                                    .collect();
                                if found.is_empty() {
                                    let alias0 = steps[0]
                                        .get("Alias")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let want_enemy = if alias0.contains("LightTeam")
                                        || alias0.contains("AllTeamMember")
                                    {
                                        Some(false)
                                    } else if alias0.contains("DarkTeam")
                                        || alias0.contains("AllEnemy")
                                    {
                                        Some(true)
                                    } else {
                                        None
                                    };
                                    for e in world.entities() {
                                        if e.is_departed
                                            && !e.is_battle_event_entity()
                                            && want_enemy.is_none_or(|we| e.is_enemy == we)
                                        {
                                            found.push(e.name.clone());
                                        }
                                    }
                                }
                                cur = dedup_preserve(found);
                            }
                            "RPG.GameCore.TargetMapSkillTarget" => {
                                let primary = if !ctx.skill_target_ids.is_empty() {
                                    vec![ctx.skill_target_ids[0].clone()]
                                } else if !ctx.param_skill_targets.is_empty() {
                                    vec![ctx.param_skill_targets[0].clone()]
                                } else if !ctx.ability_target_ids.is_empty() {
                                    vec![ctx.ability_target_ids[0].clone()]
                                } else {
                                    Vec::new()
                                };
                                cur = primary;
                            }
                            "RPG.GameCore.TargetMapSkillSubTarget" => {
                                let src = if !ctx.skill_target_ids.is_empty() {
                                    &ctx.skill_target_ids
                                } else if !ctx.param_skill_targets.is_empty() {
                                    &ctx.param_skill_targets
                                } else {
                                    &ctx.ability_target_ids
                                };
                                cur = if src.len() > 1 {
                                    src[1..].to_vec()
                                } else {
                                    Vec::new()
                                };
                            }
                            _ => {
                                cur = resolve_target_type(world, Some(step), ctx);
                            }
                        }
                    }
                    if cur.is_empty() && !world.include_limbo() {
                        let has_added_or_alive = steps[1..].iter().any(|st| {
                            st.as_object().is_some_and(|sm| {
                                sm.get("$type").and_then(Value::as_str)
                                    == Some("RPG.GameCore.TargetFilter")
                                    && sm
                                        .get("Predicate")
                                        .and_then(Value::as_object)
                                        .and_then(|pm| pm.get("AddedOrAlive"))
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false)
                            })
                        });
                        if has_added_or_alive {
                            let limbo_world = LimboOverrideWorld(world);
                            return resolve_target_type(&limbo_world, spec, ctx);
                        }
                    }
                    return cur;
                }
                if let Some(Value::Array(arr)) = map.get("Targets") {
                    for sub in arr {
                        let r = resolve_target_type(world, Some(sub), ctx);
                        if !r.is_empty() {
                            return r;
                        }
                    }
                }
                return Vec::new();
            }
            if let Some(alias) = map.get("Alias").and_then(Value::as_str) {
                return resolve_target_alias(world, alias, ctx);
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockWorld {
        entities: Vec<TargetEntityView>,
        has_mods: Vec<String>,
    }

    impl TargetWorld for MockWorld {
        fn entities(&self) -> &[TargetEntityView] {
            &self.entities
        }
        fn has_any_modifier(&self, entity_id: &str) -> bool {
            self.has_mods.iter().any(|id| id == entity_id)
        }
    }

    fn mk_ent(name: &str, is_enemy: bool, hp: f64, is_memo: bool, master: Option<&str>) -> TargetEntityView {
        TargetEntityView {
            name: name.to_string(),
            is_enemy,
            is_memosprite: is_memo,
            current_hp: hp,
            max_hp: 1000.0,
            master_name: master.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn test_compound_alias_and_suffixes() {
        let w = MockWorld {
            entities: vec![
                mk_ent("A", false, 800.0, false, None),
                mk_ent("B", false, 400.0, false, None),
                mk_ent("MemoA", false, 500.0, true, Some("A")),
                mk_ent("E1", true, 900.0, false, None),
                mk_ent("E2", true, 300.0, false, None),
            ],
            has_mods: Vec::new(),
        };
        let mut ctx = ExecutionContext::new("A", "Ab");
        ctx.ability_target_ids = vec!["E1".to_string()];

        assert_eq!(
            resolve_target_alias(&w, "AllLightTeam - Caster", &ctx),
            vec!["B".to_string(), "MemoA".to_string()]
        );
        assert_eq!(
            resolve_target_alias(&w, "AllLightTeam.RemoveServant.SortByHP.SelectFirst", &ctx),
            vec!["B".to_string()]
        );
        assert_eq!(
            resolve_target_alias(&w, "Caster.GetServant + AbilityTargetAdjoinEntity", &ctx),
            vec!["MemoA".to_string(), "E2".to_string()]
        );
    }

    #[test]
    fn test_battle_all_entity_get_alive_or_limbo_includes_phase_limbo_enemy() {
        let mut boss = mk_ent("Boss", true, 1.0, false, None);
        boss.vm_limbo_pending = true;
        let w = MockWorld {
            entities: vec![mk_ent("A", false, 800.0, false, None), boss],
            has_mods: vec!["Boss".to_string()],
        };
        let ctx = ExecutionContext::new("Boss", "Monster_ChangePhase");

        assert_eq!(
            resolve_target_alias(&w, "BattleAllEntity", &ctx),
            vec!["A".to_string()]
        );
        assert_eq!(
            resolve_target_alias(&w, "BattleAllEntity.GetAliveOrLimbo", &ctx),
            vec!["A".to_string(), "Boss".to_string()]
        );
    }
}
