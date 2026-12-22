//! Stage wave director: battle initialization, wave transitions, and summon registration.

use crate::entity::{Entity, EntityId};
use crate::simulator::{ActorSkillSet, TurnSimulator};
use crate::status::StatType;
use crate::vm::executor::SummonMonsterBlueprint;
use crate::vm::predicates::PredicateWorld;
use crate::vm::target_alias::ExecutionContext;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Clone)]
pub struct WaveSpec {
    pub wave_index: i32,
    pub enemies: Vec<(Entity, ActorSkillSet)>,
    pub enemy_blueprints: Vec<(SummonMonsterBlueprint, i32)>,
    pub summon_blueprints: Vec<(i32, SummonMonsterBlueprint)>,
    pub is_moc: bool,
    pub is_infinite_wave: bool,
    pub infinite_wave_max_count: usize,
    pub infinite_wave_max_field: usize,
    pub wave_ability: Option<String>,
    pub wave_ability_params: Vec<f64>,
    pub clear_previous_ability: bool,
}

impl Default for WaveSpec {
    fn default() -> Self {
        Self {
            wave_index: 0,
            enemies: Vec::new(),
            enemy_blueprints: Vec::new(),
            summon_blueprints: Vec::new(),
            is_moc: true,
            is_infinite_wave: false,
            infinite_wave_max_count: 0,
            infinite_wave_max_field: 5,
            wave_ability: None,
            wave_ability_params: Vec::new(),
            clear_previous_ability: false,
        }
    }
}


impl TurnSimulator {
    pub(crate) fn can_transition_wave(&self) -> bool {
        !self.has_living_side(true)
            && !self.pending_waves.is_empty()
            && !self.world.has_infinite_monster_wave_left()
    }

