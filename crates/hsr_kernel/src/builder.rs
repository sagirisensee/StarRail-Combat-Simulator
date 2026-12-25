//! Pure-Rust `t=0` Battle Builder & 7-Phase Bootstrap (`hsr_kernel::builder`).
//!
//! Replaces Python `simulator/vm/factory.py`, `simulator/vm/runtime.py` (`register_character`,
//! `enter_battle`), `simulator/vm/stage_director.py` (7-phase bootstrap), and
//! `simulator/vm/rust_bridge.py` (`export_sim_to_rust`).

use crate::damage::CritMode;
use crate::entity::{Entity, EntityId};
use crate::simulator::{ActorSkillSet, TurnSimulator};
use crate::sp::SkillPointManager;
use crate::status::StatType;
use crate::vm::executor::{
    AvatarChangeBlueprint, BattleEventBlueprint, BattleEventSkillMeta, CommonSkillDef,
    ElationSkillSpec, ServantBlueprint, SummonMonsterBlueprint,
};
use crate::vm::target_alias::ExecutionContext;
use hsr_data::ability_index::AbilityIndex;
use hsr_data::character::{
    get_avatar_base_stats, get_equipment_ability, get_relic_ability,
    get_servant_base_inheritance, load_character, load_servant, parse_skill_tree_overrides,
    CompiledCharacterSpec,
};
use hsr_data::excel::{
    dotnet_hash, normalize_element, unwrap_excel_f64, unwrap_excel_i64, ExcelTables,
};
use hsr_data::stage::{
    collect_monster_blueprint_extras, compile_monster_ai_json, load_stage,
    resolve_maze_buff_abilities, resolve_stage_invasion, CompiledBattleEventSpec,
    CompiledMonsterSpec, CompiledStageSpec,
};
use hsr_data::GameDataLoader;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAZE_BUFF_PARAM_HASHES: [i32; 5] = [462955996, 59671469, 1625755410, 866240523, -1862642832];
const BUILTIN_STANCE_HASHES: [i32; 3] = [1659254037, 1182064154, -1315627076];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreBattlePanelStats {
    pub raw: FxHashMap<String, f64>,
}

impl PreBattlePanelStats {
    pub fn from_map(raw: FxHashMap<String, f64>) -> Self {
        Self { raw }
    }

    #[inline]
    pub fn get(&self, key: &str) -> Option<f64> {
        self.raw.get(key).copied()
    }

