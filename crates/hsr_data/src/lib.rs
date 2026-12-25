//! Pure Rust loader, compiler, and binary-cached indexer for official `TurnBasedGameData`.
//!
//! Replaces Python `GameDataLoader`, `StageDataLoader`, and `StageAILoader` as part of
//! the standalone Rust architecture (M3), with zero Python dependencies.

pub mod ability_index;
pub mod character;
pub mod excel;
pub mod prunable;
pub mod stage;
pub mod store;

pub use ability_index::AbilityIndex;
pub use character::{
    compute_effective_skill_levels, get_avatar_base_stats, get_equipment_ability,
    get_relic_ability, get_servant_base_inheritance, load_character, load_servant,
    parse_skill_tree_overrides, resolve_ability_dynamic_floats,
    resolve_ability_local_dynamic_floats, resolve_avatar_dynamic_floats,
    resolve_servant_dynamic_floats, AvatarBaseStats, CompiledCharacterSpec, ServantInheritance,
};
pub use excel::{
    dotnet_hash, normalize_element, normalize_path, snap_rational_base, unwrap_excel_f64,
    unwrap_excel_i64, unwrap_param_list, CommonSkillDef, ExcelTables,
};
pub use prunable::{
    is_prunable_type, prune_ability_value, prune_modifier_value, prune_task_list,
    PRUNABLE_PRESENTATION_TYPES,
};
pub use stage::{
    collect_monster_blueprint_extras, compile_battle_event, compile_monster,
    compile_monster_ai_json, get_elite_group, get_hard_level_curve, load_stage,
    resolve_maze_buff_abilities, resolve_stage_invasion, CompiledBattleEventSpec,
    CompiledMonsterPhaseSpec, CompiledMonsterSkillSpec, CompiledMonsterSpec, CompiledStageSpec,
    CompiledWaveSpec, EliteGroupSpec, HardLevelCurveSpec, StageInvasionInfo,
};
pub use store::{normalize_rel_path, DataSource, MemoryDataStore};

use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Unified pure-Rust entry point for `data/TurnBasedGameData/`.
#[derive(Debug)]
pub struct GameDataLoader {
    pub tables: ExcelTables,
    pub ability_index: Option<Arc<AbilityIndex>>,
}

