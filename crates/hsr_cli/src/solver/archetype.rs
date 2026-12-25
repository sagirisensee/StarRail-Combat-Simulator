//! Data- and mechanics-driven archetype detection and composable solver profile hooks.
//!
//! Zero hardcoded character names: every signal in [`TeamSignals`] is derived purely from
//! live [`TurnSimulator`] entities, paths, stats, skill target metadata, and compiled
//! `ConfigAbility` definitions.

use crate::beam::{ActionFlip, HoldRule, SolverPriors, UltDecision};
use crate::freerun::RolloutMetrics;
use crate::solver::break_team::BreakProfile;
use crate::solver::dot_team::DotProfile;
use crate::solver::elation_team::ElationProfile;
use crate::solver::remembrance_team::RemembranceProfile;
use hsr_kernel::simulator::TurnSimulator;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchetypeKind {
    Break,
    Elation,
    Remembrance,
    Dot,
}

impl ArchetypeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Break => "Break",
            Self::Elation => "Elation",
            Self::Remembrance => "Remembrance",
            Self::Dot => "DoT",
        }
    }
}

/// Compact read-only snapshot of a Beam search node passed to [`ArchetypeProfile::dedup_frontier_key`].
#[allow(dead_code)]
pub struct BeamNodeView<'a> {
    pub sim: &'a TurnSimulator,
    pub decisions: &'a [UltDecision],
    pub turn_flips: &'a [ActionFlip],
    pub last_was_hold: bool,
    pub last_was_turn_flip: bool,
    pub turns_taken: usize,
    pub player_turn_idx: usize,
}

/// Frontier deduplication key used during Beam pruning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrontierKey {
    pub victory: bool,
    pub av_cents: i64,
    pub w1_bucket: i64,
    pub dmg_hundreds: i64,
    pub ult_count: usize,
    /// Optional profile-specific discriminator (0 by default).
    pub extra_tag: u64,
}

/// Mechanics-driven team & stage signals extracted once from [`TurnSimulator`] (and optional
/// [`SolverPriors`]). Contains zero hardcoded character names.
#[derive(Debug, Clone, Default)]
pub struct TeamSignals {
    /// Controllable player avatars in formation order.
    pub team_actors: Vec<String>,
    /// Canonical path per controllable player avatar (e.g. `"destruction"`, `"remembrance"`, `"elation"`, `"nihility"`).
    pub actor_paths: FxHashMap<String, String>,
    /// Base Break Effect stat per controllable player avatar.
    pub actor_break_effect: FxHashMap<String, f64>,
    /// Controllable player avatars scaling with Break / SuperBreak / Exo-Toughness.
    pub break_dps_actors: FxHashSet<String>,
    pub has_break_dps: bool,
    pub has_super_break: bool,
    pub has_exo_toughness: bool,
    /// Actors with self-advance-on-Ult equipment or abilities.
    pub self_aa_actors: FxHashSet<String>,
    /// Actors with team-wide advance-on-Ult equipment or abilities.
    pub team_aa_actors: FxHashSet<String>,
    /// True when Elation path / Aha (`StartElationTime`) / Punchline mechanics are present.
    pub has_elation_time: bool,
    /// Controllable player avatars participating in Elation mechanics.
    pub elation_actors: FxHashSet<String>,
    /// Per-actor overflow/echo point caps when exposed on entities (e.g. `elation_echo_point_max`).
    pub shared_resource_caps: FxHashMap<String, f64>,
    /// Controllable player avatars owning (or able to summon) Memosprites.
    pub memosprite_owners: FxHashSet<String>,
    pub has_memosprites: bool,
    /// Controllable player avatars whose Ultimate refills/activates team energy.
    pub team_energy_activators: FxHashSet<String>,
    /// Controllable player avatars whose abilities apply DoT debuffs.
    pub dot_appliers: FxHashSet<String>,
    /// Controllable player avatars whose abilities detonate / trigger DoTs immediately.
    pub dot_detonators: FxHashSet<String>,
    /// Controllable player avatars with a `FriendSelect` Skill or Ultimate.
    pub friend_select_supports: FxHashSet<String>,
    /// Controllable player avatars with a `FriendSelect` Ultimate specifically.
    pub friend_select_ult_actors: FxHashSet<String>,
    /// True when any enemy has `is_infinite_hp` (Pure Fiction / fixed-AV score-maximization mode).
    pub has_infinite_enemy: bool,
    /// True when the encounter has multiple waves.
    pub is_multi_wave: bool,
}