    pub fn is_complete(&self) -> bool {
        self.get("MaxHP").unwrap_or(0.0) > 0.0
            && self.get("Attack").unwrap_or(0.0) > 0.0
            && self.get("Defence").unwrap_or(0.0) > 0.0
            && self.get("Speed").unwrap_or(0.0) > 0.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamMemberSetup {
    pub avatar_id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_level")]
    pub level: i64,
    #[serde(default)]
    pub promotion: Option<i64>,
    #[serde(default)]
    pub eidolon: i64,
    #[serde(default)]
    pub enhanced: bool,
    #[serde(default)]
    pub ex_ranks: Vec<i64>,
    #[serde(default)]
    pub light_cone_id: Option<i64>,
    #[serde(default = "default_level")]
    pub light_cone_level: i64,
    #[serde(default)]
    pub light_cone_promotion: Option<i64>,
    #[serde(default = "default_one")]
    pub light_cone_superimposition: i64,
    /// `(set_id, pieces)` pairs (e.g. `(105, 2), (105, 4)` or `(105, 4)` — 4pc auto-includes 2pc if missing).
    #[serde(default)]
    pub relic_sets: Vec<(i64, i64)>,
    #[serde(default)]
    pub skill_levels: FxHashMap<String, i64>,
    #[serde(default)]
    pub skill_tree: FxHashMap<i64, i64>,
    #[serde(default)]
    pub disabled_traces: Vec<String>,
    #[serde(default)]
    pub pre_battle_panel: Option<PreBattlePanelStats>,
    #[serde(default = "default_policy")]
    pub policy: String,
    #[serde(default)]
    pub default_ally_target: Option<String>,
    #[serde(default)]
    pub initial_energy: Option<f64>,
    #[serde(default)]
    pub initial_hp: Option<f64>,
}

fn default_level() -> i64 {
    80
}
fn default_one() -> i64 {
    1
}
fn default_policy() -> String {
    "E".to_string()
}

impl Default for TeamMemberSetup {
    fn default() -> Self {
        Self {
            avatar_id: 0,
            name: String::new(),
            level: 80,
            promotion: None,
            eidolon: 0,
            enhanced: false,
            ex_ranks: Vec::new(),
            light_cone_id: None,
            light_cone_level: 80,
            light_cone_promotion: None,
            light_cone_superimposition: 1,
            relic_sets: Vec::new(),
            skill_levels: FxHashMap::default(),
            skill_tree: FxHashMap::default(),
            disabled_traces: Vec::new(),
            pre_battle_panel: None,
            policy: "E".to_string(),
            default_ally_target: None,
            initial_energy: None,
            initial_hp: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BattleSetupSpec {
    pub stage_id: i64,
    pub team: Vec<TeamMemberSetup>,
    #[serde(default)]
    pub technique_users: Vec<String>,
    #[serde(default)]
    pub extra_maze_buff_ids: Vec<i64>,
    #[serde(default = "default_sp")]
    pub initial_sp: i32,
    #[serde(default)]
    pub initial_energies: FxHashMap<String, f64>,
    #[serde(default)]
    pub override_initial_hps: FxHashMap<String, f64>,
    #[serde(default)]
    pub auto_ult: bool,
    #[serde(default)]
    pub crit_mode: Option<CritMode>,
    #[serde(default)]
    pub team_leader: Option<String>,
    #[serde(default)]
    pub entry_element: Option<String>,
    #[serde(default)]
    pub entry_toughness: Option<f64>,
    #[serde(default)]
    pub defer_opening_drain: bool,
}

fn default_sp() -> i32 {
    3
}

impl Default for BattleSetupSpec {
    fn default() -> Self {
        Self {
            stage_id: 0,
            team: Vec::new(),
            technique_users: Vec::new(),
            extra_maze_buff_ids: Vec::new(),
            initial_sp: 3,
            initial_energies: FxHashMap::default(),
            override_initial_hps: FxHashMap::default(),
            auto_ult: false,
            crit_mode: None,
            team_leader: None,
            entry_element: None,
            entry_toughness: None,
            defer_opening_drain: false,
        }
    }
}

struct CompiledMemberArtifacts {
    entity_name: String,
    setup: TeamMemberSetup,
    char_spec: CompiledCharacterSpec,
    skill_set: ActorSkillSet,
    passive_abilities: Vec<String>,
    lc_ability: Option<(String, FxHashMap<i32, f64>)>,
    relic_abilities: Vec<(String, FxHashMap<i32, f64>)>,
    servant_bp: Option<ServantBlueprint>,
    servant_preload_abilities: Vec<String>,
    servant_ability_stance_lists: FxHashMap<String, Vec<f64>>,
    servant_ability_stance_damage_types: FxHashMap<String, Option<String>>,
    skill_props: FxHashMap<String, FxHashMap<String, f64>>,
    elation_skills: Vec<ElationSkillSpec>,
    entity_skill_list: Vec<(String, String)>,
    entity_skills_by_key: FxHashMap<String, (String, String)>,
    hold_turn_skills: FxHashSet<String>,
    damaging_control_skills: FxHashSet<String>,
    entity_skill_tags: FxHashMap<String, Vec<(i32, i32)>>,
    avatar_base_type: String,
}

/// Normalize `(set_id, pieces)` list so 4-piece sets always include their 2-piece pair.
fn normalize_relic_pairs(raw: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut has_pair: FxHashSet<(i64, i64)> = FxHashSet::default();
    let mut out = Vec::new();
    for &(sid, pcs) in raw {
        if pcs >= 4 && has_pair.insert((sid, 2)) {
            out.push((sid, 2));
        }
        if has_pair.insert((sid, pcs)) {
            out.push((sid, pcs));
        }
    }
    out
}

fn build_skill_set_and_props(
    tables: &mut ExcelTables,
    _ability_index: &AbilityIndex,
    char_spec: &CompiledCharacterSpec,
    is_servant: bool,
) -> Result<
    (
        ActorSkillSet,
        FxHashMap<String, FxHashMap<String, f64>>,
        Vec<ElationSkillSpec>,
        Vec<(String, String)>,
        FxHashMap<String, (String, String)>,
        FxHashSet<String>,
        FxHashSet<String>,
        FxHashMap<String, Vec<(i32, i32)>>,
    ),
    String,
> {
    let mut ss = ActorSkillSet::default();
    let mut skill_props: FxHashMap<String, FxHashMap<String, f64>> = FxHashMap::default();
    let mut elation_skills: Vec<ElationSkillSpec> = Vec::new();
    let mut entity_skill_list: Vec<(String, String)> = Vec::new();
    let mut entity_skills_by_key: FxHashMap<String, (String, String)> = FxHashMap::default();
    let mut hold_turn_skills: FxHashSet<String> = FxHashSet::default();
    let mut damaging_control_skills: FxHashSet<String> = FxHashSet::default();
    let mut entity_skill_tags: FxHashMap<String, Vec<(i32, i32)>> = FxHashMap::default();

    let mut sk_cfg_by_name: FxHashMap<String, &Value> = FxHashMap::default();
    if let Some(slist) = char_spec.config.get("SkillList").and_then(Value::as_array) {
        for sk in slist {
            if let Some(nm) = sk.get("Name").and_then(Value::as_str) {
                sk_cfg_by_name.insert(nm.to_string(), sk);
            }
        }
    }
    let mut sa_by_skill: FxHashMap<String, Vec<String>> = FxHashMap::default();
    if let Some(salist) = char_spec.config.get("SkillAbilityList").and_then(Value::as_array) {
        for item in salist {
            let sk_k = item.get("Skill").and_then(Value::as_str).unwrap_or("");
            if sk_k.is_empty() {
                continue;
            }
            let abs: Vec<String> = item
                .get("AbilityList")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.to_string())
                        .collect()
                })
                .unwrap_or_default();
            sa_by_skill.insert(sk_k.to_string(), abs);
        }
    }

    let skill_ids: Vec<i64> = if is_servant {
        tables
            .servants
            .as_ref()
            .and_then(|m| m.get(&char_spec.unit_id))
            .and_then(|r| r.get("SkillIDList"))
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
            .unwrap_or_default()
    } else {
        tables
            .get_avatar_config(char_spec.unit_id, char_spec.enhanced)
            .map_err(|e| e.to_string())?
            .and_then(|r| r.get("SkillList").and_then(Value::as_array).cloned())
            .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
            .unwrap_or_default()
    };

    let skill_rows = if is_servant {
        tables.servant_skills.as_ref().unwrap()
    } else {
        tables.avatar_skills.as_ref().unwrap()
    };

    let mut sp_cost_by_key: FxHashMap<String, i32> = FxHashMap::default();
    let mut atk_type_by_key: FxHashMap<String, String> = FxHashMap::default();
    let mut sp_need_by_key: FxHashMap<String, f64> = FxHashMap::default();
    let mut skill_id_by_key: FxHashMap<String, i64> = FxHashMap::default();

    for sid in skill_ids {
        if sid <= 0 {
            continue;
        }
        let lv = char_spec.skill_levels.get(&sid).copied().unwrap_or(1);
        let Some(row) = skill_rows.get(&(sid, lv)).or_else(|| skill_rows.get(&(sid, 1))) else {
            continue;
        };
        let tkey = row
            .get("SkillTriggerKey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if tkey.is_empty() {
            continue;
        }
        skill_id_by_key.insert(tkey.clone(), sid);
        let atk_type = row
            .get("AttackType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !is_servant {
            let eff_atk = if !atk_type.is_empty() {
                atk_type.as_str()
            } else if tkey == "Skill01" {
                "Normal"
            } else {
                ""
            };
            let ctrl_k = match eff_atk {
                "Normal" => Some("ControlSkill01"),
                "BPSkill" => Some("ControlSkill02"),
                "Ultra" => Some("ControlSkill03"),
                _ => None,
            };
            let sk_eff = row.get("SkillEffect").and_then(Value::as_str).unwrap_or("");
            if let Some(ck) = ctrl_k {
                if matches!(sk_eff, "SingleAttack" | "Blast" | "AoEAttack" | "Bounce") {
                    damaging_control_skills.insert(ck.to_string());
                }
            }
        }
        if matches!(
            row.get("SkillEffect").and_then(Value::as_str).unwrap_or(""),
            "SingleAttack" | "Blast" | "AoEAttack" | "Bounce"
        ) {
            ss.damaging_skill_keys.insert(tkey.clone());
        }
        let sp_base = unwrap_excel_f64(row.get("SPBase"), 0.0);
        let sp_need = unwrap_excel_f64(row.get("SPNeed"), 0.0);
        let bp_need = unwrap_excel_i64(row.get("BPNeed"), 0) as i32;
        let bp_add = unwrap_excel_i64(row.get("BPAdd"), 0) as i32;
        let hide_in_ui = row
            .get("HideInUI")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut props = FxHashMap::default();
        if bp_need != 0 {
            props.insert("BPNeed".to_string(), bp_need as f64);
        }
        if bp_add != 0 {
            props.insert("BPAdd".to_string(), bp_add as f64);
        }
        if sp_base != 0.0 {
            props.insert("SPBase".to_string(), sp_base);
        }
        if sp_need != 0.0 {
            props.insert("SPNeed".to_string(), sp_need);
        }
        if let Some(ssl) = row.get("ShowStanceList").and_then(Value::as_array) {
            if let Some(v) = ssl.first() {
                props.insert("Stance_One".to_string(), unwrap_excel_f64(Some(v), 0.0));
            }
            if let Some(v) = ssl.get(1) {
                props.insert("Stance_All".to_string(), unwrap_excel_f64(Some(v), 0.0));
            }
            if let Some(v) = ssl.get(2) {
                props.insert("Stance_Spread".to_string(), unwrap_excel_f64(Some(v), 0.0));
            }
        }
        if !props.is_empty() {
            skill_props.insert(tkey.clone(), props);
        }

        if sp_base != 0.0 {
            ss.skill_sp_bases.insert(tkey.clone(), sp_base);
        }
        if sp_need > 0.0 {
            ss.skill_sp_needs.insert(tkey.clone(), sp_need);
            sp_need_by_key.insert(tkey.clone(), sp_need);
        }
        atk_type_by_key.insert(tkey.clone(), atk_type.clone());

        let cost = if bp_need > 0 {
            bp_need
        } else if bp_add > 0 {
            -bp_add
        } else if bp_need < 0 && !hide_in_ui {
            bp_need
        } else {
            0
        };
        sp_cost_by_key.insert(tkey.clone(), cost);
    }

    // Populate abilities, skill_list, hold_turn_skills, elation_skills, skill_tags
    for (idx_sk, sk_cfg) in char_spec
        .config
        .get("SkillList")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let sk_name = sk_cfg.get("Name").and_then(Value::as_str).unwrap_or("");
        if sk_name.is_empty() {
            continue;
        }
        let mut entry_ab = sk_cfg
            .get("EntryAbility")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if entry_ab.is_empty() {
            if let Some(first_ab) = sa_by_skill.get(sk_name).and_then(|v| v.first()) {
                entry_ab = first_ab.clone();
            }
        }
        if !entry_ab.is_empty() {
            ss.skill_abilities_by_key
                .insert(sk_name.to_string(), entry_ab.clone());
            if ss.damaging_skill_keys.contains(sk_name) {
                ss.damaging_skill_keys.insert(entry_ab.clone());
            }
        }
        if let Some(&sid) = skill_id_by_key.get(sk_name) {
            ss.skill_ids_by_key.insert(sk_name.to_string(), sid as i32);
        }
        if let Some(children) = sk_cfg.get("ChildSkillList").and_then(Value::as_array) {
            let names: Vec<String> = children
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if !names.is_empty() {
                ss.skill_child_lists.insert(sk_name.to_string(), names);
            }
        }
        if let Some(ti) = sk_cfg.get("TargetInfo").filter(|v| v.is_object()) {
            ss.skill_target_infos.insert(sk_name.to_string(), ti.clone());
        }
        let mut conds: Vec<Value> = Vec::new();
        if let Some(arr) = sk_cfg.get("UsableConditions").and_then(Value::as_array) {
            for c in arr {
                if let Some(pred) = c
                    .get("UsableCondition")
                    .filter(|v| v.is_object())
                    .or_else(|| c.is_object().then_some(c))
                {
                    conds.push(pred.clone());
                }
            }
        }
        if let Some(vis) = sk_cfg.get("VisibleCondition").filter(|v| v.is_object()) {
            conds.push(vis.clone());
        }
        if !conds.is_empty() {
            ss.skill_usable_conditions.insert(sk_name.to_string(), conds);
        }

        let sk_type_raw = sk_cfg
            .get("SkillType")
            .and_then(Value::as_str)
            .unwrap_or("");
        entity_skill_list.push((entry_ab.clone(), sk_type_raw.to_string()));
        if !sk_name.is_empty() && !entry_ab.is_empty() {
            entity_skills_by_key.insert(
                sk_name.to_string(),
                (entry_ab.clone(), sk_type_raw.to_string()),
            );
        }

        if sk_cfg.get("FakeSkillConfig").is_some() {
            hold_turn_skills.insert(sk_name.to_string());
        }

        // Skill tags (official ConfigCharacter uses "Tags" with EnumIndex/Value)
        let mut tags = Vec::new();
        if let Some(tarr) = sk_cfg.get("Tags").and_then(Value::as_array) {
            for tg in tarr {
                if !tg.is_object() {
                    continue;
                }
                let ei = unwrap_excel_i64(tg.get("EnumIndex"), 0) as i32;
                let tv = unwrap_excel_i64(tg.get("Value"), 0) as i32;
                let pair = (ei, tv);
                if !tags.contains(&pair) {
                    tags.push(pair);
                }
            }
        }
        if let Some(tarr) = sk_cfg.get("SkillTagList").and_then(Value::as_array) {
            for tg in tarr {
                let th = tg
                    .get("Tag")
                    .and_then(|t| t.get("Hash"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;
                let tv = unwrap_excel_i64(tg.get("Value"), 0) as i32;
                if th != 0 && !tags.contains(&(th, tv)) {
                    tags.push((th, tv));
                }
            }
        }
        if !tags.is_empty() {
            entity_skill_tags.insert(sk_name.to_string(), tags);
        }

        // Elation skills (SkillType == "Elation" or AttackType == "Elation")
        let row_atk_type = atk_type_by_key
            .get(sk_name)
            .map(String::as_str)
            .unwrap_or("");
        if sk_type_raw == "Elation" || row_atk_type == "Elation" {
            let sid = skill_id_by_key
                .get(sk_name)
                .copied()
                .unwrap_or_else(|| unwrap_excel_i64(sk_cfg.get("SkillID"), 0));
            let prio = if sid > 0 {
                tables.get_elation_skill_priority(sid) as i32
            } else {
                9999 + idx_sk as i32
            };
            let t_type = sk_cfg
                .get("TargetInfo")
                .and_then(|t| t.get("TargetType"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sp_base = ss.skill_sp_bases.get(sk_name).copied().unwrap_or(0.0);
            let has_static_8_1 = entity_skill_tags
                .get(sk_name)
                .is_some_and(|tags| tags.iter().any(|&(h, v)| h == 8 && v == 1));
            elation_skills.push(ElationSkillSpec {
                sk_name: sk_name.to_string(),
                entry_ability: entry_ab.clone(),
                skill_id: sid as i32,
                sp_base,
                attack_type: if row_atk_type.is_empty() {
                    "ElationDamage".to_string()
                } else {
                    row_atk_type.to_string()
                },
                priority: prio,
                target_type: t_type,
                has_static_8_1,
            });
        }
    }

    // Populate AbilityName -> SPBase aliases (matching rust_bridge.py lines 596-609 & 1775-1789)
    for (sk_k, abs) in &sa_by_skill {
        if let Some(&sp_v) = ss.skill_sp_bases.get(sk_k) {
            for ab_n in abs {
                if !ab_n.is_empty() {
                    ss.skill_sp_bases.entry(ab_n.clone()).or_insert(sp_v);
                }
            }
        }
    }
    if let Some(slist) = char_spec.config.get("SkillList").and_then(Value::as_array) {
        for sk in slist {
            let sk_k = sk.get("Name").and_then(Value::as_str).unwrap_or("");
            let ab_n = sk.get("EntryAbility").and_then(Value::as_str).unwrap_or("");
            if !sk_k.is_empty() && !ab_n.is_empty() {
                if let Some(&sp_v) = ss.skill_sp_bases.get(sk_k) {
                    ss.skill_sp_bases.entry(ab_n.to_string()).or_insert(sp_v);
                }
            }
        }
    }

    // Bind basic/skill/ult/technique primary abilities
    if let Some(ab) = ss.skill_abilities_by_key.get("Skill01").cloned() {
        ss.basic_ability = ab;
    } else if is_servant {
        if let Some(ab) = ss.skill_abilities_by_key.get("Skill02").cloned() {
            ss.basic_ability = ab;
        }
    }
    if let Some(&c) = sp_cost_by_key.get("Skill01") {
        ss.basic_sp_delta = if c != 0 { -c } else { 1 };
    } else {
        ss.basic_sp_delta = 1;
    }

    if let Some(ab) = ss.skill_abilities_by_key.get("Skill02").cloned() {
        ss.skill_ability = ab;
    } else if is_servant && !ss.basic_ability.is_empty() {
        ss.skill_ability = ss.basic_ability.clone();
    }
    if let Some(&c) = sp_cost_by_key.get("Skill02") {
        ss.skill_sp_delta = -c;
    } else {
        ss.skill_sp_delta = -1;
    }

    if let Some(ab) = ss.skill_abilities_by_key.get("Skill03").cloned() {
        ss.ult_ability = ab;
    }
    if let Some(ab) = ss.skill_abilities_by_key.get("SkillMaze").cloned() {
        ss.technique_ability = ab;
    }

    Ok((
        ss,
        skill_props,
        elation_skills,
        entity_skill_list,
        entity_skills_by_key,
        hold_turn_skills,
        damaging_control_skills,
        entity_skill_tags,
    ))
}

#[allow(dead_code)]
fn ability_tree_has_damage(
    ability_index: &AbilityIndex,
    node: &Value,
    seen: &mut FxHashSet<String>,
) -> bool {
    match node {
        Value::Object(obj) => {
            let t = obj.get("$type").and_then(Value::as_str).unwrap_or("");
            if t == "RPG.GameCore.DamageByAttackProperty" {
                return true;
            }
            if t == "RPG.GameCore.TriggerAbility" {
                if let Some(an) = obj.get("AbilityName") {
                    let s = an
                        .get("Value")
                        .and_then(Value::as_str)
                        .or_else(|| an.as_str())
                        .unwrap_or("");
                    if !s.is_empty() && seen.insert(s.to_string()) {
                        if let Some(sub) = ability_index.get_ability(s) {
                            if ability_tree_has_damage(ability_index, sub, seen) {
                                return true;
                            }
                        }
                    }
                }
            }
            obj.values()
                .any(|v| ability_tree_has_damage(ability_index, v, seen))
        }
        Value::Array(arr) => arr
            .iter()
            .any(|v| ability_tree_has_damage(ability_index, v, seen)),
        _ => false,
    }
}

fn collect_passive_abilities(char_spec: &CompiledCharacterSpec) -> Vec<String> {
    let mut passives = Vec::new();
    let mut seen = FxHashSet::default();
    let mut push = |ab: &str| {
        let s = ab.trim();
        if !s.is_empty() && seen.insert(s.to_string()) {
            passives.push(s.to_string());
        }
    };

    for ab in &char_spec.extra_passive_abilities {
        push(ab);
    }
    if let Some(ab_list) = char_spec.config.get("AbilityList").and_then(Value::as_array) {
        for ab_v in ab_list {
            if let Some(s) = ab_v.as_str() {
                if s.contains("PassiveSkill") {
                    push(s);
                }
            }
        }
    }
    let mut entry_by_skill: FxHashMap<String, String> = FxHashMap::default();
    if let Some(slist) = char_spec.config.get("SkillList").and_then(Value::as_array) {
        for sk in slist {
            let sk_name = sk.get("Name").and_then(Value::as_str).unwrap_or("");
            let ea = sk
                .get("EntryAbility")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !sk_name.is_empty() && !ea.is_empty() {
                entry_by_skill.insert(sk_name.to_string(), ea.to_string());
            }
        }
    }
    if let Some(sa_list) = char_spec
        .config
        .get("SkillAbilityList")
        .and_then(Value::as_array)
    {
        for item in sa_list {
            let sk = item.get("Skill").and_then(Value::as_str).unwrap_or("");
            if sk.starts_with("SkillP") {
                if let Some(ea) = entry_by_skill.get(sk) {
                    push(ea);
                } else if let Some(abs) = item.get("AbilityList").and_then(Value::as_array) {
                    for ab_v in abs {
                        if let Some(s) = ab_v.as_str() {
                            if (s.contains("Passive")
                                || s.contains("BattleCry")
                                || s.contains("DeathRattle"))
                                && !s.contains("Insert")
                                && !s.contains("Resummon")
                                && !s.contains("Camera")
                            {
                                push(s);
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(slist) = char_spec.config.get("SkillList").and_then(Value::as_array) {
        for sk in slist {
            let st = sk.get("SkillType").and_then(Value::as_str);
            let ut = sk.get("UseType").and_then(Value::as_str);
            if st == Some("Passive") || ut == Some("Passive") {
                if let Some(ea) = sk.get("EntryAbility").and_then(Value::as_str) {
                    push(ea);
                }
            }
        }
    }
    passives
}

fn apply_pre_battle_panel(ent: &mut Entity, panel: &PreBattlePanelStats) {
    if let Some(v) = panel.get("BaseHP") {
        ent.base_white_hp = v;
    }
    if let Some(v) = panel.get("BaseAttack") {
        ent.base_white_atk = v;
    }
    if let Some(v) = panel.get("BaseDefence") {
        ent.base_white_def = v;
    }
    if let Some(v) = panel.get("BaseSpeed") {
        ent.base_white_speed = v;
    }
    if let Some(v) = panel.get("AggroBase") {
        ent.base_aggro = v;
    }

    if let Some(v) = panel.get("MaxHP") {
        ent.base_max_hp = v;
        if let Some(chp) = panel.get("CurrentHP") {
            ent.current_hp = chp;
        } else {
            ent.current_hp = v;
        }
    }
    if let Some(v) = panel.get("Attack") {
        ent.base_atk = v;
    }
    if let Some(v) = panel.get("Defence") {
        ent.base_def = v;
    }
    if let Some(v) = panel.get("Speed") {
        ent.base_speed = v;
    }
    if let Some(v) = panel.get("CriticalChance") {
        ent.base_crit_rate = v;
    }
    if let Some(v) = panel.get("CriticalDamage") {
        ent.base_crit_dmg = v;
    }
    if let Some(v) = panel
        .get("BreakDamageAddedRatioBase")
        .or_else(|| panel.get("BreakDamageAddedRatio"))
    {
        ent.base_break_effect = v;
    }
    if let Some(v) = panel.get("StatusProbability") {
        ent.base_effect_hit_rate = v;
    }
    if let Some(v) = panel.get("StatusResistance") {
        ent.base_effect_res = v;
    }
    if let Some(v) = panel.get("SPRatio") {
        ent.base_err = v;
    }
    if let Some(v) = panel.get("HealRatio") {
        ent.base_outgoing_healing = v;
    }
    if let Some(v) = panel.get("ElationDamageAddedRatio") {
        ent.base_elation = v;
    }
    if let Some(v) = panel.get("AllDamageTypeAddedRatio") {
        ent.base_dmg_boost = v;
    }

    let elem_key = match ent.element.as_str() {
        "Lightning" => "Thunder",
        other => other,
    };
    let elem_prop = format!("{elem_key}AddedRatio");
    if let Some(v) = panel.get(&elem_prop) {
        ent.base_elem_dmg_boost = v;
    }
    if let Some(v) = panel.get("MaxSP").or_else(|| panel.get("MaxSpecialSP")) {
        if v > 0.0 {
            ent.max_energy = v;
        }
    }
}

fn compile_battle_event_blueprint(
    tables: &mut ExcelTables,
    ability_index: &AbilityIndex,
    be: &CompiledBattleEventSpec,
    stage_level: i64,
    curve: &hsr_data::stage::HardLevelCurveSpec,
) -> Result<(BattleEventBlueprint, Vec<String>), String> {
    tables.ensure_stage_tables().map_err(|e| e.to_string())?;
    tables.ensure_elation_tables();
    let bed_row = tables
        .battle_event_data
        .as_ref()
        .and_then(|m| m.get(&be.battle_event_id))
        .cloned()
        .unwrap_or(Value::Null);

    let cfg_path = bed_row
        .get("Config")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cfg = if !cfg_path.is_empty() && tables.has_rel_file(&cfg_path) {
        tables
            .read_rel_json(&cfg_path)
            .map_err(|e| e.to_string())?
            .clone()
    } else {
        Value::Null
    };

    let mut skills = FxHashMap::default();
    let mut skill_list = Vec::new();
    let mut skill_tags: FxHashMap<String, Vec<(i32, i32)>> = FxHashMap::default();
    let mut elation_skills = Vec::new();
    let mut default_skill_key = String::new();
    let mut passive_start_abilities = Vec::new();
    // Keep `ability_list` strictly to BattleEventConfig.AbilityList (matching rust_bridge.py L1690);
    // `collect_ab_names` holds all char_cfg abilities solely for bundle preloading & ReadInfo scanning.
    let ability_list = be.ability_list.clone();
    let mut collect_ab_names = be.ability_list.clone();

    if let Some(arr) = cfg.get("AbilityList").and_then(Value::as_array) {
        for a in arr {
            if let Some(s) = a.as_str() {
                if !s.is_empty() && !collect_ab_names.iter().any(|x| x == s) {
                    collect_ab_names.push(s.to_string());
                }
            }
        }
    }
    if let Some(arr) = cfg.get("SkillAbilityList").and_then(Value::as_array) {
        for sa in arr {
            if let Some(alist) = sa.get("AbilityList").and_then(Value::as_array) {
                for a in alist {
                    if let Some(s) = a.as_str() {
                        if !s.is_empty() && !collect_ab_names.iter().any(|x| x == s) {
                            collect_ab_names.push(s.to_string());
                        }
                    }
                }
            }
        }
    }

    let cfg_slist = cfg
        .get("SkillList")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let bed_sids: Vec<i64> = bed_row
        .get("SkillIDList")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).filter(|&x| x > 0).collect())
        .unwrap_or_default();

    // Load BattleEventSkillConfig.json (matching rust_bridge.py L1514-1533)
    let be_skill_rows = tables
        .try_read_excel_rows("BattleEventSkillConfig.json")
        .to_vec();
    let mut be_skill_params: FxHashMap<String, Vec<f64>> = FxHashMap::default();
    let mut be_skill_meta_by_key: FxHashMap<String, (i64, String, f64)> = FxHashMap::default();
    for row in &be_skill_rows {
        let sid = unwrap_excel_i64(row.get("SkillID"), 0);
        if sid <= 0 {
            continue;
        }
        let matches_be = if !bed_sids.is_empty() {
            bed_sids.contains(&sid)
        } else {
            sid / 100 == be.battle_event_id
        };
        if !matches_be {
            continue;
        }
        let tkey = row
            .get("SkillTriggerKey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if tkey.is_empty() {
            continue;
        }
        let plist: Vec<f64> = row
            .get("ParamList")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|p| unwrap_excel_f64(Some(p), 0.0)).collect())
            .unwrap_or_default();
        be_skill_params.entry(tkey.clone()).or_insert(plist);
        be_skill_meta_by_key.entry(tkey).or_insert_with(|| {
            let atk_t = row
                .get("AttackType")
                .and_then(Value::as_str)
                .unwrap_or("Normal")
                .to_string();
            let sp_b = unwrap_excel_f64(row.get("SPBase"), 0.0);
            (sid, atk_t, sp_b)
        });
    }

    for (idx, sk_cfg) in cfg_slist.iter().enumerate() {
        let sk_name = sk_cfg.get("Name").and_then(Value::as_str).unwrap_or("");
        let entry_ab = sk_cfg
            .get("EntryAbility")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let sk_type = sk_cfg
            .get("SkillType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        skill_list.push((entry_ab.clone(), sk_type.clone()));

        if !entry_ab.is_empty() {
            if !collect_ab_names.iter().any(|x| x == &entry_ab) {
                collect_ab_names.push(entry_ab.clone());
            }
            if entry_ab.ends_with("_Phase01") {
                let p2 = entry_ab.replace("_Phase01", "_Phase02");
                if !collect_ab_names.iter().any(|x| x == &p2) {
                    collect_ab_names.push(p2);
                }
            }
        }
        if sk_name.is_empty() {
            continue;
        }
        if sk_type == "Passive" || sk_name.starts_with("SkillP") || sk_name.starts_with("Passive") {
            if !entry_ab.is_empty() && !passive_start_abilities.contains(&entry_ab) {
                passive_start_abilities.push(entry_ab.clone());
            }
        }
        let (sid, atk_type, sp_base) = be_skill_meta_by_key
            .get(sk_name)
            .cloned()
            .unwrap_or_else(|| (bed_sids.get(idx).copied().unwrap_or(0), "Normal".to_string(), 0.0));
        let always_auto_lock = sk_cfg
            .get("AlwaysAutoLock")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if default_skill_key.is_empty() && sk_type != "Passive" && !sk_name.starts_with("Passive") {
            default_skill_key = sk_name.to_string();
        }
        skills.insert(
            sk_name.to_string(),
            BattleEventSkillMeta {
                skill_id: sid as i32,
                entry_ability: entry_ab.clone(),
                skill_type: sk_type.clone(),
                attack_type: atk_type.clone(),
                always_auto_lock,
            },
        );

        let mut tags = Vec::new();
        if let Some(tarr) = sk_cfg.get("Tags").and_then(Value::as_array) {
            for tg in tarr {
                if !tg.is_object() {
                    continue;
                }
                let ei = unwrap_excel_i64(tg.get("EnumIndex"), 0) as i32;
                let tv = unwrap_excel_i64(tg.get("Value"), 0) as i32;
                let pair = (ei, tv);
                if !tags.contains(&pair) {
                    tags.push(pair);
                }
            }
        }
        if let Some(tarr) = sk_cfg.get("SkillTagList").and_then(Value::as_array) {
            for tg in tarr {
                let th = tg
                    .get("Tag")
                    .and_then(|t| t.get("Hash"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32;
                let tv = unwrap_excel_i64(tg.get("Value"), 0) as i32;
                if th != 0 && !tags.contains(&(th, tv)) {
                    tags.push((th, tv));
                }
            }
        }
        if !tags.is_empty() {
            skill_tags.insert(sk_name.to_string(), tags);
        }

        if sk_type == "Elation" || atk_type == "Elation" {
            let prio = if sid > 0 {
                tables
                    .elation_skill_priority
                    .as_ref()
                    .and_then(|m| m.get(&sid).copied())
                    .unwrap_or(9999) as i32
            } else {
                9999
            };
            let t_type = sk_cfg
                .get("TargetInfo")
                .and_then(|t| t.get("TargetType"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let has_static_8_1 = skill_tags
                .get(sk_name)
                .is_some_and(|tags| tags.iter().any(|&(h, v)| h == 8 && v == 1));
            elation_skills.push(ElationSkillSpec {
                sk_name: sk_name.to_string(),
                entry_ability: entry_ab,
                skill_id: sid as i32,
                sp_base,
                attack_type: if atk_type.is_empty() {
                    "Unknown".to_string()
                } else {
                    atk_type
                },
                priority: prio,
                target_type: t_type,
                has_static_8_1,
            });
        }
    }
    if default_skill_key.is_empty() {
        default_skill_key = "Skill01".to_string();
    }

    let mut initial_dynamics = FxHashMap::default();
    if let Some(cvals) = cfg.get("CustomValues").and_then(Value::as_object) {
        for (ck, cv) in cvals {
            if let Some(n) = cv.as_f64() {
                initial_dynamics.insert(dotnet_hash(ck), n);
            }
        }
    }
    // BattleEventBlueprint.initial_dynamics only reads CustomValues + DynamicValues.Floats (ReadInfo),
    // matching simulator/vm/rust_bridge.py L1534-1548 (no generic MAZE_BUFF_PARAM_HASHES injection).
    if let Some(floats) = cfg
        .get("DynamicValues")
        .and_then(|d| d.get("Floats"))
        .and_then(Value::as_object)
    {
        for (h_str, entry) in floats {
            let Ok(h) = h_str.parse::<i32>() else {
                continue;
            };
            let Some(ri) = entry.get("ReadInfo") else {
                continue;
            };
            let rtype = ri.get("Type").and_then(Value::as_str);
            if rtype == Some("SkillParam") {
                let tkey = ri.get("TriggerKey").and_then(Value::as_str).unwrap_or("");
                let idx = ri.get("Index").and_then(Value::as_i64).unwrap_or(0) as usize;
                if let Some(&pv) = be_skill_params.get(tkey).and_then(|a| a.get(idx)) {
                    initial_dynamics.insert(h, pv);
                }
            } else if rtype == Some("BattleEvent") {
                let idx = ri.get("Index").and_then(Value::as_i64).unwrap_or(0) as usize;
                if let Some(&pv) = be.param_list.get(idx) {
                    initial_dynamics.insert(h, pv);
                }
            }
        }
    }
    for ab_n in &collect_ab_names {
        let insert_ab = format!("{ab_n}_Insert");
        for check_ab in [ab_n.as_str(), insert_ab.as_str()] {
            if let Some(ab_doc) = ability_index.get_ability(check_ab) {
                if let Some(floats) = ab_doc
                    .get("DynamicValues")
                    .and_then(|d| d.get("Floats"))
                    .and_then(Value::as_object)
                {
                    for (h_str, entry) in floats {
                        let Ok(h) = h_str.parse::<i32>() else {
                            continue;
                        };
                        let Some(ri) = entry.get("ReadInfo") else {
                            continue;
                        };
                        if ri.get("Type").and_then(Value::as_str) == Some("BattleEvent") {
                            let idx = ri.get("Index").and_then(Value::as_i64).unwrap_or(0) as usize;
                            if let Some(&pv) = be.param_list.get(idx) {
                                initial_dynamics.insert(h, pv);
                            }
                        }
                    }
                }
            }
        }
    }

    let is_dummy = matches!(
        be.event_sub_type.as_str(),
        "DummyCharacter" | "Elation" | "SelectAvatar"
    );
    let raw_max_hp = if is_dummy {
        be.override_properties
            .get("BaseHP")
            .or_else(|| be.override_properties.get("MaxHP"))
            .copied()
            .unwrap_or(1000.0)
            .max(1.0)
    } else {
        1000.0
    };
    let raw_base_atk = if is_dummy {
        be.override_properties
            .get("BaseAttack")
            .or_else(|| be.override_properties.get("Attack"))
            .copied()
            .unwrap_or(100.0)
    } else {
        100.0
    };
    let (max_hp, base_atk) = if is_dummy && be.hard_level_scaling {
        (raw_max_hp * curve.hp_ratio, raw_base_atk * curve.atk_ratio)
    } else {
        (raw_max_hp, raw_base_atk)
    };
    let eff_level = if is_dummy {
        stage_level as i32
    } else if be.hard_level_scaling {
        curve.level as i32
    } else {
        80
    };
    let max_sp = cfg
        .get("MaxSP")
        .and_then(Value::as_f64)
        .or_else(|| be.override_properties.get("MaxSP").copied())
        .unwrap_or(0.0);
    let have_action_delay = cfg
        .get("HaveActionDelay")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let base_speed = if be.effective_speed > 0.0 {
        be.effective_speed
    } else {
        140.0
    };
    let elem = if is_dummy {
        let raw_dt = cfg
            .get("DamageType")
            .and_then(Value::as_str)
            .unwrap_or("");
        let norm = normalize_element(raw_dt);
        if norm.is_empty() {
            "Quantum".to_string()
        } else {
            norm.to_string()
        }
    } else {
        String::new()
    };

    Ok((
        BattleEventBlueprint {
            event_id: be.battle_event_id as i32,
            event_sub_type: be.event_sub_type.clone(),
            team: be.team.clone(),
            level: eff_level,
            base_speed,
            base_atk,
            max_hp,
            max_sp,
            element: elem,
            have_action_delay,
            ability_list,
            passive_start_abilities,
            initial_dynamics,
            skills,
            skill_list,
            skill_tags,
            elation_skills,
            default_skill_key,
        },
        collect_ab_names,
    ))
}

fn monster_to_blueprint(
    tables: &mut ExcelTables,
    ability_index: &AbilityIndex,
    m: &CompiledMonsterSpec,
) -> Result<SummonMonsterBlueprint, String> {
    let (_char_cfg, passive_starts, init_dyns) =
        collect_monster_blueprint_extras(tables, m).map_err(|e| e.to_string())?;
    let ai_json = compile_monster_ai_json(tables, ability_index, m).map_err(|e| e.to_string())?;
    let is_boss = matches!(m.rank.as_str(), "Boss" | "BigBoss" | "LittleBoss");
    let custom_value_tag_hashes: FxHashSet<i32> = m
        .custom_value_tags
        .iter()
        .map(|s| dotnet_hash(s))
        .collect();
    let phase_max_hps: Vec<f64> = m.phases.iter().map(|p| p.max_hp).collect();
    let phase_max_toughnesses: Vec<f64> = m.phases.iter().map(|p| p.max_toughness).collect();

    Ok(SummonMonsterBlueprint {
        monster_id: m.monster_id as i32,
        monster_template_id: m.monster_template_id as i32,
        name: m.name.clone(),
        rank: m.rank.clone(),
        level: m.level as i32,
        max_hp: m.phases.first().map(|p| p.max_hp).unwrap_or(m.hp),
        base_atk: m.atk,
        base_def: m.def_,
        base_speed: m.speed,
        max_toughness: m
            .phases
            .first()
            .map(|p| p.max_toughness)
            .unwrap_or(m.toughness),
        initial_distance: m.initial_distance,
        initial_delay_ratio: m.initial_delay_ratio,
        is_boss,
        weaknesses: m.weaknesses.clone(),
        damage_res: m.damage_res.clone(),
        effect_res: m.status_resistance,
        ability_list: m.ability_list.clone(),
        passive_start_abilities: passive_starts,
        initial_dynamics: init_dyns,
        custom_value_tag_hashes,
        ai_spec_json: Some(ai_json),
        max_phase: m.max_phase.max(1) as i32,
        phase_max_hps,
        phase_max_toughnesses,
        stance_count: m.stance_count.max(1) as i32,
        summon_ids: m.summon_ids.iter().map(|&id| id as i32).collect(),
    })
}

fn scan_avatar_change_ids(node: &Value, out: &mut Vec<i64>) {
    match node {
        Value::Object(obj) => {
            if obj.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.AttachAvatarChange") {
                if let Some(v) = obj.get("NewAvatarID") {
                    let nid = unwrap_excel_i64(v.get("FixedValue").or(Some(v)), 0);
                    if nid > 0 && !out.contains(&nid) {
                        out.push(nid);
                    }
                }
            }
            for v in obj.values() {
                scan_avatar_change_ids(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                scan_avatar_change_ids(item, out);
            }
        }
        _ => {}
    }
}

fn scan_battle_event_ids(node: &Value, out: &mut Vec<i64>) {
    match node {
        Value::Object(obj) => {
            let t = obj.get("$type").and_then(Value::as_str).unwrap_or("");
            if t == "RPG.GameCore.PreloadBattleEventByID" {
                if let Some(ids) = obj.get("BattleEventID").and_then(Value::as_array) {
                    for id_v in ids {
                        let bid = unwrap_excel_i64(Some(id_v), 0);
                        if bid > 0 && !out.contains(&bid) {
                            out.push(bid);
                        }
                    }
                }
            } else if t == "RPG.GameCore.CreateBattleEvent" {
                if let Some(ev) = obj.get("EventID") {
                    let bid = unwrap_excel_i64(ev.get("FixedValue").or(Some(ev)), 0);
                    if bid > 0 && !out.contains(&bid) {
                        out.push(bid);
                    }
                }
            }
            for v in obj.values() {
                scan_battle_event_ids(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                scan_battle_event_ids(item, out);
            }
        }
        _ => {}
    }
}

fn extract_dynamic_key_hash(dk: &Value) -> Option<i32> {
    dk.get("Hash")
        .and_then(Value::as_i64)
        .map(|x| x as i32)
        .or_else(|| {
            dk.get("Value")
                .or(Some(dk))
                .and_then(Value::as_str)
                .map(dotnet_hash)
        })
}

fn scan_non_negative_hashes(node: &Value, out: &mut FxHashSet<i32>) {
    match node {
        Value::Object(obj) => {
            if obj.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.SetDynamicValueInRange")
            {
                if let Some(min_v) = obj.get("Min") {
                    let mv = unwrap_excel_f64(min_v.get("FixedValue").or(Some(min_v)), -1.0);
                    if mv == 0.0 {
                        if let Some(kh) = obj.get("DynamicKey").and_then(extract_dynamic_key_hash) {
                            out.insert(kh);
                        }
                    }
                }
            }
            for v in obj.values() {
                scan_non_negative_hashes(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                scan_non_negative_hashes(item, out);
            }
        }
        _ => {}
    }
}

fn scan_signed_dynamic_hashes(node: &Value, out: &mut FxHashSet<i32>) {
    match node {
        Value::Object(obj) => {
            if let Some(t) = obj.get("$type").and_then(Value::as_str) {
                match t {
                    "RPG.GameCore.SetDynamicValueByChangeValue"
                    | "RPG.GameCore.SetDynamicValueByBPChange" => {
                        if let Some(kh) = obj
                            .get("DynamicKey")
                            .or_else(|| obj.get("Key"))
                            .and_then(extract_dynamic_key_hash)
                        {
                            out.insert(kh);
                        }
                    }
                    "RPG.GameCore.SetDynamicValue" => {
                        if let Some(val) = obj.get("Value") {
                            let is_dyn = val
                                .get("IsDynamic")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if !is_dyn {
                                let fv = unwrap_excel_f64(val.get("FixedValue").or(Some(val)), 0.0);
                                if fv < 0.0 {
                                    if let Some(kh) = obj
                                        .get("DynamicKey")
                                        .or_else(|| obj.get("Key"))
                                        .and_then(extract_dynamic_key_hash)
                                    {
                                        out.insert(kh);
                                    }
                                }
                            }
                        }
                    }
                    "RPG.GameCore.ByCompareDynamicValue" => {
                        if let Some(val) = obj.get("CompareValue") {
                            let is_dyn = val
                                .get("IsDynamic")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if !is_dyn {
                                let cv = unwrap_excel_f64(val.get("FixedValue").or(Some(val)), 0.0);
                                let cmp = obj.get("CompareType").and_then(Value::as_str);
                                if cv < 0.0 || (cmp == Some("Less") && cv <= 0.0) {
                                    if let Some(kh) = obj
                                        .get("DynamicKey")
                                        .or_else(|| obj.get("Key"))
                                        .and_then(extract_dynamic_key_hash)
                                    {
                                        out.insert(kh);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            for v in obj.values() {
                scan_signed_dynamic_hashes(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                scan_signed_dynamic_hashes(item, out);
            }
        }
        _ => {}
    }
}

fn build_avatar_change_blueprint(
    tables: &mut ExcelTables,
    new_avatar_id: i64,
) -> Result<Option<AvatarChangeBlueprint>, String> {
    // Prefer ActivityAvatarConfig.json + ActivityAvatarSkillConfig.json (matching rust_bridge.py L1814-1891).
    let ac_rows = tables.try_read_excel_rows("ActivityAvatarConfig.json").to_vec();
    if let Some(row) = ac_rows
        .into_iter()
        .find(|r| unwrap_excel_i64(r.get("AvatarID"), 0) == new_avatar_id)
    {
        let jp = row
            .get("JsonPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let ac_char_cfg = if !jp.is_empty() && tables.has_rel_file(&jp) {
            tables.read_rel_json(&jp).ok().cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let ac_skill_ids: Vec<i64> = row
            .get("SkillList")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).filter(|&x| x > 0).collect())
            .unwrap_or_default();
        let ac_sk_rows = tables
            .try_read_excel_rows("ActivityAvatarSkillConfig.json")
            .to_vec();
        let mut ac_skill_params: FxHashMap<String, Vec<f64>> = FxHashMap::default();
        let mut ac_skill_sp_cost: FxHashMap<String, i32> = FxHashMap::default();
        let mut ac_skill_id_map: FxHashMap<String, i32> = FxHashMap::default();
        for srow in &ac_sk_rows {
            let sid = unwrap_excel_i64(srow.get("SkillID"), 0);
            if sid <= 0 {
                continue;
            }
            let matches_av = if !ac_skill_ids.is_empty() {
                ac_skill_ids.contains(&sid)
            } else {
                sid / 100 == new_avatar_id
            };
            if !matches_av {
                continue;
            }
            let tkey = srow
                .get("SkillTriggerKey")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if tkey.is_empty() || ac_skill_params.contains_key(&tkey) {
                continue;
            }
            let plist: Vec<f64> = srow
                .get("ParamList")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|p| unwrap_excel_f64(Some(p), 0.0)).collect())
                .unwrap_or_default();
            ac_skill_params.insert(tkey.clone(), plist);
            ac_skill_id_map.insert(tkey.clone(), sid as i32);
            let bp_need = unwrap_excel_f64(srow.get("BPNeed"), 0.0);
            let bp_add = unwrap_excel_f64(srow.get("BPAdd"), 0.0);
            if bp_need > 0.0 {
                ac_skill_sp_cost.insert(tkey, bp_need.round() as i32);
            } else if bp_add > 0.0 {
                ac_skill_sp_cost.insert(tkey, -(bp_add.round() as i32));
            }
        }
        let mut ac_dyn_floats: FxHashMap<i32, f64> = FxHashMap::default();
        if let Some(floats) = ac_char_cfg
            .get("DynamicValues")
            .and_then(|d| d.get("Floats"))
            .and_then(Value::as_object)
        {
            for (h_str, entry) in floats {
                let Ok(h) = h_str.parse::<i32>() else {
                    continue;
                };
                let Some(ri) = entry.get("ReadInfo") else {
                    continue;
                };
                if ri.get("Type").and_then(Value::as_str) == Some("SkillParam") {
                    let tkey = ri.get("TriggerKey").and_then(Value::as_str).unwrap_or("");
                    let idx = ri.get("Index").and_then(Value::as_i64).unwrap_or(0) as usize;
                    if let Some(val) = ac_skill_params.get(tkey).and_then(|p| p.get(idx)) {
                        ac_dyn_floats.insert(h, *val);
                    }
                }
            }
        }
        let mut skill01_ab = String::new();
        let mut passive_ab = String::new();
        if let Some(slist) = ac_char_cfg.get("SkillList").and_then(Value::as_array) {
            for sk in slist {
                let sn = sk.get("Name").and_then(Value::as_str).unwrap_or("");
                let ea = sk.get("EntryAbility").and_then(Value::as_str).unwrap_or("");
                if ea.is_empty() {
                    continue;
                }
                if sn == "Skill01" && skill01_ab.is_empty() {
                    skill01_ab = ea.to_string();
                } else if matches!(sn, "SkillP01" | "PassiveSkill01") && passive_ab.is_empty() {
                    passive_ab = ea.to_string();
                }
            }
        }
        return Ok(Some(AvatarChangeBlueprint {
            avatar_id: new_avatar_id as i32,
            skill01_ability: skill01_ab,
            skill01_sp_cost: ac_skill_sp_cost.get("Skill01").copied().unwrap_or(0),
            skill01_id: ac_skill_id_map
                .get("Skill01")
                .copied()
                .unwrap_or((new_avatar_id * 100 + 1) as i32),
            passive_ability: passive_ab,
            initial_dynamics: ac_dyn_floats,
            skill_param_bindings: Vec::new(),
        }));
    }

    let Ok(spec) = load_character(
        tables,
        &AbilityIndex::default(),
        new_avatar_id,
        0,
        None,
        false,
        &[],
    ) else {
        return Ok(None);
    };
    let mut skill01_ab = String::new();
    let mut passive_ab = String::new();
    if let Some(slist) = spec.config.get("SkillList").and_then(Value::as_array) {
        for sk in slist {
            let nm = sk.get("Name").and_then(Value::as_str).unwrap_or("");
            let ea = sk.get("EntryAbility").and_then(Value::as_str).unwrap_or("");
            if nm == "Skill01" && !ea.is_empty() {
                skill01_ab = ea.to_string();
            } else if (nm.starts_with("Passive")
                || sk.get("SkillType").and_then(Value::as_str) == Some("Passive"))
                && !ea.is_empty()
                && passive_ab.is_empty()
            {
                passive_ab = ea.to_string();
            }
        }
    }
    if passive_ab.is_empty() {
        if let Some(alist) = spec.config.get("AbilityList").and_then(Value::as_array) {
            for a in alist {
                if let Some(s) = a.as_str() {
                    if s.contains("PassiveSkill") {
                        passive_ab = s.to_string();
                        break;
                    }
                }
            }
        }
    }
    let skill01_id = tables
        .get_avatar_config(new_avatar_id, false)
        .ok()
        .flatten()
        .and_then(|av| av.get("SkillList").and_then(Value::as_array).cloned())
        .and_then(|arr| arr.first().map(|v| unwrap_excel_i64(Some(v), 0)))
        .unwrap_or(0) as i32;

    Ok(Some(AvatarChangeBlueprint {
        avatar_id: new_avatar_id as i32,
        skill01_ability: skill01_ab,
        skill01_sp_cost: -1,
        skill01_id,
        passive_ability: passive_ab,
        initial_dynamics: spec.dynamic_floats,
        skill_param_bindings: Vec::new(),
    }))
}

fn register_member_equipment_and_passives(
    sim: &mut TurnSimulator,
    member: &CompiledMemberArtifacts,
) -> Result<(), String> {
    let name = &member.entity_name;

    // Register Light Cone OnAdd
    if let Some((ref lc_ab, ref lc_dyn)) = member.lc_ability {
        if sim.world.bundle.abilities.contains_key(lc_ab) {
            for (&h, &v) in lc_dyn {
                sim.world.set_equip_dynamic(name.clone(), lc_ab.clone(), h, v);
            }
            let mut ctx = ExecutionContext::new(name.clone(), lc_ab.clone());
            ctx.ability_target_ids = vec![name.clone()];
            ctx.modifier_owner_id = Some(name.clone());
            ctx.local_dynamics = lc_dyn.clone();
            sim.world.execute_ability(lc_ab, ctx, "OnStart")?;
        }
    }

    // Register Relic Set OnAdd
    for (rel_ab, rel_dyn) in &member.relic_abilities {
        if sim.world.bundle.abilities.contains_key(rel_ab) {
            for (&h, &v) in rel_dyn {
                sim.world.set_equip_dynamic(name.clone(), rel_ab.clone(), h, v);
            }
            let mut ctx = ExecutionContext::new(name.clone(), rel_ab.clone());
            ctx.ability_target_ids = vec![name.clone()];
            ctx.modifier_owner_id = Some(name.clone());
            ctx.local_dynamics = rel_dyn.clone();
            sim.world.execute_ability(rel_ab, ctx, "OnStart")?;
        }
    }

    // Register Character Passive abilities (OnStart -> OnAdd already executed inside OnStart if OnAdd exists)
    for ab_name in &member.passive_abilities {
        if sim.world.bundle.abilities.contains_key(ab_name) {
            let mut ctx = ExecutionContext::new(name.clone(), ab_name.clone());
            ctx.ability_target_ids = vec![name.clone()];
            ctx.modifier_owner_id = Some(name.clone());
            sim.world.execute_ability(ab_name, ctx, "OnStart")?;
        }
    }
    Ok(())
}

fn execute_maze_buff_ability(
    sim: &mut TurnSimulator,
    ab_name: &str,
    params: &[f64],
) -> Result<(), String> {
    if ab_name.is_empty() || !sim.world.bundle.abilities.contains_key(ab_name) {
        return Ok(());
    }
    let mut init_dyn = FxHashMap::default();
    for (idx, &val) in params.iter().enumerate() {
        if idx < MAZE_BUFF_PARAM_HASHES.len() {
            let h = MAZE_BUFF_PARAM_HASHES[idx];
            init_dyn.insert(h, val);
            sim.world
                .set_equip_dynamic("__LEVEL__".to_string(), ab_name.to_string(), h, val);
        }
    }
    let before_uids: FxHashSet<u64> = sim
        .world
        .modifier_engine
        .get_owner_modifier_uids("__LEVEL__", None)
        .into_iter()
        .collect();
    let mut ctx = ExecutionContext::new("__LEVEL__", ab_name);
    ctx.ability_target_ids = vec!["__LEVEL__".to_string()];
    ctx.modifier_owner_id = Some("__LEVEL__".to_string());
    ctx.local_dynamics = init_dyn;
    sim.world.execute_ability(ab_name, ctx, "OnAdd")?;

    let after_uids = sim
        .world
        .modifier_engine
        .get_owner_modifier_uids("__LEVEL__", None);
    for &uid in &after_uids {
        if !before_uids.contains(&uid) {
            if let Some(m) = sim.world.modifier_engine.get_modifier_mut(uid) {
                if m.ability_name == ab_name {
                    for (idx, &val) in params.iter().enumerate() {
                        if idx < MAZE_BUFF_PARAM_HASHES.len() {
                            m.dynamic_values.insert(MAZE_BUFF_PARAM_HASHES[idx], val);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn ensure_stage_ability_elation(sim: &mut TurnSimulator, after_enter: bool) -> Result<(), String> {
    if sim.world.stage_type == "FateRin"
        || !sim.world.bundle.abilities.contains_key("StageAbility_Elation")
    {
        return Ok(());
    }
    if !sim
        .world
        .modifier_engine
        .get_owner_modifier_uids("__LEVEL__", Some("MLevel_Elation_Common"))
        .is_empty()
    {
        return Ok(());
    }
    let has_elation_ally = sim.world.entities.iter().any(|e| {
        !e.is_enemy
            && !e.is_countdown
            && (e.path == "Elation" || e.avatar_base_type == "Elation")
    });
    let mut should_mount = has_elation_ally;
    if !should_mount {
        sim.world.sync_views();
        let mut lv_ctx = ExecutionContext::new("__LEVEL__", "");
        lv_ctx.modifier_owner_id = Some("__LEVEL__".to_string());
        for alias in ["Elation_AllEntities", "Elation_ExtraElationSkillEntities"] {
            let spec = serde_json::json!({"$type": "RPG.GameCore.TargetAlias", "Alias": alias});
            if !crate::vm::target_alias::resolve_target_type(&sim.world, Some(&spec), &lv_ctx)
                .is_empty()
            {
                should_mount = true;
                break;
            }
        }
    }
    if !should_mount {
        return Ok(());
    }
    execute_maze_buff_ability(sim, "StageAbility_Elation", &[])?;
    if after_enter {
        let new_uids = sim
            .world
            .modifier_engine
            .get_owner_modifier_uids("__LEVEL__", Some("MLevel_Elation_Common"));
        if !new_uids.is_empty() {
            let mut ctx = ExecutionContext::new("__LEVEL__", "StageAbility_Elation");
            sim.world
                .dispatch_event_to_modifiers(&new_uids, "OnEnterBattle", &mut ctx)?;
        }
    }
    Ok(())
}

fn dispatch_create_for_all(sim: &mut TurnSimulator) -> Result<(), String> {
    let names: Vec<String> = sim
        .world
        .entities
        .iter()
        .filter(|e| !e.is_countdown)
        .map(|e| e.name.clone())
        .collect();
    for ename in &names {
        let mut ctx = ExecutionContext::new(ename, "");
        ctx.param_entity_id = Some(ename.clone());
        sim.world
            .dispatch_param_flag_callback("CallBackBefore_OnListenCharacterCreate", &ctx)?;
        sim.world
            .dispatch_event("OnListenCharacterCreate", None, &mut ctx)?;
        sim.world.attach_halos_to_new_entity(ename)?;
    }
    Ok(())
}

fn sync_full_hps(sim: &mut TurnSimulator, was_full: &FxHashSet<String>) {
    for ename in was_full {
        let max_hp = sim
            .world
            .calculate_entity_stat(ename, StatType::MaxHpPercent, false, None);
        if let Some(e) = sim.world.get_entity_mut(ename) {
            if max_hp > e.current_hp && max_hp.is_finite() {
                e.current_hp = max_hp;
            }
        }
    }
}

fn apply_team_leader_stage_abilities(
    sim: &mut TurnSimulator,
    leader_name: &str,
    leader_elem: &str,
    stage: &CompiledStageSpec,
    entry_toughness_override: Option<f64>,
) -> Result<(), String> {
    if sim
        .world
        .bundle
        .global_modifiers
        .contains_key("StageAbility_MazeCommon_EnterBattle_MarkTeamLeader")
        || sim
            .world
            .bundle
            .abilities
            .contains_key("StageAbility_MazeCommon_EnterBattle_MarkTeamLeader")
    {
        sim.world.modifier_engine.add_modifier(
            &sim.world.bundle,
            crate::vm::modifier_engine::AddModifierParams {
                owner_id: leader_name,
                caster_id: "__LEVEL__",
                mod_name: "StageAbility_MazeCommon_EnterBattle_MarkTeamLeader",
                ability_name: "StageAbility_MazeCommon_EnterBattle_CheckTeamLeader",
                ..Default::default()
            },
            |_| 0.0,
        );
    }

    let entry_toughness = entry_toughness_override.unwrap_or_else(|| {
        stage
            .stage_config_data
            .get("_EntryToughness")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(20.0)
    });

    if !(entry_toughness > 0.0 || leader_elem == "NoWeakness") {
        return Ok(());
    }

    let elem_key = match leader_elem {
        "Lightning" => "Thunder",
        other => other,
    };
    let elem_ab = format!("StageAbility_MazeCommon_EnterBattle_{elem_key}");

    if sim.world.bundle.abilities.contains_key(&elem_ab) {
        let mut eb_caster = leader_name.to_string();
        if !matches!(leader_elem, "IgnoreWeakness" | "NoWeakness")
            && sim
                .world
                .get_entity(&eb_caster)
                .is_some_and(|e| !e.element.eq_ignore_ascii_case(leader_elem))
        {
            if let Some(cand) = sim.world.entities.iter().find(|e| {
                !e.is_enemy
                    && !e.is_countdown
                    && e.element.eq_ignore_ascii_case(leader_elem)
            }) {
                eb_caster = cand.name.clone();
            }
        }
        let mut ctx = ExecutionContext::new(&eb_caster, &elem_ab);
        ctx.ability_target_ids = vec![eb_caster.clone()];
        ctx.modifier_owner_id = Some(eb_caster.clone());
        sim.world.execute_ability(&elem_ab, ctx, "OnStart")?;

        if leader_elem != "NoWeakness" {
            let mod_prefix = format!("{elem_ab}_Modifier");
            let uids = sim
                .world
                .modifier_engine
                .get_owner_modifier_uids(&eb_caster, None);
            for uid in uids {
                if let Some(m) = sim.world.modifier_engine.get_modifier_mut(uid) {
                    if m.name == mod_prefix || m.name.starts_with(&elem_ab) {
                        m.dynamic_values.insert(-1699110901, 0.0);
                        m.dynamic_values.insert(1486738352, entry_toughness);
                        m.dynamic_values.insert(-1763421411, entry_toughness);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Build a completely initialized `t=0` `TurnSimulator` directly from `TurnBasedGameData`
/// and `BattleSetupSpec` (zero Python dependency).
pub fn build_battle(
    loader: &mut GameDataLoader,
    spec: &BattleSetupSpec,
) -> Result<TurnSimulator, String> {
    build_battle_with_hook(loader, spec, None::<fn(&mut TurnSimulator)>)
}

/// Same as `build_battle`, but invokes `pre_enter_hook` on the `TurnSimulator` right
/// between Phase 4 (wave 0 enemies initialized) and Phase 5 (techniques & `OnEnterBattle`),
/// so oracles, replay plans, and diagnostics are active during `av=0.0` opening actions.
pub fn build_battle_with_hook<F>(
    loader: &mut GameDataLoader,
    spec: &BattleSetupSpec,
    pre_enter_hook: Option<F>,
) -> Result<TurnSimulator, String>
where
    F: FnOnce(&mut TurnSimulator),
{
    loader.ensure_ability_index().map_err(|e| e.to_string())?;
    loader.tables.ensure_avatars().map_err(|e| e.to_string())?;
    loader.tables.ensure_avatar_skills().map_err(|e| e.to_string())?;
    loader.tables.ensure_servants().map_err(|e| e.to_string())?;
    loader
        .tables
        .ensure_servant_skills()
        .map_err(|e| e.to_string())?;
    loader.tables.ensure_ranks().map_err(|e| e.to_string())?;
    loader.tables.ensure_equipments().map_err(|e| e.to_string())?;
    loader.tables.ensure_relics().map_err(|e| e.to_string())?;
    loader
        .tables
        .ensure_stage_tables()
        .map_err(|e| e.to_string())?;
    loader.tables.ensure_status_config_tables();
    loader.tables.ensure_elation_tables();
    loader.tables.ensure_character_id_groups();
    loader.tables.ensure_common_skill_pools();
    let _ = loader.tables.load_break_base_damage_table();

    let mut sim = TurnSimulator::new();
    sim.auto_ult = spec.auto_ult;
    sim.world.auto_ult = spec.auto_ult;
    sim.world.crit_mode = spec.crit_mode.unwrap_or(CritMode::Expected);
    sim.world.sp = SkillPointManager::new(spec.initial_sp, 5, false);

    // Populate global modifier status & dispel metadata
    if let Some(st_map) = &loader.tables.status_type_by_mod {
        sim.world.bundle_mut().modifier_status_types = st_map.clone();
    }
    if let Some(cd_map) = &loader.tables.can_dispel_by_mod {
        sim.world.bundle_mut().modifier_can_dispel = cd_map.clone();
    }
    if let Some(groups) = &loader.tables.character_id_groups {
        for (gname, ids) in groups {
            sim.world.character_id_groups.insert(
                gname.clone(),
                ids.iter().map(|&id| id as i32).collect(),
            );
        }
    }
    if let Some(pools) = &loader.tables.common_skill_pools {
        for (pname, defs) in pools {
            let converted: Vec<CommonSkillDef> = defs
                .iter()
                .map(|d| CommonSkillDef {
                    skill_id: d.skill_id as i32,
                    skill_name: d.skill_name.clone(),
                    skill_type: d.skill_type.clone(),
                    entry_ability: d.entry_ability.clone(),
                    ability_list: d.ability_list.clone(),
                    target_type: d.target_type.clone(),
                    usable_conditions: d.usable_conditions.clone(),
                })
                .collect();
            sim.world
                .common_skill_pools
                .insert(pname.clone(), converted);
        }
    }
    // Populate MazeBuff ability & param lookup tables
    let mut mb_abilities: FxHashMap<i64, Vec<(String, Vec<f64>)>> = FxHashMap::default();
    let mut mb_params: FxHashMap<i64, Vec<f64>> = FxHashMap::default();
    for (idx_map, map_opt) in [&loader.tables.maze_buffs, &loader.tables.avatar_maze_buffs]
        .iter()
        .enumerate()
    {
        if let Some(mb) = map_opt {
            for (&tid, row) in mb {
                let params: Vec<f64> = row
                    .get("ParamList")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|p| unwrap_excel_f64(Some(p), 0.0)).collect())
                    .unwrap_or_default();
                if idx_map == 0 {
                    mb_params.entry(tid).or_insert_with(|| params.clone());
                }
                let ab_key = row
                    .get("InBattleBindingKey")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if ab_key.is_empty() {
                    continue;
                }
                mb_abilities
                    .entry(tid)
                    .or_default()
                    .push((ab_key.to_string(), params));
            }
        }
    }
    *sim.world.maze_buff_abilities = mb_abilities;
    *sim.world.maze_buff_params = mb_params;

    // Compile stage
    let stage: CompiledStageSpec = {
        let ab_idx = loader.ability_index.as_ref().unwrap();
        load_stage(&mut loader.tables, ab_idx, spec.stage_id).map_err(|e| e.to_string())?
    };
    sim.world.stage_type = stage.stage_type.clone();
    sim.world.stage_id = stage.stage_id as i32;
    sim.world.has_cycle_aha_extra_turn = stage.has_cycle_aha_extra_turn;
    sim.world
        .hard_level_ratios
        .insert("HPRatio".to_string(), stage.hard_level_curve.hp_ratio);
    sim.world
        .hard_level_ratios
        .insert("AttackRatio".to_string(), stage.hard_level_curve.atk_ratio);
    sim.world
        .hard_level_ratios
        .insert("DefenceRatio".to_string(), stage.hard_level_curve.def_ratio);
    sim.world
        .hard_level_ratios
        .insert("SpeedRatio".to_string(), stage.hard_level_curve.speed_ratio);
    sim.world
        .hard_level_ratios
        .insert("StanceRatio".to_string(), stage.hard_level_curve.stance_ratio);

    let extra_maze_buffs = resolve_maze_buff_abilities(&mut loader.tables, &spec.extra_maze_buff_ids)
        .map_err(|e| e.to_string())?;
    let invasion_info = resolve_stage_invasion(&mut loader.tables, spec.stage_id);
    let invasion_buff_abilities = if let Some(ref inv) = invasion_info {
        *sim.world.invasion_monster_params = inv.monster_params.clone();
        sim.world.invasion_monster_rules = inv
            .monster_rules
            .iter()
            .map(|(&mid, pat)| (mid as i32, pat.clone()))
            .collect();
        if inv.maze_buff_id > 0 {
            resolve_maze_buff_abilities(&mut loader.tables, &[inv.maze_buff_id])
                .map_err(|e| e.to_string())?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // Compile all team members
    let mut compiled_members: Vec<CompiledMemberArtifacts> = Vec::with_capacity(spec.team.len());
    for member in &spec.team {
        let entity_name = if member.name.is_empty() {
            format!("UID_{}", member.avatar_id)
        } else {
            member.name.clone()
        };

        let (mut trained_str_map, tree_disabled) = parse_skill_tree_overrides(
            &mut loader.tables,
            member.avatar_id,
            &member.skill_tree,
            member.enhanced,
        )
        .map_err(|e| e.to_string())?;
        for (k, v) in &member.skill_levels {
            trained_str_map.insert(k.clone(), *v);
        }
        let mut all_disabled = member.disabled_traces.clone();
        for dt in tree_disabled {
            if !all_disabled.contains(&dt) {
                all_disabled.push(dt);
            }
        }

        let char_spec = {
            let ab_idx = loader.ability_index.as_ref().unwrap();
            hsr_data::character::load_character_with_ex_ranks(
                &mut loader.tables,
                ab_idx,
                member.avatar_id,
                member.eidolon,
                if trained_str_map.is_empty() {
                    None
                } else {
                    Some(&trained_str_map)
                },
                member.enhanced,
                &all_disabled,
                &member.ex_ranks,
            )
            .map_err(|e| e.to_string())?
        };

        let av_cfg = loader
            .tables
            .get_avatar_config(member.avatar_id, member.enhanced)
            .map_err(|e| e.to_string())?
            .unwrap_or(Value::Null);
        let avatar_base_type = av_cfg
            .get("AvatarBaseType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let (
            skill_set,
            skill_props,
            elation_skills,
            entity_skill_list,
            entity_skills_by_key,
            hold_turn_skills,
            damaging_control_skills,
            entity_skill_tags,
        ) = {
            let ab_idx = loader.ability_index.as_ref().unwrap();
            build_skill_set_and_props(&mut loader.tables, ab_idx, &char_spec, false)?
        };
        let passive_abilities = collect_passive_abilities(&char_spec);

        // Light Cone (skip if LC AvatarBaseType mismatches character's AvatarBaseType)
        let lc_ability = if let Some(lc_id) = member.light_cone_id {
            loader.tables.ensure_equipments().map_err(|e| e.to_string())?;
            let lc_type = loader
                .tables
                .equipments
                .as_ref()
                .and_then(|m| m.get(&lc_id))
                .and_then(|r| r.get("AvatarBaseType"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !lc_type.is_empty() && !avatar_base_type.is_empty() && lc_type != avatar_base_type {
                None
            } else {
                let ab_idx = loader.ability_index.as_ref().unwrap();
                get_equipment_ability(
                    &mut loader.tables,
                    ab_idx,
                    lc_id,
                    member.light_cone_superimposition,
                )
                .map_err(|e| e.to_string())?
                .map(|(ab_n, _ab_val, dyn_m)| (ab_n, dyn_m))
            }
        } else {
            None
        };

        // Relics
        let relic_pairs = normalize_relic_pairs(&member.relic_sets);
        let mut relic_abilities = Vec::new();
        for (sid, pcs) in relic_pairs {
            let ab_idx = loader.ability_index.as_ref().unwrap();
            if let Some((ab_n, _ab_val, dyn_m)) =
                get_relic_ability(&mut loader.tables, ab_idx, sid, pcs)
                    .map_err(|e| e.to_string())?
            {
                relic_abilities.push((ab_n, dyn_m));
            }
        }

        // Servant blueprint
        let mut servant_ability_stance_lists = FxHashMap::default();
        let mut servant_ability_stance_damage_types = FxHashMap::default();
        let mut servant_preload_abilities: Vec<String> = Vec::new();
        let servant_bp = if let Some(sv_id) = char_spec.servant_id {
            let sv_spec = load_servant(
                &mut loader.tables,
                sv_id,
                Some(member.avatar_id),
                member.eidolon,
                if trained_str_map.is_empty() {
                    None
                } else {
                    Some(&trained_str_map)
                },
            )
            .map_err(|e| e.to_string())?;
            let inh = get_servant_base_inheritance(&mut loader.tables, sv_id, member.eidolon)
                .map_err(|e| e.to_string())?;
            let (sv_ss, _sv_props, _sv_el, _sv_sl, _sv_sk_by_key, _sv_ht, _sv_dc, _sv_tags) = {
                let ab_idx = loader.ability_index.as_ref().unwrap();
                build_skill_set_and_props(&mut loader.tables, ab_idx, &sv_spec, true)?
            };
            let sv_passives = collect_passive_abilities(&sv_spec);
            let is_player_controlled = sv_spec
                .config
                .get("IsPlayerControlled")
                .or_else(|| sv_spec.config.get("PlayerControl"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut sv_skill_ids_by_key: FxHashMap<String, i32> = FxHashMap::default();
            if let Some(sv_sids) = loader
                .tables
                .servants
                .as_ref()
                .and_then(|m| m.get(&sv_id))
                .and_then(|r| r.get("SkillIDList"))
                .and_then(Value::as_array)
            {
                if let Some(sv_skill_rows) = loader.tables.servant_skills.as_ref() {
                    for sid_v in sv_sids {
                        let sid = unwrap_excel_i64(Some(sid_v), 0);
                        if sid <= 0 {
                            continue;
                        }
                        if let Some(row) = sv_skill_rows.get(&(sid, 1)) {
                            if let Some(tkey) = row.get("SkillTriggerKey").and_then(Value::as_str) {
                                if !tkey.is_empty() {
                                    sv_skill_ids_by_key.insert(tkey.to_string(), sid as i32);
                                }
                            }
                        }
                    }
                }
            }
            servant_ability_stance_lists = sv_spec.ability_stance_lists.clone();
            servant_ability_stance_damage_types = sv_spec.ability_stance_damage_types.clone();
            servant_preload_abilities = sv_spec.ability_names.clone();
            // Keep ServantBlueprint.ability_list strictly to sv_cfg["AbilityList"]
            // (matching rust_bridge.py L1726); all other skill/passive abilities are preloaded via seed_abilities.
            let sv_cfg_ab_list: Vec<String> = sv_spec
                .config
                .get("AbilityList")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            Some(ServantBlueprint {
                servant_id: sv_id as i32,
                name: loader.tables.get_servant_name(sv_id),
                hp_base: inh.hp_base,
                hp_inherit: inh.hp_inherit,
                speed_base: inh.speed_base,
                speed_inherit: inh.speed_inherit,
                ability_list: sv_cfg_ab_list,
                passive_start_abilities: sv_passives,
                initial_dynamics: sv_spec.dynamic_floats,
                basic_ability: sv_ss.basic_ability,
                skill_ability: sv_ss.skill_ability,
                skill_abilities_by_key: sv_ss.skill_abilities_by_key,
                skill_sp_bases: sv_ss.skill_sp_bases,
                skill_ids_by_key: sv_skill_ids_by_key,
                skill_target_infos: sv_ss.skill_target_infos,
                is_player_controlled,
            })
        } else {
            None
        };

        compiled_members.push(CompiledMemberArtifacts {
            entity_name,
            setup: member.clone(),
            char_spec,
            skill_set,
            passive_abilities,
            lc_ability,
            relic_abilities,
            servant_bp,
            servant_preload_abilities,
            servant_ability_stance_lists,
            servant_ability_stance_damage_types,
            skill_props,
            elation_skills,
            entity_skill_list,
            entity_skills_by_key,
            hold_turn_skills,
            damaging_control_skills,
            entity_skill_tags,
            avatar_base_type,
        });
    }

    // Compile stage and monster-referenced battle events
    let mut compiled_be_bps: Vec<BattleEventBlueprint> = Vec::new();
    let mut be_preload_abilities: Vec<String> = Vec::new();
    let mut seen_be_ids: FxHashSet<i64> = FxHashSet::default();
    let mut push_be = |be: &CompiledBattleEventSpec| -> Result<(), String> {
        if seen_be_ids.insert(be.battle_event_id) {
            let ab_idx = loader.ability_index.as_ref().unwrap();
            let (bp, collect_abs) = compile_battle_event_blueprint(
                &mut loader.tables,
                ab_idx,
                be,
                stage.level,
                &stage.hard_level_curve,
            )?;
            compiled_be_bps.push(bp);
            be_preload_abilities.extend(collect_abs);
        }
        Ok(())
    };
    for be in &stage.battle_events {
        push_be(be)?;
    }
    for w in &stage.waves {
        for mon in &w.monsters {
            for be in &mon.battle_events {
                push_be(be)?;
            }
        }
        for sm in w.summon_monsters.values() {
            for be in &sm.battle_events {
                push_be(be)?;
            }
        }
    }
    for sm in stage.summon_monsters.values() {
        for be in &sm.battle_events {
            push_be(be)?;
        }
    }

    // Collect seed ability names for transitive compilation
    let mut seed_abilities: Vec<String> = Vec::new();
    let mut push_seed = |s: &str| {
        if !s.is_empty() && !seed_abilities.iter().any(|x| x == s) {
            seed_abilities.push(s.to_string());
        }
    };

    for m in &compiled_members {
        for ab in &m.char_spec.ability_names {
            push_seed(ab);
        }
        for ab in &m.passive_abilities {
            push_seed(ab);
        }
        if let Some((ref ab, _)) = m.lc_ability {
            push_seed(ab);
        }
        for (ab, _) in &m.relic_abilities {
            push_seed(ab);
        }
        if let Some(ref sbp) = m.servant_bp {
            for ab in &sbp.ability_list {
                push_seed(ab);
            }
            for ab in &sbp.passive_start_abilities {
                push_seed(ab);
            }
        }
        for ab in &m.servant_preload_abilities {
            push_seed(ab);
        }
    }
    for be in &compiled_be_bps {
        for ab in &be.ability_list {
            push_seed(ab);
        }
        for ab in &be.passive_start_abilities {
            push_seed(ab);
        }
    }
    for ab in &be_preload_abilities {
        push_seed(ab);
    }
    for w in &stage.waves {
        if let Some(ref wab) = w.wave_ability {
            push_seed(wab);
        }
        for mon in &w.monsters {
            for ab in &mon.ability_list {
                push_seed(ab);
            }
            if let Ok((cfg, passive_starts, _dyns)) =
                collect_monster_blueprint_extras(&mut loader.tables, mon)
            {
                for ab in &passive_starts {
                    push_seed(ab);
                }
                if let Some(slist) = cfg.get("SkillList").and_then(Value::as_array) {
                    for sk in slist {
                        if let Some(ea) = sk.get("EntryAbility").and_then(Value::as_str) {
                            push_seed(ea);
                        }
                    }
                }
            }
        }
        for sm in w.summon_monsters.values() {
            for ab in &sm.ability_list {
                push_seed(ab);
            }
            if let Ok((cfg, passive_starts, _dyns)) =
                collect_monster_blueprint_extras(&mut loader.tables, sm)
            {
                for ab in &passive_starts {
                    push_seed(ab);
                }
                if let Some(slist) = cfg.get("SkillList").and_then(Value::as_array) {
                    for sk in slist {
                        if let Some(ea) = sk.get("EntryAbility").and_then(Value::as_str) {
                            push_seed(ea);
                        }
                    }
                }
            }
        }
    }
    for sm in stage.summon_monsters.values() {
        for ab in &sm.ability_list {
            push_seed(ab);
        }
        if let Ok((cfg, passive_starts, _dyns)) =
            collect_monster_blueprint_extras(&mut loader.tables, sm)
        {
            for ab in &passive_starts {
                push_seed(ab);
            }
            if let Some(slist) = cfg.get("SkillList").and_then(Value::as_array) {
                for sk in slist {
                    if let Some(ea) = sk.get("EntryAbility").and_then(Value::as_str) {
                        push_seed(ea);
                    }
                }
            }
        }
    }
    for (ab, _) in &stage.stage_affix_abilities {
        push_seed(ab);
    }
    for (ab, _) in &extra_maze_buffs {
        push_seed(ab);
    }
    for (ab, _) in &invasion_buff_abilities {
        push_seed(ab);
    }
    for pool in sim.world.common_skill_pools.values() {
        for sk in pool {
            push_seed(&sk.entry_ability);
            for ab in &sk.ability_list {
                push_seed(ab);
            }
        }
    }
    for affixes in sim.world.maze_buff_abilities.values() {
        for (ab, _) in affixes {
            push_seed(ab);
        }
    }
    push_seed("StageAbility_BattleCommonRule");
    push_seed("StageAbility_Elation");
    push_seed("Elation_BaseSkill_Extra");
    push_seed("Monster_Common_PassiveSkill_StanceBreak_Action");
    push_seed("StageAbility_MazeCommon_EnterBattle_MarkTeamLeader");
    for elem in [
        "Physical",
        "Fire",
        "Ice",
        "Thunder",
        "Wind",
        "Quantum",
        "Imaginary",
        "IgnoreWeakness",
        "NoWeakness",
    ] {
        push_seed(&format!("StageAbility_MazeCommon_EnterBattle_{elem}"));
    }

    // Also include AvatarGlobalBuffConfig abilities & AvatarChange target abilities
    let global_buff_rows = loader
        .tables
        .try_read_excel_rows("AvatarGlobalBuffConfig.json")
        .to_vec();
    for grow in &global_buff_rows {
        let mb_id = unwrap_excel_i64(grow.get("MazeBuffID"), 0);
        if mb_id > 0 {
            if let Ok(abs) = resolve_maze_buff_abilities(&mut loader.tables, &[mb_id]) {
                for (ab, _) in abs {
                    push_seed(&ab);
                }
            }
        }
    }

    // Collect transitive closure from AbilityIndex
    let (all_abs, mut non_neg_hashes, mut signed_dyn_hashes) = {
        let ab_idx = loader.ability_index.as_ref().unwrap();
        let (abs, _has_gmod, _dyn_refs) =
            ab_idx.collect_transitive_abilities(seed_abilities.iter().map(String::as_str));
        let mut nn = FxHashSet::default();
        let mut sd = FxHashSet::default();
        for ab_n in &abs {
            if let Some(ab_v) = ab_idx.get_ability(ab_n) {
                scan_non_negative_hashes(ab_v, &mut nn);
                scan_signed_dynamic_hashes(ab_v, &mut sd);
            }
        }
        (abs, nn, sd)
    };

    // Detect any AttachAvatarChange NewAvatarIDs and ability-referenced BattleEvents
    let mut avatar_change_ids = Vec::new();
    let mut extra_be_ids = Vec::new();
    {
        let ab_idx = loader.ability_index.as_ref().unwrap();
        for ab_n in &all_abs {
            if let Some(ab_v) = ab_idx.get_ability(ab_n) {
                scan_avatar_change_ids(ab_v, &mut avatar_change_ids);
                scan_battle_event_ids(ab_v, &mut extra_be_ids);
            }
        }
        // Also scan global modifiers (matching rust_bridge.py L1452-1458 & L196-214) and ensure Elation Aha BattleEvents (70001/70002)
        for m_doc in ab_idx.global_modifiers.values() {
            scan_avatar_change_ids(m_doc, &mut avatar_change_ids);
            scan_battle_event_ids(m_doc, &mut extra_be_ids);
        }
    }
    for core_be_id in [70001i64, 70002i64] {
        if !extra_be_ids.contains(&core_be_id) {
            extra_be_ids.push(core_be_id);
        }
    }
    let mut be_queue: std::collections::VecDeque<i64> = extra_be_ids.into_iter().collect();
    while let Some(bid) = be_queue.pop_front() {
        if seen_be_ids.contains(&bid) {
            continue;
        }
        if loader
            .tables
            .battle_events
            .as_ref()
            .is_some_and(|m| m.contains_key(&bid))
        {
            if let Ok(be_spec) = hsr_data::stage::compile_battle_event(
                &mut loader.tables,
                bid,
                Some(&stage.hard_level_curve),
            ) {
                let ab_idx = loader.ability_index.as_ref().unwrap();
                let (bp, collect_abs) = compile_battle_event_blueprint(
                    &mut loader.tables,
                    ab_idx,
                    &be_spec,
                    stage.level,
                    &stage.hard_level_curve,
                )?;
                let mut nested_be_ids = Vec::new();
                for ab in bp
                    .ability_list
                    .iter()
                    .chain(bp.passive_start_abilities.iter())
                    .chain(collect_abs.iter())
                {
                    if !ab.is_empty() && !seed_abilities.iter().any(|x| x == ab) {
                        seed_abilities.push(ab.clone());
                    }
                    if let Some(ab_v) = ab_idx.get_ability(ab) {
                        scan_battle_event_ids(ab_v, &mut nested_be_ids);
                    }
                }
                for nbid in nested_be_ids {
                    if !seen_be_ids.contains(&nbid) {
                        be_queue.push_back(nbid);
                    }
                }
                seen_be_ids.insert(bid);
                compiled_be_bps.push(bp);
            }
        }
    }
    let mut avatar_change_bps = Vec::new();
    for nid in avatar_change_ids {
        if let Some(bp) = build_avatar_change_blueprint(&mut loader.tables, nid)? {
            if !bp.skill01_ability.is_empty() {
                if !seed_abilities.contains(&bp.skill01_ability) {
                    seed_abilities.push(bp.skill01_ability.clone());
                }
                let p2 = bp.skill01_ability.replace("_Phase01", "_Phase02");
                if p2 != bp.skill01_ability && !seed_abilities.contains(&p2) {
                    seed_abilities.push(p2);
                }
            }
            if !bp.passive_ability.is_empty() && !seed_abilities.contains(&bp.passive_ability) {
                seed_abilities.push(bp.passive_ability.clone());
            }
            avatar_change_bps.push(bp);
        }
    }

    let (final_abs, _final_has_gmod) = {
        let ab_idx = loader.ability_index.as_ref().unwrap();
        let (abs, hg, _) =
            ab_idx.collect_transitive_abilities(seed_abilities.iter().map(String::as_str));
        for ab_n in &abs {
            if let Some(ab_v) = ab_idx.get_ability(ab_n) {
                scan_non_negative_hashes(ab_v, &mut non_neg_hashes);
                scan_signed_dynamic_hashes(ab_v, &mut signed_dyn_hashes);
            }
        }
        (abs, hg)
    };

    // Load into CompiledAbilityBundle
    {
        let ab_idx = loader.ability_index.as_ref().unwrap();
        let bundle = sim.world.bundle_mut();
        for ab_n in &final_abs {
            if let Some(ab_v) = ab_idx.get_ability(ab_n) {
                bundle.load_ability_value(ab_n, ab_v);
            }
        }
        for (tname, tval) in &ab_idx.global_templates {
            bundle.load_global_template_slice(tname, tval);
        }
        for (aname, aval) in &ab_idx.global_target_aliases {
            bundle.load_global_target_alias_value(aname, aval);
        }
        for (gname, gval) in &ab_idx.global_modifiers {
            bundle.load_global_modifier_value(gname, gval);
        }
    }

    // Register BattleEvent & AvatarChange blueprints
    for bp in compiled_be_bps {
        sim.world.battle_event_blueprints.insert(bp.event_id, bp);
    }
    for bp in avatar_change_bps {
        sim.world.avatar_change_blueprints.insert(bp.avatar_id, bp);
    }

    // Build and add Team Entities
    let mut team_names = Vec::with_capacity(compiled_members.len());
    for (idx, m) in compiled_members.iter().enumerate() {
        let stats = get_avatar_base_stats(
            &mut loader.tables,
            m.setup.avatar_id,
            m.setup.level,
            m.setup.promotion,
        )
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("AvatarID {} stats not found", m.setup.avatar_id))?;

        let eid = EntityId((idx + 1) as u32);
        let mut ent = Entity::new(
            eid,
            m.entity_name.clone(),
            stats.base_spd,
            stats.base_hp,
            false,
        );
        ent.avatar_id = m.setup.avatar_id as u32;
        ent.eidolon = m.setup.eidolon as u8;
        ent.level = m.setup.level as i32;
        ent.element = stats.element.clone();
        ent.path = stats.path.clone();
        ent.avatar_base_type = m.avatar_base_type.clone();
        ent.base_white_hp = stats.base_hp;
        ent.base_white_atk = stats.base_atk;
        ent.base_white_def = stats.base_def;
        ent.base_white_speed = stats.base_spd;
        ent.base_atk = stats.base_atk;
        ent.base_def = stats.base_def;
        ent.base_aggro = stats.base_aggro;
        ent.max_energy = stats.max_energy;
        ent.uses_special_sp = m.char_spec.uses_special_sp;
        ent.damaging_control_skills = m.damaging_control_skills.clone();
        ent.damaging_skill_keys = m.skill_set.damaging_skill_keys.clone();
        ent.skill_tags = m.entity_skill_tags.clone();
        ent.policy = m.setup.policy.clone();
        ent.default_ally_target = m.setup.default_ally_target.clone();

        if let Some(ref panel) = m.setup.pre_battle_panel {
            apply_pre_battle_panel(&mut ent, panel);
        }

        // Initial energy
        let explicit_ep = m
            .setup
            .initial_energy
            .or_else(|| spec.initial_energies.get(&m.entity_name).copied())
            .or_else(|| {
                spec.initial_energies
                    .get(&m.setup.avatar_id.to_string())
                    .copied()
            });
        if let Some(ep) = explicit_ep {
            ent.energy = ep.clamp(0.0, ent.max_energy);
        } else if !ent.uses_special_sp {
            ent.energy = 0.5 * ent.max_energy;
        } else {
            ent.energy = 0.0;
        }

        // Override initial HP
        let explicit_hp = m
            .setup
            .initial_hp
            .or_else(|| spec.override_initial_hps.get(&m.entity_name).copied())
            .or_else(|| {
                spec.override_initial_hps
                    .get(&m.setup.avatar_id.to_string())
                    .copied()
            });
        if let Some(hp) = explicit_hp {
            ent.current_hp = hp.clamp(1.0, ent.base_max_hp.max(hp));
            ent.hp_explicitly_set = true;
        }

        sim.add_entity(ent, m.skill_set.clone());

        // Dynamic values & rank activation
        for (&dh, &dv) in &m.char_spec.dynamic_floats {
            sim.world
                .entity_dynamics
                .insert((m.entity_name.clone(), dh), dv);
        }
        for &kh in &non_neg_hashes {
            sim.world
                .non_negative_dynamics
                .insert((m.entity_name.clone(), kh));
        }
        if let Some(c_floats) = m
            .char_spec
            .config
            .get("DynamicValues")
            .and_then(|d| d.get("Floats"))
            .and_then(Value::as_object)
        {
            for (h_str, f_def) in c_floats {
                if f_def
                    .get("ReadInfo")
                    .and_then(|ri| ri.get("Type"))
                    .and_then(Value::as_str)
                    == Some("None")
                {
                    if let Ok(kh) = h_str.parse::<i32>() {
                        if !signed_dyn_hashes.contains(&kh) {
                            sim.world
                                .non_negative_dynamics
                                .insert((m.entity_name.clone(), kh));
                        }
                    }
                }
            }
        }
        if !m.char_spec.disabled_traces.is_empty() {
            sim.world
                .disabled_traces
                .insert(m.entity_name.clone(), m.char_spec.disabled_traces.clone());
        }
        for &rk in &m.char_spec.unlocked_ranks {
            sim.world
                .rank_activated
                .insert((m.entity_name.clone(), rk as i32));
            if (1..=6).contains(&rk) {
                if let Ok(hashes) = loader.tables.get_rank_trigger_hashes(rk) {
                    for rh in hashes {
                        sim.world
                            .rank_activated
                            .insert((m.entity_name.clone(), rh));
                    }
                }
                for rname in [format!("Rank0{rk}"), format!("Rank{rk}")] {
                    sim.world
                        .rank_activated
                        .insert((m.entity_name.clone(), crate::expr::dotnet_hash(&rname)));
                }
            }
        }
        for (sk_key, props) in &m.skill_props {
            sim.world
                .entity_skill_props
                .insert((m.entity_name.clone(), sk_key.clone()), props.clone());
        }
        {
            let mut by_tkey: FxHashMap<String, Vec<(i32, usize)>> = FxHashMap::default();
            if let Some(c_floats) = m
                .char_spec
                .config
                .get("DynamicValues")
                .and_then(|d| d.get("Floats"))
                .and_then(Value::as_object)
            {
                for (h_str, f_def) in c_floats {
                    let Ok(kh) = h_str.parse::<i32>() else {
                        continue;
                    };
                    let Some(ri) = f_def.get("ReadInfo") else {
                        continue;
                    };
                    if ri.get("Type").and_then(Value::as_str) == Some("SkillParam") {
                        let tkey = ri.get("TriggerKey").and_then(Value::as_str).unwrap_or("");
                        let idx = ri.get("Index").and_then(Value::as_i64).unwrap_or(0) as usize;
                        if !tkey.is_empty() {
                            by_tkey.entry(tkey.to_string()).or_default().push((kh, idx));
                        }
                    }
                }
            }
            if !by_tkey.is_empty() {
                if let Ok(Some(av)) = loader
                    .tables
                    .get_avatar_config(m.char_spec.unit_id, m.char_spec.enhanced)
                {
                    let skill_ids: Vec<i64> = av
                        .get("SkillList")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
                        .unwrap_or_default();
                    if let Some(av_skills) = loader.tables.avatar_skills.as_ref() {
                        for sid in skill_ids {
                            let cur_lv = m.char_spec.skill_levels.get(&sid).copied().unwrap_or(1);
                            let max_lv = loader
                                .tables
                                .avatar_skill_max_lv
                                .as_ref()
                                .and_then(|mm| mm.get(&sid).copied())
                                .unwrap_or(cur_lv)
                                .max(cur_lv);
                            let tkey = av_skills
                                .get(&(sid, cur_lv))
                                .or_else(|| av_skills.get(&(sid, 1)))
                                .and_then(|r| r.get("SkillTriggerKey"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if let Some(bindings) = by_tkey.get(&tkey) {
                                let mut entries: Vec<(i64, Vec<(i32, f64)>)> = Vec::new();
                                for lv in 1..=max_lv {
                                    if let Some(row) = av_skills.get(&(sid, lv)) {
                                        let plist = row
                                            .get("ParamList")
                                            .and_then(Value::as_array);
                                        let mut vals = Vec::new();
                                        for &(kh, idx) in bindings {
                                            if let Some(pv) = plist.and_then(|pl| pl.get(idx)) {
                                                vals.push((kh, unwrap_excel_f64(Some(pv), 0.0)));
                                            }
                                        }
                                        if !vals.is_empty() {
                                            entries.push((lv, vals));
                                        }
                                    }
                                }
                                if !entries.is_empty() {
                                    sim.world
                                        .avatar_skill_level_dynamics
                                        .insert((m.entity_name.clone(), tkey), (cur_lv, entries));
                                }
                            }
                        }
                    }
                }
            }
        }
        if !m.elation_skills.is_empty() {
            sim.world
                .entity_elation_skills
                .insert(m.entity_name.clone(), m.elation_skills.clone());
        }
        if !m.entity_skill_list.is_empty() {
            sim.world
                .entity_skill_lists
                .insert(m.entity_name.clone(), m.entity_skill_list.clone());
        }
        if !m.entity_skills_by_key.is_empty() {
            sim.world
                .entity_skills_by_key
                .insert(m.entity_name.clone(), m.entity_skills_by_key.clone());
        }
        if !m.hold_turn_skills.is_empty() {
            sim.world
                .entity_hold_turn_skills
                .insert(m.entity_name.clone(), m.hold_turn_skills.clone());
        }
        if let Some(ref sbp) = m.servant_bp {
            sim.world
                .servant_blueprints
                .insert(sbp.servant_id, sbp.clone());
            for (ab_n, stance_vals) in &m.servant_ability_stance_lists {
                for (i, &val) in stance_vals.iter().enumerate() {
                    if i < BUILTIN_STANCE_HASHES.len() {
                        sim.world.set_equip_dynamic(
                            sbp.name.clone(),
                            ab_n.clone(),
                            BUILTIN_STANCE_HASHES[i],
                            val,
                        );
                    }
                }
            }
            for (ab_n, sdt) in &m.servant_ability_stance_damage_types {
                sim.world
                    .ability_stance_damage_types
                    .insert(ab_n.clone(), sdt.clone());
            }
        }
        for (ab_n, stance_vals) in &m.char_spec.ability_stance_lists {
            for (i, &val) in stance_vals.iter().enumerate() {
                if i < BUILTIN_STANCE_HASHES.len() {
                    sim.world.set_equip_dynamic(
                        m.entity_name.clone(),
                        ab_n.clone(),
                        BUILTIN_STANCE_HASHES[i],
                        val,
                    );
                }
            }
        }
        for (ab_n, sdt) in &m.char_spec.ability_stance_damage_types {
            sim.world
                .ability_stance_damage_types
                .insert(ab_n.clone(), sdt.clone());
        }
        team_names.push(m.entity_name.clone());
    }

    // Spawn Wave 0 enemy entities BEFORE Phase 1 (matching Python TurnSimulator(entities=list(team) + list(wave0_enemies))),
    // so Phase 2/3 stage affixes, Wave 0 abilities (e.g. PF +400% MaxHP), and OnListenCharacterCreate see Wave 0 enemies.
    // Monster dynamic values & passive abilities are still initialized in Phase 4 (matching stage_director.py).
    let mut wave0_spawned: Vec<(String, SummonMonsterBlueprint)> = Vec::new();
    if let Some(w0) = stage.waves.first() {
        for (&sid, sm) in &w0.summon_monsters {
            let sbp = monster_to_blueprint(&mut loader.tables, loader.ability_index.as_ref().unwrap(), sm)?;
            sim.world.summon_blueprints.insert(sid as i32, sbp);
        }

        let is_inf = stage.stage_infinite_group_id.is_some();
        let mut wave0_bps = Vec::with_capacity(w0.monsters.len());
        for mon in &w0.monsters {
            wave0_bps.push(monster_to_blueprint(
                &mut loader.tables,
                loader.ability_index.as_ref().unwrap(),
                mon,
            )?);
        }

        if is_inf {
            sim.world.is_infinite_wave = true;
            sim.world.infinite_wave_pool = wave0_bps
                .iter()
                .map(|bp| (bp.clone(), w0.elite_group as i32))
                .collect();
            sim.world.infinite_wave_cursor = 0;
            let max_c = w0
                .max_monster_count
                .map(|v| v as usize)
                .filter(|&v| v > 0)
                .unwrap_or(wave0_bps.len());
            sim.world.infinite_wave_max_count = max_c;
            let max_f = w0
                .max_teammate_count
                .map(|v| v as usize)
                .filter(|&v| v > 0)
                .unwrap_or(5);
            sim.world.infinite_wave_max_field = max_f;

            let limit = sim.world.infinite_wave_pool.len().min(max_c);
            let mut fmt_cnt = 0usize;
            while sim.world.infinite_wave_cursor < limit && fmt_cnt < max_f {
                let (bp, _) = sim.world.infinite_wave_pool[sim.world.infinite_wave_cursor].clone();
                sim.world.infinite_wave_cursor += 1;
                let is_ctrl = bp
                    .ability_list
                    .iter()
                    .any(|a| a == "Monster_XP_MonsterGroup_00_PassiveSkillInitiate");
                let ename = sim.spawn_wave_enemy_from_blueprint(&bp, is_ctrl);
                if !is_ctrl {
                    if let Some(e) = sim.world.get_entity_mut(&ename) {
                        e.infinite_formation_slot = Some(fmt_cnt);
                    }
                    fmt_cnt += 1;
                }
                wave0_spawned.push((ename, bp));
            }
        } else {
            for bp in wave0_bps {
                let is_ctrl = bp
                    .ability_list
                    .iter()
                    .any(|a| a == "Monster_XP_MonsterGroup_00_PassiveSkillInitiate");
                let ename = sim.spawn_wave_enemy_from_blueprint(&bp, is_ctrl);
                wave0_spawned.push((ename, bp));
            }
        }
        sim.sync_newly_summoned_enemies();
    }

    // =========================================================================
    // 7-PHASE BOOTSTRAP (1-to-1 parity with simulator/vm/stage_director.py)
    // =========================================================================

    // Phase 1: bind_context_and_team_leader
    for m in &compiled_members {
        register_member_equipment_and_passives(&mut sim, m)?;
    }
    let leader_opt = spec
        .team_leader
        .as_ref()
        .and_then(|tl| {
            compiled_members
                .iter()
                .find(|m| m.entity_name == *tl || m.setup.avatar_id.to_string() == *tl)
        })
        .or_else(|| compiled_members.first());
    if let Some(leader) = leader_opt {
        let leader_elem = spec
            .entry_element
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                sim.world
                    .get_entity(&leader.entity_name)
                    .map(|e| e.element.clone())
                    .unwrap_or_else(|| "Physical".to_string())
            });
        apply_team_leader_stage_abilities(
            &mut sim,
            &leader.entity_name,
            &leader_elem,
            &stage,
            spec.entry_toughness,
        )?;
    }

    // Phase 2: mount_common_rules_and_affixes
    execute_maze_buff_ability(&mut sim, "StageAbility_BattleCommonRule", &[])?;
    let mut seen_affix_abs: FxHashSet<String> = FxHashSet::default();
    for (ab_n, params) in &stage.stage_affix_abilities {
        seen_affix_abs.insert(ab_n.clone());
        execute_maze_buff_ability(&mut sim, ab_n, params)?;
    }
    for (ab_n, params) in &invasion_buff_abilities {
        if seen_affix_abs.insert(ab_n.clone()) {
            execute_maze_buff_ability(&mut sim, ab_n, params)?;
        }
    }
    // AvatarGlobalBuffConfig (AppendAvatarToBattle=True), matching stage_director.py L129-170
    let team_aids: FxHashSet<i64> = spec.team.iter().map(|t| t.avatar_id).collect();
    let extra_mb_set: FxHashSet<i64> = spec
        .extra_maze_buff_ids
        .iter()
        .copied()
        .filter(|&id| id > 0)
        .collect();
    let mut wanted_global_mb_ids: Vec<i64> = Vec::new();
    for grow in &global_buff_rows {
        if !grow
            .get("AppendAvatarToBattle")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let aid = unwrap_excel_i64(grow.get("AvatarID"), 0);
        let mb_id = unwrap_excel_i64(grow.get("MazeBuffID"), 0);
        if aid <= 0 || mb_id <= 0 {
            continue;
        }
        let in_team = team_aids.contains(&aid);
        let in_extra = extra_mb_set.contains(&mb_id);
        if in_team || in_extra {
            sim.world.appended_global_avatar_ids.insert(aid as u32);
            if let Ok(Some(av_stats)) = get_avatar_base_stats(&mut loader.tables, aid, 80, Some(6))
            {
                let mut props = FxHashMap::default();
                props.insert("BaseAttack".to_string(), av_stats.base_atk);
                props.insert("Attack".to_string(), av_stats.base_atk);
                props.insert("BaseHP".to_string(), av_stats.base_hp);
                props.insert("MaxHP".to_string(), av_stats.base_hp);
                props.insert("BaseDefence".to_string(), av_stats.base_def);
                props.insert("Defence".to_string(), av_stats.base_def);
                props.insert("BaseSpeed".to_string(), av_stats.base_spd);
                props.insert("Speed".to_string(), av_stats.base_spd);
                sim.world
                    .appended_global_avatar_props
                    .insert(aid as u32, props);
            }
        }
        if in_team && !wanted_global_mb_ids.contains(&mb_id) {
            wanted_global_mb_ids.push(mb_id);
        }
    }
    if !wanted_global_mb_ids.is_empty() {
        if let Ok(abs) = resolve_maze_buff_abilities(&mut loader.tables, &wanted_global_mb_ids) {
            for (ab_n, params) in &abs {
                execute_maze_buff_ability(&mut sim, ab_n, params)?;
            }
        }
    }
    for (ab_n, params) in &extra_maze_buffs {
        execute_maze_buff_ability(&mut sim, ab_n, params)?;
    }

    // Phase 3: mount_wave0_and_infinite_spawners
    if let Some(w0) = stage.waves.first() {
        if let Some(ref wab) = w0.wave_ability {
            execute_maze_buff_ability(&mut sim, wab, &w0.wave_ability_params)?;
            sim.set_active_wave_ability(Some(wab.clone()));
        }
    }
    for be in &stage.battle_events {
        let sub_type = be.event_sub_type.as_str();
        if !matches!(be.team.as_str(), "" | "TeamNeutral")
            || matches!(sub_type, "AssistEvent" | "DummyCharacter")
        {
            continue;
        }
        if sub_type == "BattleVersusBarWarningEvent" && be.effective_speed > 0.0 {
            continue;
        }
        for ab_n in &be.ability_list {
            if ab_n.contains("SummonMonsterInfinite") {
                let insert_ab = format!("{ab_n}_Insert");
                for check_ab in [ab_n.as_str(), insert_ab.as_str()] {
                    if let Some(ab_doc) = loader
                        .ability_index
                        .as_ref()
                        .and_then(|idx| idx.get_ability(check_ab))
                    {
                        if let Some(floats) = ab_doc
                            .get("DynamicValues")
                            .and_then(|d| d.get("Floats"))
                            .and_then(Value::as_object)
                        {
                            for (h_str, entry) in floats {
                                let Ok(h) = h_str.parse::<i32>() else {
                                    continue;
                                };
                                let Some(ri) = entry.get("ReadInfo") else {
                                    continue;
                                };
                                if ri.get("Type").and_then(Value::as_str) == Some("BattleEvent") {
                                    let idx = ri
                                        .get("Index")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(0)
                                        as usize;
                                    if let Some(&pv) = be.param_list.get(idx) {
                                        sim.world.set_equip_dynamic(
                                            "__LEVEL__".to_string(),
                                            check_ab.to_string(),
                                            h,
                                            pv,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                if sim.world.bundle.abilities.contains_key(ab_n) {
                    let mut bctx = ExecutionContext::new("__LEVEL__", ab_n);
                    bctx.ability_target_ids = vec!["__LEVEL__".to_string()];
                    bctx.modifier_owner_id = Some("__LEVEL__".to_string());
                    sim.world.execute_ability(ab_n, bctx, "OnAdd")?;
                }
            }
        }
    }
    ensure_stage_ability_elation(&mut sim, false)?;
    let full_all_before_p3: FxHashSet<String> = sim
        .world
        .entities
        .iter()
        .filter(|e| !e.is_countdown && !e.hp_explicitly_set)
        .map(|e| e.name.clone())
        .collect();
    dispatch_create_for_all(&mut sim)?;
    sync_full_hps(&mut sim, &full_all_before_p3);

    // Phase 4: init_wave0_enemies_and_monster_be
    for (ename, bp) in &wave0_spawned {
        sim.world.init_spawned_monster(ename, bp)?;
    }
    sim.sync_newly_summoned_enemies();
    // Global summon blueprints fallback
    for (&sid, sm) in &stage.summon_monsters {
        let sbp = monster_to_blueprint(&mut loader.tables, loader.ability_index.as_ref().unwrap(), sm)?;
        sim.world.summon_blueprints.entry(sid as i32).or_insert(sbp);
    }

    // Pending waves (wave_index >= 1)
    let is_moc = stage.challenge_mode == "MoC" || stage.stage_type == "Challenge";
    for w in stage.waves.iter().skip(1) {
        let w_idx = w.wave_index as i32;
        let is_inf_w = w.infinite_wave_id.is_some();
        let max_c = w
            .max_monster_count
            .filter(|&v| v > 0)
            .map(|v| v as usize)
            .unwrap_or(w.monsters.len());
        let max_f = w.max_teammate_count.unwrap_or(5).max(1) as usize;
        sim.configure_pending_wave(
            w_idx,
            is_moc && !is_inf_w,
            is_inf_w,
            max_c,
            max_f,
            w.wave_ability.clone(),
            w.wave_ability_params.clone(),
            w.clear_previous_ability,
        );
        for mon in &w.monsters {
            let bp = monster_to_blueprint(
                &mut loader.tables,
                loader.ability_index.as_ref().unwrap(),
                mon,
            )?;
            sim.add_pending_wave_enemy_blueprint(w_idx, bp, w.elite_group as i32);
        }
        for (&sid, sm) in &w.summon_monsters {
            let sbp = monster_to_blueprint(
                &mut loader.tables,
                loader.ability_index.as_ref().unwrap(),
                sm,
            )?;
            sim.add_pending_wave_summon_blueprint(w_idx, sid as i32, sbp);
        }
    }

    if let Some(hook) = pre_enter_hook {
        hook(&mut sim);
    }

    // Phase 5: techniques + enter_battle + post_enter_stage_abilities_and_battle_events
    for user_key in &spec.technique_users {
        let matched_name = compiled_members
            .iter()
            .find(|m| {
                m.entity_name == *user_key || m.setup.avatar_id.to_string() == *user_key
            })
            .map(|m| m.entity_name.clone());
        let Some(ename) = matched_name else {
            continue;
        };
        let tech_ab = sim
            .skill_sets
            .get(&ename)
            .map(|s| s.technique_ability.clone())
            .unwrap_or_default();
        if !tech_ab.is_empty() && sim.world.bundle.abilities.contains_key(&tech_ab) {
            let mut ctx = ExecutionContext::new(ename.clone(), tech_ab.clone());
            ctx.skill_target_ids = vec![ename.clone()];
            ctx.ability_target_ids = vec![ename.clone()];
            ctx.current_skill_type = "Maze".to_string();
            sim.world.execute_ability(&tech_ab, ctx, "OnStart")?;
            if !spec.defer_opening_drain {
                sim.drain_scheduler()?;
            }
        }
    }

    for m in &compiled_members {
        if let Some(lp_list) = m
            .char_spec
            .config
            .get("LineupPrepareAbilityList")
            .and_then(Value::as_array)
        {
            for ab_v in lp_list {
                let Some(prep_ab) = ab_v.as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                if !sim.world.bundle.abilities.contains_key(prep_ab) {
                    continue;
                }
                let mut pctx = ExecutionContext::new(&m.entity_name, prep_ab);
                pctx.ability_target_ids = vec![m.entity_name.clone()];
                pctx.modifier_owner_id = Some(m.entity_name.clone());
                sim.world.execute_ability(prep_ab, pctx, "OnStart")?;
            }
        }
    }
    sim.world.check_property_changes(None)?;

    for m in &compiled_members {
        let mut btype_ctx = ExecutionContext::new(&m.entity_name, "");
        btype_ctx.param_entity_id = Some(m.entity_name.clone());
        sim.world
            .dispatch_event("OnListenAvatarBaseTypeChange", None, &mut btype_ctx)?;
    }

    let mut enter_ctx = ExecutionContext::new("__LEVEL__", "");
    sim.world
        .dispatch_event("OnEnterBattle", None, &mut enter_ctx)?;
    sim.world.check_property_changes(None)?;

    // Post-enter stage battle events (countdown BattleVersusBarWarningEvent)
    let before_be_uids: FxHashSet<u64> = sim
        .world
        .modifier_engine
        .all_active_uids()
        .into_iter()
        .collect();
    for be in &stage.battle_events {
        let sub_type = be.event_sub_type.as_str();
        if !matches!(be.team.as_str(), "" | "TeamNeutral")
            || matches!(sub_type, "AssistEvent" | "DummyCharacter")
        {
            continue;
        }
        let use_countdown_entity =
            sub_type == "BattleVersusBarWarningEvent" && be.battle_event_id > 0 && be.effective_speed > 0.0;
        let host_id = if use_countdown_entity {
            let be_name = format!("BattleEvent_{}", be.battle_event_id);
            if sim.world.get_entity(&be_name).is_none() {
                let eid = EntityId(sim.world.next_summon_eid);
                sim.world.next_summon_eid += 1;
                let mut ent = Entity::new(eid, be_name.clone(), be.effective_speed, 1000.0, false);
                ent.avatar_id = be.battle_event_id as u32;
                ent.level = 0;
                ent.base_atk = 100.0;
                ent.current_hp = 1000.0;
                ent.master_name = Some("__LEVEL__".to_string());
                ent.is_unselectable = true;
                ent.is_countdown = true;
                ent.is_battle_event = true;
                ent.battle_event_sub_type = be.event_sub_type.clone();
                let mut be_ss = ActorSkillSet::default();
                be_ss.basic_sp_delta = 1;
                be_ss.skill_sp_delta = -1;
                sim.add_entity(ent, be_ss);
            }
            if let Some(bp) = sim
                .world
                .battle_event_blueprints
                .get(&(be.battle_event_id as i32))
                .cloned()
            {
                for (&h, &v) in &bp.initial_dynamics {
                    sim.world.entity_dynamics.insert((be_name.clone(), h), v);
                }
            }
            let be_list = sim
                .world
                .named_targets_map
                .entry("BattleEventEntityList".to_string())
                .or_default();
            if !be_list.contains(&be_name) {
                be_list.push(be_name.clone());
            }
            be_name
        } else {
            "__LEVEL__".to_string()
        };
        for ab_n in &be.ability_list {
            // Phase 3 already mounted SummonMonsterInfinite abilities on __LEVEL__
            if !use_countdown_entity && ab_n.contains("SummonMonsterInfinite") {
                continue;
            }
            let insert_ab = format!("{ab_n}_Insert");
            for check_ab in [ab_n.as_str(), insert_ab.as_str()] {
                if let Some(ab_doc) = loader
                    .ability_index
                    .as_ref()
                    .and_then(|idx| idx.get_ability(check_ab))
                {
                    if let Some(floats) = ab_doc
                        .get("DynamicValues")
                        .and_then(|d| d.get("Floats"))
                        .and_then(Value::as_object)
                    {
                        for (h_str, entry) in floats {
                            let Ok(h) = h_str.parse::<i32>() else {
                                continue;
                            };
                            let Some(ri) = entry.get("ReadInfo") else {
                                continue;
                            };
                            if ri.get("Type").and_then(Value::as_str) == Some("BattleEvent") {
                                let idx =
                                    ri.get("Index").and_then(Value::as_i64).unwrap_or(0) as usize;
                                if let Some(&pv) = be.param_list.get(idx) {
                                    if host_id != "__LEVEL__" {
                                        sim.world.entity_dynamics.insert((host_id.clone(), h), pv);
                                    }
                                    sim.world.set_equip_dynamic(
                                        host_id.clone(),
                                        check_ab.to_string(),
                                        h,
                                        pv,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            if sim.world.bundle.abilities.contains_key(ab_n) {
                let mut bctx = ExecutionContext::new(&host_id, ab_n);
                bctx.ability_target_ids = vec![host_id.clone()];
                bctx.modifier_owner_id = Some(host_id.clone());
                sim.world.execute_ability(ab_n, bctx, "OnAdd")?;
            }
        }
    }
    let new_be_uids: Vec<u64> = sim
        .world
        .modifier_engine
        .all_active_uids()
        .into_iter()
        .filter(|uid| !before_be_uids.contains(uid))
        .collect();
    if !new_be_uids.is_empty() {
        let non_countdown_names: Vec<String> = sim
            .world
            .entities
            .iter()
            .filter(|e| !e.is_countdown)
            .map(|e| e.name.clone())
            .collect();
        for ename in &non_countdown_names {
            let prev_max = sim
                .world
                .calculate_entity_stat(ename, StatType::MaxHpPercent, false, None);
            let was_full = sim
                .world
                .get_entity(ename)
                .is_some_and(|e| (e.current_hp - prev_max).abs() <= 1.0);
            let mut cctx = ExecutionContext::new("__LEVEL__", "");
            cctx.param_entity_id = Some(ename.clone());
            sim.world.dispatch_event_to_modifiers(
                &new_be_uids,
                "OnListenCharacterCreate",
                &mut cctx,
            )?;
            if was_full {
                let new_max = sim
                    .world
                    .calculate_entity_stat(ename, StatType::MaxHpPercent, false, None);
                if let Some(e) = sim.world.get_entity_mut(ename) {
                    if new_max > e.current_hp && new_max.is_finite() {
                        e.current_hp = new_max;
                    }
                }
            }
        }
        let mut eb_ctx = ExecutionContext::new("__LEVEL__", "");
        sim.world
            .dispatch_event_to_modifiers(&new_be_uids, "OnEnterBattle", &mut eb_ctx)?;
    }

    // Phase 6: sync_wave0_and_conditional_elation
    ensure_stage_ability_elation(&mut sim, true)?;

    // Phase 7: drain_opening_actions + ready BattleEvents (skipped when defer_opening_drain=true, matching Python)
    if !spec.defer_opening_drain {
        sim.drain_scheduler()?;
        let ready_bes: Vec<String> = sim
            .world
            .entities
            .iter()
            .filter(|e| e.is_countdown && !e.is_dummy && e.distance_remaining <= 1e-6)
            .map(|e| e.name.clone())
            .collect();
        for bname in ready_bes {
            let mut p1_ctx = ExecutionContext::new(&bname, "");
            p1_ctx.param_entity_id = Some(bname.clone());
            sim.world
                .dispatch_event("OnPhase1", Some(&bname), &mut p1_ctx)?;
            sim.drain_scheduler()?;
            if let Some(e) = sim.world.get_entity_mut(&bname) {
                e.distance_remaining = 10000.0;
            }
        }
    }

    sim.battle_started = true;
    sim.world.sync_views();
    Ok(sim)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn find_game_data_root() -> Option<PathBuf> {
        let candidates = [
            PathBuf::from("data/TurnBasedGameData"),
            PathBuf::from("../data/TurnBasedGameData"),
            PathBuf::from("../../data/TurnBasedGameData"),
        ];
        candidates.into_iter().find(|p| p.join("ExcelOutput").is_dir())
    }

    #[test]
    fn test_native_build_battle_stage_and_team() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let Some(root) = find_game_data_root() else {
                    return;
                };
                let mut loader = GameDataLoader::new(&root);
                let spec = BattleSetupSpec {
                    stage_id: 30019011,
                    team: vec![
                        TeamMemberSetup {
                            avatar_id: 1005, // Kafka
                            level: 80,
                            eidolon: 0,
                            light_cone_id: Some(23006),
                            light_cone_superimposition: 1,
                            relic_sets: vec![(109, 4), (302, 2)],
                            policy: "E".to_string(),
                            ..Default::default()
                        },
                        TeamMemberSetup {
                            avatar_id: 1307, // Black Swan
                            level: 80,
                            eidolon: 0,
                            policy: "E".to_string(),
                            ..Default::default()
                        },
                    ],
                    technique_users: vec!["UID_1005".to_string()],
                    initial_sp: 3,
                    auto_ult: true,
                    crit_mode: Some(CritMode::Expected),
                    ..Default::default()
                };

                let mut sim = build_battle(&mut loader, &spec).expect("build_battle should succeed");
                assert!(sim.battle_started);
                assert!(sim.world.get_entity("UID_1005").is_some());
                assert!(sim.world.get_entity("UID_1307").is_some());
                assert!(sim.world.entities.iter().any(|e| e.is_enemy));

                let summary = sim
                    .run_until_av(150.0, 30)
                    .expect("native battle simulation should run cleanly");
                assert!(summary.total_turns >= 2);
                assert!(summary.total_damage > 0.0);
            })
            .expect("spawn test thread")
            .join()
            .expect("test thread panicked");
    }

    #[test]
    fn test_scan_signed_dynamic_hashes_distinguishes_signed_from_counters() {
        let doc = serde_json::json!([
            {
                "$type": "RPG.GameCore.SetDynamicValueByChangeValue",
                "DynamicKey": "Signed_HPDelta"
            },
            {
                "$type": "RPG.GameCore.SetDynamicValueByBPChange",
                "DynamicKey": { "Value": "Signed_BPDelta" }
            },
            {
                "$type": "RPG.GameCore.SetDynamicValue",
                "DynamicKey": { "Value": "Signed_Literal" },
                "Value": { "IsDynamic": false, "FixedValue": { "Value": -1 } }
            },
            {
                "$type": "RPG.GameCore.ByCompareDynamicValue",
                "DynamicKey": { "Value": "Signed_LessZero" },
                "CompareType": "Less",
                "CompareValue": { "IsDynamic": false, "FixedValue": { "Value": 0 } }
            },
            {
                "$type": "RPG.GameCore.ByCompareDynamicValue",
                "DynamicKey": { "Value": "Signed_CmpNeg" },
                "CompareType": "GreaterEqual",
                "CompareValue": { "IsDynamic": false, "FixedValue": { "Value": -1 } }
            },
            {
                "$type": "RPG.GameCore.ByCompareDynamicValue",
                "DynamicKey": { "Value": "Counter_Eq" },
                "CompareType": "Equal",
                "CompareValue": { "IsDynamic": false, "FixedValue": { "Value": 0 } }
            },
            {
                "$type": "RPG.GameCore.ByCompareDynamicValue",
                "DynamicKey": { "Value": "Counter_Gt" },
                "CompareType": "Greater",
                "CompareValue": { "IsDynamic": false, "FixedValue": { "Value": 0 } }
            },
            {
                "$type": "RPG.GameCore.ByCompareDynamicValue",
                "DynamicKey": { "Value": "Counter_Le" },
                "CompareType": "LessEqual",
                "CompareValue": { "IsDynamic": false, "FixedValue": { "Value": 0 } }
            },
            {
                "$type": "RPG.GameCore.SetDynamicValue",
                "DynamicKey": { "Value": "Rank02_CD" },
                "Value": {
                    "IsDynamic": true,
                    "PostfixExpr": {
                        "OpCodes": "AQAAAAMR",
                        "FixedValues": [{ "Value": 1 }],
                        "DynamicHashes": [-1640725592]
                    }
                }
            }
        ]);

        let mut signed = FxHashSet::default();
        scan_signed_dynamic_hashes(&doc, &mut signed);

        for name in [
            "Signed_HPDelta",
            "Signed_BPDelta",
            "Signed_Literal",
            "Signed_LessZero",
            "Signed_CmpNeg",
        ] {
            assert!(
                signed.contains(&dotnet_hash(name)),
                "expected {name} to be flagged as signed"
            );
        }
        for name in ["Counter_Eq", "Counter_Gt", "Counter_Le", "Rank02_CD"] {
            assert!(
                !signed.contains(&dotnet_hash(name)),
                "expected {name} NOT to be flagged as signed"
            );
        }

        // Verify SetDynamicValue clamps < 0 to 0.0 when in non_negative_dynamics,
        // and preserves negative values when excluded.
        use crate::vm::target_alias::TargetWorld;
        let mut world = crate::vm::executor::BattleWorld::new();
        world.add_entity(Entity::new(EntityId(1), "Hero", 120.0, 1000.0, false));
        let h_counter = dotnet_hash("Rank02_CD");
        let h_signed = dotnet_hash("Signed_HPDelta");
        world
            .non_negative_dynamics
            .insert(("Hero".to_string(), h_counter));

        let mut ctx = ExecutionContext::new("Hero", "Test_DynClamp");
        for key in ["Rank02_CD", "Signed_HPDelta"] {
            world
                .execute_task(
                    &serde_json::json!({
                        "$type": "RPG.GameCore.SetDynamicValue",
                        "DynamicKey": { "Value": key },
                        "Value": { "IsDynamic": false, "FixedValue": { "Value": -1 } }
                    }),
                    &mut ctx,
                )
                .unwrap();
        }
        assert_eq!(world.entity_dynamic_value("Hero", h_counter), 0.0);
        assert_eq!(world.entity_dynamic_value("Hero", h_signed), -1.0);
    }
}
