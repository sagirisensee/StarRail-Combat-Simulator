#![allow(unused_imports)]
use crate::damage::{calculate_damage, CritMode, DamageBreakdown, DamageInput};
use crate::entity::{Entity, EntityId};
use crate::expr::{dotnet_hash, eval_compiled_expr};
use crate::priority_table::{ActionKind, ActionScheduleCategory, DamageType};
use crate::scheduler::ActionScheduler;
use crate::sp::SkillPointManager;
use crate::status::{StatType, StatusCategory, StatusManager, StatusTagMask};
use crate::vm::executor::{
    resolve_custom_str, AvatarChangeBlueprint, BattleEventBlueprint, BattleEventSkillMeta,
    BattleWorld, CommonSkillDef, DamageEventRecord, ElationSkillSpec, PendingAfterAttack,
    PendingElationEchoAdd, PendingElationStart, PendingElationUnit, PendingInsertAbility,
    PendingInsertAction, ServantBlueprint, SkillPropertyOverride, SummonMonsterBlueprint,
};
use crate::vm::ir::{
    parse_hash_from_value, parse_postfix_expr, CompiledAbilityBundle, DynamicFloatSpec,
};
use crate::vm::modifier_engine::{
    convert_property_pair, element_penetrate_prop, is_max_hp_affecting_prop, AddModifierParams,
    ModifierEngine,
};
use crate::vm::predicates::{
    compare_values, eval_predicate, normalize_element, str_val, PredicateWorld,
};
use crate::vm::target_alias::{
    resolve_target_type, ExecutionContext, TargetEntityView, TargetWorld,
};
use std::cell::RefCell;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct ReplayOracleState {
    /// Optional V2 GT crit oracle queues keyed by `(round(av * 100), attacker_base)` -> `Vec<(is_crit, ability_name, target_name)>`.
    pub crit_oracle_queues: FxHashMap<(i64, String), Vec<(bool, String, String)>>,
    /// Optional V2 GT random-retarget / bounce oracle: `(av, caster_name, target_name, servant_only, used)`.
    pub enemy_retarget_oracle: RefCell<Vec<(f64, String, String, bool, bool)>>,
    /// Observed targets of follow-ups bound to an entity marked by an earlier
    /// random retarget (e.g. a passive's marked insert), keyed by acting caster.
    pub bound_followup_retarget_oracle: RefCell<Vec<(f64, String, String, bool, bool)>>,
    /// Optional V2 GT BattleEvent (Aha / neutral) retarget oracle: `(av, target_name, used)`.
    pub battle_event_retarget_oracle: RefCell<Vec<(f64, String, bool)>>,
    /// Optional V2 GT modifier-add retarget oracle: `(av, caster_name, owner_name, mod_name, used)`.
    pub mod_add_retarget_oracle: RefCell<Vec<(f64, String, String, String, bool)>>,
    /// Optional V2 GT ally retarget picks `(av, caster_uid, target_avatar_uid, used)`.
    pub ally_retarget_oracle: RefCell<Vec<(f64, i32, i32, bool)>>,
    pub ally_retarget_enemy_uids: FxHashSet<i32>,
    /// Optional V2 GT enemy death order for `Retarget(ByRandom)` without `MaxNumber`: `(av, enemy_name)`.
    pub enemy_death_order_oracle: Vec<(f64, String)>,
    /// Optional V2 GT enemy target plan mirrored from TurnSimulator for enemy `Retarget(ByRandom)`.
    pub enemy_target_plan: Vec<(f64, String, Vec<Vec<String>>)>,
    pub current_enemy_sub_idx: usize,
    pub current_enemy_plan_idx: Option<usize>,
    pub current_enemy_skill_has_damage: bool,
    /// Active Aha (BattleEvent 70001) Skill41 bounce replay state.
    pub aha_active: bool,
    pub aha_be_name: String,
    pub aha_bounces: Vec<(String, String, bool)>,
    pub aha_bounce_cursor: usize,
    pub aha_current_bounce: RefCell<Option<(String, String, bool)>>,
    /// Optional V2 GT RandomConfig draw oracle: `(av, caster_uid, branch, used)`.
    pub random_config_oracle: RefCell<Vec<(f64, i32, usize, bool)>>,
    /// Optional V2 GT ByRandomChance trigger oracle: `(av, caster_uid, used)`.
    pub random_chance_oracle_enabled: bool,
    pub random_chance_oracle: RefCell<Vec<(f64, i32, bool)>>,
    /// Optional V2 GT modifier-keyed ByRandomChance oracle: `(av, caster_uid, mod_name, outcome, used)`.
    pub random_chance_mod_oracle: RefCell<Vec<(f64, i32, String, bool, bool)>>,
    /// Enemy entity name -> V2 log entity UID mapping for oracle resolution.
    pub enemy_uid_by_name: FxHashMap<String, i32>,
    /// Optional V2 GT modifier truth stream for `AddModifier` / `ByRandomChance` / `RandomConfig`.
    pub v2_modifier_oracle_enabled: bool,
    pub v2_modifier_oracle_events: Vec<(f64, String, String, String, bool)>,
    /// Full V2 modifier timeline `(av, is_resist, caster, owner, mod_name, layer, flags, used)`.
    pub v2_modifier_timeline: RefCell<Vec<(f64, bool, String, String, String, i32, Vec<String>, bool)>>,
    /// AVs where V2 log observed an enemy action advance (used to disambiguate unobservable RandomConfig branches).
    pub v2_enemy_advance_avs: Vec<f64>,
    pub v2_enemy_spawns: Vec<(f64, i32, String)>,
    pub used_v2_spawn_indices: FxHashSet<usize>,
    /// Optional replay oracle: `(av, maze_buff_id)` pairs confirmed as LightSelection.
    pub card_buff_confirmed_light: Vec<(f64, i64)>,
    /// Optional replay oracle: `(av, maze_buff_id)` pairs observed as DarkSelection (eliminates matching group).
    pub card_buff_observed_dark: Vec<(f64, i64)>,
    /// Optional replay oracle: `(av, target_uid, delay_av_delta, used)` for `ByRandomChance` + `ModifyActionDelay` branches.
    pub enemy_action_delay_deltas: Vec<(f64, i32, f64, bool)>,
}