impl GameDataLoader {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            tables: ExcelTables::new(root),
            ability_index: None,
        }
    }

    pub fn with_ability_index(root: impl Into<PathBuf>, ability_index: Arc<AbilityIndex>) -> Self {
        Self {
            tables: ExcelTables::new(root),
            ability_index: Some(ability_index),
        }
    }

    /// Construct an empty in-memory `GameDataLoader` (zero filesystem access, WASM-ready).
    /// Call `load_web_chunk` / `load_web_chunk_bytes` to populate core + entity chunks.
    pub fn new_memory() -> Self {
        Self::from_memory(MemoryDataStore::new(), AbilityIndex::default())
    }

    /// Construct an in-memory `GameDataLoader` from pre-populated `MemoryDataStore` + `AbilityIndex`.
    pub fn from_memory(store: MemoryDataStore, ability_index: AbilityIndex) -> Self {
        Self {
            tables: ExcelTables::from_memory(store),
            ability_index: Some(Arc::new(ability_index)),
        }
    }

    /// Merge a parsed web data chunk JSON object (produced by `hsr pack-web-data`) into this
    /// in-memory loader, updating both `MemoryDataStore` and `AbilityIndex`.
    pub fn load_web_chunk(&mut self, chunk: &Value) -> io::Result<()> {
        if let Some(store) = self.tables.memory_store_mut() {
            store.merge_web_chunk(chunk)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "load_web_chunk requires an in-memory GameDataLoader",
            ));
        }
        self.tables.invalidate_caches();

        let mut idx = match self.ability_index.take() {
            Some(arc) => Arc::try_unwrap(arc).unwrap_or_else(|a| {
                let mut cloned = AbilityIndex::default();
                cloned.abilities = a.abilities.clone();
                cloned.global_modifiers = a.global_modifiers.clone();
                cloned.global_target_aliases = a.global_target_aliases.clone();
                cloned.global_templates = a.global_templates.clone();
                cloned.ability_modifier_sources = a.ability_modifier_sources.clone();
                cloned.symbol_sources = a.symbol_sources.clone();
                cloned
            }),
            None => AbilityIndex::default(),
        };
        idx.merge_web_chunk(chunk)?;
        self.ability_index = Some(Arc::new(idx));
        Ok(())
    }

    /// Parse and merge a raw UTF-8 JSON web data chunk byte slice into this in-memory loader.
    pub fn load_web_chunk_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let chunk: Value = serde_json::from_slice(bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.load_web_chunk(&chunk)
    }

    pub fn root(&self) -> &Path {
        self.tables.root()
    }

    pub fn ensure_ability_index(&mut self) -> io::Result<&AbilityIndex> {
        if self.ability_index.is_none() {
            if self.tables.is_memory() {
                self.ability_index = Some(Arc::new(AbilityIndex::default()));
            } else {
                let idx = AbilityIndex::load_from_root(self.tables.root())?;
                self.ability_index = Some(Arc::new(idx));
            }
        }
        Ok(self.ability_index.as_deref().unwrap())
    }

    pub fn load_break_base_damage_table(&mut self) -> io::Result<FxHashMap<u32, f64>> {
        self.tables.load_break_base_damage_table()
    }

    pub fn load_character(
        &mut self,
        avatar_id: i64,
        eidolon: i64,
        trained_levels: Option<&FxHashMap<String, i64>>,
        enhanced: bool,
        disabled_traces: &[String],
    ) -> io::Result<CompiledCharacterSpec> {
        if self.ability_index.is_none() {
            if self.tables.is_memory() {
                self.ability_index = Some(Arc::new(AbilityIndex::default()));
            } else {
                let idx = AbilityIndex::load_from_root(self.tables.root())?;
                self.ability_index = Some(Arc::new(idx));
            }
        }
        let idx = self.ability_index.as_deref().unwrap();
        load_character(
            &mut self.tables,
            idx,
            avatar_id,
            eidolon,
            trained_levels,
            enhanced,
            disabled_traces,
        )
    }

    pub fn load_stage(&mut self, stage_id: i64) -> io::Result<CompiledStageSpec> {
        if self.ability_index.is_none() {
            if self.tables.is_memory() {
                self.ability_index = Some(Arc::new(AbilityIndex::default()));
            } else {
                let idx = AbilityIndex::load_from_root(self.tables.root())?;
                self.ability_index = Some(Arc::new(idx));
            }
        }
        let idx = self.ability_index.as_deref().unwrap();
        load_stage(&mut self.tables, idx, stage_id)
    }

    pub fn get_enhanced_skill_ids(&mut self) -> io::Result<FxHashMap<i64, FxHashSet<i64>>> {
        self.tables.get_enhanced_skill_ids()
    }

    pub fn read_excel_rows(&mut self, filename: &str) -> io::Result<Vec<Value>> {
        Ok(self.tables.read_excel_rows(filename)?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_tbgd_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("data")
            .join("TurnBasedGameData")
    }

    #[test]
    fn test_unwrap_excel_helpers() {
        let wrapped = serde_json::json!({"Value": 3767.5535});
        assert!((unwrap_excel_f64(Some(&wrapped), 0.0) - 3767.5535).abs() < 1e-9);
        let raw = serde_json::json!(80);
        assert_eq!(unwrap_excel_i64(Some(&raw), 0), 80);
        let params = serde_json::json!([{"Value": 0.12}, {"Value": 0.24}]);
        assert_eq!(unwrap_param_list(Some(&params)), vec![0.12, 0.24]);
        assert_eq!(snap_rational_base(1023.0, 1.454545), 1488.0);
    }

    #[test]
    fn test_ability_index_binary_cache_roundtrip() {
        let root = repo_tbgd_root();
        if !root.join("Config").join("ConfigAbility").is_dir() {
            return;
        }
        let tmp_cache = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join(format!("hsr_data_test_abi_{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&tmp_cache);

        let idx1 = AbilityIndex::load_with_cache(&root, Some(&tmp_cache))
            .expect("cold load AbilityIndex");
        assert!(!idx1.loaded_from_cache);
        assert!(idx1.abilities.len() > 1000);
        assert!(tmp_cache.is_file());

        let idx2 = AbilityIndex::load_with_cache(&root, Some(&tmp_cache))
            .expect("warm load AbilityIndex from binary cache");
        assert!(idx2.loaded_from_cache);
        assert_eq!(idx1.abilities.len(), idx2.abilities.len());
        assert_eq!(idx1.global_modifiers.len(), idx2.global_modifiers.len());
        assert_eq!(idx1.global_templates.len(), idx2.global_templates.len());

        let _ = std::fs::remove_file(&tmp_cache);
    }

    #[test]
    fn test_load_real_character_stage_and_ai() {
        let root = repo_tbgd_root();
        if !root.join("ExcelOutput").is_dir() {
            return;
        }
        let mut loader = GameDataLoader::new(&root);

        let break_tbl = loader
            .load_break_base_damage_table()
            .expect("load AvatarBreakDamage.json");
        let lv80 = *break_tbl.get(&80).expect("lv80 break base damage");
        assert!((lv80 - 3767.5535).abs() < 1e-3, "lv80={lv80}");

        // StatusConfig + TextMapCHS localized display lookup
        let disp = loader
            .tables
            .get_modifier_status_display("MAvatar_March7th_00_BPSkill_Shield")
            .expect("March7th shield status display");
        assert!(!disp.name.is_empty());
        assert_eq!(disp.status_type, "Buff");
        assert!(disp.can_dispel);

        // AvatarSkillConfig + TextMapCHS localized skill display lookup
        let sk_name = loader
            .tables
            .get_skill_display_name(1005, 0, "Avatar_Kafka_00_Skill02_Phase01", "Skill")
            .expect("Kafka skill02 localized display name");
        assert!(!sk_name.is_empty());

        // Load Kafka (1005) enhanced & base
        let kafka = loader
            .load_character(1005, 0, None, true, &[])
            .expect("load Kafka");
        assert!(!kafka.ability_names.is_empty());
        assert!(!kafka.dynamic_floats.is_empty());

        // Load stage 30511012
        let stage = loader.load_stage(30511012).expect("load stage 30511012");
        assert!(!stage.waves.is_empty());
        assert!(!stage.waves[0].monsters.is_empty());

        // Compile AI JSON for first enemy in wave 0
        let idx = loader.ability_index.as_ref().unwrap();
        let ai_json = compile_monster_ai_json(
            &mut loader.tables,
            idx,
            &stage.waves[0].monsters[0],
        )
        .expect("compile enemy AI json");
        let parsed: Value = serde_json::from_str(&ai_json).expect("valid AI json");
        assert!(parsed.get("decisions").is_some());
        assert!(parsed.get("skills_by_key").is_some());

        // Base stats lookup
        let st = get_avatar_base_stats(&mut loader.tables, 1005, 80, Some(6))
            .expect("base stats")
            .expect("kafka stats");
        assert_eq!(st.element, "Lightning");
        assert_eq!(st.path, "Nihility");
        assert!((st.base_spd - 100.0).abs() < 1e-6);
    }

    #[test]
    fn test_memory_data_store_and_ability_bytes_roundtrip() {
        let mut loader = GameDataLoader::new_memory();
        assert!(loader.tables.is_memory());

        let core_chunk = serde_json::json!({
            "excel_rows": {
                "AvatarBreakDamage.json": [
                    {"Level": 80, "BreakBaseDamage": {"Value": 3767.5535}}
                ]
            },
            "files": {
                "Config/GlobalConfig/GameCoreConstValue.json": {
                    "CharacterIDGroupList": [
                        {"GroupName": "TestGroup", "CharacterIDList": [1005]}
                    ]
                }
            },
            "servant_names": {
                "11402": "忆灵测试"
            },
            "monster_names": {
                "1001010": "测试怪物"
            },
            "abilities": {
                "Test_Ability_A": {
                    "Name": "Test_Ability_A",
                    "OnStart": []
                }
            },
            "global_modifiers": {
                "Test_Global_Mod": {
                    "Stacking": "Unique"
                }
            }
        });
        loader
            .load_web_chunk(&core_chunk)
            .expect("load core web chunk");

        let break_tbl = loader
            .load_break_base_damage_table()
            .expect("load break table from memory");
        assert!((break_tbl[&80] - 3767.5535).abs() < 1e-6);
        assert!(loader
            .tables
            .has_rel_file("Config/GlobalConfig/GameCoreConstValue.json"));
        assert_eq!(loader.tables.get_servant_name(11402), "忆灵测试");
        assert_eq!(loader.tables.get_monster_name(1001010), "测试怪物");

        // Binary roundtrip of AbilityIndex in memory (zero fs)
        let idx = loader.ensure_ability_index().expect("ability index");
        assert!(idx.get_ability("Test_Ability_A").is_some());
        assert!(idx.get_global_modifier("Test_Global_Mod").is_some());
        let bytes = idx.to_bytes().expect("serialize AbilityIndex to bytes");
        let restored = AbilityIndex::from_bytes(&bytes).expect("deserialize AbilityIndex");
        assert!(restored.get_ability("Test_Ability_A").is_some());
        assert!(restored.get_global_modifier("Test_Global_Mod").is_some());
    }

    #[test]
    fn test_load_character_with_ex_ranks_1308() {
        let root = repo_tbgd_root();
        if !root.join("ExcelOutput").is_dir() {
            return;
        }
        let mut loader = GameDataLoader::new(&root);
        loader.ensure_ability_index().expect("ability index");
        let idx = loader.ability_index.as_deref().unwrap();
        let spec = character::load_character_with_ex_ranks(
            &mut loader.tables,
            idx,
            1308,
            0,
            None,
            false,
            &[],
            &[130801],
        )
        .expect("load avatar 1308 with ex rank 130801");
        assert!(
            spec.extra_passive_abilities
                .iter()
                .any(|a| a == "Avatar_Acheron_00_ExRank01")
                || spec
                    .ability_names
                    .iter()
                    .any(|a| a == "Avatar_Acheron_00_ExRank01"),
            "expected Avatar_Acheron_00_ExRank01 to be mounted"
        );
        assert!((spec.dynamic_floats[&-1686595397] - 3.0).abs() < 1e-6);
        assert!((spec.dynamic_floats[&21888035] - 1.0).abs() < 1e-6);
        assert!((spec.dynamic_floats[&-1736890338] - 1.0).abs() < 1e-6);
        assert!((spec.dynamic_floats[&1968870696] - 0.8).abs() < 1e-6);
    }
}
