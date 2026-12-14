//! Pure Rust loader, compiler, and binary-cached indexer for official `TurnBasedGameData`.
//!
//! Replaces Python `GameDataLoader`, `StageDataLoader`, and `StageAILoader` as part of
//! the standalone Rust architecture (M3), with zero Python dependencies.

pub mod ability_index;
pub mod character;
pub mod excel;
pub mod prunable;
pub mod stage;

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

    pub fn root(&self) -> &Path {
        self.tables.root()
    }

    pub fn ensure_ability_index(&mut self) -> io::Result<&AbilityIndex> {
        if self.ability_index.is_none() {
            let idx = AbilityIndex::load_from_root(self.tables.root())?;
            self.ability_index = Some(Arc::new(idx));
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
            let idx = AbilityIndex::load_from_root(self.tables.root())?;
            self.ability_index = Some(Arc::new(idx));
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
            let idx = AbilityIndex::load_from_root(self.tables.root())?;
            self.ability_index = Some(Arc::new(idx));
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
        let tmp_cache = std::env::temp_dir().join(format!(
            "hsr_data_test_abi_{}.bin",
            std::process::id()
        ));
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
}
