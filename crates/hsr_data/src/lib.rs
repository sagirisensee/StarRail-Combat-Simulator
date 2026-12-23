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