fn canon_path(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "warrior" | "destruction" | "毁灭" => "destruction".to_string(),
        "rogue" | "hunt" | "巡猎" => "hunt".to_string(),
        "mage" | "erudition" | "智识" => "erudition".to_string(),
        "shaman" | "harmony" | "同谐" => "harmony".to_string(),
        "warlock" | "nihility" | "虚无" => "nihility".to_string(),
        "knight" | "preservation" | "存护" => "preservation".to_string(),
        "priest" | "abundance" | "丰饶" => "abundance".to_string(),
        "memory" | "remembrance" | "记忆" => "remembrance".to_string(),
        "elation" | "joy" | "欢愉" => "elation".to_string(),
        other => other.to_string(),
    }
}

#[derive(Default)]
struct AbilityMechanicFlags {
    has_super_break: bool,
    has_exo_toughness: bool,
    has_create_servant: bool,
    has_elation: bool,
    has_dot_apply: bool,
    has_dot_detonate: bool,
    has_team_energy_refill: bool,
    has_team_aa: bool,
    has_self_aa: bool,
}

fn json_field_str(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => Some(s.as_str()),
        Value::Object(m) => m
            .get("Value")
            .and_then(Value::as_str)
            .or_else(|| m.get("Alias").and_then(Value::as_str)),
        _ => None,
    }
}