    pub fn check_and_transition_wave(&mut self) -> Result<bool, String> {
        if self.can_transition_wave() {
            self.transition_to_next_wave()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn sync_newly_summoned_enemies(&mut self) {
        if self.world.newly_summoned_enemies.is_empty() {
            return;
        }
        let spawned = std::mem::take(&mut self.world.newly_summoned_enemies);
        for (sname, ai_opt) in spawned {
            if !self.spawn_seq.contains_key(&sname) {
                self.next_spawn_seq += 1;
                self.spawn_seq.insert(sname.clone(), self.next_spawn_seq);
                self.av_tie_epoch.insert(sname.clone(), self.av_batch_seq);
            }
            if let Some(ai_json) = ai_opt {
                let _ = self.set_enemy_ai_json(&sname, &ai_json);
            }
        }
    }

    pub fn sync_newly_summoned_servants(&mut self) {
        if self.world.newly_summoned_servants.is_empty() {
            return;
        }
        let spawned = std::mem::take(&mut self.world.newly_summoned_servants);
        for (sname, bp) in spawned {
            if !self.spawn_seq.contains_key(&sname) {
                self.next_spawn_seq += 1;
                self.spawn_seq.insert(sname.clone(), self.next_spawn_seq);
                self.av_tie_epoch.insert(sname.clone(), self.av_batch_seq);
            }
            let ss = self.skill_sets.entry(sname).or_default();
            if !bp.basic_ability.is_empty() {
                ss.basic_ability = bp.basic_ability;
            }
            if !bp.skill_ability.is_empty() {
                ss.skill_ability = bp.skill_ability;
            }
            for (k, v) in bp.skill_abilities_by_key {
                ss.skill_abilities_by_key.insert(k, v);
            }
            for (k, v) in bp.skill_sp_bases {
                ss.skill_sp_bases.insert(k, v);
            }
            for (k, v) in bp.skill_target_infos {
                ss.skill_target_infos.insert(k, v);
            }
        }
    }

    #[inline]
    pub fn current_cycle(&self) -> i32 {
        if self.world.current_av <= 150.0 {
            0
        } else {
            1 + ((self.world.current_av - 150.0) / 100.0).floor() as i32
        }
    }

    pub fn add_entity(&mut self, entity: Entity, skills: ActorSkillSet) {
        let name = entity.name.clone();
        self.next_spawn_seq += 1;
        self.spawn_seq.insert(name.clone(), self.next_spawn_seq);
        let epoch = if self.battle_started {
            self.av_batch_seq
        } else {
            0
        };
        self.av_tie_epoch.insert(name.clone(), epoch);
        self.skill_sets.insert(name, skills);
        self.world.add_entity(entity);
    }

    pub fn set_entity_spawn_seq(&mut self, name: &str, spawn_seq: usize) {
        if let Some(e) = self.world.get_entity_mut(name) {
            e.spawn_seq = spawn_seq;
        }
        self.world.next_spawn_seq = self.world.next_spawn_seq.max(spawn_seq);
        self.spawn_seq.insert(name.to_string(), spawn_seq);
        self.next_spawn_seq = self.next_spawn_seq.max(spawn_seq);
        self.world.sync_views();
    }

    pub fn add_wave(&mut self, wave: WaveSpec) {
        self.pending_waves.push(wave);
        self.world.pending_wave_count = self.pending_waves.len();
    }

    pub fn set_active_wave_ability(&mut self, ab: Option<String>) {
        self.active_wave_ability = ab;
    }

    pub(crate) fn get_or_create_pending_wave_mut(&mut self, wave_index: i32) -> &mut WaveSpec {
        if let Some(pos) = self
            .pending_waves
            .iter()
            .position(|w| w.wave_index == wave_index)
        {
            return &mut self.pending_waves[pos];
        }
        self.pending_waves.push(WaveSpec {
            wave_index,
            ..WaveSpec::default()
        });
        self.world.pending_wave_count = self.pending_waves.len();
        self.pending_waves.last_mut().unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn configure_pending_wave(
        &mut self,
        wave_index: i32,
        is_moc: bool,
        is_infinite_wave: bool,
        infinite_wave_max_count: usize,
        infinite_wave_max_field: usize,
        wave_ability: Option<String>,
        wave_ability_params: Vec<f64>,
        clear_previous_ability: bool,
    ) {
        let w = self.get_or_create_pending_wave_mut(wave_index);
        w.is_moc = is_moc;
        w.is_infinite_wave = is_infinite_wave;
        w.infinite_wave_max_count = infinite_wave_max_count;
        w.infinite_wave_max_field = infinite_wave_max_field;
        w.wave_ability = wave_ability;
        w.wave_ability_params = wave_ability_params;
        w.clear_previous_ability = clear_previous_ability;
    }

    pub fn add_pending_wave_enemy_blueprint(
        &mut self,
        wave_index: i32,
        bp: SummonMonsterBlueprint,
        elite_group: i32,
    ) {
        let w = self.get_or_create_pending_wave_mut(wave_index);
        w.enemy_blueprints.push((bp, elite_group));
    }

    pub fn set_pending_wave_enemy_phases(
        &mut self,
        wave_index: i32,
        monster_id: i32,
        max_phase: i32,
        phase_max_hps: Vec<f64>,
        phase_max_toughnesses: Vec<f64>,
    ) {
        if let Some(w) = self
            .pending_waves
            .iter_mut()
            .find(|w| w.wave_index == wave_index)
        {
            for (bp, _) in &mut w.enemy_blueprints {
                if bp.monster_id == monster_id {
                    bp.max_phase = max_phase.max(phase_max_hps.len() as i32).max(1);
                    bp.phase_max_hps = phase_max_hps.clone();
                    bp.phase_max_toughnesses = phase_max_toughnesses.clone();
                }
            }
        }
    }

    pub fn add_pending_wave_summon_blueprint(
        &mut self,
        wave_index: i32,
        monster_id: i32,
        bp: SummonMonsterBlueprint,
    ) {
        let w = self.get_or_create_pending_wave_mut(wave_index);
        w.summon_blueprints.push((monster_id, bp));
    }

    /// Initialize battle: execute Techniques, Talent `OnAdd`, `OnEnterBattle`, and align starting MaxHP.
    pub fn start_battle(&mut self, use_techniques: bool) -> Result<(), String> {
        if self.battle_started {
            return Ok(());
        }
        let names: Vec<(String, bool)> = self
            .world
            .entities
            .iter()
            .map(|e| (e.name.clone(), e.is_enemy))
            .collect();

        if use_techniques {
            for (name, is_enemy) in &names {
                if *is_enemy {
                    continue;
                }
                let tech = self
                    .skill_sets
                    .get(name)
                    .map(|s| s.technique_ability.clone())
                    .unwrap_or_default();
                if !tech.is_empty() {
                    let targets = self.default_targets_for(name, false);
                    let mut ctx = ExecutionContext::new(name.clone(), tech.clone());
                    ctx.skill_target_ids = targets.clone();
                    ctx.ability_target_ids = targets;
                    ctx.current_skill_type = "Maze".to_string();
                    self.world.execute_ability(&tech, ctx, "OnStart")?;
                }
            }
        }

        // Apply Talent / Passive abilities (OnAdd)
        for (name, _) in &names {
            let talent = self
                .skill_sets
                .get(name)
                .map(|s| s.talent_ability.clone())
                .unwrap_or_default();
            if !talent.is_empty() {
                let ctx = ExecutionContext::new(name.clone(), talent.clone());
                self.world.execute_ability(&talent, ctx, "OnAdd")?;
            }
        }

        // Dispatch global OnEnterBattle
        let mut enter_ctx = ExecutionContext::new("__LEVEL__", "");
        self.world.dispatch_event("OnEnterBattle", None, &mut enter_ctx)?;

        // Align full-HP allies to their buffed MaxHP
        for (name, is_enemy) in &names {
            if !*is_enemy {
                let max_hp = self
                    .world
                    .calculate_entity_stat(name, StatType::MaxHpPercent, false, None);
                if let Some(e) = self.world.get_entity_mut(name) {
                    if e.base_max_hp > 0.0
                        && e.current_hp >= e.base_max_hp
                        && max_hp > 0.0
                        && max_hp.is_finite()
                    {
                        e.current_hp = max_hp;
                    }
                }
            }
        }

        self.battle_started = true;
        self.world.sync_views();
        Ok(())
    }

    pub(crate) fn spawn_wave_enemy_from_blueprint(
        &mut self,
        bp: &SummonMonsterBlueprint,
        is_controller: bool,
    ) -> String {
        let mut ename = if !is_controller && self.world.is_infinite_wave {
            self.world.alloc_infinite_enemy_name(&bp.name)
        } else {
            bp.name.clone()
        };
        if !is_controller
            && !self.world.is_infinite_wave
            && self.world.entities.iter().any(|e| e.name == ename)
        {
            let mut n = 2usize;
            loop {
                let cand = format!("{}_{}", bp.name, n);
                if !self.world.entities.iter().any(|e| e.name == cand) {
                    ename = cand;
                    break;
                }
                n += 1;
            }
        }
        let eid = EntityId(self.world.next_summon_eid);
        self.world.next_summon_eid += 1;
        let mut ent = Entity::new(eid, ename.clone(), bp.base_speed, bp.max_hp, true);
        ent.base_atk = bp.base_atk;
        ent.base_def = bp.base_def;
        ent.base_effect_res = bp.effect_res;
        ent.level = bp.level;
        ent.max_toughness = bp.max_toughness;
        ent.current_toughness = bp.max_toughness;
        ent.max_stance_count = bp.stance_count.max(1);
        ent.current_stance_count = bp.stance_count.max(1);
        ent.distance_remaining = if is_controller { 1e12 } else { bp.initial_distance };
        ent.is_boss = bp.is_boss;
        ent.is_unselectable = is_controller;
        ent.is_stage_controller = is_controller;
        ent.weaknesses = bp.weaknesses.clone();
        ent.damage_res = bp.damage_res.clone();
        ent.monster_id = bp.monster_id;
        ent.monster_template_id = bp.monster_template_id;
        ent.summon_ids = bp.summon_ids.clone();
        ent.monster_rank = bp.rank.clone();
        ent.custom_value_tag_hashes = bp.custom_value_tag_hashes.clone();
        ent.max_phase = bp.max_phase.max(bp.phase_max_hps.len() as i32).max(1);
        ent.phase_max_hps = bp.phase_max_hps.clone();
        ent.phase_max_toughnesses = bp.phase_max_toughnesses.clone();

        self.world.next_spawn_seq += 1;
        let seq = self.world.next_spawn_seq;
        ent.spawn_seq = seq;
        self.world.entities.push(ent);
        for (&dk, &dv) in &bp.initial_dynamics {
            self.world.entity_dynamics.insert((ename.clone(), dk), dv);
        }
        self.world
            .newly_summoned_enemies
            .push((ename.clone(), bp.ai_spec_json.clone()));
        ename
    }

    pub(crate) fn apply_wave_ability(
        &mut self,
        wave_ability: Option<&str>,
        wave_ability_params: &[f64],
        clear_previous_ability: bool,
    ) -> Result<(), String> {
        if clear_previous_ability {
            if let Some(prev_ab) = self.active_wave_ability.take() {
                let mut uids_to_destroy: Vec<u64> = Vec::new();
                for uid in self.world.modifier_engine.get_owner_modifier_uids("__LEVEL__", None) {
                    if self
                        .world
                        .modifier_engine
                        .get_modifier(uid)
                        .is_some_and(|m| m.ability_name == prev_ab)
                    {
                        uids_to_destroy.push(uid);
                    }
                }
                let all_ent_names: Vec<String> = self
                    .world
                    .entities
                    .iter()
                    .map(|e| e.name.clone())
                    .collect();
                for ename in &all_ent_names {
                    for uid in self.world.modifier_engine.get_owner_modifier_uids(ename, None) {
                        if self
                            .world
                            .modifier_engine
                            .get_modifier(uid)
                            .is_some_and(|m| m.ability_name == prev_ab)
                        {
                            uids_to_destroy.push(uid);
                        }
                    }
                }
                for uid in uids_to_destroy {
                    let _ = self.world.destroy_modifier_with_lifecycle(uid);
                }
                self.world
                    .added_abilities
                    .remove(&("__LEVEL__".to_string(), prev_ab));
            }
        }

        let Some(ab_name) = wave_ability.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        if !self.world.bundle.abilities.contains_key(ab_name) {
            return Ok(());
        }
        self.active_wave_ability = Some(ab_name.to_string());
        const MAZE_BUFF_PARAM_HASHES: [i32; 5] = [462955996, 59671469, 1625755410, 866240523, -1862642832];
        let mut init_dyn: FxHashMap<i32, f64> = FxHashMap::default();
        for (idx, &val) in wave_ability_params.iter().enumerate() {
            if idx < MAZE_BUFF_PARAM_HASHES.len() {
                let h = MAZE_BUFF_PARAM_HASHES[idx];
                init_dyn.insert(h, val);
                self.world
                    .set_equip_dynamic("__LEVEL__".to_string(), ab_name.to_string(), h, val);
            }
        }
        let before_uids: FxHashSet<u64> = self
            .world
            .modifier_engine
            .get_owner_modifier_uids("__LEVEL__", None)
            .into_iter()
            .collect();
        let ent_names: Vec<String> = self
            .world
            .entities
            .iter()
            .filter(|e| !e.is_countdown)
            .map(|e| e.name.clone())
            .collect();
        let mut was_full_before: FxHashSet<String> = FxHashSet::default();
        for ename in &ent_names {
            let prev_max = self
                .world
                .calculate_entity_stat(ename, StatType::MaxHpPercent, false, None);
            if self
                .world
                .get_entity(ename)
                .is_some_and(|e| e.current_hp > 0.0 && (e.current_hp - prev_max).abs() <= 1.0)
            {
                was_full_before.insert(ename.clone());
            }
        }
        let mut ctx = ExecutionContext::new("__LEVEL__", ab_name);
        ctx.ability_target_ids = vec!["__LEVEL__".to_string()];
        ctx.modifier_owner_id = Some("__LEVEL__".to_string());
        ctx.local_dynamics = init_dyn;
        self.world
            .added_abilities
            .remove(&("__LEVEL__".to_string(), ab_name.to_string()));
        self.world.execute_ability(ab_name, ctx, "OnAdd")?;
        let after_uids = self
            .world
            .modifier_engine
            .get_owner_modifier_uids("__LEVEL__", None);
        for &uid in &after_uids {
            if let Some(m) = self.world.modifier_engine.get_modifier_mut(uid) {
                if m.ability_name == ab_name {
                    for (idx, &val) in wave_ability_params.iter().enumerate() {
                        if idx < MAZE_BUFF_PARAM_HASHES.len() {
                            m.dynamic_values.insert(MAZE_BUFF_PARAM_HASHES[idx], val);
                        }
                    }
                }
            }
        }
        let new_uids: Vec<u64> = after_uids
            .into_iter()
            .filter(|u| !before_uids.contains(u))
            .collect();
        if !new_uids.is_empty() {
            for ename in &ent_names {
                let mut cctx = ExecutionContext::new("__LEVEL__", ab_name);
                cctx.param_entity_id = Some(ename.clone());
                self.world
                    .dispatch_event_to_modifiers(&new_uids, "OnListenCharacterCreate", &mut cctx)?;
            }
        }
        for ename in &was_full_before {
            let new_max = self
                .world
                .calculate_entity_stat(ename, StatType::MaxHpPercent, false, None);
            if let Some(e) = self.world.get_entity_mut(ename) {
                if new_max > e.current_hp {
                    e.current_hp = new_max;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn transition_to_next_wave(&mut self) -> Result<(), String> {
        let next_wave = self.pending_waves.remove(0);
        self.world.pending_wave_count = self.pending_waves.len();
        self.world.current_wave = (self.world.current_wave + 1).max(next_wave.wave_index);

        // 1. Kill & destroy modifiers of previous wave stage controllers
        let ctrl_names: Vec<String> = self
            .world
            .entities
            .iter()
            .filter(|e| e.is_enemy && e.is_stage_controller)
            .map(|e| e.name.clone())
            .collect();
        for cname in &ctrl_names {
            if let Some(e) = self.world.get_entity_mut(cname) {
                e.current_hp = 0.0;
            }
            let uids = self.world.modifier_engine.get_owner_modifier_uids(cname, None);
            for uid in uids {
                let _ = self.world.destroy_modifier_with_lifecycle(uid);
            }
        }

        // 1b. If wave cleared during an ally's turn before their primary action ran,
        // end the current turn without resetting runway distance (matches Python stage_director.py:1247-1257)
        // so TurnEnd modifier lifetimes tick and the ally immediately re-enters their turn on the next wave.
        if let Some(cur_name) = self.world.current_turn_entity.clone() {
            let should_end_turn = !self.turn_primary_action_done
                && self.world.get_entity(&cur_name).is_some_and(|e| {
                    !e.is_enemy && !e.is_battle_event && !e.is_countdown
                });
            if should_end_turn {
                if let Some(e) = self.world.get_entity_mut(&cur_name) {
                    e.skip_reset_dist_on_turn_end = true;
                }
                self.end_current_turn(&cur_name)?;
            }
        }

        // 2. Clear dead enemies from previous wave (preserve infinite-wave name counters)
        let prev_enemy_names: Vec<String> = self
            .world
            .entities
            .iter()
            .filter(|e| e.is_enemy && !e.is_stage_controller)
            .map(|e| e.name.clone())
            .collect();
        for ename in &prev_enemy_names {
            self.world.record_infinite_seen_name(ename);
        }
        for e in &self.world.entities {
            if (e.is_enemy || e.is_countdown) && !(e.current_hp > 0.0 || e.is_infinite_hp) {
                self.world.removed_non_player_names.insert(e.name.clone());
            }
        }
        self.world
            .entities
            .retain(|e| !e.is_enemy || e.current_hp > 0.0 || e.is_infinite_hp);
        self.world.removed_from_formation.clear();

        // 3. MoC wave transition: reset living non-enemy runway to 10000 & clear ready queue
        if next_wave.is_moc {
            let legacy_mode = next_wave.enemy_blueprints.is_empty();
            for e in &mut self.world.entities {
                if legacy_mode {
                    e.distance_remaining = 10000.0;
                } else if !e.is_enemy
                    && e.battle_event_sub_type != "Elation"
                    && (e.current_hp > 0.0 || e.is_infinite_hp)
                    && e.base_speed > 0.0
                    && e.distance_remaining < 1e5
                {
                    e.distance_remaining = 10000.0;
                }
            }
            self.world.mark_entities_dirty();
            self.world.ready_queue.clear();
            self.world.natural_due_names.clear();
        }

        // 4. Register wave-specific summon blueprints (replace previous wave's summon pool on non-legacy waves)
        if !next_wave.enemy_blueprints.is_empty() {
            self.world.summon_blueprints.clear();
        }
        for (mid, sbp) in &next_wave.summon_blueprints {
            self.world.summon_blueprints.insert(*mid, sbp.clone());
        }

        // 5. Spawn next wave enemies
        let mut spawned_entries: Vec<(String, SummonMonsterBlueprint)> = Vec::new();
        if next_wave.is_infinite_wave {
            self.world.is_infinite_wave = true;
            self.world.infinite_wave_pool =
                crate::vm::executor::Shared::new(next_wave.enemy_blueprints.clone());
            self.world.infinite_wave_cursor = 0;
            let max_count = if next_wave.infinite_wave_max_count > 0 {
                next_wave.infinite_wave_max_count
            } else {
                next_wave.enemy_blueprints.len()
            };
            self.world.infinite_wave_max_count = max_count;
            let max_field = next_wave.infinite_wave_max_field.max(1);
            self.world.infinite_wave_max_field = max_field;
            self.world.recorded_formation_slots.clear();

            let limit = self.world.infinite_wave_pool.len().min(max_count);
            let mut formation_count = 0usize;
            while self.world.infinite_wave_cursor < limit && formation_count < max_field {
                let (bp, _eg) = self.world.infinite_wave_pool[self.world.infinite_wave_cursor].clone();
                self.world.infinite_wave_cursor += 1;
                let is_controller = bp
                    .ability_list
                    .iter()
                    .any(|a| a == "Monster_XP_MonsterGroup_00_PassiveSkillInitiate");
                let ename = self.spawn_wave_enemy_from_blueprint(&bp, is_controller);
                if !is_controller {
                    if let Some(e) = self.world.get_entity_mut(&ename) {
                        e.infinite_formation_slot = Some(formation_count);
                    }
                    formation_count += 1;
                }
                spawned_entries.push((ename, bp));
            }
        } else if !next_wave.enemy_blueprints.is_empty() {
            self.world.is_infinite_wave = false;
            self.world.infinite_wave_pool.clear();
            self.world.infinite_wave_cursor = 0;
            self.world.infinite_wave_max_count = 0;
            self.world.recorded_formation_slots.clear();

            for (bp, _eg) in &next_wave.enemy_blueprints {
                let is_controller = bp
                    .ability_list
                    .iter()
                    .any(|a| a == "Monster_XP_MonsterGroup_00_PassiveSkillInitiate");
                let ename = self.spawn_wave_enemy_from_blueprint(bp, is_controller);
                spawned_entries.push((ename, bp.clone()));
            }
        } else {
            // Legacy WaveSpec path (unit tests & add_wave_enemy)
            for (enemy, skills) in next_wave.enemies {
                self.add_entity(enemy, skills);
            }
            let mut w_ctx = ExecutionContext::new("__LEVEL__", "");
            self.world
                .dispatch_event("OnWaveStart", None, &mut w_ctx)?;
            self.world.sync_views();
            return Ok(());
        }

        self.world.sync_views();
        self.sync_newly_summoned_enemies();

        // 6. Initialize spawned monsters (OnListenCharacterCreate, halos, MaxHP, AbilityList OnAdd, Passive OnStart)
        for (ename, bp) in &spawned_entries {
            self.world.init_spawned_monster(ename, bp)?;
        }
        self.world.sync_views();

        // 7. Apply wave ability (e.g. FantasticStory_Wave_Ability_0001)
        self.apply_wave_ability(
            next_wave.wave_ability.as_deref(),
            &next_wave.wave_ability_params,
            next_wave.clear_previous_ability,
        )?;

        // 8. Dispatch OnWaveMonster & OnEnterBattle, then drain scheduler
        let mut wm_ctx = ExecutionContext::new("__LEVEL__", "");
        self.world
            .dispatch_event("OnWaveMonster", None, &mut wm_ctx)?;
        if !spawned_entries.is_empty() {
            let mut eb_ctx = ExecutionContext::new("__LEVEL__", "");
            self.world
                .dispatch_event("OnEnterBattle", None, &mut eb_ctx)?;
        }
        self.drain_scheduler()?;
        self.sync_newly_summoned_enemies();

        // 9. Non-infinite wave: dispatch OnListenTurnBegin on __LEVEL__
        if !next_wave.is_infinite_wave {
            let mut tb_ctx = ExecutionContext::new("__LEVEL__", "");
            tb_ctx.param_entity_id = Some("__LEVEL__".to_string());
            self.world
                .dispatch_event("OnListenTurnBegin", None, &mut tb_ctx)?;
        }

        self.world.sync_views();
        Ok(())
    }

}
