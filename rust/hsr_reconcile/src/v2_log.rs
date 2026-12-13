//! Streaming parser for Veritas `schema_version == 2` battle JSONL logs.

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BattleMeta {
    pub schema_version: u32,
    pub stage_id: i64,
    pub battle_id: i64,
    pub logic_random_seed: i64,
    pub max_cycles: u32,
    pub max_waves: u32,
    pub maze_buff_ids: Vec<i64>,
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
    pub relic_set_effects: Vec<RelicSetEffect>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnemySpawn {
    pub seq: u64,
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
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillUseEvent {
    pub seq: u64,
    pub av: f64,
    pub action_id: i64,
    pub actor_uid: i64,
    pub actor_team: String,
    pub skill_config_id: i64,
    pub skill_name: String,
    pub skill_type: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DamageEvent {
    pub seq: u64,
    pub av: f64,
    pub action_id: i64,
    pub attack_id: i64,
    pub hit_id: i64,
    pub attacker_uid: i64,
    pub attacker_team: String,
    pub target_uid: i64,
    pub target_name: String,
    pub target_team: String,
    pub ability_name: String,
    pub damage: f64,
    pub overkill_damage: f64,
    pub is_crit: bool,
    pub damage_element: String,
    pub formula_type: String,
    pub skill_effect: String,
    pub dmg_type: String,
}

#[derive(Debug, Clone, Default)]
pub struct V2BattleLog {
    pub meta: BattleMeta,
    pub pre_battle_team: Vec<PreBattleAvatar>,
    pub enemy_spawns: Vec<EnemySpawn>,
    pub turns: Vec<TurnEvent>,
    pub skill_uses: Vec<SkillUseEvent>,
    pub damages: Vec<DamageEvent>,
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
            if let Some(Value::Array(rsets)) = obj.get("relic_sets") {
                for rs in rsets {
                    if let Some(Value::Array(effs)) = rs.get("effects") {
                        for ef in effs {
                            relic_set_effects.push(RelicSetEffect {
                                set_id: ef.get("set_id").and_then(Value::as_i64).unwrap_or(0),
                                require_num: ef
                                    .get("require_num")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0) as u32,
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
                relic_set_effects,
            })
        })
        .collect()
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
                if let Some(Value::Array(ids)) = data.get("maze_buff_ids") {
                    log.meta.maze_buff_ids = ids.iter().filter_map(Value::as_i64).collect();
                }
                if let Some(Value::Array(team)) = data.get("team_pre_battle") {
                    if !team.is_empty() {
                        log.pre_battle_team = parse_pre_battle_team(team);
                    }
                }
            }
            "OnBattleBegin" => {
                battle_begun = true;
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
                if let Some(Value::Array(ids)) = data.get("maze_buff_ids") {
                    log.meta.maze_buff_ids = ids.iter().filter_map(Value::as_i64).collect();
                }
                if log.pre_battle_team.is_empty() {
                    if let Some(Value::Array(team)) = data.get("pre_battle_team") {
                        log.pre_battle_team = parse_pre_battle_team(team);
                    }
                }
            }
            "OnUpdateWave" => {
                current_wave = data.get("wave").and_then(Value::as_u64).unwrap_or(0) as u32;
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
                log.enemy_spawns.push(EnemySpawn {
                    seq,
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
                });
            }
            "OnUseSkill" => {
                let actor = data
                    .get("avatar")
                    .or_else(|| data.get("caster"))
                    .and_then(Value::as_object);
                let skill = data.get("skill").and_then(Value::as_object);
                log.skill_uses.push(SkillUseEvent {
                    seq,
                    av: current_av,
                    action_id: data.get("action_id").and_then(Value::as_i64).unwrap_or(0),
                    actor_uid: actor
                        .and_then(|a| a.get("uid"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    actor_team: actor
                        .and_then(|a| a.get("team"))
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
                });
            }
            "OnDamage" => {
                let attacker = data.get("attacker").and_then(Value::as_object);
                let target = data.get("target").and_then(Value::as_object);
                log.damages.push(DamageEvent {
                    seq,
                    av: current_av,
                    action_id: data.get("action_id").and_then(Value::as_i64).unwrap_or(0),
                    attack_id: data.get("attack_id").and_then(Value::as_i64).unwrap_or(0),
                    hit_id: data.get("hit_id").and_then(Value::as_i64).unwrap_or(0),
                    attacker_uid: attacker
                        .and_then(|a| a.get("uid"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    attacker_team: attacker
                        .and_then(|a| a.get("team"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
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
                    ability_name: data
                        .get("ability_name")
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
            _ => {}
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