fn scan_value_for_mechanics(
    v: &Value,
    flags: &mut AbilityMechanicFlags,
    pending_abilities: &mut Vec<String>,
    pending_templates: &mut Vec<String>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    match v {
        Value::Array(arr) => {
            for item in arr {
                scan_value_for_mechanics(item, flags, pending_abilities, pending_templates, depth + 1);
            }
        }
        Value::Object(map) => {
            if let Some(t) = map.get("$type").and_then(Value::as_str) {
                match t {
                    "RPG.GameCore.TriggerAbility" => {
                        if let Some(aname) = map.get("AbilityName").and_then(json_field_str) {
                            let low = aname.to_ascii_lowercase();
                            if !low.contains("camera") && !low.contains("cutin") {
                                pending_abilities.push(aname.to_string());
                            }
                        }
                    }
                    "RPG.GameCore.IncludeTaskListTemplate" => {
                        if let Some(tname) = map.get("Name").and_then(json_field_str) {
                            pending_templates.push(tname.to_string());
                        }
                    }
                    "RPG.GameCore.TriggerSuperBreak" | "RPG.GameCore.SuperBreakDamage" => {
                        flags.has_super_break = true;
                    }
                    "RPG.GameCore.AddRedStance" | "RPG.GameCore.ModifyRedStance" => {
                        flags.has_exo_toughness = true;
                    }
                    "RPG.GameCore.CreateServant" => {
                        flags.has_create_servant = true;
                    }
                    "RPG.GameCore.StartElationTime"
                    | "RPG.GameCore.ModifyElationPoint"
                    | "RPG.GameCore.AddElationEchoPoint" => {
                        flags.has_elation = true;
                    }
                    "RPG.GameCore.TriggerDot"
                    | "RPG.GameCore.TriggerAllDot"
                    | "RPG.GameCore.DamageByDot" => {
                        flags.has_dot_detonate = true;
                    }
                    "RPG.GameCore.TriggerModifierCustomEvent" => {
                        if let Some(dk) = map.get("DynamicKey").and_then(json_field_str) {
                            let dkl = dk.to_ascii_lowercase();
                            if dkl.contains("dot_trigger") || dkl.contains("triggerdot") {
                                flags.has_dot_detonate = true;
                            }
                        }
                    }
                    "RPG.GameCore.ByContainBehaviorFlag" => {
                        if let Some(flag) = map.get("Flag").and_then(json_field_str) {
                            if flag.to_ascii_lowercase().starts_with("stat_dot") {
                                flags.has_dot_apply = true;
                            }
                        }
                    }
                    "RPG.GameCore.DamageByAttackProperty" => {
                        if let Some(ft) = map.get("FormulaType").and_then(json_field_str) {
                            if ft.contains("SuperBreak") {
                                flags.has_super_break = true;
                            } else if ft.contains("Elation") {
                                flags.has_elation = true;
                            } else if ft.contains("Dot") {
                                flags.has_dot_detonate = true;
                            }
                        }
                    }
                    "RPG.GameCore.AddModifier" => {
                        if let Some(mname) = map.get("ModifierName").and_then(json_field_str) {
                            let ml = mname.to_ascii_lowercase();
                            if ml.contains("dot")
                                || ml.contains("shock")
                                || ml.contains("bleed")
                                || ml.contains("burn")
                                || ml.contains("windsheer")
                                || ml.contains("arcana")
                            {
                                flags.has_dot_apply = true;
                            }
                            if ml.contains("redstance") || ml.contains("exotough") {
                                flags.has_exo_toughness = true;
                            }
                            if ml.contains("superbreak") {
                                flags.has_super_break = true;
                            }
                        }
                    }
                    "RPG.GameCore.ModifySPNew" | "RPG.GameCore.ModifySP" => {
                        let target_is_team = map
                            .get("TargetType")
                            .and_then(json_field_str)
                            .is_some_and(|tt| {
                                let ttl = tt.to_ascii_lowercase();
                                ttl.contains("allteam") || ttl.contains("otherteam")
                            });
                        if target_is_team {
                            flags.has_team_energy_refill = true;
                        }
                    }
                    "RPG.GameCore.ModifyActionDelay" => {
                        if let Some(tt) = map.get("TargetType").and_then(json_field_str) {
                            let ttl = tt.to_ascii_lowercase();
                            if ttl.contains("allteam") || ttl.contains("otherteam") {
                                flags.has_team_aa = true;
                            } else if ttl == "caster" {
                                flags.has_self_aa = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            for val in map.values() {
                scan_value_for_mechanics(val, flags, pending_abilities, pending_templates, depth + 1);
            }
        }
        _ => {}
    }
}

fn scan_ability_name(
    sim: &TurnSimulator,
    ability_name: &str,
    flags: &mut AbilityMechanicFlags,
    visited: &mut FxHashSet<String>,
) {
    let mut visited_templates = FxHashSet::default();
    scan_ability_name_inner(sim, ability_name, flags, visited, &mut visited_templates, 0);
}

fn scan_ability_name_inner(
    sim: &TurnSimulator,
    ability_name: &str,
    flags: &mut AbilityMechanicFlags,
    visited: &mut FxHashSet<String>,
    visited_templates: &mut FxHashSet<String>,
    hop_depth: usize,
) {
    if ability_name.is_empty()
        || hop_depth > 4
        || visited.len() >= 32
        || !visited.insert(ability_name.to_string())
    {
        return;
    }
    let Some(ab) = sim.world.bundle.abilities.get(ability_name) else {
        return;
    };
    let mut pending_abilities = Vec::new();
    let mut pending_templates = Vec::new();
    for t in ab.on_start.iter() {
        scan_value_for_mechanics(t, flags, &mut pending_abilities, &mut pending_templates, 0);
    }
    for mdef in ab.modifiers.values() {
        for bf in &mdef.behavior_flags {
            let bl = bf.to_ascii_lowercase();
            if bl.starts_with("stat_dot")
                || bl == "dot"
                || bl.contains("shock")
                || bl.contains("bleed")
                || bl.contains("burn")
                || bl.contains("windsheer")
            {
                flags.has_dot_apply = true;
            }
            if bl == "redstance" {
                flags.has_exo_toughness = true;
            }
        }
        for cbs in mdef.callbacks_by_event.values() {
            for cb in cbs {
                for t in cb.tasks.iter() {
                    scan_value_for_mechanics(
                        t,
                        flags,
                        &mut pending_abilities,
                        &mut pending_templates,
                        0,
                    );
                }
            }
        }
    }
    while let Some(tname) = pending_templates.pop() {
        if visited_templates.len() >= 24 || !visited_templates.insert(tname.clone()) {
            continue;
        }
        let tpl = ab
            .task_list_templates
            .get(&tname)
            .or_else(|| sim.world.bundle.global_templates.get(&tname));
        if let Some(tasks) = tpl {
            for t in tasks.iter() {
                scan_value_for_mechanics(
                    t,
                    flags,
                    &mut pending_abilities,
                    &mut pending_templates,
                    0,
                );
            }
        }
    }
    for next_ab in pending_abilities {
        scan_ability_name_inner(
            sim,
            &next_ab,
            flags,
            visited,
            visited_templates,
            hop_depth + 1,
        );
    }
}

impl TeamSignals {
    /// Extract purely data/mechanics-driven signals from `sim` (optionally enriched with
    /// equipment-level [`SolverPriors`]).
    pub fn from_sim(sim: &TurnSimulator, priors: Option<&SolverPriors>) -> Self {
        let mut sig = Self::default();
        sig.has_infinite_enemy = sim
            .world
            .entities
            .iter()
            .any(|e| e.is_enemy && e.is_infinite_hp);
        sig.is_multi_wave = sim.world.pending_wave_count > 0 || sim.world.current_wave > 1;

        if let Some(p) = priors {
            sig.self_aa_actors.extend(p.self_aa_on_ult_actors.iter().cloned());
            sig.team_aa_actors.extend(p.team_aa_on_ult_actors.iter().cloned());
        }

        // Track live memosprites and their masters first.
        for e in &sim.world.entities {
            if !e.is_enemy && e.is_memosprite {
                sig.has_memosprites = true;
                if let Some(ref master) = e.master_name {
                    sig.memosprite_owners.insert(master.clone());
                }
            }
        }
        if !sim.world.servant_blueprints.is_empty() {
            sig.has_memosprites = true;
        }
        // Only mark Elation active when a controllable team avatar actually uses Elation
        // mechanics (avoids false positives from stage/enemy battle-event blueprints).

        for e in &sim.world.entities {
            if e.is_enemy
                || e.is_memosprite
                || e.is_countdown
                || e.is_battle_event
                || e.is_stage_controller
                || e.is_departed
            {
                continue;
            }
            let name = e.name.clone();
            sig.team_actors.push(name.clone());

            let path = canon_path(&e.avatar_base_type);
            if !path.is_empty() {
                sig.actor_paths.insert(name.clone(), path.clone());
            }
            sig.actor_break_effect.insert(name.clone(), e.base_break_effect);

            if let Some(cap) = e.elation_echo_point_max {
                if cap > 0.0 {
                    sig.shared_resource_caps.insert(name.clone(), cap);
                    sig.has_elation_time = true;
                }
            }
            if path == "elation"
                || e.base_elation > 0.0
                || sim.world.entity_elation_skills.contains_key(&name)
            {
                sig.has_elation_time = true;
                sig.elation_actors.insert(name.clone());
            }
            if path == "remembrance" {
                sig.has_memosprites = true;
                sig.memosprite_owners.insert(name.clone());
            }

            // Inspect skill target metadata & compiled abilities for this avatar.
            let mut flags = AbilityMechanicFlags::default();
            let mut visited: FxHashSet<String> = FxHashSet::default();
            if let Some(ss) = sim.skill_sets.get(&name) {
                let has_fs = ss.skill_target_infos.values().any(|ti| {
                    ti.get("TargetType").and_then(Value::as_str) == Some("FriendSelect")
                });
                if has_fs {
                    sig.friend_select_supports.insert(name.clone());
                }
                let ult_sk_key = sim
                    .world
                    .control_skill_mapping
                    .get(&(name.clone(), "ControlSkill03".to_string()))
                    .map(String::as_str)
                    .unwrap_or("Skill03");
                if !ss.ult_ability.is_empty()
                    && ss
                        .skill_target_infos
                        .get(ult_sk_key)
                        .and_then(|ti| ti.get("TargetType"))
                        .and_then(Value::as_str)
                        == Some("FriendSelect")
                {
                    sig.friend_select_ult_actors.insert(name.clone());
                }

                for ab_name in [
                    ss.basic_ability.as_str(),
                    ss.skill_ability.as_str(),
                    ss.ult_ability.as_str(),
                    ss.talent_ability.as_str(),
                    ss.technique_ability.as_str(),
                ] {
                    scan_ability_name(sim, ab_name, &mut flags, &mut visited);
                }
                for ab_name in ss.skill_abilities_by_key.values() {
                    scan_ability_name(sim, ab_name, &mut flags, &mut visited);
                }

                // Specifically check Ult ability for team-wide energy activation / team AA.
                let mut ult_flags = AbilityMechanicFlags::default();
                let mut ult_visited = FxHashSet::default();
                scan_ability_name(sim, &ss.ult_ability, &mut ult_flags, &mut ult_visited);
                if ult_flags.has_team_energy_refill {
                    sig.team_energy_activators.insert(name.clone());
                }
                if ult_flags.has_team_aa {
                    sig.team_aa_actors.insert(name.clone());
                }
                if ult_flags.has_self_aa {
                    sig.self_aa_actors.insert(name.clone());
                }
            }

            // Also scan active modifiers owned by this actor (captures passive/relic/LC/eidolon abilities).
            let uids = sim.world.modifier_engine.owner_modifier_uids_slice(&name, None);
            if !uids.is_empty() {
                for &uid in uids {
                    if let Some(m) = sim.world.modifier_engine.get_modifier(uid) {
                        if !m.ability_name.is_empty() {
                            scan_ability_name(sim, &m.ability_name, &mut flags, &mut visited);
                        }
                    }
                }
            }

            if flags.has_super_break {
                sig.has_super_break = true;
            }
            if flags.has_exo_toughness {
                sig.has_exo_toughness = true;
            }
            if flags.has_create_servant {
                sig.has_memosprites = true;
                sig.memosprite_owners.insert(name.clone());
            }
            if flags.has_elation {
                sig.has_elation_time = true;
                sig.elation_actors.insert(name.clone());
            }
            if flags.has_dot_apply {
                sig.dot_appliers.insert(name.clone());
            }
            if flags.has_dot_detonate {
                sig.dot_detonators.insert(name.clone());
            }
            if e.base_break_effect >= 1.2 || flags.has_super_break {
                sig.break_dps_actors.insert(name.clone());
                sig.has_break_dps = true;
            }
        }

        // Global fallback scan of bundle abilities for exo-toughness / super-break / elation
        // (catches passive abilities registered outside `skill_sets`, e.g. trace/LC/eidolon passives).
        if !sig.has_super_break || !sig.has_exo_toughness {
            for ab_name in sim.world.bundle.abilities.keys() {
                let low = ab_name.to_ascii_lowercase();
                if low.contains("superbreak") {
                    sig.has_super_break = true;
                }
                if low.contains("redstance") || low.contains("exotough") {
                    sig.has_exo_toughness = true;
                }
            }
        }
        if sig.has_super_break || sig.has_exo_toughness {
            sig.has_break_dps = true;
        }

        sig
    }
}

/// Composable archetype-specific solver hooks.
///
/// Every method has a sensible no-op / pass-through default so each specialist only overrides
/// the hooks relevant to its combat mechanics.
pub trait ArchetypeProfile: Send + Sync {
    fn kind(&self) -> ArchetypeKind;

    /// Extra `(HoldRule, Option<pending_ult_target>)` candidates to explore at Ult-ready windows
    /// (both inside Beam Search and in post-Beam `collect_ult_delay_jobs`).
    fn priority_hold_rules(
        &self,
        _sim: &TurnSimulator,
        _actor: &str,
        _upcoming: &[String],
        _signals: &TeamSignals,
    ) -> Vec<(HoldRule, Option<String>)> {
        Vec::new()
    }

    /// Reorder ready ultimates at the same AV (e.g., buff/debuff/DoT-applier before burst/detonator).
    fn order_ready_ults(
        &self,
        _sim: &TurnSimulator,
        _ready: &mut Vec<String>,
        _signals: &TeamSignals,
    ) {
    }

    /// Additive priority bias for Phase 1 policy grid ordering & diverse seed selection.
    /// Higher score = explored earlier / preferred as a diverse seed.
    fn seed_bias(&self, _policies: &[(String, String)], _signals: &TeamSignals) -> i32 {
        0
    }

    /// Returns `true` if `actor`'s current turn is a same-AV multi-press micro-step
    /// where E/A branching should be suppressed.
    fn is_micro_step(&self, _sim: &TurnSimulator, _actor: &str, _signals: &TeamSignals) -> bool {
        false
    }

    /// Reorder or filter `FriendSelect` ally target candidates for `actor` (`is_ult` distinguishes
    /// Ultimate vs Skill targeting).
    fn ally_target_candidates(
        &self,
        _sim: &TurnSimulator,
        _actor: &str,
        _is_ult: bool,
        base: Vec<String>,
        _signals: &TeamSignals,
    ) -> Vec<String> {
        base
    }

    /// Customize the Beam frontier deduplication key (e.g. collapsing identical-AV `NextTurn`
    /// hold clones so they don't flood the frontier).
    fn dedup_frontier_key(
        &self,
        _node: &BeamNodeView<'_>,
        _metrics: &RolloutMetrics,
        base: FrontierKey,
        _signals: &TeamSignals,
    ) -> FrontierKey {
        base
    }

    /// Optional tie-break bonus (higher is better) applied only when primary rollout metrics tie.
    fn score_tie_break(
        &self,
        _sim: &TurnSimulator,
        _metrics: &RolloutMetrics,
        _signals: &TeamSignals,
    ) -> f64 {
        0.0
    }

    /// Adaptive SP preference for `actor` at a decision window:
    /// positive = prefer Skill (E), negative = prefer Basic (A), 0 = neutral.
    fn adaptive_sp_bias(
        &self,
        _sim: &TurnSimulator,
        _actor: &str,
        _signals: &TeamSignals,
    ) -> i32 {
        0
    }

    /// Optional extra `(first_actor, second_actor)` LNS Ult-delay pair priorities for
    /// post-Beam `refine_ult_delays` when single-step holds plateau.
    fn extra_lns_pairs(
        &self,
        _sim: &TurnSimulator,
        _signals: &TeamSignals,
    ) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// Composes zero or more active [`ArchetypeProfile`] instances alongside [`TeamSignals`].
#[derive(Default)]
pub struct CompositeProfile {
    pub signals: TeamSignals,
    pub profiles: Vec<Box<dyn ArchetypeProfile>>,
}

impl fmt::Debug for CompositeProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kinds: Vec<ArchetypeKind> = self.profiles.iter().map(|p| p.kind()).collect();
        f.debug_struct("CompositeProfile")
            .field("active_archetypes", &kinds)
            .field("has_infinite_enemy", &self.signals.has_infinite_enemy)
            .field("is_multi_wave", &self.signals.is_multi_wave)
            .finish()
    }
}

impl CompositeProfile {
    #[allow(dead_code)]
    pub fn active_kinds(&self) -> Vec<ArchetypeKind> {
        self.profiles.iter().map(|p| p.kind()).collect()
    }

    pub fn describe(&self) -> String {
        if self.profiles.is_empty() {
            return "Generic".to_string();
        }
        self.profiles
            .iter()
            .map(|p| p.kind().label())
            .collect::<Vec<_>>()
            .join("+")
    }

    pub fn priority_hold_rules(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        upcoming: &[String],
    ) -> Vec<(HoldRule, Option<String>)> {
        let mut out = Vec::new();
        for p in &self.profiles {
            for item in p.priority_hold_rules(sim, actor, upcoming, &self.signals) {
                if !out.contains(&item) {
                    out.push(item);
                }
            }
        }
        out
    }

    pub fn order_ready_ults(&self, sim: &TurnSimulator, ready: &mut Vec<String>) {
        if ready.len() <= 1 {
            return;
        }
        for p in &self.profiles {
            p.order_ready_ults(sim, ready, &self.signals);
        }
    }

    pub fn seed_bias(&self, policies: &[(String, String)]) -> i32 {
        self.profiles
            .iter()
            .map(|p| p.seed_bias(policies, &self.signals))
            .sum()
    }

    pub fn is_micro_step(&self, sim: &TurnSimulator, actor: &str) -> bool {
        // Generic base check: if the entity currently has an active hold-turn / multi-press
        // skill override registered by the VM, treat as micro-step when already acted at same AV.
        self.profiles
            .iter()
            .any(|p| p.is_micro_step(sim, actor, &self.signals))
    }

    pub fn ally_target_candidates(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        is_ult: bool,
        mut base: Vec<String>,
    ) -> Vec<String> {
        for p in &self.profiles {
            base = p.ally_target_candidates(sim, actor, is_ult, base, &self.signals);
        }
        base
    }

    pub fn dedup_frontier_key(
        &self,
        node: &BeamNodeView<'_>,
        metrics: &RolloutMetrics,
        mut base: FrontierKey,
    ) -> FrontierKey {
        for p in &self.profiles {
            base = p.dedup_frontier_key(node, metrics, base, &self.signals);
        }
        base
    }

    pub fn score_tie_break(&self, sim: &TurnSimulator, metrics: &RolloutMetrics) -> f64 {
        self.profiles
            .iter()
            .map(|p| p.score_tie_break(sim, metrics, &self.signals))
            .sum()
    }

    #[allow(dead_code)]
    pub fn adaptive_sp_bias(&self, sim: &TurnSimulator, actor: &str) -> i32 {
        self.profiles
            .iter()
            .map(|p| p.adaptive_sp_bias(sim, actor, &self.signals))
            .sum()
    }

    pub fn extra_lns_pairs(&self, sim: &TurnSimulator) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for p in &self.profiles {
            for pair in p.extra_lns_pairs(sim, &self.signals) {
                if !out.contains(&pair) {
                    out.push(pair);
                }
            }
        }
        out
    }
}

/// Detect all active archetype profiles from a live [`TurnSimulator`].
#[allow(dead_code)]
pub fn detect_profiles(sim: &TurnSimulator) -> CompositeProfile {
    detect_profiles_with_priors(sim, None)
}

/// Detect all active archetype profiles from a live [`TurnSimulator`] and optional [`SolverPriors`].
pub fn detect_profiles_with_priors(
    sim: &TurnSimulator,
    priors: Option<&SolverPriors>,
) -> CompositeProfile {
    let signals = TeamSignals::from_sim(sim, priors);
    let mut profiles: Vec<Box<dyn ArchetypeProfile>> = Vec::new();

    if signals.has_break_dps || signals.has_super_break || signals.has_exo_toughness {
        profiles.push(Box::new(BreakProfile));
    }
    if signals.has_elation_time || !signals.elation_actors.is_empty() {
        profiles.push(Box::new(ElationProfile));
    }
    if signals.has_memosprites || !signals.memosprite_owners.is_empty() {
        profiles.push(Box::new(RemembranceProfile));
    }
    if !signals.dot_detonators.is_empty() || signals.dot_appliers.len() >= 2 {
        profiles.push(Box::new(DotProfile));
    }

    CompositeProfile { signals, profiles }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hsr_kernel::entity::Entity;
    use hsr_kernel::simulator::ActorSkillSet;
    use hsr_kernel::vm::executor::{BattleEventBlueprint, ElationSkillSpec};
    use hsr_kernel::vm::ir::AbilityDef;
    use serde_json::json;
    use std::sync::Arc;

    fn mk_avatar(id: u32, name: &str, path: &str) -> Entity {
        let mut e = Entity::new(hsr_kernel::entity::EntityId(id), name, 100.0, 1000.0, false);
        e.avatar_base_type = path.to_string();
        e
    }

    fn mk_skill_set() -> ActorSkillSet {
        ActorSkillSet {
            basic_ability: String::new(),
            basic_sp_delta: 1,
            skill_ability: String::new(),
            skill_sp_delta: -1,
            ult_ability: String::new(),
            talent_ability: String::new(),
            technique_ability: String::new(),
            enemy_skills: Vec::new(),
            skill_abilities_by_key: FxHashMap::default(),
            skill_sp_bases: FxHashMap::default(),
            skill_sp_needs: FxHashMap::default(),
            skill_target_infos: FxHashMap::default(),
            skill_usable_conditions: FxHashMap::default(),
            skill_child_lists: FxHashMap::default(),
            skill_ids_by_key: FxHashMap::default(),
            damaging_skill_keys: Default::default(),
        }
    }

    #[test]
    fn test_scan_object_encoded_dot_energy_and_aa_fields() {
        let mut sim = TurnSimulator::default();
        sim.world.entities.push(mk_avatar(1, "Det", "Nihility"));
        sim.world.entities.push(mk_avatar(2, "App", "Nihility"));
        sim.world.entities.push(mk_avatar(3, "Bat", "Abundance"));

        let bundle = Arc::make_mut(&mut sim.world.bundle);
        bundle.abilities.insert(
            "Det_S".to_string(),
            AbilityDef {
                name: "Det_S".to_string(),
                on_start: Arc::from(vec![
                    json!({
                        "$type": "RPG.GameCore.ByContainBehaviorFlag",
                        "Flag": "STAT_DOT"
                    }),
                    json!({
                        "$type": "RPG.GameCore.TriggerModifierCustomEvent",
                        "DynamicKey": "DOT_TriggerRatio"
                    }),
                ]),
                ..Default::default()
            },
        );
        bundle.abilities.insert(
            "App_U".to_string(),
            AbilityDef {
                name: "App_U".to_string(),
                on_start: Arc::from(vec![json!({
                    "$type": "RPG.GameCore.AddModifier",
                    "ModifierName": { "Value": "MCommon_DOT_Electric" }
                })]),
                ..Default::default()
            },
        );
        bundle.abilities.insert(
            "Bat_U".to_string(),
            AbilityDef {
                name: "Bat_U".to_string(),
                on_start: Arc::from(vec![
                    json!({
                        "$type": "RPG.GameCore.ModifySPNew",
                        "TargetType": {
                            "$type": "RPG.GameCore.TargetAlias",
                            "Alias": "AllTeammateOnlyAddSPOnceForServant"
                        }
                    }),
                    json!({
                        "$type": "RPG.GameCore.ModifyActionDelay",
                        "TargetType": {
                            "$type": "RPG.GameCore.TargetAlias",
                            "Alias": "AllTeamMember"
                        }
                    }),
                ]),
                ..Default::default()
            },
        );

        let mut det_ss = mk_skill_set();
        det_ss.skill_ability = "Det_S".to_string();
        sim.skill_sets.insert("Det".to_string(), det_ss);
        let mut app_ss = mk_skill_set();
        app_ss.ult_ability = "App_U".to_string();
        sim.skill_sets.insert("App".to_string(), app_ss);
        let mut bat_ss = mk_skill_set();
        bat_ss.ult_ability = "Bat_U".to_string();
        sim.skill_sets.insert("Bat".to_string(), bat_ss);

        // Non-team battle_event_blueprint with elation_skills must NOT false-positive Elation.
        let bp = BattleEventBlueprint {
            event_id: 999,
            event_sub_type: String::new(),
            team: "TeamDark".to_string(),
            level: 80,
            base_speed: 100.0,
            base_atk: 1000.0,
            max_hp: 1000.0,
            max_sp: 0.0,
            element: String::new(),
            have_action_delay: false,
            ability_list: Vec::new(),
            passive_start_abilities: Vec::new(),
            initial_dynamics: FxHashMap::default(),
            skills: FxHashMap::default(),
            skill_list: Vec::new(),
            skill_tags: FxHashMap::default(),
            elation_skills: vec![ElationSkillSpec {
                sk_name: "EnemyJoy".to_string(),
                entry_ability: String::new(),
                skill_id: 1,
                sp_base: 0.0,
                attack_type: String::new(),
                priority: 0,
                target_type: String::new(),
                has_static_8_1: false,
            }],
            default_skill_key: String::new(),
        };
        sim.world.battle_event_blueprints.insert(999, bp);

        let profile = detect_profiles(&sim);
        assert!(profile.signals.dot_detonators.contains("Det"));
        assert!(profile.signals.dot_appliers.contains("Det"));
        assert!(profile.signals.dot_appliers.contains("App"));
        assert!(profile.signals.team_energy_activators.contains("Bat"));
        assert!(profile.signals.team_aa_actors.contains("Bat"));
        assert!(!profile.signals.has_elation_time);
        assert_eq!(profile.active_kinds(), vec![ArchetypeKind::Dot]);
    }

    #[test]
    fn test_real_elation_avatar_still_detected() {
        let mut sim = TurnSimulator::default();
        sim.world.entities.push(mk_avatar(1, "JoyUnit", "Elation"));
        let profile = detect_profiles(&sim);
        assert!(profile.signals.has_elation_time);
        assert!(profile.signals.elation_actors.contains("JoyUnit"));
        assert_eq!(profile.active_kinds(), vec![ArchetypeKind::Elation]);
    }

    #[test]
    fn test_scan_follows_trigger_ability_phase01_to_phase02_and_templates() {
        let mut sim = TurnSimulator::default();
        sim.world.entities.push(mk_avatar(1, "Det", "Nihility"));
        sim.world.entities.push(mk_avatar(2, "Bat", "Abundance"));

        let bundle = Arc::make_mut(&mut sim.world.bundle);
        bundle.abilities.insert(
            "Det_Skill_Phase01".to_string(),
            AbilityDef {
                name: "Det_Skill_Phase01".to_string(),
                on_start: Arc::from(vec![
                    json!({
                        "$type": "RPG.GameCore.TriggerAbility",
                        "AbilityName": { "Value": "Det_Skill_Phase02" }
                    }),
                    json!({
                        "$type": "RPG.GameCore.TriggerAbility",
                        "AbilityName": { "Value": "Det_Skill_Camera" }
                    }),
                ]),
                ..Default::default()
            },
        );
        bundle.abilities.insert(
            "Det_Skill_Phase02".to_string(),
            AbilityDef {
                name: "Det_Skill_Phase02".to_string(),
                on_start: Arc::from(vec![json!({
                    "$type": "RPG.GameCore.IncludeTaskListTemplate",
                    "Name": "DotDetonateTpl"
                })]),
                ..Default::default()
            },
        );
        bundle.global_templates.insert(
            "DotDetonateTpl".to_string(),
            Arc::from(vec![json!({
                "$type": "RPG.GameCore.TriggerModifierCustomEvent",
                "DynamicKey": "DOT_TriggerRatio"
            })]),
        );
        bundle.abilities.insert(
            "Bat_Ult_Phase01".to_string(),
            AbilityDef {
                name: "Bat_Ult_Phase01".to_string(),
                on_start: Arc::from(vec![json!({
                    "$type": "RPG.GameCore.TriggerAbility",
                    "AbilityName": "Bat_Ult_Phase02"
                })]),
                ..Default::default()
            },
        );
        bundle.abilities.insert(
            "Bat_Ult_Phase02".to_string(),
            AbilityDef {
                name: "Bat_Ult_Phase02".to_string(),
                on_start: Arc::from(vec![
                    json!({
                        "$type": "RPG.GameCore.ModifySPNew",
                        "TargetType": {
                            "$type": "RPG.GameCore.TargetAlias",
                            "Alias": "AllTeammateOnlyAddSPOnceForServant"
                        }
                    }),
                    json!({
                        "$type": "RPG.GameCore.ModifyActionDelay",
                        "TargetType": {
                            "$type": "RPG.GameCore.TargetAlias",
                            "Alias": "AllTeamMember"
                        }
                    }),
                ]),
                ..Default::default()
            },
        );

        let mut det_ss = mk_skill_set();
        det_ss.skill_ability = "Det_Skill_Phase01".to_string();
        sim.skill_sets.insert("Det".to_string(), det_ss);
        let mut bat_ss = mk_skill_set();
        bat_ss.ult_ability = "Bat_Ult_Phase01".to_string();
        sim.skill_sets.insert("Bat".to_string(), bat_ss);

        let profile = detect_profiles(&sim);
        assert!(profile.signals.dot_detonators.contains("Det"));
        assert!(profile.signals.team_energy_activators.contains("Bat"));
        assert!(profile.signals.team_aa_actors.contains("Bat"));
        assert_eq!(profile.active_kinds(), vec![ArchetypeKind::Dot]);
    }
}
