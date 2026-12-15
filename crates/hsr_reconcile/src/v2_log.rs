//! Streaming parser for Veritas `schema_version == 2` battle JSONL logs.

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetRef {
    pub uid: i64,
    pub team: String,
    pub name: String,
    pub is_servant: bool,
    pub summoner_uid: i64,
    pub entity_type: String,
}

impl TargetRef {
    pub fn from_value(v: Option<&Value>) -> Option<Self> {
        let obj = v?.as_object()?;
        Some(Self {
            uid: obj.get("uid").and_then(Value::as_i64).unwrap_or(0),
            team: obj
                .get("team")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            name: obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            is_servant: obj
                .get("is_servant")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            summoner_uid: obj
                .get("summoner_uid")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            entity_type: obj
                .get("entity_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    }

    #[inline]
    pub fn effective_player_uid(&self) -> i64 {
        if self.is_servant && self.summoner_uid > 0 {
            self.summoner_uid
        } else {
            self.uid
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BattleMeta {
    pub schema_version: u32,
    pub stage_id: i64,
    pub battle_id: i64,
    pub logic_random_seed: i64,
    pub max_cycles: u32,
    pub max_waves: u32,
    pub maze_buff_ids: Vec<i64>,
    pub final_av: f64,
    pub lineup_avatar_names: FxHashMap<i64, String>,
    pub wave0_enemies: Vec<(i64, String)>,
    pub technique_users: Vec<String>,
    pub has_explicit_technique_users: bool,
    pub entry_element: Option<String>,
    pub entry_toughness: Option<f64>,
    pub entry_actor_uid: Option<i64>,
    pub wave0_max_stance: FxHashMap<i64, f64>,
    pub pre_battle_stance: FxHashMap<i64, f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RelicSetEffect {
    pub set_id: i64,
    pub require_num: u32,
    pub key: String,
    pub ability_name: String,
    pub params: Vec<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreBattleAvatar {
    pub uid: i64,
    pub name: String,
    pub slot: usize,
    pub level: u32,
    pub promotion: u32,
    pub rank: u32,
    pub light_cone_id: i64,
    pub light_cone_level: u32,
    pub light_cone_promotion: u32,
    pub light_cone_rank: u32,
    pub enhanced_id: i64,
    pub pre_tech_initial_sp: Option<f64>,
    pub initial_sp: Option<f64>,
    pub max_hp: f64,
    pub attack: f64,
    pub defence: f64,
    pub speed: f64,
    pub crit_rate: f64,
    pub crit_dmg: f64,
    pub break_effect: f64,
    pub energy_regen_rate: f64,
    pub effect_hit_rate: f64,
    pub effect_res: f64,
    pub outgoing_healing: f64,
    pub elation: f64,
    pub panel_stats: FxHashMap<String, f64>,
    pub skill_tree: FxHashMap<i64, u32>,
    pub relic_sets_raw: Vec<(i64, i64)>,
    pub relic_set_effects: Vec<RelicSetEffect>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnemySpawn {
    pub seq: u64,
    pub av: f64,
    pub uid: i64,
    pub monster_id: i64,
    pub name: String,
    pub wave: u32,
    pub slot: usize,
    pub is_mid_battle_summon: bool,
    pub base_stats: FxHashMap<String, f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnEvent {
    pub seq: u64,
    pub av: f64,
    pub wave: u32,
    pub owner_uid: i64,
    pub owner_name: String,
    pub owner_team: String,
    pub is_env: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillUseEvent {
    pub seq: u64,
    pub av: f64,
    pub battle_started: bool,
    pub time_ms: Option<f64>,
    pub action_id: i64,
    pub actor_uid: i64,
    pub actor_team: String,
    pub actor_is_servant: bool,
    pub actor_summoner_uid: i64,
    pub caster_entity_type: String,
    pub caster_uid: i64,
    pub caster_team: String,
    pub caster_name: String,
    pub skill_config_id: i64,
    pub skill_name: String,
    pub skill_type: String,
    pub selected_target: Option<TargetRef>,
    pub targets: Vec<TargetRef>,
    pub sub_targets: Vec<TargetRef>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DamageEvent {
    pub seq: u64,
    pub av: f64,
    pub battle_started: bool,
    pub time_ms: Option<f64>,
    pub action_id: i64,
    pub attack_id: i64,
    pub hit_id: i64,
    pub hit_depth: i64,
    pub parent_hit_id: i64,
    pub attacker_uid: i64,
    pub attacker_team: String,
    pub attacker_entity_type: String,
    pub attacker_is_servant: bool,
    pub attacker_summoner_uid: i64,
    pub target_uid: i64,
    pub target_name: String,
    pub target_team: String,
    pub target_is_servant: bool,
    pub target_summoner_uid: i64,
    pub ability_name: String,
    pub modifier_name: String,
    pub damage: f64,
    pub overkill_damage: f64,
    pub is_crit: bool,
    pub damage_element: String,
    pub formula_type: String,
    pub skill_effect: String,
    pub dmg_type: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatChangeEvent {
    pub seq: u64,
    pub av: f64,
    pub battle_started: bool,
    pub time_ms: Option<f64>,
    pub entity: TargetRef,
    pub prop_type: String,
    pub prop_value: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModifierTimelineEvent {
    pub seq: u64,
    pub av: f64,
    pub battle_started: bool,
    pub is_resist: bool,
    pub is_stack: bool,
    pub caster: TargetRef,
    pub owner: TargetRef,
    pub modifier_name: String,
    pub layer: i32,
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TeamFormationEvent {
    pub seq: u64,
    pub team: String,
    pub entity_uids: Vec<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct V2BattleLog {
    pub meta: BattleMeta,
    pub pre_battle_team: Vec<PreBattleAvatar>,
    pub enemy_spawns: Vec<EnemySpawn>,
    pub team_formations: Vec<TeamFormationEvent>,
    pub turns: Vec<TurnEvent>,
    pub skill_uses: Vec<SkillUseEvent>,
    pub damages: Vec<DamageEvent>,
    pub stat_changes: Vec<StatChangeEvent>,
    pub modifier_events: Vec<ModifierTimelineEvent>,
    pub total_events: usize,
}

fn parse_f64_map(val: Option<&Value>) -> FxHashMap<String, f64> {
    let mut out = FxHashMap::default();
    if let Some(Value::Object(map)) = val {
        for (k, v) in map {
            if let Some(n) = v.as_f64() {
                out.insert(k.clone(), n);
            }
        }
    }
    out
}

fn parse_uid_f64_map(val: Option<&Value>) -> FxHashMap<i64, f64> {
    let mut out = FxHashMap::default();
    if let Some(Value::Object(map)) = val {
        for (k, v) in map {
            if let (Ok(uid), Some(n)) = (k.parse::<i64>(), v.as_f64()) {
                out.insert(uid, n);
            }
        }
    }
    out
}

/// Lightweight ISO-8601 timestamp parser returning relative milliseconds within the day/month
/// (used only for small delta comparisons `< 500ms` in `infer_friend_select_target_uid`).
fn parse_iso_time_ms(s: Option<&str>) -> Option<f64> {
    let s = s?.trim();
    let t_pos = s.find('T').or_else(|| s.find(' '))?;
    let date_part = &s[..t_pos];
    let rest = &s[t_pos + 1..];
    let mut d_parts = date_part.split('-');
    let y: i64 = d_parts.next()?.parse().ok()?;
    let m: i64 = d_parts.next()?.parse().ok()?;
    let d: i64 = d_parts.next()?.parse().ok()?;

    let time_end = rest
        .find(|c| c == 'Z' || c == '+' || c == '-')
        .unwrap_or(rest.len());
    let time_part = &rest[..time_end];
    let mut t_parts = time_part.split(':');
    let hh: i64 = t_parts.next()?.parse().ok()?;
    let mm: i64 = t_parts.next()?.parse().ok()?;
    let sec_str = t_parts.next().unwrap_or("0");
    let sec_f: f64 = sec_str.parse().ok()?;

    let days = (y - 1970) * 365 + (m - 1) * 31 + (d - 1);
    let total_secs = (days * 86400 + hh * 3600 + mm * 60) as f64 + sec_f;
    Some(total_secs * 1000.0)
}

fn parse_pre_battle_team(arr: &[Value]) -> Vec<PreBattleAvatar> {
    arr.iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let obj = item.as_object()?;
            let mut skill_tree = FxHashMap::default();
            if let Some(Value::Object(st)) = obj.get("skill_tree") {
                for (k, v) in st {
                    if let (Ok(id), Some(lv)) = (k.parse::<i64>(), v.as_u64()) {
                        skill_tree.insert(id, lv as u32);
                    }
                }
            }
            let mut relic_set_effects = Vec::new();
            let mut relic_sets_raw = Vec::new();
            if let Some(Value::Array(rsets)) = obj.get("relic_sets") {
                for rs in rsets {
                    let rs_sid = rs.get("set_id").and_then(Value::as_i64).unwrap_or(0);
                    let rs_req = rs
                        .get("require_num")
                        .or_else(|| rs.get("count"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if rs_sid > 0 && rs_req > 0 && !relic_sets_raw.contains(&(rs_sid, rs_req)) {
                        relic_sets_raw.push((rs_sid, rs_req));
                    }
                    if let Some(Value::Array(effs)) = rs.get("effects") {
                        for ef in effs {
                            let sid = ef.get("set_id").and_then(Value::as_i64).unwrap_or(rs_sid);
                            let req = ef
                                .get("require_num")
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as u32;
                            if sid > 0 && req > 0 && !relic_sets_raw.contains(&(sid, req as i64)) {
                                relic_sets_raw.push((sid, req as i64));
                            }
                            relic_set_effects.push(RelicSetEffect {
                                set_id: sid,
                                require_num: req,
                                key: ef
                                    .get("key")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                ability_name: ef
                                    .get("ability_name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                params: ef
                                    .get("params")
                                    .and_then(Value::as_array)
                                    .map(|a| a.iter().filter_map(Value::as_f64).collect())
                                    .unwrap_or_default(),
                            });
                        }
                    }
                }
            }
            Some(PreBattleAvatar {
                uid: obj.get("uid").and_then(Value::as_i64).unwrap_or(0),
                name: obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                slot: obj
                    .get("slot")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(idx),
                level: obj.get("level").and_then(Value::as_u64).unwrap_or(80) as u32,
                promotion: obj.get("promotion").and_then(Value::as_u64).unwrap_or(6) as u32,
                rank: obj.get("rank").and_then(Value::as_u64).unwrap_or(0) as u32,
                light_cone_id: obj.get("light_cone_id").and_then(Value::as_i64).unwrap_or(0),
                light_cone_level: obj
                    .get("light_cone_level")
                    .and_then(Value::as_u64)
                    .unwrap_or(80) as u32,
                light_cone_promotion: obj
                    .get("light_cone_promotion")
                    .and_then(Value::as_u64)
                    .unwrap_or(6) as u32,
                light_cone_rank: obj
                    .get("light_cone_rank")
                    .and_then(Value::as_u64)
                    .unwrap_or(1) as u32,
                enhanced_id: obj.get("enhanced_id").and_then(Value::as_i64).unwrap_or(0),
                pre_tech_initial_sp: obj.get("pre_tech_initial_sp").and_then(Value::as_f64),
                initial_sp: obj.get("initial_sp").and_then(Value::as_f64),
                max_hp: obj.get("max_hp").and_then(Value::as_f64).unwrap_or(0.0),
                attack: obj.get("attack").and_then(Value::as_f64).unwrap_or(0.0),
                defence: obj.get("defence").and_then(Value::as_f64).unwrap_or(0.0),
                speed: obj.get("speed").and_then(Value::as_f64).unwrap_or(0.0),
                crit_rate: obj.get("crit_rate").and_then(Value::as_f64).unwrap_or(0.0),
                crit_dmg: obj.get("crit_dmg").and_then(Value::as_f64).unwrap_or(0.0),
                break_effect: obj
                    .get("break_effect")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                energy_regen_rate: obj
                    .get("energy_regen_rate")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0),
                effect_hit_rate: obj
                    .get("effect_hit_rate")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                effect_res: obj.get("effect_res").and_then(Value::as_f64).unwrap_or(0.0),
                outgoing_healing: obj
                    .get("outgoing_healing")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                elation: obj.get("elation").and_then(Value::as_f64).unwrap_or(0.0),
                panel_stats: parse_f64_map(obj.get("panel_stats")),
                skill_tree,
                relic_sets_raw,
                relic_set_effects,
            })
        })
        .collect()
}

fn collect_avatar_names(ev: &str, data: &serde_json::Map<String, Value>, out: &mut FxHashMap<i64, String>) {
    if ev == "OnSetBattleLineup" {
        if let Some(Value::Array(avs)) = data.get("avatars") {
            for a in avs {
                let uid = a.get("id").and_then(Value::as_i64).unwrap_or(0);
                let name = a.get("name").and_then(Value::as_str).unwrap_or("").trim();
                if uid > 0 && !name.is_empty() {
                    out.entry(uid).or_insert_with(|| name.to_string());
                }
            }
        }
        if let Some(Value::Array(pbs)) = data.get("team_pre_battle") {
            for pb in pbs {
                let uid = pb.get("uid").and_then(Value::as_i64).unwrap_or(0);
                let name = pb.get("name").and_then(Value::as_str).unwrap_or("").trim();
                if uid > 0 && !name.is_empty() {
                    out.entry(uid).or_insert_with(|| name.to_string());
                }
            }
        }
    } else if ev == "OnBattleBegin" {
        for key in ["pre_battle_team", "team"] {
            if let Some(Value::Array(ms)) = data.get(key) {
                for m in ms {
                    let uid = m.get("uid").and_then(Value::as_i64).unwrap_or(0);
                    let name = m.get("name").and_then(Value::as_str).unwrap_or("").trim();
                    if uid > 0 && !name.is_empty() {
                        out.entry(uid).or_insert_with(|| name.to_string());
                    }
                }
            }
        }
    }
}

fn merge_maze_buff_ids(val: Option<&Value>, out: &mut Vec<i64>) {
    if let Some(Value::Array(ids)) = val {
        for raw in ids {
            let bid = raw.as_i64().unwrap_or(0);
            if bid > 0 && !out.contains(&bid) {
                out.push(bid);
            }
        }
    }
}

fn parse_pre_battle_team_sorted(arr: &[Value]) -> Vec<PreBattleAvatar> {
    let mut team = parse_pre_battle_team(arr);
    team.sort_by_key(|a| a.slot);
    team
}

/// Parse a Veritas V2 JSONL battle log from disk.
///
/// Enforces the V2 contract: `schema_version == 2` and non-empty pre-battle team stats.
pub fn parse_v2_log(path: &Path) -> io::Result<V2BattleLog> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut log = V2BattleLog::default();
    let mut battle_begun = false;
    let mut current_av = 0.0_f64;
    let mut current_wave = 0_u32;
    let mut enhanced_by_uid: FxHashMap<i64, i64> = FxHashMap::default();

    for (line_no, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: Value = serde_json::from_str(trimmed).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}:{}: {e}", path.display(), line_no + 1),
            )
        })?;
        log.total_events += 1;

        let ev = rec.get("event").and_then(Value::as_str).unwrap_or("");
        let time_ms = parse_iso_time_ms(rec.get("time").and_then(Value::as_str));
        let Some(data) = rec.get("data").and_then(Value::as_object) else {
            continue;
        };
        let seq = data
            .get("seq")
            .and_then(Value::as_u64)
            .or_else(|| rec.get("index").and_then(Value::as_u64))
            .unwrap_or(0);

        match ev {
            "OnSetBattleLineup" => {
                collect_avatar_names(ev, data, &mut log.meta.lineup_avatar_names);
                if let Some(Value::Object(enh_map)) = data.get("enhanced_ids") {
                    for (k, v) in enh_map {
                        if let (Ok(u), Some(ev_id)) = (k.parse::<i64>(), v.as_i64()) {
                            if u > 0 && ev_id > 0 {
                                enhanced_by_uid.insert(u, ev_id);
                            }
                        }
                    }
                }
                merge_maze_buff_ids(data.get("maze_buff_ids"), &mut log.meta.maze_buff_ids);
                if let Some(Value::Array(team)) = data.get("team_pre_battle") {
                    if !team.is_empty() {
                        log.pre_battle_team = parse_pre_battle_team_sorted(team);
                    }
                }
            }
            "OnBattleBegin" => {
                battle_begun = true;
                collect_avatar_names(ev, data, &mut log.meta.lineup_avatar_names);
                log.meta.schema_version = data
                    .get("schema_version")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                log.meta.stage_id = data.get("stage_id").and_then(Value::as_i64).unwrap_or(0);
                log.meta.battle_id = data.get("battle_id").and_then(Value::as_i64).unwrap_or(0);
                log.meta.logic_random_seed = data
                    .get("logic_random_seed")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                log.meta.max_cycles = data
                    .get("max_cycles")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                log.meta.max_waves = data
                    .get("max_waves")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                merge_maze_buff_ids(data.get("maze_buff_ids"), &mut log.meta.maze_buff_ids);
                if let Some(Value::Array(team_snap)) = data.get("team") {
                    for m in team_snap {
                        let u = m.get("uid").and_then(Value::as_i64).unwrap_or(0);
                        let eid = m.get("enhanced_id").and_then(Value::as_i64).unwrap_or(0);
                        if u > 0 && eid > 0 {
                            enhanced_by_uid.insert(u, eid);
                        }
                    }
                }
                if let Some(Value::Array(team)) = data.get("pre_battle_team") {
                    if !team.is_empty() {
                        log.pre_battle_team = parse_pre_battle_team_sorted(team);
                    }
                }
                if log.pre_battle_team.is_empty() {
                    if let Some(Value::Array(team_snap)) = data.get("team") {
                        let has_panel = team_snap.iter().any(|t| {
                            t.get("panel_stats")
                                .and_then(Value::as_object)
                                .is_some_and(|m| !m.is_empty())
                        });
                        if has_panel {
                            log.pre_battle_team = parse_pre_battle_team_sorted(team_snap);
                        }
                    }
                }
                if let Some(Value::Array(w0s)) = data.get("wave0_enemies") {
                    for w0 in w0s {
                        if let Some(wuid) = w0.get("uid").and_then(Value::as_i64) {
                            let wname = w0
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            log.meta.wave0_enemies.push((wuid, wname));
                            if let Some(ms) = w0
                                .get("base_stats")
                                .and_then(|b| b.get("properties"))
                                .and_then(|p| p.get("MaxStance"))
                                .and_then(Value::as_f64)
                            {
                                if ms > 0.0 {
                                    log.meta.wave0_max_stance.entry(wuid).or_insert(ms);
                                }
                            }
                        }
                    }
                }
                if let Some(Value::Array(tus)) = data.get("technique_users") {
                    log.meta.has_explicit_technique_users = true;
                    for tu in tus {
                        if let Some(s) = tu.as_str() {
                            log.meta.technique_users.push(s.to_string());
                        } else if let Some(u) = tu.as_i64() {
                            log.meta.technique_users.push(u.to_string());
                        }
                    }
                }
                log.meta.entry_element = data
                    .get("entry_element")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
                if let Some(et) = data.get("entry_toughness").and_then(Value::as_f64) {
                    log.meta.entry_toughness = Some(et);
                }
                if let Some(eau) = data.get("entry_actor_uid").and_then(Value::as_i64) {
                    log.meta.entry_actor_uid = Some(eau);
                }
                for (k, v) in parse_uid_f64_map(data.get("wave0_max_stance")) {
                    log.meta.wave0_max_stance.insert(k, v);
                }
                for (k, v) in parse_uid_f64_map(data.get("pre_battle_stance")) {
                    log.meta.pre_battle_stance.insert(k, v);
                }
            }
            "OnUpdateWave" => {
                current_wave = data.get("wave").and_then(Value::as_u64).unwrap_or(0) as u32;
            }
            "OnUpdateTeamFormation" => {
                let team = data
                    .get("team")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let entity_uids = data
                    .get("entities")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|e| e.get("uid").and_then(Value::as_i64))
                            .filter(|&u| u > 0)
                            .collect()
                    })
                    .unwrap_or_default();
                log.team_formations.push(TeamFormationEvent {
                    seq,
                    team,
                    entity_uids,
                });
            }
            "OnInitializeEnemy" => {
                let enemy_obj = data.get("enemy").and_then(Value::as_object);
                let uid = enemy_obj
                    .and_then(|e| e.get("uid"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let monster_id = data
                    .get("monster_id")
                    .and_then(Value::as_i64)
                    .or_else(|| enemy_obj.and_then(|e| e.get("id")).and_then(Value::as_i64))
                    .unwrap_or(0);
                let name = enemy_obj
                    .and_then(|e| e.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let wave = data
                    .get("wave")
                    .and_then(Value::as_u64)
                    .unwrap_or(current_wave as u64) as u32;
                let slot = data.get("slot").and_then(Value::as_u64).unwrap_or(0) as usize;
                let base_stats = parse_f64_map(
                    enemy_obj
                        .and_then(|e| e.get("base_stats"))
                        .and_then(|b| b.get("properties")),
                );
                if !battle_begun && uid > 0 {
                    if let Some(&ms) = base_stats.get("MaxStance") {
                        if ms > 0.0 {
                            log.meta.wave0_max_stance.entry(uid).or_insert(ms);
                        }
                    }
                }
                log.enemy_spawns.push(EnemySpawn {
                    seq,
                    av: current_av,
                    uid,
                    monster_id,
                    name,
                    wave,
                    slot,
                    is_mid_battle_summon: battle_begun,
                    base_stats,
                });
            }
            "OnTurnBegin" => {
                if let Some(av) = data
                    .get("action_value")
                    .or_else(|| data.get("av"))
                    .and_then(Value::as_f64)
                {
                    current_av = av;
                }
                let owner = data
                    .get("turn_owner")
                    .or_else(|| data.get("owner"))
                    .and_then(Value::as_object);
                log.turns.push(TurnEvent {
                    seq,
                    av: current_av,
                    wave: current_wave,
                    owner_uid: owner
                        .and_then(|o| o.get("uid"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    owner_name: owner
                        .and_then(|o| o.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    owner_team: owner
                        .and_then(|o| o.get("team"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    is_env: owner.is_none(),
                });
            }
            "OnUseSkill" => {
                let actor = data.get("avatar").and_then(Value::as_object);
                let caster = data.get("caster").and_then(Value::as_object);
                let actor_or_caster = actor.or(caster);
                let skill = data.get("skill").and_then(Value::as_object);
                let targets = data
                    .get("targets")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| TargetRef::from_value(Some(v)))
                            .collect()
                    })
                    .unwrap_or_default();
                let sub_targets = data
                    .get("sub_targets")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| TargetRef::from_value(Some(v)))
                            .collect()
                    })
                    .unwrap_or_default();
                log.skill_uses.push(SkillUseEvent {
                    seq,
                    av: current_av,
                    battle_started: battle_begun,
                    time_ms,
                    action_id: data.get("action_id").and_then(Value::as_i64).unwrap_or(0),
                    actor_uid: actor_or_caster
                        .and_then(|a| a.get("uid"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    actor_team: actor_or_caster
                        .and_then(|a| a.get("team"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    actor_is_servant: actor_or_caster
                        .and_then(|a| a.get("is_servant"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    actor_summoner_uid: actor_or_caster
                        .and_then(|a| a.get("summoner_uid"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    caster_entity_type: caster
                        .and_then(|c| c.get("entity_type"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    caster_uid: caster
                        .and_then(|c| c.get("uid"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    caster_team: caster
                        .and_then(|c| c.get("team"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    caster_name: caster
                        .and_then(|c| c.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    skill_config_id: skill
                        .and_then(|s| s.get("skill_config_id"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    skill_name: skill
                        .and_then(|s| s.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    skill_type: skill
                        .and_then(|s| s.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    selected_target: TargetRef::from_value(data.get("selected_target")),
                    targets,
                    sub_targets,
                });
            }
            "OnDamage" => {
                let attacker = data.get("attacker").and_then(Value::as_object);
                let atk_detail = data.get("attacker_detail").and_then(Value::as_object);
                let target = data.get("target").and_then(Value::as_object);
                let tgt_detail = data.get("target_detail").and_then(Value::as_object);
                log.damages.push(DamageEvent {
                    seq,
                    av: current_av,
                    battle_started: battle_begun,
                    time_ms,
                    action_id: data.get("action_id").and_then(Value::as_i64).unwrap_or(0),
                    attack_id: data.get("attack_id").and_then(Value::as_i64).unwrap_or(0),
                    hit_id: data.get("hit_id").and_then(Value::as_i64).unwrap_or(0),
                    hit_depth: data.get("hit_depth").and_then(Value::as_i64).unwrap_or(0),
                    parent_hit_id: data
                        .get("parent_hit_id")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    attacker_uid: attacker
                        .and_then(|a| a.get("uid"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    attacker_team: attacker
                        .and_then(|a| a.get("team"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    attacker_entity_type: atk_detail
                        .and_then(|d| d.get("entity_type"))
                        .or_else(|| attacker.and_then(|a| a.get("entity_type")))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    attacker_is_servant: atk_detail
                        .and_then(|d| d.get("is_servant"))
                        .or_else(|| attacker.and_then(|a| a.get("is_servant")))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    attacker_summoner_uid: atk_detail
                        .and_then(|d| d.get("summoner_uid"))
                        .or_else(|| attacker.and_then(|a| a.get("summoner_uid")))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    target_uid: target
                        .and_then(|t| t.get("uid"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    target_name: target
                        .and_then(|t| t.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    target_team: target
                        .and_then(|t| t.get("team"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    target_is_servant: tgt_detail
                        .and_then(|d| d.get("is_servant"))
                        .or_else(|| target.and_then(|t| t.get("is_servant")))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    target_summoner_uid: tgt_detail
                        .and_then(|d| d.get("summoner_uid"))
                        .or_else(|| target.and_then(|t| t.get("summoner_uid")))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    ability_name: data
                        .get("ability_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    modifier_name: data
                        .get("modifier_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    damage: data.get("damage").and_then(Value::as_f64).unwrap_or(0.0),
                    overkill_damage: data
                        .get("overkill_damage")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    is_crit: data
                        .get("is_crit")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    damage_element: data
                        .get("damage_element")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    formula_type: data
                        .get("formula_type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    skill_effect: data
                        .get("skill_effect")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    dmg_type: data
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                });
            }
            "OnStatChange" => {
                let entity = TargetRef::from_value(data.get("entity")).unwrap_or_default();
                let prop = data.get("property").and_then(Value::as_object);
                let prop_type = prop
                    .and_then(|p| p.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let prop_value = prop
                    .and_then(|p| p.get("value"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                if !battle_begun
                    && entity.team == "Enemy"
                    && entity.uid > 0
                    && prop_type == "CurrentStance"
                {
                    log.meta
                        .pre_battle_stance
                        .entry(entity.uid)
                        .or_insert(prop_value);
                }
                log.stat_changes.push(StatChangeEvent {
                    seq,
                    av: current_av,
                    battle_started: battle_begun,
                    time_ms,
                    entity,
                    prop_type,
                    prop_value,
                });
            }
            "OnModifierAdd" | "OnModifierStack" => {
                let caster = TargetRef::from_value(data.get("caster")).unwrap_or_default();
                let owner = TargetRef::from_value(data.get("owner")).unwrap_or_default();
                let modifier_name = data
                    .get("modifier_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let layer = data.get("layer").and_then(Value::as_i64).unwrap_or(1) as i32;
                let flags = data
                    .get("behavior_flags")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(|s| s.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                log.modifier_events.push(ModifierTimelineEvent {
                    seq,
                    av: current_av,
                    battle_started: battle_begun,
                    is_resist: false,
                    is_stack: ev == "OnModifierStack",
                    caster,
                    owner,
                    modifier_name,
                    layer,
                    flags,
                });
            }
            "OnModifierResist" => {
                let caster = TargetRef::from_value(data.get("attacker")).unwrap_or_default();
                let owner = TargetRef::from_value(data.get("target")).unwrap_or_default();
                let flags = data
                    .get("flags")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(|s| s.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                log.modifier_events.push(ModifierTimelineEvent {
                    seq,
                    av: current_av,
                    battle_started: battle_begun,
                    is_resist: true,
                    is_stack: false,
                    caster,
                    owner,
                    modifier_name: String::new(),
                    layer: 0,
                    flags,
                });
            }
            "OnBattleEnd" => {
                log.meta.final_av = data
                    .get("action_value")
                    .and_then(Value::as_f64)
                    .unwrap_or(current_av);
            }
            _ => {}
        }
    }

    if !enhanced_by_uid.is_empty() {
        for av in &mut log.pre_battle_team {
            if av.enhanced_id <= 0 {
                if let Some(&eid) = enhanced_by_uid.get(&av.uid) {
                    av.enhanced_id = eid;
                }
            }
        }
    }

    if log.meta.final_av <= 0.0 {
        if let Some(last_t) = log.turns.last() {
            log.meta.final_av = last_t.av;
        }
    }

    if log.meta.schema_version != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: expected V2 schema_version == 2, got {}",
                path.display(),
                log.meta.schema_version
            ),
        ));
    }
    if log.pre_battle_team.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: missing pre_battle_team / team_pre_battle", path.display()),
        ));
    }

    Ok(log)
}