impl Default for ReplayOracleState {
    fn default() -> Self {
        Self {
            crit_oracle_queues: FxHashMap::default(),
            enemy_retarget_oracle: RefCell::new(Vec::new()),
            bound_followup_retarget_oracle: RefCell::new(Vec::new()),
            battle_event_retarget_oracle: RefCell::new(Vec::new()),
            mod_add_retarget_oracle: RefCell::new(Vec::new()),
            ally_retarget_oracle: RefCell::new(Vec::new()),
            ally_retarget_enemy_uids: FxHashSet::default(),
            enemy_death_order_oracle: Vec::new(),
            enemy_target_plan: Vec::new(),
            current_enemy_sub_idx: 0,
            current_enemy_plan_idx: None,
            current_enemy_skill_has_damage: true,
            aha_active: false,
            aha_be_name: String::new(),
            aha_bounces: Vec::new(),
            aha_bounce_cursor: 0,
            aha_current_bounce: RefCell::new(None),
            random_config_oracle: RefCell::new(Vec::new()),
            random_chance_oracle_enabled: false,
            random_chance_oracle: RefCell::new(Vec::new()),
            random_chance_mod_oracle: RefCell::new(Vec::new()),
            enemy_uid_by_name: FxHashMap::default(),
            v2_modifier_oracle_enabled: false,
            v2_modifier_oracle_events: Vec::new(),
            v2_modifier_timeline: RefCell::new(Vec::new()),
            v2_enemy_advance_avs: Vec::new(),
            v2_enemy_spawns: Vec::new(),
            used_v2_spawn_indices: FxHashSet::default(),
            card_buff_confirmed_light: Vec::new(),
            card_buff_observed_dark: Vec::new(),
            enemy_action_delay_deltas: Vec::new(),
        }
    }
}

impl BattleWorld {
    pub fn has_enemy_retarget_oracle(&self) -> bool {
        self.oracle.aha_active
            || !self.oracle.enemy_retarget_oracle.borrow().is_empty()
            || !self.oracle.bound_followup_retarget_oracle.borrow().is_empty()
            || !self.oracle.battle_event_retarget_oracle.borrow().is_empty()
            || !self.oracle.mod_add_retarget_oracle.borrow().is_empty()
    }

    pub fn pick_mod_add_retarget_oracle(
        &self,
        caster_id: &str,
        candidates: &[String],
        want_mods: &[String],
    ) -> Option<String> {
        if candidates.is_empty() || want_mods.is_empty() {
            return None;
        }
        let cur_av = self.current_av;
        let mut caster_names: Vec<String> = vec![caster_id.to_string()];
        if let Some((base, suffix)) = caster_id.rsplit_once('_') {
            if !base.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                let b = base.to_string();
                if !caster_names.contains(&b) {
                    caster_names.push(b);
                }
            }
        }
        if let Some(e) = self.get_entity(caster_id) {
            if let Some(m) = &e.master_name {
                if !m.is_empty() && !caster_names.contains(m) {
                    caster_names.push(m.clone());
                }
            }
        }
        let mut oracle = self.oracle.mod_add_retarget_oracle.borrow_mut();
        for entry in oracle.iter_mut() {
            let (m_av, ref m_caster, ref m_owner, ref m_name, ref mut used) = *entry;
            if *used {
                continue;
            }
            if (cur_av - m_av).abs() <= 0.25
                && want_mods.iter().any(|w| w == m_name)
                && candidates.iter().any(|c| c == m_owner)
                && (m_caster.is_empty() || caster_names.iter().any(|cn| cn == m_caster))
            {
                *used = true;
                return Some(m_owner.clone());
            }
        }
        None
    }

    pub fn pick_ally_retarget_oracle(
        &self,
        caster_id: &str,
        candidates: &[String],
    ) -> Option<String> {
        if candidates.is_empty() {
            return None;
        }
        if self.oracle.aha_active && caster_id == self.oracle.aha_be_name {
            let mut cur_guard = self.oracle.aha_current_bounce.borrow_mut();
            if let Some((side, want, is_servant)) = cur_guard.as_ref() {
                if side == "light" {
                    let want = want.clone();
                    let is_servant = *is_servant;
                    *cur_guard = None;
                    drop(cur_guard);
                    if is_servant {
                        for cand in candidates {
                            if let Some(e) = self.get_entity(cand) {
                                if !e.is_memosprite {
                                    continue;
                                }
                                if e.master_name.as_deref() == Some(want.as_str()) {
                                    return Some(cand.clone());
                                }
                            }
                            if let Some(v) = self.entity_views.iter().find(|v| v.name == *cand) {
                                if v.is_memosprite
                                    && (v.master_name.as_deref() == Some(want.as_str())
                                        || v.summoner_name.as_deref() == Some(want.as_str()))
                                {
                                    return Some(cand.clone());
                                }
                            }
                        }
                        for cand in candidates {
                            if cand == &want {
                                return Some(cand.clone());
                            }
                        }
                    } else {
                        for cand in candidates {
                            if cand == &want
                                && !self.get_entity(cand).is_some_and(|e| e.is_memosprite)
                            {
                                return Some(cand.clone());
                            }
                        }
                    }
                }
            }
        }
        if candidates.len() > 1 {
            let mut oracle = self.oracle.ally_retarget_oracle.borrow_mut();
            if !oracle.is_empty() {
                let cur_av = self.current_av;
                let (caster_avatar_id, is_enemy_or_be) = self
                    .get_entity(caster_id)
                    .map(|e| {
                        if e.is_enemy || e.is_battle_event {
                            (0i32, true)
                        } else {
                            (e.avatar_id as i32, false)
                        }
                    })
                    .unwrap_or((0, false));
                let c_uid = self.oracle.enemy_uid_by_name.get(caster_id).copied().unwrap_or(0);
                for entry in oracle.iter_mut() {
                    let (p_av, p_cuid, p_auid, ref mut used) = *entry;
                    if *used || (cur_av - p_av).abs() > 0.25 {
                        continue;
                    }
                    let caster_ok = if caster_avatar_id > 0 {
                        p_cuid == caster_avatar_id
                    } else if is_enemy_or_be {
                        p_cuid == c_uid
                            || self.oracle.ally_retarget_enemy_uids.contains(&p_cuid)
                            || self.oracle.enemy_uid_by_name.values().any(|&v| v == p_cuid)
                    } else {
                        false
                    };
                    if !caster_ok {
                        continue;
                    }
                    for cand in candidates {
                        if self
                            .get_entity(cand)
                            .is_some_and(|e| e.avatar_id as i32 == p_auid)
                        {
                            *used = true;
                            return Some(cand.clone());
                        }
                    }
                }
            }
        }
        None
    }

    pub fn pick_random_config_oracle(&self, caster_id: &str, tlist_len: usize) -> Option<usize> {
        let caster_uid = if let Some(e) = self.get_entity(caster_id) {
            if e.is_enemy {
                self.oracle.enemy_uid_by_name.get(caster_id).copied().unwrap_or(0)
            } else {
                e.avatar_id as i32
            }
        } else {
            0
        };
        if caster_uid == 0 {
            return None;
        }
        let cur_av = self.current_av;
        let mut oracle = self.oracle.random_config_oracle.borrow_mut();
        for entry in oracle.iter_mut() {
            let (d_av, d_uid, d_branch, ref mut used) = *entry;
            if *used {
                continue;
            }
            if d_uid == caster_uid && (cur_av - d_av).abs() <= 0.25 && d_branch < tlist_len {
                *used = true;
                return Some(d_branch);
            }
        }
        None
    }

    /// Consume a matching `random_config_oracle` draw when a `PredicateTaskList` pity branch
    /// bypasses a `RandomConfig` in the skipped branch (mirrors Python `random_config_pity_skip_cb`).
    pub fn skip_random_config_oracle(&self, caster_id: &str, matched_idx: usize) {
        let caster_uid = if let Some(e) = self.get_entity(caster_id) {
            if e.is_enemy {
                self.oracle.enemy_uid_by_name.get(caster_id).copied().unwrap_or(0)
            } else {
                e.avatar_id as i32
            }
        } else {
            0
        };
        if caster_uid == 0 {
            return;
        }
        let cur_av = self.current_av;
        let mut oracle = self.oracle.random_config_oracle.borrow_mut();
        for entry in oracle.iter_mut() {
            let (d_av, d_uid, d_branch, ref mut used) = *entry;
            if *used {
                continue;
            }
            if d_uid == caster_uid && (cur_av - d_av).abs() <= 0.25 && d_branch == matched_idx {
                *used = true;
                return;
            }
        }
    }

    pub fn pick_enemy_retarget_oracle(
        &self,
        caster_id: &str,
        candidates: &[String],
    ) -> Option<String> {
        if candidates.is_empty() {
            return None;
        }
        if self.oracle.aha_active && caster_id == self.oracle.aha_be_name {
            let mut cur_guard = self.oracle.aha_current_bounce.borrow_mut();
            if let Some((side, want, _)) = cur_guard.as_ref() {
                if side == "dark" {
                    let want = want.clone();
                    *cur_guard = None;
                    drop(cur_guard);
                    if candidates.iter().any(|c| c == &want) {
                        return Some(want);
                    }
                }
            }
        }
        let cur_av = self.current_av;
        let mut caster_names: Vec<String> = vec![caster_id.to_string()];
        let mut is_caster_servant = false;
        let mut is_caster_be = false;
        if let Some(e) = self.get_entity(caster_id) {
            is_caster_servant = e.is_memosprite;
            is_caster_be = e.is_battle_event;
            if let Some(m) = &e.master_name {
                if !m.is_empty() && !caster_names.contains(m) {
                    caster_names.push(m.clone());
                }
            }
        }
        if let Some(v) = self.entity_views.iter().find(|v| v.name == caster_id) {
            if let Some(s) = &v.summoner_name {
                if !s.is_empty() && !caster_names.contains(s) {
                    caster_names.push(s.clone());
                }
            }
            if let Some(m) = &v.master_name {
                if !m.is_empty() && !caster_names.contains(m) {
                    caster_names.push(m.clone());
                }
            }
        }
        {
            let mut oracle = self.oracle.enemy_retarget_oracle.borrow_mut();
            for pass_used in [false, true] {
                for entry in oracle.iter_mut() {
                    let (p_av, ref c_name, ref v_name, servant_only, ref mut used) = *entry;
                    if *used != pass_used {
                        continue;
                    }
                    if servant_only && !is_caster_servant {
                        continue;
                    }
                    if (cur_av - p_av).abs() < 0.05
                        && caster_names.iter().any(|cn| cn == c_name)
                        && candidates.iter().any(|cand| cand == v_name)
                    {
                        if !pass_used {
                            *used = true;
                        }
                        return Some(v_name.clone());
                    }
                }
            }
        }
        if is_caster_be {
            let mut be_oracle = self.oracle.battle_event_retarget_oracle.borrow_mut();
            for entry in be_oracle.iter_mut() {
                let (h_av, ref v_name, ref mut used) = *entry;
                if *used {
                    continue;
                }
                if (cur_av - h_av).abs() < 0.05 && candidates.iter().any(|cand| cand == v_name) {
                    *used = true;
                    return Some(v_name.clone());
                }
            }
        }
        None
    }

    pub fn pick_bound_followup_retarget_oracle(
        &self,
        caster_id: &str,
        candidates: &[String],
    ) -> Option<String> {
        if candidates.is_empty() {
            return None;
        }
        let cur_av = self.current_av;
        let mut oracle = self.oracle.bound_followup_retarget_oracle.borrow_mut();
        for pass_used in [false, true] {
            for entry in oracle.iter_mut() {
                let (p_av, ref c_name, ref v_name, _servant_only, ref mut used) = *entry;
                if *used != pass_used {
                    continue;
                }
                if c_name == caster_id
                    && (cur_av - p_av).abs() < 0.05
                    && candidates.iter().any(|c| c == v_name)
                {
                    if !pass_used {
                        *used = true;
                    }
                    return Some(v_name.clone());
                }
            }
        }
        None
    }

    pub(crate) fn resist_matches_mods(&self, r_flags: &[String], hint_mods: &[String], ability_name: &str) -> bool {
        if r_flags.is_empty() {
            return true;
        }
        let base_ab = ability_name.split(':').next().unwrap_or(ability_name);
        for mn in hint_mods {
            if let Some(mdef) = self.bundle.lookup_modifier(mn, base_ab) {
                if !mdef.behavior_flags.is_empty() {
                    let r_sub_m = r_flags.iter().all(|f| mdef.behavior_flags.contains(f));
                    let m_sub_r = mdef.behavior_flags.iter().all(|f| r_flags.iter().any(|rf| rf == f));
                    if r_sub_m || m_sub_r {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(crate) fn consume_v2_mod_outcome(
        &self,
        caster_id: &str,
        target_id: &str,
        hint_mods: &[String],
        ability_name: &str,
    ) -> bool {
        let cur_av = self.current_av;
        let mut tl = self.oracle.v2_modifier_timeline.borrow_mut();
        if !tl.is_empty() {
            let mut matched_idx: Option<(usize, bool)> = None;
            for (i, entry) in tl.iter().enumerate() {
                let (m_av, is_resist, ref m_caster, ref m_owner, ref m_name, _m_layer, ref m_flags, used) = *entry;
                if used || (m_av - cur_av).abs() > 0.25 || m_owner != target_id {
                    continue;
                }
                if !m_caster.is_empty() && !caster_id.is_empty() && m_caster != caster_id {
                    continue;
                }
                if !is_resist && hint_mods.iter().any(|h| h == m_name) {
                    matched_idx = Some((i, true));
                    break;
                }
                if is_resist && self.resist_matches_mods(m_flags, hint_mods, ability_name) {
                    // When a caster applies multiple distinct modifiers with identical
                    // BehaviorFlags in the same action (e.g. Sub + Sub2), V2 logs can
                    // emit `OnModifierResist` for a sibling modifier before flushing
                    // `OnModifierAdd` for `hint_mods`. Only defer this resist if:
                    // (1) an unused success for `hint_mods` exists at the exact same AV
                    //     with no intervening same-flag success on `target_id`, AND
                    // (2) the same caster applied a different modifier with matching flags
                    //     to another target at the same AV that `target_id` did not receive.
                    let mut immediate_succ_idx: Option<usize> = None;
                    for (j, e2) in tl.iter().enumerate().skip(i + 1) {
                        if e2.7 || (e2.0 - m_av).abs() > 0.01 || e2.3 != target_id {
                            continue;
                        }
                        if !e2.2.is_empty() && !caster_id.is_empty() && e2.2 != caster_id {
                            continue;
                        }
                        if !e2.1 {
                            if hint_mods.iter().any(|h| h == &e2.4) {
                                immediate_succ_idx = Some(j);
                                break;
                            }
                            if self.resist_matches_mods(m_flags, &[e2.4.clone()], ability_name) {
                                break;
                            }
                        }
                    }
                    if let Some(s_idx) = immediate_succ_idx {
                        let base_ab = ability_name.split(':').next().unwrap_or(ability_name);
                        let has_missing_sibling = !base_ab.is_empty()
                            && self.bundle.abilities.get(base_ab).is_some_and(|ab| {
                                ab.modifiers.keys().any(|sib_name| {
                                    !hint_mods.iter().any(|h| h == sib_name)
                                        && self.resist_matches_mods(
                                            m_flags,
                                            &[sib_name.clone()],
                                            ability_name,
                                        )
                                        && !tl.iter().any(|e4| {
                                            !e4.7
                                                && !e4.1
                                                && (e4.0 - m_av).abs() <= 0.01
                                                && (e4.2.is_empty()
                                                    || caster_id.is_empty()
                                                    || e4.2 == caster_id)
                                                && e4.3 == target_id
                                                && e4.4 == *sib_name
                                        })
                                })
                            });
                        if has_missing_sibling {
                            matched_idx = Some((s_idx, true));
                            break;
                        }
                    }
                    matched_idx = Some((i, false));
                    break;
                }
            }
            if let Some((idx, ok)) = matched_idx {
                tl[idx].7 = true;
                return ok;
            }
            return false;
        }
        false
    }

    pub(crate) fn consume_v2_mod_applied(&self, caster_id: &str, owner_id: &str, mod_name: &str) {
        let cur_av = self.current_av;
        let mut tl = self.oracle.v2_modifier_timeline.borrow_mut();
        for entry in tl.iter_mut() {
            let (m_av, is_resist, ref m_caster, ref m_owner, ref m_name, _m_layer, ref _flags, ref mut used) = *entry;
            if *used || is_resist {
                continue;
            }
            if (m_av - cur_av).abs() <= 0.25
                && m_owner == owner_id
                && m_name == mod_name
                && (m_caster.is_empty() || caster_id.is_empty() || m_caster == caster_id)
            {
                *used = true;
                return;
            }
        }
    }

    pub(crate) fn peek_v2_mod_layer_bonus(
        &self,
        caster_id: &str,
        target_id: &str,
        mod_names: &[String],
        key_hash: i32,
        ctx: &ExecutionContext,
    ) -> Option<bool> {
        if target_id.is_empty() || mod_names.is_empty() {
            return None;
        }
        let cur_av = self.current_av;
        let tl = self.oracle.v2_modifier_timeline.borrow();
        if tl.is_empty() {
            return None;
        }
        for entry in tl.iter() {
            let (m_av, is_resist, ref m_caster, ref m_owner, ref m_name, m_layer, ref m_flags, used) = *entry;
            if used || (m_av - cur_av).abs() > 0.25 || m_owner != target_id {
                continue;
            }
            if !m_caster.is_empty() && !caster_id.is_empty() && m_caster != caster_id {
                continue;
            }
            if !is_resist && mod_names.iter().any(|h| h == m_name) {
                if m_layer <= 0 {
                    return None;
                }
                let cur_planned_add = self.resolve_hash_value(key_hash, ctx).round() as i32;
                let cur_mod_layer: i32 = self
                    .modifier_engine
                    .get_owner_modifier_uids(target_id, Some(m_name))
                    .iter()
                    .filter_map(|&uid| self.modifier_engine.get_modifier(uid))
                    .map(|m| m.layer)
                    .sum();
                return Some(cur_planned_add < (m_layer - cur_mod_layer));
            }
            if is_resist && self.resist_matches_mods(m_flags, mod_names, &ctx.ability_name) {
                return Some(false);
            }
        }
        None
    }

    pub(crate) fn pred_has_random_chance(pred: Option<&Value>) -> bool {
        let Some(Value::Object(map)) = pred else {
            return false;
        };
        let pt = map.get("$type").and_then(Value::as_str).unwrap_or("");
        if pt == "RPG.GameCore.ByRandomChance" {
            return true;
        }
        if let Some(Value::Array(list)) = map.get("PredicateList") {
            return list.iter().any(|p| Self::pred_has_random_chance(Some(p)));
        }
        if let Some(sub) = map.get("Predicate") {
            return Self::pred_has_random_chance(Some(sub));
        }
        false
    }

    pub(crate) fn find_random_chance_written_dyn_hashes(node: &Value, out: &mut Vec<i32>) {
        match node {
            Value::Array(arr) => {
                for item in arr {
                    Self::find_random_chance_written_dyn_hashes(item, out);
                }
            }
            Value::Object(map) => {
                if map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.PredicateTaskList")
                    && Self::pred_has_random_chance(map.get("Predicate"))
                {
                    if let Some(Value::Array(succ)) = map.get("SuccessTaskList") {
                        for sub in succ {
                            if let Some(sm) = sub.as_object() {
                                let st = sm.get("$type").and_then(Value::as_str).unwrap_or("");
                                if st == "RPG.GameCore.SetDynamicValue" || st == "RPG.GameCore.SetDynamicValueByAddValue" {
                                    let dk = sm.get("DynamicKey").and_then(|v| {
                                        v.as_str().or_else(|| v.get("Value").and_then(Value::as_str))
                                    });
                                    if let Some(dk) = dk {
                                        if !dk.is_empty() {
                                            let kh = dotnet_hash(dk);
                                            if !out.contains(&kh) {
                                                out.push(kh);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                for key in ["TaskList", "SuccessTaskList", "FailedTaskList", "DefaultTaskList", "CaseTaskList", "CaseList"] {
                    if let Some(sub) = map.get(key) {
                        Self::find_random_chance_written_dyn_hashes(sub, out);
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn find_layer_add_mods_for_hash(tasks: &[Value], key_hash: i32, out: &mut Vec<String>) {
        fn walk(cur: &Value, key_hash: i32, out: &mut Vec<String>) {
            match cur {
                Value::Array(arr) => {
                    for it in arr {
                        walk(it, key_hash, out);
                    }
                }
                Value::Object(map) => {
                    if map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.AddModifier") {
                        if let Some(dyn_hashes) = map
                            .get("LayerAddWhenStack")
                            .and_then(|l| l.get("PostfixExpr"))
                            .and_then(|p| p.get("DynamicHashes"))
                            .and_then(Value::as_array)
                        {
                            let has_kh = dyn_hashes.iter().any(|h| h.as_i64().map(|v| v as i32) == Some(key_hash));
                            if has_kh {
                                let mname = map.get("ModifierName").and_then(|mv| {
                                    mv.as_str().or_else(|| mv.get("Value").and_then(Value::as_str))
                                });
                                if let Some(mname) = mname {
                                    if !mname.is_empty() && !out.iter().any(|x| x == mname) {
                                        out.push(mname.to_string());
                                    }
                                }
                            }
                        }
                    }
                    for key in ["TaskList", "SuccessTaskList", "FailedTaskList", "CaseTaskList", "CaseList", "DefaultTaskList"] {
                        if let Some(sub) = map.get(key) {
                            walk(sub, key_hash, out);
                        }
                    }
                }
                _ => {}
            }
        }
        for t in tasks {
            walk(t, key_hash, out);
        }
    }

    pub fn check_v2_modifier_oracle(
        &mut self,
        caster_id: &str,
        target_id: &str,
        mod_name: &str,
        ability_name: &str,
    ) -> bool {
        if !self.oracle.v2_modifier_timeline.borrow().is_empty() {
            let hit = self.consume_v2_mod_outcome(caster_id, target_id, &[mod_name.to_string()], ability_name);
            if hit {
                let cur_av = self.current_av;
                for entry in self.oracle.v2_modifier_oracle_events.iter_mut() {
                    let (m_av, ref m_caster, ref m_owner, ref m_name, ref mut used) = *entry;
                    if !*used
                        && (m_av - cur_av).abs() <= 0.25
                        && m_owner == target_id
                        && m_name == mod_name
                        && (m_caster.is_empty() || caster_id.is_empty() || m_caster == caster_id)
                    {
                        *used = true;
                        break;
                    }
                }
            }
            return hit;
        }
        let cur_av = self.current_av;
        for entry in self.oracle.v2_modifier_oracle_events.iter_mut() {
            let (m_av, ref m_caster, ref m_owner, ref m_name, ref mut used) = *entry;
            if *used {
                continue;
            }
            if (m_av - cur_av).abs() <= 0.25
                && m_owner == target_id
                && m_name == mod_name
                && (m_caster.is_empty() || caster_id.is_empty() || m_caster == caster_id)
            {
                *used = true;
                return true;
            }
        }
        false
    }

    pub(crate) fn json_task_may_deal_damage(
        &self,
        node: &Value,
        ctx: &crate::vm::target_alias::ExecutionContext,
        depth: u8,
    ) -> bool {
        if depth > 4 {
            return true;
        }
        match node {
            Value::Array(arr) => arr
                .iter()
                .any(|v| self.json_task_may_deal_damage(v, ctx, depth)),
            Value::Object(map) => {
                if let Some(t) = map.get("$type").and_then(Value::as_str) {
                    match t {
                        "RPG.GameCore.DamageByAttackProperty"
                        | "RPG.GameCore.LoseHP"
                        | "RPG.GameCore.LoseHPByRatio"
                        | "RPG.GameCore.TaskTemplateFetchParamSequence"
                        | "RPG.GameCore.TurnInsertAbility" => {
                            return true;
                        }
                        "RPG.GameCore.IncludeTaskListTemplate"
                        | "RPG.GameCore.IncludeGlobalTaskListTemplate" => {
                            let tpl_name = map
                                .get("Name")
                                .or_else(|| map.get("TemplateName"))
                                .and_then(|v| {
                                    v.as_str().or_else(|| v.get("Value").and_then(Value::as_str))
                                });
                            if let Some(tpl_name) = tpl_name.filter(|s| !s.is_empty()) {
                                let mod_name_opt = ctx
                                    .modifier_uid
                                    .and_then(|u| self.modifier_engine.get_modifier(u))
                                    .map(|m| m.name.as_str());
                                if let Some((tasks, _)) = self.bundle.find_compiled_template(
                                    tpl_name,
                                    &ctx.ability_name,
                                    mod_name_opt,
                                ) {
                                    return tasks
                                        .iter()
                                        .any(|v| self.json_task_may_deal_damage(v, ctx, depth + 1));
                                }
                            }
                            return false;
                        }
                        "RPG.GameCore.TriggerAbility" => {
                            let ab_name = map.get("AbilityName").and_then(|v| {
                                v.as_str().or_else(|| v.get("Value").and_then(Value::as_str))
                            });
                            if let Some(ab_name) = ab_name.filter(|s| !s.is_empty()) {
                                if let Some(ab) = self.bundle.abilities.get(ab_name) {
                                    return ab
                                        .on_start
                                        .iter()
                                        .any(|v| self.json_task_may_deal_damage(v, ctx, depth + 1));
                                }
                            }
                            return false;
                        }
                        _ => {}
                    }
                }
                map.values()
                    .any(|v| self.json_task_may_deal_damage(v, ctx, depth))
            }
            _ => false,
        }
    }

    pub(crate) fn collect_task_modifier_names(node: &Value, out: &mut Vec<String>) {
        match node {
            Value::Array(arr) => {
                for item in arr {
                    Self::collect_task_modifier_names(item, out);
                }
            }
            Value::Object(map) => {
                if map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.AddModifier") {
                    let mname = map.get("ModifierName").and_then(|mv| {
                        mv.as_str()
                            .or_else(|| mv.get("Value").and_then(Value::as_str))
                    });
                    if let Some(mname) = mname {
                        if !mname.is_empty() && !out.iter().any(|x| x == mname) {
                            out.push(mname.to_string());
                        }
                    }
                }
                for key in [
                    "TaskList",
                    "SuccessTaskList",
                    "FailedTaskList",
                    "OnHit",
                    "OnProjectileHit",
                    "ProjectileOnHitList",
                    "CaseTaskList",
                ] {
                    if let Some(sub) = map.get(key) {
                        Self::collect_task_modifier_names(sub, out);
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn task_has_modify_action_delay(node: &Value) -> bool {
        match node {
            Value::Array(arr) => arr.iter().any(Self::task_has_modify_action_delay),
            Value::Object(map) => {
                if map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay") {
                    return true;
                }
                for key in [
                    "TaskList",
                    "SuccessTaskList",
                    "FailedTaskList",
                    "OnHit",
                    "OnProjectileHit",
                    "ProjectileOnHitList",
                    "CaseTaskList",
                    "Task",
                ] {
                    if let Some(sub) = map.get(key) {
                        if Self::task_has_modify_action_delay(sub) {
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    pub(crate) fn pick_v2_random_config_branch(&self, ctx: &ExecutionContext, tlist: &[Value]) -> Option<usize> {
        if !self.oracle.v2_modifier_oracle_enabled || tlist.len() < 2 {
            return None;
        }
        let mut bsets: Vec<Vec<String>> = Vec::with_capacity(tlist.len());
        let mut non_empty_sets: Vec<Vec<String>> = Vec::new();
        for branch in tlist {
            let mut mods = Vec::new();
            Self::collect_task_modifier_names(branch, &mut mods);
            if !mods.is_empty() {
                let mut sorted = mods.clone();
                sorted.sort();
                if !non_empty_sets.iter().any(|s| s == &sorted) {
                    non_empty_sets.push(sorted);
                }
            }
            bsets.push(mods);
        }
        let non_empty_count = bsets.iter().filter(|s| !s.is_empty()).count();
        if non_empty_count < 2 {
            return None;
        }
        let base_ab = ctx.ability_name.split(':').next().unwrap_or(&ctx.ability_name);
        if non_empty_sets.len() < 2 {
            // Branches emit the same modifier name(s) — disambiguate by distinct target entity
            // (including modifiers triggered in `OnCreate`, e.g. shell-game cup assignments).
            let mut branch_pairs: Vec<(Vec<String>, Vec<String>)> = Vec::with_capacity(tlist.len());
            let mut any_distinct_targets = false;
            let mut first_targets: Option<Vec<String>> = None;
            for branch in tlist {
                let mut owners: Vec<String> = Vec::new();
                let mut mods: Vec<String> = Vec::new();
                let collect_node = |n: &Value, owners: &mut Vec<String>, mods: &mut Vec<String>| {
                    let Some(obj) = n.as_object() else { return };
                    if obj.get("$type").and_then(Value::as_str) != Some("RPG.GameCore.AddModifier") {
                        return;
                    }
                    let mn = obj
                        .get("ModifierName")
                        .and_then(|v| v.get("Value").and_then(Value::as_str).or_else(|| v.as_str()))
                        .unwrap_or("");
                    if mn.is_empty() {
                        return;
                    }
                    let ts = resolve_target_type(self, obj.get("TargetType"), ctx);
                    for t in ts {
                        if !t.is_empty() && !owners.contains(&t) {
                            owners.push(t);
                        }
                    }
                    if !mods.iter().any(|m| m == mn) {
                        mods.push(mn.to_string());
                    }
                    if let Some(mdef) = self.bundle.lookup_modifier(mn, base_ab) {
                        if let Some(cbs) = mdef.callbacks_by_event.get("OnCreate") {
                            for cb in cbs {
                                for sub in cb.tasks.iter() {
                                    Self::collect_task_modifier_names(sub, mods);
                                }
                            }
                        }
                    }
                };
                match branch {
                    Value::Object(_) => collect_node(branch, &mut owners, &mut mods),
                    Value::Array(arr) => {
                        for item in arr {
                            collect_node(item, &mut owners, &mut mods);
                        }
                    }
                    _ => {}
                }
                owners.sort();
                if let Some(ref ft) = first_targets {
                    if ft != &owners {
                        any_distinct_targets = true;
                    }
                } else {
                    first_targets = Some(owners.clone());
                }
                branch_pairs.push((owners, mods));
            }
            if any_distinct_targets {
                let cur_av = self.current_av;
                let caster_id = ctx.caster_id.as_str();
                let tl = self.oracle.v2_modifier_timeline.borrow();
                for (m_av, is_resist, m_caster, m_owner, m_name, _m_layer, _m_flags, used) in tl.iter() {
                    if *used || *is_resist || (m_av - cur_av).abs() > 0.25 {
                        continue;
                    }
                    if !caster_id.is_empty() && !m_caster.is_empty() && m_caster != caster_id {
                        continue;
                    }
                    let hits: Vec<usize> = branch_pairs
                        .iter()
                        .enumerate()
                        .filter(|(_, (owners, mods))| {
                            owners.iter().any(|o| o == m_owner) && mods.iter().any(|m| m == m_name)
                        })
                        .map(|(bi, _)| bi)
                        .collect();
                    if hits.len() == 1 {
                        return Some(hits[0]);
                    }
                }
            }
            return None;
        }
        let mut owner_of_mod: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
        for (bi, mods) in bsets.iter().enumerate() {
            for mn in mods {
                owner_of_mod.entry(mn.as_str()).or_default().push(bi);
            }
        }
        let target_id = ctx
            .param_entity_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| ctx.modifier_owner_id.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| ctx.ability_target_ids.first().map(|s| s.as_str()))
            .unwrap_or("");
        let caster_id = ctx.caster_id.as_str();
        let cur_av = self.current_av;
        let mut fallback_branch: Option<usize> = None;
        let tl = self.oracle.v2_modifier_timeline.borrow();
        if !tl.is_empty() {
            for (m_av, is_resist, m_caster, m_owner, m_name, _m_layer, m_flags, used) in tl.iter() {
                if *used || (m_av - cur_av).abs() > 0.25 {
                    continue;
                }
                if !target_id.is_empty() && m_owner != target_id {
                    continue;
                }
                if !caster_id.is_empty() && !m_caster.is_empty() && m_caster != caster_id {
                    continue;
                }
                if !is_resist {
                    if let Some(branches) = owner_of_mod.get(m_name.as_str()) {
                        if branches.len() == 1 {
                            return Some(branches[0]);
                        }
                        if fallback_branch.is_none() {
                            fallback_branch = Some(branches[0]);
                        }
                    }
                } else if fallback_branch.is_none() {
                    let res_branches: Vec<usize> = bsets
                        .iter()
                        .enumerate()
                        .filter(|(_, bm)| !bm.is_empty() && self.resist_matches_mods(m_flags, bm, &ctx.ability_name))
                        .map(|(bi, _)| bi)
                        .collect();
                    if res_branches.len() == 1 {
                        fallback_branch = Some(res_branches[0]);
                    }
                }
            }
            if fallback_branch.is_some() {
                return fallback_branch;
            }
            if !caster_id.is_empty() {
                for (m_av, is_resist, m_caster, _m_owner, m_name, _m_layer, m_flags, used) in tl.iter() {
                    if *used || (m_av - cur_av).abs() > 0.25 {
                        continue;
                    }
                    if m_caster != caster_id {
                        continue;
                    }
                    if !is_resist {
                        if let Some(branches) = owner_of_mod.get(m_name.as_str()) {
                            if branches.len() == 1 {
                                return Some(branches[0]);
                            }
                            if fallback_branch.is_none() {
                                fallback_branch = Some(branches[0]);
                            }
                        }
                    } else if fallback_branch.is_none() {
                        let res_branches: Vec<usize> = bsets
                            .iter()
                            .enumerate()
                            .filter(|(_, bm)| !bm.is_empty() && self.resist_matches_mods(m_flags, bm, &ctx.ability_name))
                            .map(|(bi, _)| bi)
                            .collect();
                        if res_branches.len() == 1 {
                            fallback_branch = Some(res_branches[0]);
                        }
                    }
                }
                if fallback_branch.is_some() {
                    return fallback_branch;
                }
            }
        } else {
            drop(tl);
            for (m_av, m_caster, m_owner, m_name, used) in &self.oracle.v2_modifier_oracle_events {
                if *used || (m_av - cur_av).abs() > 0.25 {
                    continue;
                }
                if !target_id.is_empty() && m_owner != target_id {
                    continue;
                }
                if !caster_id.is_empty() && !m_caster.is_empty() && m_caster != caster_id {
                    continue;
                }
                if let Some(branches) = owner_of_mod.get(m_name.as_str()) {
                    if branches.len() == 1 {
                        return Some(branches[0]);
                    }
                    if fallback_branch.is_none() {
                        fallback_branch = Some(branches[0]);
                    }
                }
            }
            if fallback_branch.is_some() {
                return fallback_branch;
            }
        }
        let base_ab = ctx.ability_name.split(':').next().unwrap_or(&ctx.ability_name);
        let is_observable: Vec<bool> = bsets
            .iter()
            .map(|mods| {
                mods.iter().any(|mn| {
                    self.bundle
                        .lookup_modifier(mn, base_ab)
                        .map(|mdef| !mdef.behavior_flags.is_empty())
                        .unwrap_or(false)
                })
            })
            .collect();
        let candidates: Vec<usize> = (0..tlist.len())
            .filter(|&bi| !is_observable[bi])
            .collect();
        if is_observable.iter().any(|&obs| obs) {
            if candidates.len() == 1 {
                return Some(candidates[0]);
            }
            if candidates.len() >= 2 {
                let branch_has_delay: Vec<bool> = tlist
                    .iter()
                    .map(Self::task_has_modify_action_delay)
                    .collect();
                let delay_cands: Vec<usize> = candidates
                    .iter()
                    .copied()
                    .filter(|&bi| branch_has_delay[bi])
                    .collect();
                let non_delay_cands: Vec<usize> = candidates
                    .iter()
                    .copied()
                    .filter(|&bi| !branch_has_delay[bi])
                    .collect();
                if !delay_cands.is_empty() && !non_delay_cands.is_empty() {
                    let has_adv = self
                        .oracle
                        .v2_enemy_advance_avs
                        .iter()
                        .any(|a_av| (a_av - cur_av).abs() <= 0.25);
                    if has_adv && delay_cands.len() == 1 {
                        return Some(delay_cands[0]);
                    }
                    if !has_adv && non_delay_cands.len() == 1 {
                        return Some(non_delay_cands[0]);
                    }
                }
            }
        }
        None
    }

}
