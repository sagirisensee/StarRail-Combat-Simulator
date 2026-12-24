use super::*;
use crate::damage::CritMode;
use crate::entity::{Entity, EntityId};

#[test]
fn test_end_to_end_ability_execution_with_prehit_buff_and_damage() {
    let mut world = BattleWorld::new();
    world.crit_mode = CritMode::Always;

    let mut dps = Entity::new(EntityId(1), "DPS", 134.0, 3000.0, false);
    dps.base_atk = 3000.0;
    dps.base_white_atk = 1200.0;
    dps.base_crit_rate = 1.0;
    dps.base_crit_dmg = 1.50;
    dps.element = "Quantum".to_string();
    dps.energy = 0.0;
    dps.max_energy = 120.0;
    world.add_entity(dps);

    let mut boss = Entity::new(EntityId(2), "Boss", 100.0, 100000.0, true);
    boss.level = 90;
    boss.max_toughness = 120.0;
    boss.current_toughness = 120.0;
    boss.weaknesses = vec!["Quantum".to_string()];
    world.add_entity(boss);

    // Compile an ability that:
    // 1. Checks BP >= 3
    // 2. Consumes 1 BP, adds a modifier with +50% ATK & an OnBeforeHitAll callback that adds +0.30 DMG boost
    // 3. Deals 200% ATK Quantum damage with 30 toughness & 30 energy
    let ab_json = r#"{
        "OnStart": [
            {
                "$type": "RPG.GameCore.PredicateTaskList",
                "Predicate": {
                    "$type": "RPG.GameCore.ByCompareBP",
                    "CompareType": "GreaterEqual",
                    "CompareValue": {"FixedValue": {"Value": 3}}
                },
                "SuccessTaskList": [
                    {
                        "$type": "RPG.GameCore.ModifyTeamBoostPoint",
                        "AddValue": {"FixedValue": {"Value": -1}}
                    },
                    {
                        "$type": "RPG.GameCore.AddModifier",
                        "TargetType": {"Alias": "Caster"},
                        "ModifierName": "M_SkillBuff"
                    },
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"Alias": "AbilityTargetEntity"},
                        "AttackProperty": {
                            "DamageType": "Quantum",
                            "DamageProperty": "Attack",
                            "DamagePercentage": {"FixedValue": {"Value": 2.0}},
                            "StanceValue": {"FixedValue": {"Value": 30.0}},
                            "SPHitRatio": {"FixedValue": {"Value": 1.0}}
                        }
                    }
                ]
            }
        ],
        "Modifiers": {
            "M_SkillBuff": {
                "Stacking": "Replace",
                "LifeTime": {"FixedValue": {"Value": 2}},
                "Properties": {
                    "AttackAddedRatio": {"FixedValue": {"Value": 0.50}}
                },
                "_CallbackList": [
                    {
                        "Event": "OnBeforeHitAll",
                        "Priority": -80,
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.ModifyDamageData",
                                "Property": "AllDamageTypeAddedRatio",
                                "Value": {"FixedValue": {"Value": 0.30}}
                            }
                        ]
                    }
                ]
            }
        }
    }"#;

    world.bundle_mut().load_ability_json("Ab_Skill", ab_json).unwrap();
    world.active_skill_sp_base = Some(30.0);
    let mut ctx = ExecutionContext::new("DPS", "Ab_Skill");
    ctx.ability_target_ids = vec!["Boss".to_string()];
    ctx.current_skill_type = "Skill".to_string();

    world.execute_ability("Ab_Skill", ctx, "OnStart").unwrap();

    // SP consumed 3 -> 2
    assert_eq!(world.sp.current_sp, 2);
    // ATK = 3000 + 1200 * 0.50 = 3600; base_dmg = 7200; crit = 2.5; dmg_boost = 1.3;
    // def_mult = 1000 / (1000 + 1100) = 10/21; res_mult = 1.0 (Quantum weak); toughness = 0.9
    assert_eq!(world.damage_log.len(), 1);
    let rec = &world.damage_log[0];
    let expected = 7200.0 * 2.5 * 1.3 * (1000.0 / 2100.0) * 1.0 * 1.0 * 0.9;
    assert!((rec.breakdown.final_damage - expected).abs() < 1e-6);
    assert!((world.get_entity("Boss").unwrap().current_toughness - 90.0).abs() < 1e-6);
    assert!((world.get_entity("DPS").unwrap().energy - 30.0).abs() < 1e-6);
}

#[test]
fn test_phase3_templates_predicates_hp_lock_dispel_and_v2_obfuscated_ops() {
    let mut world = BattleWorld::new();
    world.crit_mode = CritMode::Always;
    world.stage_type = "Peak".to_string();
    world.elation_points = 5.0;
    *world.invasion_monster_params = vec![1.5, 2.5];

    let mut hero = Entity::new(EntityId(1), "Hero", 140.0, 5000.0, false);
    hero.avatar_id = 1409;
    hero.avatar_base_type = "Memory".to_string();
    hero.base_crit_rate = 1.0;
    hero.base_crit_dmg = 1.0;
    hero.element = "Wind".to_string();
    hero.custom_value_tag_hashes.insert(dotnet_hash("Tag_Ready"));
    world.add_entity(hero);

    let mut boss = Entity::new(EntityId(2), "Boss", 100.0, 10000.0, true);
    boss.monster_id = 501402404;
    boss.monster_rank = "BigBoss".to_string();
    boss.monster_phase = 2;
    boss.max_phase = 3;
    boss.level = 90;
    boss.damage_res.insert("Wind".to_string(), 0.20);
    world.add_entity(boss);

    world
        .invasion_target_cache
        .borrow_mut()
        .insert("Boss".to_string(), true);

    let ab_json = r#"{
        "TargetInfo": {"TargetType": "SkillTargetEntityList"},
        "TaskListTemplate": [
            {
                "Name": "Tpl_Test",
                "TaskList": [
                    {
                        "$type": "RPG.GameCore.LockTargetHP",
                        "TargetType": {"Alias": "AbilityTargetEntity"},
                        "LockKey": "phase_lock",
                        "Threshold": {"FixedValue": {"Value": 5000.0}}
                    },
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"Alias": "AbilityTargetEntity"},
                        "AttackProperty": {
                            "DamageType": {"DamageType": "Wind"},
                            "FormulaType": "ByMaxHP",
                            "DamagePercentage": {"FixedValue": {"Value": 10.0}}
                        }
                    },
                    {
                        "$type": "RPG.GameCore.TaskTemplateFetchParamSequence",
                        "ParamName": "AfterHit"
                    }
                ]
            }
        ],
        "OnStart": [
            {
                "$type": "JDOLDFECMPL",
                "AJHHCOHFIFA": {"FixedValue": {"Value": 3.0}},
                "FKCKKFALPBK": "ADD"
            },
            {
                "$type": "DIHCJLDIMNA",
                "FHLJGDGMMHK": "ElationSnap"
            },
            {
                "$type": "IJJGPIPMNAE",
                "DKJFDABPLCO": {"FixedValue": {"Value": 1}},
                "FHLJGDGMMHK": "InvParam1",
                "OLPAJJAEEHH": {"Alias": "Caster"}
            },
            {
                "$type": "RPG.GameCore.PredicateTaskList",
                "Predicate": {
                    "$type": "RPG.GameCore.ByAnd",
                    "PredicateList": [
                        {"$type": "RPG.GameCore.ByCompareStageType", "StageType": "Peak"},
                        {"$type": "RPG.GameCore.ByAvatarBaseType", "TargetType": {"Alias": "Caster"}, "AvatarBaseType": "Memory"},
                        {"$type": "RPG.GameCore.ByCompareMonsterRank", "TargetType": {"Alias": "AbilityTargetEntity"}, "Rank": "BigBoss"},
                        {"$type": "RPG.GameCore.ByCompareMonsterPhase", "TargetType": {"Alias": "AbilityTargetEntity"}, "CompareType": "Equal", "CompareValue": {"FixedValue": {"Value": 2}}},
                        {"$type": "RPG.GameCore.ByCheckCustomValueBool", "TargetType": {"Alias": "Caster"}, "Key": "Tag_Ready"},
                        {"$type": "DNILHDGHLGL", "TargetType": {"Alias": "AbilityTargetEntity"}}
                    ]
                },
                "SuccessTaskList": [
                    {
                        "$type": "RPG.GameCore.IncludeTaskListTemplate",
                        "Name": "Tpl_Test",
                        "TemplateParamSequences": {
                            "AfterHit": [
                                {
                                    "$type": "RPG.GameCore.TurnInsertAbility",
                                    "AbilityName": {"Value": "Ab_FollowUp"},
                                    "InsertAbilityPriority": "Character_ChainSkill"
                                }
                            ]
                        }
                    }
                ]
            }
        ]
    }"#;

    world.bundle_mut().load_ability_json("Ab_P3", ab_json).unwrap();
    let mut ctx = ExecutionContext::new("Hero", "Ab_P3");
    ctx.skill_target_ids = vec!["Boss".to_string()];
    ctx.ability_target_ids = vec!["Boss".to_string()];
    world.execute_ability("Ab_P3", ctx, "OnStart").unwrap();

    // Elation points 5 + 3 = 8, captured into ElationSnap; invasion param[1] = 2.5
    assert!((world.elation_points - 8.0).abs() < 1e-6);
    assert!((world.entity_dynamics[&("Hero".to_string(), dotnet_hash("ElationSnap"))] - 8.0).abs() < 1e-6);
    assert!((world.entity_dynamics[&("Hero".to_string(), dotnet_hash("InvParam1"))] - 2.5).abs() < 1e-6);
    // HP locked at 5000 even after massive ByMaxHP hit
    assert_eq!(world.damage_log.len(), 1);
    assert!((world.get_entity("Boss").unwrap().current_hp - 5000.0).abs() < 1e-6);
    // TurnInsertAbility queued via TaskTemplateFetchParamSequence
    assert_eq!(world.scheduler.staging_intents.len(), 1);
    assert_eq!(world.scheduler.staging_intents[0].name, "Ab_FollowUp");

    // FBCGHKLKHJN Disable clears HP lock
    let unlock = serde_json::json!({
        "$type": "FBCGHKLKHJN",
        "MEPFOEEGBEA": "Disable",
        "TargetType": {"Alias": "AbilityTargetEntity"}
    });
    let mut uctx = ExecutionContext::new("Hero", "Ab_P3");
    uctx.ability_target_ids = vec!["Boss".to_string()];
    world.execute_task(&unlock, &mut uctx).unwrap();
    assert!(world.get_entity("Boss").unwrap().locked_hp_thresholds.is_empty());
}

#[test]
fn test_phase3b_switch_case_schema_attack_grouping_and_summon_monster() {
    let mut world = BattleWorld::new();
    world.crit_mode = CritMode::Always;

    let mut hero = Entity::new(EntityId(1), "Hero", 134.0, 4000.0, false);
    hero.base_atk = 1000.0;
    hero.base_crit_rate = 1.0;
    hero.base_crit_dmg = 1.0;
    hero.element = "Ice".to_string();
    world.add_entity(hero);

    let mut boss = Entity::new(EntityId(2), "Boss", 100.0, 100000.0, true);
    boss.level = 80;
    boss.is_boss = true;
    boss.weaknesses = vec!["Ice".to_string()];
    world.add_entity(boss);

    // Register a summon blueprint (monster_id=9001)
    world.summon_blueprints.insert(
        9001,
        SummonMonsterBlueprint {
            monster_id: 9001,
            monster_template_id: 90010,
            name: "Minion".to_string(),
            rank: "Minion".to_string(),
            level: 80,
            max_hp: 5000.0,
            base_atk: 500.0,
            base_def: 500.0,
            base_speed: 110.0,
            max_toughness: 30.0,
            initial_distance: 10000.0,
            initial_delay_ratio: 1.0,
            is_boss: false,
            weaknesses: vec!["Ice".to_string()],
            damage_res: FxHashMap::default(),
            effect_res: 0.1,
            ability_list: Vec::new(),
            passive_start_abilities: Vec::new(),
            initial_dynamics: FxHashMap::default(),
            custom_value_tag_hashes: FxHashSet::default(),
            ai_spec_json: None,
            max_phase: 1,
            phase_max_hps: Vec::new(),
            phase_max_toughnesses: Vec::new(),
            stance_count: 1,
            summon_ids: Vec::new(),
        },
    );

    let ab_json = r#"{
        "OnStart": [
            {
                "$type": "RPG.GameCore.AddModifier",
                "TargetType": {"Alias": "Caster"},
                "ModifierName": "M_Hooks"
            },
            {
                "$type": "RPG.GameCore.LoopExecuteTaskList",
                "MaxLoopCount": {"FixedValue": {"Value": 3}},
                "TaskList": [
                    {
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"Alias": "AbilityTargetEntity"},
                        "AttackProperty": {
                            "DamageType": "Ice",
                            "DamageProperty": "Attack",
                            "DamagePercentage": {"FixedValue": {"Value": 1.0}}
                        }
                    }
                ]
            }
        ],
        "Modifiers": {
            "M_Hooks": {
                "Stacking": "Unique",
                "_CallbackList": [
                    {
                        "Event": "OnAttackerPrepareAttackData",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                                "TargetType": {"Alias": "Caster"},
                                "DynamicKey": {"Hash": 101},
                                "AddValue": {"FixedValue": {"Value": 1.0}}
                            }
                        ]
                    },
                    {
                        "Event": "OnAfterAttack",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                                "TargetType": {"Alias": "Caster"},
                                "DynamicKey": {"Hash": 102},
                                "AddValue": {"FixedValue": {"Value": 1.0}}
                            }
                        ]
                    },
                    {
                        "Event": "OnListenBeforeHitAll",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.SetDynamicValueByCharacterCount",
                                "TargetType": {"Alias": "Caster"},
                                "ReadTargetType": {"Alias": "AllDarkTeam"},
                                "AliveOnly": true,
                                "DynamicKey": {"Hash": 103}
                            },
                            {
                                "$type": "RPG.GameCore.SwitchCaseByDynamicValue",
                                "Switch": {"IsDynamic": true, "DynamicKey": {"Hash": 103}},
                                "CompareType": "Equal",
                                "CaseTaskList": [
                                    {
                                        "Case": {"FixedValue": {"Value": 1}},
                                        "TaskList": [
                                            {
                                                "$type": "RPG.GameCore.ModifyDamageData",
                                                "Attacker_BaseDamageMultiRatio": {"FixedValue": {"Value": 1.5}}
                                            }
                                        ]
                                    },
                                    {
                                        "Case": {"FixedValue": {"Value": 3}},
                                        "TaskList": [
                                            {
                                                "$type": "RPG.GameCore.ModifyDamageData",
                                                "Attacker_BaseDamageMultiRatio": {"FixedValue": {"Value": 1.25}}
                                            }
                                        ]
                                    }
                                ]
                            }
                        ]
                    }
                ]
            }
        }
    }"#;

    world.bundle_mut().load_ability_json("Ab_3b", ab_json).unwrap();
    let mut ctx = ExecutionContext::new("Hero", "Ab_3b");
    ctx.ability_target_ids = vec!["Boss".to_string()];
    world.execute_ability("Ab_3b", ctx, "OnStart").unwrap();

    // 3 hits fired, but PrepareAttackData & AfterAttack each fired ONCE
    assert_eq!(world.damage_log.len(), 3);
    assert!((world.entity_dynamics[&("Hero".to_string(), 101)] - 1.0).abs() < 1e-6);
    assert!((world.entity_dynamics[&("Hero".to_string(), 102)] - 1.0).abs() < 1e-6);
    // 1 enemy -> 1.5x BaseDamageMultiRatio -> base_dmg = 1500
    assert!((world.damage_log[0].breakdown.base_dmg - 1500.0).abs() < 1e-6);

    // Summon 2 minions via KeepOnEdge -> alive enemies become 3 ([Minion_2, Boss, Minion_1])
    let summon_task = serde_json::json!({
        "$type": "RPG.GameCore.SummonMonster",
        "SummonMonsterDataList": [
            {"MonsterID": {"FixedValue": {"Value": 9001}}, "LocationType": "KeepOnEdge"},
            {"MonsterID": {"FixedValue": {"Value": 9001}}, "LocationType": "KeepOnEdge"}
        ]
    });
    let mut sctx = ExecutionContext::new("Boss", "Ab_Summon");
    world.execute_task(&summon_task, &mut sctx).unwrap();
    let enemy_names: Vec<&str> = world
        .entities
        .iter()
        .filter(|e| e.is_enemy)
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(enemy_names, vec!["Minion_2", "Boss", "Minion_1"]);
    assert_eq!(
        world.named_targets_map.get("LastSummonMonsters").unwrap(),
        &vec!["Minion_1".to_string(), "Minion_2".to_string()]
    );

    // Re-cast Ab_3b with 3 enemies -> 1.25x BaseDamageMultiRatio -> base_dmg = 1250
    let mut ctx2 = ExecutionContext::new("Hero", "Ab_3b");
    ctx2.ability_target_ids = vec!["Boss".to_string()];
    world.execute_ability("Ab_3b", ctx2, "OnStart").unwrap();
    assert_eq!(world.damage_log.len(), 6);
    assert!((world.damage_log[3].breakdown.base_dmg - 1250.0).abs() < 1e-6);
}

#[test]
fn test_set_die_immediately_only_finalizes_limbo_when_enabled() {
    let mut world = BattleWorld::new();
    let servant = Entity::new(EntityId(1), "Servant", 134.0, 4000.0, false);
    world.add_entity(servant);

    // Enable: false on an alive entity must not kill it
    let task_disable = serde_json::json!({
        "$type": "RPG.GameCore.SetDieImmediately",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
        "Enable": false
    });
    let mut ctx = ExecutionContext::new("Servant", "Passive");
    world.execute_task(&task_disable, &mut ctx).unwrap();
    assert!((world.get_entity("Servant").unwrap().current_hp - 4000.0).abs() < 1e-6);

    // Enable: true on an alive entity NOT in deathrattle limbo must not kill it
    let task_enable = serde_json::json!({
        "$type": "RPG.GameCore.SetDieImmediately",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
        "Enable": true
    });
    world.execute_task(&task_enable, &mut ctx).unwrap();
    assert!((world.get_entity("Servant").unwrap().current_hp - 4000.0).abs() < 1e-6);

    // Enable: true on an entity in deathrattle limbo finalizes its death
    world.get_entity_mut("Servant").unwrap().in_deathrattle_limbo = true;
    world.execute_task(&task_enable, &mut ctx).unwrap();
    let s = world.get_entity("Servant").unwrap();
    assert_eq!(s.current_hp, 0.0);
    assert!(!s.in_deathrattle_limbo);
}

#[test]
fn test_sync_entity_hp_after_max_hp_change() {
    let mut world = BattleWorld::new();
    let mut hero = Entity::new(EntityId(1), "Hero", 100.0, 2000.0, false);
    hero.base_white_hp = 1000.0;
    hero.current_hp = 1000.0; // 50% HP
    world.add_entity(hero);

    let ab_json = serde_json::json!({
        "Name": "Ab_MaxHpBuff",
        "Modifiers": {
            "M_HpUp": {
                "ModifierName": "M_HpUp",
                "Properties": {
                    "HPAddedRatio": {"FixedValue": {"Value": 0.5}}
                }
            }
        }
    });
    world
        .bundle_mut()
        .load_ability_json("Ab_MaxHpBuff", &ab_json.to_string())
        .unwrap();

    let ctx = ExecutionContext::new("Hero", "Ab_MaxHpBuff");
    let uid = world
        .add_modifier_with_lifecycle(
            "Hero",
            "M_HpUp",
            "",
            None,
            None,
            None,
            false,
            None,
            false,
            FxHashMap::default(),
            FxHashMap::default(),
            &ctx,
        )
        .unwrap()
        .unwrap();
    // MaxHP: 2000 -> 2500 (+500 from 1000 * 0.5), HP scales 1000 -> 1250
    let new_max = world.calculate_entity_stat("Hero", StatType::MaxHpPercent, false, None);
    assert!((new_max - 2500.0).abs() < 1e-6);
    assert!((world.get_entity("Hero").unwrap().current_hp - 1250.0).abs() < 1e-6);

    // Removing the buff scales HP back 1250 -> 1000
    world.destroy_modifier_with_lifecycle(uid).unwrap();
    let restored_max = world.calculate_entity_stat("Hero", StatType::MaxHpPercent, false, None);
    assert!((restored_max - 2000.0).abs() < 1e-6);
    assert!((world.get_entity("Hero").unwrap().current_hp - 1000.0).abs() < 1e-6);
}

#[test]
fn test_create_servant_attaches_existing_halos_and_scales_white_hp() {
    let mut world = BattleWorld::new();
    let mut master = Entity::new(EntityId(1), "Master", 100.0, 4000.0, false);
    master.base_white_hp = 2000.0;
    world.add_entity(master);

    let ab_json = serde_json::json!({
        "Name": "Ab_Halo",
        "Modifiers": {
            "M_HaloHolder": {
                "ModifierName": "M_HaloHolder",
                "AdditionConfig": {
                    "SubModifierList": [
                        {
                            "Name": "M_TeamHpHalo",
                            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllTeamMember"},
                            "IsHaloStatus": true
                        }
                    ]
                }
            },
            "M_TeamHpHalo": {
                "ModifierName": "M_TeamHpHalo",
                "Properties": {
                    "HPAddedRatio": {"FixedValue": {"Value": 0.2}}
                }
            }
        }
    });
    world
        .bundle_mut()
        .load_ability_json("Ab_Halo", &ab_json.to_string())
        .unwrap();

    let ctx = ExecutionContext::new("Master", "Ab_Halo");
    world
        .add_modifier_with_lifecycle(
            "Master",
            "M_HaloHolder",
            "",
            None,
            None,
            None,
            false,
            None,
            false,
            FxHashMap::default(),
            FxHashMap::default(),
            &ctx,
        )
        .unwrap();

    world.servant_blueprints.insert(
        11413,
        ServantBlueprint {
            servant_id: 11413,
            name: "Memo".to_string(),
            hp_inherit: 0.5,
            hp_base: 300.0,
            speed_inherit: 0.0,
            speed_base: 160.0,
            ability_list: Vec::new(),
            passive_start_abilities: Vec::new(),
            initial_dynamics: FxHashMap::default(),
            basic_ability: String::new(),
            skill_ability: String::new(),
            skill_abilities_by_key: FxHashMap::default(),
            skill_sp_bases: FxHashMap::default(),
            skill_ids_by_key: FxHashMap::default(),
            skill_target_infos: FxHashMap::default(),
            is_player_controlled: false,
        },
    );

    let summon_task = serde_json::json!({
        "$type": "RPG.GameCore.CreateServant",
        "ServantID": {"FixedValue": {"Value": 11413}}
    });
    let mut sctx = ExecutionContext::new("Master", "Ab_Summon");
    world.execute_task(&summon_task, &mut sctx).unwrap();

    let (memo_white_hp, memo_cur_hp) = {
        let memo = world.get_entity("Memo").unwrap();
        (memo.base_white_hp, memo.current_hp)
    };
    // base_white_hp = 2000 * 0.5 = 1000 (no + hp_base)
    assert!((memo_white_hp - 1000.0).abs() < 1e-6);
    // base_max_hp = 4000 * 0.5 + 300 = 2300; halo adds 1000 * 0.2 = 200 -> 2500
    let memo_max = world.calculate_entity_stat("Memo", StatType::MaxHpPercent, false, None);
    assert!((memo_max - 2500.0).abs() < 1e-6);
    assert!((memo_cur_hp - 2500.0).abs() < 1e-6);
}

#[test]
fn test_retarget_filters_deathrattle_limbo_unless_targeting_dying_state() {
    let mut world = BattleWorld::new();
    let ally = Entity::new(EntityId(1), "Ally", 100.0, 4000.0, false);
    world.add_entity(ally);
    let mut enemy_limbo = Entity::new(EntityId(2), "EnemyLimbo", 100.0, 1000.0, true);
    enemy_limbo.current_hp = 0.0;
    enemy_limbo.in_deathrattle_limbo = true;
    world.add_entity(enemy_limbo);

    let retarget_normal = serde_json::json!({
        "$type": "RPG.GameCore.Retarget",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
        "TaskList": [{
            "$type": "RPG.GameCore.SetDynamicValue",
            "TargetType": "Caster",
            "Key": "NormalMatched",
            "Value": {"FixedValue": {"Value": 1.0}}
        }],
        "FailedTaskList": [{
            "$type": "RPG.GameCore.SetDynamicValue",
            "TargetType": "Caster",
            "Key": "NormalFailed",
            "Value": {"FixedValue": {"Value": 1.0}}
        }]
    });
    let mut ctx = ExecutionContext::new("Ally", "Ab_Test");
    world.execute_task(&retarget_normal, &mut ctx).unwrap();
    assert_eq!(world.get_dynamic_value("Ally", dotnet_hash("NormalMatched"), &ctx), 0.0);
    assert_eq!(world.get_dynamic_value("Ally", dotnet_hash("NormalFailed"), &ctx), 1.0);

    let retarget_dying_alias = serde_json::json!({
        "$type": "RPG.GameCore.Retarget",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeamDyingCharacter"},
        "TaskList": [{
            "$type": "RPG.GameCore.SetDynamicValue",
            "TargetType": "Caster",
            "Key": "DyingAliasMatched",
            "Value": {"FixedValue": {"Value": 1.0}}
        }]
    });
    world.execute_task(&retarget_dying_alias, &mut ctx).unwrap();
    assert_eq!(world.get_dynamic_value("Ally", dotnet_hash("DyingAliasMatched"), &ctx), 1.0);

    let retarget_query = serde_json::json!({
        "$type": "RPG.GameCore.Retarget",
        "TargetType": {
            "$type": "RPG.GameCore.TargetQuery",
            "Team": "Dark",
            "AliveStateMask": "Bit_Deathrattle"
        },
        "TaskList": [{
            "$type": "RPG.GameCore.SetDynamicValue",
            "TargetType": "Caster",
            "Key": "QueryMatched",
            "Value": {"FixedValue": {"Value": 1.0}}
        }]
    });
    world.execute_task(&retarget_query, &mut ctx).unwrap();
    assert_eq!(world.get_dynamic_value("Ally", dotnet_hash("QueryMatched"), &ctx), 1.0);
}

#[test]
fn test_destroy_battle_character_clears_added_abilities_for_recreate() {
    let mut world = BattleWorld::new();
    let enemy = Entity::new(EntityId(1), "Enemy", 100.0, 1000.0, true);
    world.add_entity(enemy);

    let be_ab_json = serde_json::json!({
        "Name": "Ab_BE_Check",
        "Modifiers": {
            "M_BE_Check": {
                "_CallbackList": []
            }
        },
        "OnAdd": [{
            "$type": "RPG.GameCore.AddModifier",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "ModifierName": {"Value": "M_BE_Check"}
        }]
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_BE_Check", &be_ab_json.to_string())
        .unwrap();
    world.battle_event_blueprints.insert(
        99901,
        BattleEventBlueprint {
            event_id: 99901,
            event_sub_type: String::new(),
            team: "TeamDark".to_string(),
            level: 80,
            base_speed: 100.0,
            base_atk: 100.0,
            max_hp: 1000.0,
            max_sp: 0.0,
            element: String::new(),
            have_action_delay: true,
            ability_list: vec!["Ab_BE_Check".to_string()],
            passive_start_abilities: Vec::new(),
            initial_dynamics: FxHashMap::default(),
            skills: FxHashMap::default(),
            default_skill_key: "Skill01".to_string(),
            elation_skills: Vec::new(),
            skill_list: Vec::new(),
            skill_tags: FxHashMap::default(),
        },
    );

    let create_task = serde_json::json!({
        "$type": "RPG.GameCore.CreateBattleEvent",
        "EventID": {"FixedValue": {"Value": 99901}},
        "Team": "TeamDark"
    });
    let destroy_task = serde_json::json!({
        "$type": "RPG.GameCore.DestroyBattleCharacter",
        "CharacterUniqueName": "BE_Unique"
    });
    let mut ctx = ExecutionContext::new("Enemy", "Ab_Spawner");

    // First create: OnAdd attaches M_BE_Check.
    world.execute_task(&create_task, &mut ctx).unwrap();
    assert!(world.modifier_engine.has_modifier("BattleEvent_99901", "M_BE_Check", None));
    world.named_targets_map.insert("BE_Unique".to_string(), vec!["BattleEvent_99901".to_string()]);

    // Destroy via DestroyBattleCharacter: must clear modifiers and added_abilities.
    world.execute_task(&destroy_task, &mut ctx).unwrap();
    assert!(!world.modifier_engine.has_modifier("BattleEvent_99901", "M_BE_Check", None));
    assert!(!world.added_abilities.contains(&("BattleEvent_99901".to_string(), "Ab_BE_Check".to_string())));

    // Re-create: OnAdd must run again and re-attach M_BE_Check.
    world.execute_task(&create_task, &mut ctx).unwrap();
    assert!(world.modifier_engine.has_modifier("BattleEvent_99901", "M_BE_Check", None));
}

#[test]
fn summon_monster_inherits_phase_hp_and_toughness_for_set_monster_phase() {
    let mut world = BattleWorld::new();
    let boss = Entity::new(EntityId(1), "Boss", 120.0, 10000.0, true);
    world.add_entity(boss);
    let ab_json = serde_json::json!({
        "Name": "Ab_SummonPhase3",
        "OnStart": [
            {
                "$type": "RPG.GameCore.SetMonsterPhase",
                "PhaseNum": 3
            }
        ]
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_SummonPhase3", &ab_json.to_string())
        .unwrap();
    world.summon_blueprints.insert(
        9050,
        SummonMonsterBlueprint {
            monster_id: 9050,
            monster_template_id: 90500,
            name: "BossAvatar".to_string(),
            rank: "BigBoss".to_string(),
            level: 100,
            max_hp: 10000.0,
            base_atk: 700.0,
            base_def: 1200.0,
            base_speed: 140.0,
            max_toughness: 1200.0,
            initial_distance: 10000.0,
            initial_delay_ratio: 1.0,
            is_boss: true,
            weaknesses: vec!["Fire".to_string()],
            damage_res: FxHashMap::default(),
            effect_res: 0.3,
            ability_list: vec!["Ab_SummonPhase3".to_string()],
            passive_start_abilities: vec!["Ab_SummonPhase3".to_string()],
            initial_dynamics: FxHashMap::default(),
            custom_value_tag_hashes: FxHashSet::default(),
            ai_spec_json: None,
            max_phase: 3,
            phase_max_hps: vec![10000.0, 12000.0, 16500.0],
            phase_max_toughnesses: vec![1200.0, 1320.0, 2040.0],
            stance_count: 1,
            summon_ids: Vec::new(),
        },
    );

    let summon_task = serde_json::json!({
        "$type": "RPG.GameCore.SummonMonster",
        "SummonMonsterDataList": [
            {
                "MonsterID": {"FixedValue": {"Value": 9050}}
            }
        ]
    });
    let mut ctx = ExecutionContext::new("Boss", "Ab_PhaseTransition");
    world.execute_task(&summon_task, &mut ctx).unwrap();

    let summoned = world
        .get_entity("BossAvatar_1")
        .expect("summoned boss avatar should exist");
    assert_eq!(summoned.monster_phase, 3);
    assert_eq!(summoned.max_phase, 3);
    assert!((summoned.base_max_hp - 16500.0).abs() < 1e-6);
    assert!((summoned.current_hp - 16500.0).abs() < 1e-6);
    assert!((summoned.max_toughness - 2040.0).abs() < 1e-6);
    assert!((summoned.current_toughness - 2040.0).abs() < 1e-6);
}

#[test]
fn damage_by_attack_property_is_nonlethal_clamps_to_one_hp() {
    let mut world = BattleWorld::new();
    world.add_entity(Entity::new(EntityId(1), "Boss", 120.0, 10000.0, true));
    let mut add = Entity::new(EntityId(2), "Minion", 100.0, 500.0, true);
    add.current_hp = 200.0;
    world.add_entity(add);

    let dmg_task = serde_json::json!({
        "$type": "RPG.GameCore.DamageByAttackProperty",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
        "AttackProperty": {
            "$type": "RPG.GameCore.AttackData",
            "DamageType": {"DamageType": "Fire"},
            "FormulaType": "ByMaxHP",
            "DamagePercentage": {"IsDynamic": false, "FixedValue": {"Value": 0.05}},
            "AttackType": "Pursued",
            "FinalFormulaType": "ByBaseDamage",
            "IsNonlethal": true
        }
    });
    let mut ctx = ExecutionContext::new("Boss", "Ab_Nonlethal");
    world.execute_task(&dmg_task, &mut ctx).unwrap();

    let minion = world.get_entity("Minion").expect("minion should exist");
    assert!((minion.current_hp - 1.0).abs() < 1e-6);
    assert!(world.pending_dying_entities.is_empty());

    let boss = world.get_entity("Boss").expect("boss should exist");
    assert!((boss.current_hp - 9500.0).abs() < 1e-6);
}

#[test]
fn damage_by_attack_property_is_nonlethal_does_not_trigger_one_hp_lock() {
    let mut world = BattleWorld::new();
    world.add_entity(Entity::new(EntityId(1), "Boss", 120.0, 10000.0, true));
    let mut add = Entity::new(EntityId(2), "Minion", 100.0, 500.0, true);
    add.current_hp = 200.0;
    add.locked_hp_thresholds.insert("LockOneHP".to_string(), 1.0);
    world.add_entity(add);

    let ab_json = serde_json::json!({
        "Name": "Ab_Nonlethal",
        "Modifiers": {
            "M_LockWatcher": {
                "_CallbackList": [
                    {
                        "Event": "OnLockHPThresholdReached",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.AddModifier",
                                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                "ModifierName": {"Value": "M_LockReachedMark"}
                            }
                        ]
                    }
                ]
            },
            "M_LockReachedMark": {}
        }
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_Nonlethal", &ab_json.to_string())
        .unwrap();
    let mut setup_ctx = ExecutionContext::new("Boss", "Ab_Nonlethal");
    let add_mod = serde_json::json!({
        "$type": "RPG.GameCore.AddModifier",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
        "ModifierName": {"Value": "M_LockWatcher"}
    });
    world.execute_task(&add_mod, &mut setup_ctx).unwrap();

    let nonlethal_dmg = serde_json::json!({
        "$type": "RPG.GameCore.DamageByAttackProperty",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
        "AttackProperty": {
            "$type": "RPG.GameCore.AttackData",
            "DamageType": {"DamageType": "Fire"},
            "FormulaType": "ByMaxHP",
            "DamagePercentage": {"IsDynamic": false, "FixedValue": {"Value": 0.05}},
            "AttackType": "Pursued",
            "FinalFormulaType": "ByBaseDamage",
            "IsNonlethal": true
        }
    });
    let mut ctx = ExecutionContext::new("Boss", "Ab_Nonlethal");
    world.execute_task(&nonlethal_dmg, &mut ctx).unwrap();

    let minion = world.get_entity("Minion").expect("minion should exist");
    assert!((minion.current_hp - 1.0).abs() < 1e-6);
    assert!(!world.modifier_engine.has_modifier("Minion", "M_LockReachedMark", None));

    let lethal_dmg = serde_json::json!({
        "$type": "RPG.GameCore.DamageByAttackProperty",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
        "AttackProperty": {
            "$type": "RPG.GameCore.AttackData",
            "DamageType": {"DamageType": "Fire"},
            "FormulaType": "ByMaxHP",
            "DamagePercentage": {"IsDynamic": false, "FixedValue": {"Value": 0.05}},
            "AttackType": "Pursued",
            "FinalFormulaType": "ByBaseDamage"
        }
    });
    world.execute_task(&lethal_dmg, &mut ctx).unwrap();

    let minion = world.get_entity("Minion").expect("minion should exist");
    assert!((minion.current_hp - 1.0).abs() < 1e-6);
    assert!(world.modifier_engine.has_modifier("Minion", "M_LockReachedMark", None));
}

#[test]
fn test_set_dynamic_value_by_delay_cumulate_uses_global_elapsed_av() {
    let mut world = BattleWorld::new();
    world.current_av = 182.5;
    let mut hero = Entity::new(EntityId(1), "Hero", 100.0, 1000.0, false);
    hero.distance_remaining = 4321.0;
    world.add_entity(hero);

    let task = serde_json::json!({
        "$type": "RPG.GameCore.SetDynamicValueByDelayCumulate",
        "DynamicKey": "DelayVal"
    });
    let h_delay = dotnet_hash("DelayVal");

    let mut hero_ctx = ExecutionContext::new("Hero", "");
    world.execute_task(&task, &mut hero_ctx).unwrap();
    let hero_val = world
        .entity_dynamics
        .get(&("Hero".to_string(), h_delay))
        .copied()
        .unwrap_or(-1.0);
    assert!(
        (hero_val - 182.5).abs() < 1e-6,
        "expected global elapsed AV 182.5, got {hero_val}"
    );

    let mut level_ctx = ExecutionContext::new("__LEVEL__", "");
    world.execute_task(&task, &mut level_ctx).unwrap();
    let level_val = world
        .entity_dynamics
        .get(&("__LEVEL__".to_string(), h_delay))
        .copied()
        .unwrap_or(-1.0);
    assert!(
        (level_val - 182.5).abs() < 1e-6,
        "expected global elapsed AV 182.5 on __LEVEL__, got {level_val}"
    );
}

#[test]
fn test_set_dynamic_value_by_current_bp_handles_dirty_value_type() {
    let mut world = BattleWorld::new();
    world.sp.max_sp = 9;
    world.sp.current_sp = 7;
    world.add_entity(Entity::new(EntityId(1), "Hero", 100.0, 1000.0, false));

    let mut ctx = ExecutionContext::new("Hero", "");
    let task_normal = serde_json::json!({
        "$type": "RPG.GameCore.SetDynamicValueByCurrentBP",
        "DynamicKey": "CurBP"
    });
    let task_dirty = serde_json::json!({
        "$type": "RPG.GameCore.SetDynamicValueByCurrentBP",
        "DynamicKey": "DirtyBP",
        "ValueType": "Dirty"
    });
    world.execute_task(&task_normal, &mut ctx).unwrap();
    world.execute_task(&task_dirty, &mut ctx).unwrap();

    let h_cur = dotnet_hash("CurBP");
    let h_dirty = dotnet_hash("DirtyBP");
    let cur_val = world
        .entity_dynamics
        .get(&("Hero".to_string(), h_cur))
        .copied()
        .unwrap_or(-1.0);
    let dirty_val = world
        .entity_dynamics
        .get(&("Hero".to_string(), h_dirty))
        .copied()
        .unwrap_or(-1.0);
    assert!((cur_val - 7.0).abs() < 1e-6, "expected CurBP=7.0, got {cur_val}");
    assert!(
        (dirty_val - 0.0).abs() < 1e-6,
        "expected DirtyBP=0.0, got {dirty_val}"
    );
}

#[test]
fn test_same_av_cross_ally_bp_listener_buff_expires_on_owner_turn_end() {
    let mut world = BattleWorld::new();
    world.add_entity(Entity::new(EntityId(1), "AllyA", 100.0, 1000.0, false));
    world.add_entity(Entity::new(EntityId(2), "AllyB", 100.0, 1000.0, false));

    let ab_json = serde_json::json!({
        "Name": "Ab_BpListenerCounterexample",
        "Modifiers": {
            "M_BpWatcher": {
                "_CallbackList": [
                    {
                        "Event": "OnListenBpChange",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.AddModifier",
                                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                "ModifierName": {"Value": "M_OneTurnBuff"},
                                "LifeTime": {"IsDynamic": false, "FixedValue": {"Value": 1}}
                            }
                        ]
                    }
                ]
            },
            "M_OneTurnBuff": {
                "Stacking": "ReplaceByCaster",
                "LifeStepMoment": "TurnEnd"
            }
        }
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_BpListenerCounterexample", &ab_json.to_string())
        .unwrap();

    let mut setup_ctx = ExecutionContext::new("AllyB", "Ab_BpListenerCounterexample");
    let add_watcher = serde_json::json!({
        "$type": "RPG.GameCore.AddModifier",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
        "ModifierName": {"Value": "M_BpWatcher"}
    });
    world.execute_task(&add_watcher, &mut setup_ctx).unwrap();

    // AllyA acts at AV 54.1589 and changes BP, applying a 1-turn buff to AllyB.
    world.current_av = 54.1589;
    world.current_turn_entity = Some("AllyA".to_string());
    world.current_turn_id = 1;
    world.dispatch_listen_bp_change("AllyA", 1, 1).unwrap();
    assert!(
        world.modifier_engine.has_modifier("AllyB", "M_OneTurnBuff", None),
        "M_OneTurnBuff should be active on AllyB after AllyA's BP change"
    );

    // AllyB immediately takes a full turn at the exact same AV 54.1589 and reaches TurnEnd.
    // The 1-turn buff granted outside AllyB's own turn MUST tick down and expire.
    world.current_turn_entity = Some("AllyB".to_string());
    world.current_turn_id = 2;
    world.tick_life_step_with_lifecycle("TurnEnd", "AllyB").unwrap();
    assert!(
        !world.modifier_engine.has_modifier("AllyB", "M_OneTurnBuff", None),
        "1-turn buff applied during AllyA's action at the same AV must expire at AllyB's TurnEnd"
    );
}

#[test]
fn test_depleted_personal_shield_destroys_modifier_and_fires_lifecycle() {
    let mut world = BattleWorld::new();
    world.add_entity(Entity::new(EntityId(1), "Tank", 100.0, 2000.0, false));

    let ab_json = serde_json::json!({
        "Name": "Ab_ShieldLifecycleTest",
        "Modifiers": {
            "M_ShieldBuff": {
                "Stacking": "Unique",
                "_CallbackList": [
                    {
                        "Event": "OnDestroy",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.SetDynamicValue",
                                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                "DynamicKey": "ShieldDestroyed",
                                "Value": {"IsDynamic": false, "FixedValue": {"Value": 1}}
                            }
                        ]
                    }
                ]
            }
        }
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_ShieldLifecycleTest", &ab_json.to_string())
        .unwrap();

    let mut ctx = ExecutionContext::new("Tank", "Ab_ShieldLifecycleTest");
    let add_mod = serde_json::json!({
        "$type": "RPG.GameCore.AddModifier",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
        "ModifierName": {"Value": "M_ShieldBuff"}
    });
    world.execute_task(&add_mod, &mut ctx).unwrap();

    // Attach a personal shield value of 500 to M_ShieldBuff and sync entity shield.
    let uid = *world
        .modifier_engine
        .owner_modifier_uids_slice("Tank", None)
        .first()
        .unwrap();
    world
        .modifier_engine
        .by_uid
        .get_mut(&uid)
        .unwrap()
        .shield_value = 500.0;
    world.get_entity_mut("Tank").unwrap().shield = 500.0;

    // Absorb 600 damage -> shield fully depleted (500 absorbed, 100 remaining).
    let (absorbed, remaining) = world.absorb_entity_shield("Tank", 600.0, false).unwrap();
    assert!((remaining - 100.0).abs() < 1e-6, "expected 100 remaining, got {remaining}");
    assert!((absorbed - 500.0).abs() < 1e-6, "expected 500 absorbed, got {absorbed}");
    assert!(
        !world.modifier_engine.has_modifier("Tank", "M_ShieldBuff", None),
        "depleted personal shield modifier uid={uid} should be destroyed"
    );
    let destroyed_flag = world
        .entity_dynamics
        .get(&("Tank".to_string(), dotnet_hash("ShieldDestroyed")))
        .copied()
        .unwrap_or(0.0);
    assert!(
        (destroyed_flag - 1.0).abs() < 1e-6,
        "OnDestroy callback must fire when personal shield is depleted"
    );
}

#[test]
fn test_set_dynamic_value_by_bp_change_unclamped_delta() {
    let mut world = BattleWorld::new();
    world.sp.max_sp = 5;
    world.sp.current_sp = 4;
    world.add_entity(Entity::new(EntityId(1), "Sparkle", 100.0, 1000.0, false));

    let ab_json = serde_json::json!({
        "Name": "Ab_BpDeltaTest",
        "Modifiers": {
            "M_BpDeltaListener": {
                "_CallbackList": [
                    {
                        "Event": "OnListenBpChange",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.SetDynamicValueByBPChange",
                                "DynamicKey": "ActualDelta"
                            },
                            {
                                "$type": "RPG.GameCore.SetDynamicValueByBPChange",
                                "DynamicKey": "RawDelta",
                                "ValueType": "UnclampedDelta"
                            }
                        ]
                    }
                ]
            }
        }
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_BpDeltaTest", &ab_json.to_string())
        .unwrap();

    let mut ctx = ExecutionContext::new("Sparkle", "Ab_BpDeltaTest");
    let add_mod = serde_json::json!({
        "$type": "RPG.GameCore.AddModifier",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
        "ModifierName": {"Value": "M_BpDeltaListener"}
    });
    world.execute_task(&add_mod, &mut ctx).unwrap();

    // Adding +4 SP when at 4/5 yields actual=+1, unclamped=+4.
    world.dispatch_listen_bp_change("Sparkle", 1, 4).unwrap();
    let actual = world
        .entity_dynamics
        .get(&("Sparkle".to_string(), dotnet_hash("ActualDelta")))
        .copied()
        .unwrap_or(-1.0);
    let raw = world
        .entity_dynamics
        .get(&("Sparkle".to_string(), dotnet_hash("RawDelta")))
        .copied()
        .unwrap_or(-1.0);
    assert!((actual - 1.0).abs() < 1e-6, "expected ActualDelta=1.0, got {actual}");
    assert!((raw - 4.0).abs() < 1e-6, "expected RawDelta=4.0, got {raw}");
}

#[test]
fn test_pending_dead_enemies_included_during_multi_hit_attack() {
    let mut world = BattleWorld::new();
    world.add_entity(Entity::new(EntityId(1), "Attacker", 100.0, 1000.0, false));
    world.add_entity(Entity::new(EntityId(2), "EnemyA", 100.0, 1000.0, true));
    world.add_entity(Entity::new(EntityId(3), "EnemyB", 100.0, 1000.0, true));

    // Simulate EnemyA killed by an earlier hit within the same attack (pending death).
    world.get_entity_mut("EnemyA").unwrap().current_hp = 0.0;
    world.sync_views();
    world
        .pending_dying_entities
        .push(("EnemyA".to_string(), "Attacker".to_string()));

    let ctx = ExecutionContext::new("Attacker", "");
    let target_all = serde_json::json!({"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"});

    world.include_pending_dead_enemies = false;
    let normal_targets =
        crate::vm::target_alias::resolve_target_type(&world, Some(&target_all), &ctx);
    assert_eq!(normal_targets, vec!["EnemyB".to_string()]);

    world.include_pending_dead_enemies = true;
    let multi_hit_targets =
        crate::vm::target_alias::resolve_target_type(&world, Some(&target_all), &ctx);
    assert_eq!(
        multi_hit_targets,
        vec!["EnemyA".to_string(), "EnemyB".to_string()]
    );
}

#[test]
fn test_reduce_stance_ratio_reduces_by_max_toughness_ratio() {
    let mut world = BattleWorld::new();
    world.add_entity(Entity::new(EntityId(1), "Attacker", 100.0, 1000.0, false));
    let mut boss = Entity::new(EntityId(2), "Boss", 100.0, 10000.0, true);
    boss.max_toughness = 720.0;
    boss.current_toughness = 720.0;
    world.add_entity(boss);

    let mut ctx = ExecutionContext::new("Attacker", "");
    let task = serde_json::json!({
        "$type": "RPG.GameCore.ReduceStanceRatio",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
        "ReduceValue": {"IsDynamic": false, "FixedValue": {"Value": 0.25}}
    });
    world.execute_task(&task, &mut ctx).unwrap();

    let cur = world.get_entity("Boss").unwrap().current_toughness;
    assert!(
        (cur - 540.0).abs() < 1e-6,
        "expected current_toughness=540.0 after 25% ReduceStanceRatio on 720, got {cur}"
    );

    // 0.99 fixed ratio (as in Monster_W4_Herta_00_Ability.json) clamps to 0 when exceeding remaining toughness
    let task_99 = serde_json::json!({
        "$type": "RPG.GameCore.ReduceStanceRatio",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
        "ReduceValue": {"IsDynamic": false, "FixedValue": {"Value": 0.99}}
    });
    world.execute_task(&task_99, &mut ctx).unwrap();
    assert!(world.get_entity("Boss").unwrap().current_toughness.abs() < 1e-6);
}

#[test]
fn test_reduce_stance_ratio_dynamic_expr_and_broken_boundary() {
    let mut world = BattleWorld::new();
    world.add_entity(Entity::new(EntityId(1), "Attacker", 100.0, 1000.0, false));
    let mut alive = Entity::new(EntityId(2), "EnemyA", 100.0, 10000.0, true);
    alive.max_toughness = 300.0;
    alive.current_toughness = 300.0;
    world.add_entity(alive);
    let mut broken = Entity::new(EntityId(3), "EnemyB", 100.0, 10000.0, true);
    broken.max_toughness = 300.0;
    broken.current_toughness = 50.0;
    broken.is_broken = true;
    world.add_entity(broken);

    // Dynamic PostfixExpr reading dynamic float "StanceCut" = 0.99 on Attacker
    let h_cut = dotnet_hash("StanceCut");
    world
        .entity_dynamics
        .insert(("Attacker".to_string(), h_cut), 0.99);
    // OpCodes: [1, 0, 17] (PUSH_VAR 0, RET) -> base64 "AQAR"
    let mut ctx = ExecutionContext::new("Attacker", "");
    let task_dyn = serde_json::json!({
        "$type": "RPG.GameCore.ReduceStanceRatio",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
        "ReduceValue": {
            "IsDynamic": true,
            "PostfixExpr": {
                "OpCodes": "AQAR",
                "FixedValues": [],
                "DynamicHashes": [h_cut]
            }
        }
    });
    world.execute_task(&task_dyn, &mut ctx).unwrap();

    let ea = world.get_entity("EnemyA").unwrap();
    assert!(
        (ea.current_toughness - 3.0).abs() < 1e-6,
        "expected EnemyA toughness=3.0 (1% of 300 after 0.99 dynamic cut), got {}",
        ea.current_toughness
    );
    assert!(!ea.is_broken, "0.99 ReduceStanceRatio must not break toughness");

    // Already-broken target must remain untouched
    let eb = world.get_entity("EnemyB").unwrap();
    assert!(
        (eb.current_toughness - 50.0).abs() < 1e-6,
        "broken target must not be modified by ReduceStanceRatio, got {}",
        eb.current_toughness
    );
}

#[test]
fn test_set_monster_phase_does_not_emit_duplicate_custom_events() {
    let mut world = BattleWorld::new();
    let mut boss = Entity::new(EntityId(1), "Boss", 100.0, 1000.0, true);
    boss.monster_phase = 1;
    boss.phase_max_hps = vec![1000.0, 2000.0];
    boss.phase_max_toughnesses = vec![300.0, 600.0];
    boss.current_hp = 0.0;
    world.add_entity(boss);

    let ab_json = serde_json::json!({
        "Name": "Ab_PhaseCustomEventSpy",
        "Modifiers": {
            "M_PhaseSpy": {
                "BehaviorFlagList": ["1006", "CustomEvent_MonsterChangePhaseTrigger", "KeepOnDeathrattle"],
                "_CallbackList": [
                    {
                        "Event": "OnCustomEvent",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.SetDynamicValue",
                                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                "ContextScope": "TargetEntity",
                                "DynamicKey": {"Value": "CustomEventCount"},
                                "Value": {"IsDynamic": false, "FixedValue": {"Value": 1.0}},
                                "ModifyFunction": "Add"
                            }
                        ]
                    },
                    {
                        "Event": "OnMonsterPhaseChanged",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.SetDynamicValue",
                                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                "ContextScope": "TargetEntity",
                                "DynamicKey": {"Value": "PhaseChangedCount"},
                                "Value": {"IsDynamic": false, "FixedValue": {"Value": 1.0}},
                                "ModifyFunction": "Add"
                            }
                        ]
                    }
                ]
            }
        }
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_PhaseCustomEventSpy", &ab_json.to_string())
        .unwrap();

    let mut ctx = ExecutionContext::new("Boss", "Ab_PhaseCustomEventSpy");
    let add_mod = serde_json::json!({
        "$type": "RPG.GameCore.AddModifier",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
        "AliveOnly": false,
        "ModifierName": {"Value": "M_PhaseSpy"}
    });
    world.execute_task(&add_mod, &mut ctx).unwrap();

    let set_phase = serde_json::json!({
        "$type": "RPG.GameCore.SetMonsterPhase",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
        "SetMode": "Inc"
    });
    world.execute_task(&set_phase, &mut ctx).unwrap();

    let b = world.get_entity("Boss").unwrap();
    assert_eq!(b.monster_phase, 2);
    assert!((b.current_hp - 2000.0).abs() < 1e-6);
    let custom_cnt = world
        .entity_dynamics
        .get(&("Boss".to_string(), dotnet_hash("CustomEventCount")))
        .copied()
        .unwrap_or(0.0);
    let phase_cnt = world
        .entity_dynamics
        .get(&("Boss".to_string(), dotnet_hash("PhaseChangedCount")))
        .copied()
        .unwrap_or(0.0);
    assert!(
        custom_cnt.abs() < 1e-6,
        "SetMonsterPhase must not synthetically fire CustomEvent 13/8 (owned by Monster_ChangePhase); got {custom_cnt}"
    );
    assert!(
        (phase_cnt - 1.0).abs() < 1e-6,
        "SetMonsterPhase must dispatch OnMonsterPhaseChanged once; got {phase_cnt}"
    );
}

#[test]
fn test_change_battle_event_owner_updates_summoner_dynamics_and_event() {
    let mut world = BattleWorld::new();
    let ally_a = Entity::new(EntityId(1), "AllyA", 100.0, 3000.0, false);
    let ally_b = Entity::new(EntityId(2), "AllyB", 100.0, 3000.0, false);
    let mut be = Entity::new(EntityId(3), "BattleEvent_9901", 165.0, 1.0, false);
    be.is_battle_event = true;
    be.is_countdown = true;
    be.master_name = Some("AllyA".to_string());
    world.add_entity(ally_a);
    world.add_entity(ally_b);
    world.add_entity(be);

    let ab_json = serde_json::json!({
        "Name": "Ab_BEOwnerSpy",
        "Modifiers": {
            "M_BEOwnerSpy": {
                "_CallbackList": [
                    {
                        "Event": "OnOwnerChanged",
                        "CallbackConfig": [
                            {
                                "$type": "RPG.GameCore.SetDynamicValue",
                                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity.GetSummoner"},
                                "DynamicKey": {"Value": "OwnerChangedHit"},
                                "Value": {"FixedValue": {"Value": 1.0}}
                            }
                        ]
                    }
                ]
            }
        }
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_BEOwnerSpy", &ab_json.to_string())
        .unwrap();

    let mut ctx = ExecutionContext::new("AllyA", "Ab_BEOwnerSpy");
    let add_mod = serde_json::json!({
        "$type": "RPG.GameCore.AddModifier",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "BattleEvent_9901"},
        "ModifierName": {"Value": "M_BEOwnerSpy"}
    });
    world.execute_task(&add_mod, &mut ctx).unwrap();

    ctx.ability_target_ids = vec!["AllyB".to_string()];
    let change_owner = serde_json::json!({
        "$type": "RPG.GameCore.ChangeBattleEventOwner",
        "BattleEvent": {"$type": "RPG.GameCore.TargetAlias", "Alias": "BattleEvent_9901"},
        "Owner": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AbilityTargetEntity"},
        "DynamicValues": {
            "MDF_Stance": {"FixedValue": {"Value": 20.0}}
        }
    });
    world.execute_task(&change_owner, &mut ctx).unwrap();

    let be_ent = world.get_entity("BattleEvent_9901").unwrap();
    assert_eq!(be_ent.master_name.as_deref(), Some("AllyB"));
    assert_eq!(
        world.entity_dynamics.get(&("BattleEvent_9901".to_string(), dotnet_hash("MDF_Stance"))).copied(),
        Some(20.0)
    );
    assert_eq!(
        world.entity_dynamics.get(&("AllyB".to_string(), dotnet_hash("OwnerChangedHit"))).copied(),
        Some(1.0),
        "OnOwnerChanged must fire after updating summoner so ModifierOwnerEntity.GetSummoner resolves to AllyB"
    );
}

#[test]
fn test_set_and_remove_bp_feature() {
    let mut world = BattleWorld::new();
    let boss = Entity::new(crate::entity::EntityId(1), "BossSam", 100.0, 1000.0, true);
    world.add_entity(boss);
    let ab_json = serde_json::json!({
        "Name": "Ab_BpFeatureTest",
        "Modifiers": {
            "M_BurningBP": {}
        }
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_BpFeatureTest", &ab_json.to_string())
        .unwrap();

    let mut ctx = ExecutionContext::new("BossSam", "Ab_BpFeatureTest");
    let set_task = serde_json::json!({
        "$type": "RPG.GameCore.SetBpFeature",
        "SpecialBpFeature": {
            "ModifierName": "M_BurningBP",
            "DisplayStyle": "SamBurning"
        }
    });
    world.execute_task(&set_task, &mut ctx).unwrap();
    assert!(
        !world
            .modifier_engine
            .get_owner_modifier_uids("BossSam", Some("M_BurningBP"))
            .is_empty(),
        "SetBpFeature should attach SpecialBpFeature.ModifierName to owner"
    );

    let rm_task = serde_json::json!({
        "$type": "RPG.GameCore.RemoveBpFeature",
        "ModifierNameOfSpeicalBp": "M_BurningBP"
    });
    world.execute_task(&rm_task, &mut ctx).unwrap();
    assert!(
        world
            .modifier_engine
            .get_owner_modifier_uids("BossSam", Some("M_BurningBP"))
            .is_empty(),
        "RemoveBpFeature should destroy the attached BP feature modifier"
    );
}

#[test]
fn test_bp_feature_attaches_to_sp_spender_and_clears_on_remove() {
    let mut world = BattleWorld::new();
    let boss = Entity::new(crate::entity::EntityId(1), "BossSam", 100.0, 1000.0, true);
    let ally = Entity::new(crate::entity::EntityId(2), "AllyA", 100.0, 1000.0, false);
    world.add_entity(boss);
    world.add_entity(ally);
    world.sp.set_max_sp(5);
    world.sp.current_sp = 5;

    let ab_json = serde_json::json!({
        "Name": "Ab_BpFeatureSpTest",
        "Modifiers": {
            "M_UseBurningBP": {
                "_CallbackList": [
                    {
                        "Event": "OnActionEnd",
                        "CallbackConfig": [
                            { "$type": "RPG.GameCore.RemoveSelfModifier" }
                        ]
                    }
                ]
            }
        }
    });
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json("Ab_BpFeatureSpTest", &ab_json.to_string())
        .unwrap();

    let mut ctx = ExecutionContext::new("BossSam", "Ab_BpFeatureSpTest");
    let set_task = serde_json::json!({
        "$type": "RPG.GameCore.SetBpFeature",
        "SpecialBpFeature": {
            "ModifierName": "M_UseBurningBP",
            "DisplayStyle": "SamBurning"
        }
    });
    world.execute_task(&set_task, &mut ctx).unwrap();

    // Even after the boss's own copy ends on OnActionEnd, the BP feature stays registered.
    let mut boss_end_ctx = ExecutionContext::new("BossSam", "Ab_BpFeatureSpTest");
    world
        .dispatch_event("OnActionEnd", Some("BossSam"), &mut boss_end_ctx)
        .unwrap();
    assert!(world
        .modifier_engine
        .get_owner_modifier_uids("BossSam", Some("M_UseBurningBP"))
        .is_empty());

    // Zero-cost action does not attach the BP feature modifier.
    assert!(world.consume_sp_with_boost("AllyA", 0, "Basic"));
    assert!(world
        .modifier_engine
        .get_owner_modifier_uids("AllyA", Some("M_UseBurningBP"))
        .is_empty());

    // SP-consuming action attaches the BP feature modifier to the acting ally.
    assert!(world.consume_sp_with_boost("AllyA", 1, "Skill"));
    assert!(!world
        .modifier_engine
        .get_owner_modifier_uids("AllyA", Some("M_UseBurningBP"))
        .is_empty());

    // RemoveBpFeature clears both the registry and any remaining ally instance.
    let rm_task = serde_json::json!({
        "$type": "RPG.GameCore.RemoveBpFeature",
        "ModifierNameOfSpeicalBp": "M_UseBurningBP"
    });
    world.execute_task(&rm_task, &mut ctx).unwrap();
    assert!(world.active_bp_features.is_empty());
    assert!(world
        .modifier_engine
        .get_owner_modifier_uids("AllyA", Some("M_UseBurningBP"))
        .is_empty());

    // Subsequent SP consumption no longer attaches the feature modifier.
    assert!(world.consume_sp_with_boost("AllyA", 1, "Skill"));
    assert!(world
        .modifier_engine
        .get_owner_modifier_uids("AllyA", Some("M_UseBurningBP"))
        .is_empty());
}

#[test]
fn test_set_target_team_location_reorders_formation() {
    let mut world = BattleWorld::new();
    let e_a = Entity::new(crate::entity::EntityId(1), "A", 100.0, 1000.0, true);
    let e_b = Entity::new(crate::entity::EntityId(2), "B", 100.0, 1000.0, true);
    let m1 = Entity::new(crate::entity::EntityId(3), "M1", 100.0, 500.0, true);
    let m2 = Entity::new(crate::entity::EntityId(4), "M2", 100.0, 500.0, true);
    let m3 = Entity::new(crate::entity::EntityId(5), "M3", 100.0, 500.0, true);
    for e in [m1, e_a, m3, e_b, m2] {
        world.add_entity(e);
    }
    let names = |w: &BattleWorld| -> Vec<String> {
        w.entities.iter().map(|e| e.name.clone()).collect()
    };

    // Simulate alternating KeepOnFirst / KeepOnLast on [M1, M2, M3].
    let mut ctx = ExecutionContext::new("B", "Ab_Loc");
    for (tgt, loc) in [("M1", "KeepOnFirst"), ("M2", "KeepOnLast"), ("M3", "KeepOnFirst")] {
        ctx.ability_target_ids = vec![tgt.to_string()];
        let task = serde_json::json!({
            "$type": "RPG.GameCore.SetTargetTeamLocation",
            "TargetType": { "$type": "RPG.GameCore.TargetAlias", "Alias": "AbilityTargetEntity" },
            "Location": loc
        });
        world.execute_task(&task, &mut ctx).unwrap();
    }
    assert_eq!(names(&world), vec!["M3", "M1", "A", "B", "M2"]);

    // BeforeCaster / AfterCaster relative to CustomCaster.
    ctx.ability_target_ids = vec!["M2".to_string()];
    let before = serde_json::json!({
        "$type": "RPG.GameCore.SetTargetTeamLocation",
        "TargetType": { "$type": "RPG.GameCore.TargetAlias", "Alias": "AbilityTargetEntity" },
        "Location": "BeforeCaster",
        "CustomCaster": { "$type": "RPG.GameCore.TargetAlias", "Alias": "Caster" }
    });
    world.execute_task(&before, &mut ctx).unwrap();
    assert_eq!(names(&world), vec!["M3", "M1", "A", "M2", "B"]);
}

#[test]
fn test_sync_views_fast_dirty_tracking_and_arc_template_ctx() {
    let mut world = BattleWorld::new();
    let mut ally = Entity::new(crate::entity::EntityId(1), "AllyA", 120.0, 2000.0, false);
    ally.element = "Fire".to_string();
    ally.master_name = Some("Owner1".to_string());
    let mut enemy = Entity::new(crate::entity::EntityId(2), "EnemyB", 100.0, 5000.0, true);
    enemy.weaknesses = vec!["Ice".to_string()];
    world.add_entity(ally);
    world.add_entity(enemy);

    world.sync_views_fast();
    assert_eq!(world.entity_views.len(), 2);
    assert_eq!(world.entity_views[0].master_name.as_deref(), Some("Owner1"));
    assert_eq!(world.entity_views[1].weaknesses, vec!["Ice".to_string()]);
    assert_eq!(world.entity_views[1].current_hp, 5000.0);

    // Live scalar mutations must still propagate on sync_views_fast without mark_views_dirty
    if let Some(e) = world.get_entity_mut("EnemyB") {
        e.current_hp = 2500.0;
        e.is_broken = true;
        e.is_departed = true;
    }
    world.sync_views_fast();
    assert_eq!(world.entity_views[1].current_hp, 2500.0);
    assert!(world.entity_views[1].is_broken);
    assert!(world.entity_views[1].is_departed);
    if let Some(e) = world.get_entity_mut("EnemyB") {
        e.is_departed = false;
    }
    world.sync_views_fast();
    assert!(!world.entity_views[1].is_departed);

    // Base stat mutation (speed / max_hp) must recompute views
    if let Some(e) = world.get_entity_mut("AllyA") {
        e.base_speed = 150.0;
        e.base_max_hp = 3000.0;
    }
    world.sync_views_fast();
    assert!((world.entity_views[0].speed - 150.0).abs() < 1e-9);
    assert!((world.entity_views[0].max_hp - 3000.0).abs() < 1e-9);

    // External link mutation caught by full sync_views()
    if let Some(e) = world.get_entity_mut("AllyA") {
        e.master_name = Some("Owner2".to_string());
    }
    world.sync_views();
    assert_eq!(world.entity_views[0].master_name.as_deref(), Some("Owner2"));

    // Weakness implant, skill_tags, and unselectable_by_teams via mark_views_dirty / ops
    let mut ctx = ExecutionContext::new("AllyA", "Ab_Test");
    let stack_weak = serde_json::json!({
        "$type": "RPG.GameCore.StackWeakness",
        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
        "OPType": "Add",
        "WeakList": ["Fire"]
    });
    world.execute_task(&stack_weak, &mut ctx).unwrap();
    world.sync_views_fast();
    assert!(world.entity_views[1].weaknesses.contains(&"Fire".to_string()));

    if let Some(e) = world.get_entity_mut("EnemyB") {
        e.skill_tags
            .entry("Skill01".to_string())
            .or_default()
            .push((8, 1));
        e.unselectable_by_teams.insert("TeamLight".to_string());
    }
    world.mark_views_dirty();
    world.sync_views_fast();
    assert_eq!(
        world.entity_views[1]
            .skill_tags
            .get("Skill01")
            .map(Vec::as_slice),
        Some(&[(8, 1)][..])
    );
    assert!(world.entity_views[1]
        .unselectable_by_teams
        .contains(&"TeamLight".to_string()));

    // Spawn and despawn update view length and slots
    let extra = Entity::new(crate::entity::EntityId(3), "EnemyC", 90.0, 1000.0, true);
    world.add_entity(extra);
    world.sync_views_fast();
    assert_eq!(world.entity_views.len(), 3);
    world.entities.remove(1);
    world.sync_views_fast();
    assert_eq!(world.entity_views.len(), 2);
    assert_eq!(world.entity_views[1].name, "EnemyC");

    // build_template_sub_ctx shares Arc for template_param_sequences and template_param_target_spec
    let tpl_node = serde_json::json!({
        "ParamTarget": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
        "TemplateParamSequences": {
            "SeqA": [{"$type": "RPG.GameCore.WaitSeconds", "Second": 0.0}]
        }
    });
    let sub = world.build_template_sub_ctx(tpl_node.as_object().unwrap(), &ctx, "TplA");
    let sub_clone = sub.clone_with_param(Some("AllyA".to_string()));
    assert!(std::sync::Arc::ptr_eq(
        sub.template_param_target_spec.as_ref().unwrap(),
        sub_clone.template_param_target_spec.as_ref().unwrap()
    ));
    assert!(std::sync::Arc::ptr_eq(
        sub.template_param_sequences.as_ref().unwrap(),
        sub_clone.template_param_sequences.as_ref().unwrap()
    ));
}

#[test]
fn test_views_dirty_mask_partial_and_full_sync() {
    let mut world = BattleWorld::new();
    let a = Entity::new(crate::entity::EntityId(1), "Ally0", 120.0, 2000.0, false);
    let b = Entity::new(crate::entity::EntityId(2), "Enemy1", 100.0, 5000.0, true);
    world.add_entity(a);
    world.add_entity(b);
    world.sync_views_fast();
    assert_eq!(world.views_dirty_mask, 0);

    if let Some(e) = world.get_entity_mut("Enemy1") {
        e.current_hp = 3210.0;
    }
    assert_eq!(world.views_dirty_mask, 1u64 << 1);
    world.sync_views_fast();
    assert_eq!(world.views_dirty_mask, 0);
    assert_eq!(world.entity_views[0].current_hp, 2000.0);
    assert_eq!(world.entity_views[1].current_hp, 3210.0);

    world.mark_entities_dirty();
    assert_eq!(world.views_dirty_mask, u64::MAX);
    world.sync_views_fast();
    assert_eq!(world.views_dirty_mask, 0);
}

#[test]
fn test_batch1_missing_operators_semantics() {
    let mut world = BattleWorld::new();
    let mut a1 = Entity::new(crate::entity::EntityId(1), "A1", 100.0, 1000.0, false);
    a1.current_hp = 300.0;
    a1.distance_remaining = 5000.0;
    a1.spawn_seq = 1;
    a1.element = "Wind".to_string();
    let mut a2 = Entity::new(crate::entity::EntityId(2), "A2", 100.0, 1000.0, false);
    a2.current_hp = 900.0;
    a2.distance_remaining = 8000.0;
    a2.spawn_seq = 2;
    let mut e1 = Entity::new(crate::entity::EntityId(3), "E1", 100.0, 5000.0, true);
    e1.is_enemy = true;
    e1.base_weaknesses = Some(vec!["Wind".to_string()]);
    e1.weaknesses = vec!["Wind".to_string(), "Ice".to_string(), "Quantum".to_string()];
    e1.max_toughness = 30.0;
    e1.current_toughness = 30.0;
    e1.distance_remaining = 2000.0;
    e1.spawn_seq = 3;
    world.entities.push(a1);
    world.entities.push(a2);
    world.entities.push(e1);
    world.hp_shared_groups.insert("E1".to_string(), "Boss".to_string());
    std::sync::Arc::make_mut(&mut world.bundle).load_ability_json("Ab_M", r#"{"Modifiers":{"M_Mark":{"Stacking":"Multiple"}}}"#).unwrap();
    world.modifier_engine.add_modifier(
        &world.bundle,
        crate::vm::modifier_engine::AddModifierParams {
            owner_id: "E1",
            caster_id: "A1",
            mod_name: "M_Mark",
            ability_name: "Ab_M",
            count: Some(4),
            ..Default::default()
        },
        |_| 0.0,
    );
    world.sync_views();

    let mut ctx = ExecutionContext::new("A1", "Ab_M");
    ctx.current_skill_type = "Normal".to_string();
    ctx.custom_strings.insert("Tag".to_string(), "Yes".to_string());

    // SetDynamicValueByWeaknessCount (All=3, Original=1, Added=2)
    for (wf, exp) in [("All", 3.0), ("Original", 1.0), ("Added", 2.0)] {
        let t = serde_json::json!({
            "$type": "RPG.GameCore.SetDynamicValueByWeaknessCount",
            "ContextScope": "ContextAbility",
            "DynamicKey": "_WC",
            "WeaknessFilter": wf,
            "TargetType": {"Alias": "AllEnemy"}
        });
        world.execute_task(&t, &mut ctx).unwrap();
        assert_eq!(ctx.local_dynamics.get(&dotnet_hash("_WC")).copied(), Some(exp));
    }

    // LockTargetActionDelay
    let lock_t = serde_json::json!({
        "$type": "RPG.GameCore.LockTargetActionDelay",
        "Lock": true,
        "TargetType": {"Alias": "AllEnemy"}
    });
    world.execute_task(&lock_t, &mut ctx).unwrap();
    assert!(world.get_entity("E1").unwrap().action_delay_locked);
    let unlock_t = serde_json::json!({
        "$type": "RPG.GameCore.LockTargetActionDelay",
        "Lock": false,
        "TargetType": {"Alias": "AllEnemy"}
    });
    world.execute_task(&unlock_t, &mut ctx).unwrap();
    assert!(!world.get_entity("E1").unwrap().action_delay_locked);

    // TriggerBreak
    let brk_t = serde_json::json!({
        "$type": "RPG.GameCore.TriggerBreak",
        "TargetType": {"Alias": "AllEnemy"}
    });
    world.execute_task(&brk_t, &mut ctx).unwrap();
    assert!(world.get_entity("E1").unwrap().is_broken);

    // Predicates
    let p_min = serde_json::json!({
        "$type": "RPG.GameCore.ByIsPropertyValueMinOrMax",
        "TargetType": {"Alias": "Caster"},
        "CompareTargetType": {"Alias": "AllTeamMember"},
        "PropertyRatioType": "HPRatio"
    });
    assert!(eval_predicate(&world, Some(&p_min), &ctx).unwrap());
    let p_hp_sub = serde_json::json!({
        "$type": "RPG.GameCore.ByIsSubTargetOfHpSharedGroup",
        "TargetType": {"Alias": "AllEnemy"}
    });
    assert!(eval_predicate(&world, Some(&p_hp_sub), &ctx).unwrap());
    assert!(!eval_predicate(&world, Some(&serde_json::json!({"$type": "RPG.GameCore.ByTurnOwnerHasActionInTurn"})), &ctx).unwrap());
    world.turn_primary_action_done = true;
    assert!(eval_predicate(&world, Some(&serde_json::json!({"$type": "RPG.GameCore.ByTurnOwnerHasActionInTurn"})), &ctx).unwrap());
    assert!(eval_predicate(&world, Some(&serde_json::json!({"$type": "RPG.GameCore.ByIsCurrentSkillActive", "TargetType": {"Alias": "Caster"}})), &ctx).unwrap());
    assert!(eval_predicate(&world, Some(&serde_json::json!({"$type": "RPG.GameCore.ByContainCustomString", "Key": "Tag"})), &ctx).unwrap());
    assert!(eval_predicate(&world, Some(&serde_json::json!({
        "$type": "RPG.GameCore.ByCompareCustomString",
        "CompareType": "Equal",
        "LeftValue": {"Custom": true, "Key": "Tag"},
        "RightValue": {"Value": "Yes"}
    })), &ctx).unwrap());

    // TargetTypes
    let sort_spec = serde_json::json!({
        "$type": "RPG.GameCore.TargetSequence",
        "Sequence": [
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllLightTeam+AllEnemy"},
            {"$type": "RPG.GameCore.TargetSortByModifierValue", "ModifierName": "M_Mark", "ValueType": "Layer", "HighestFirst": true}
        ]
    });
    assert_eq!(resolve_target_type(&world, Some(&sort_spec), &ctx).first().map(String::as_str), Some("E1"));

    // Action bar order: E1 (2000) < A1 (5000) < A2 (8000)
    let adj_spec = serde_json::json!({
        "$type": "RPG.GameCore.TargetSequence",
        "Sequence": [
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            {"$type": "RPG.GameCore.TargetMapActionBarAdjoinEntityList", "ContainsSource": false, "LessMaxCount": {"FixedValue": {"Value": 1}}, "GreaterMaxCount": {"FixedValue": {"Value": 1}}}
        ]
    });
    let adj = resolve_target_type(&world, Some(&adj_spec), &ctx);
    assert_eq!(adj, vec!["E1".to_string(), "A2".to_string()]);
}

#[test]
fn test_batch2_missing_operators_semantics() {
    let mut world = BattleWorld::new();
    let mut a1 = Entity::new(EntityId(1), "A1", 100.0, 1000.0, false);
    a1.distance_remaining = 5000.0;
    a1.element = "Fire".to_string();
    let mut a2 = Entity::new(EntityId(2), "A2", 100.0, 1000.0, false);
    a2.distance_remaining = 8000.0;
    a2.element = "Ice".to_string();
    let mut a3 = Entity::new(EntityId(3), "A3", 100.0, 1000.0, false);
    a3.distance_remaining = 3000.0;
    a3.element = "Fire".to_string();
    let mut e1 = Entity::new(EntityId(4), "E1", 100.0, 1000.0, true);
    e1.distance_remaining = 2000.0;
    e1.weaknesses = vec!["Fire".to_string()];
    world.add_entity(a1);
    world.add_entity(a2);
    world.add_entity(a3);
    world.add_entity(e1);
    world
        .entity_dynamics
        .insert_str("A1", dotnet_hash("DamageCarry"), 5.0);
    world
        .entity_dynamics
        .insert_str("A2", dotnet_hash("DamageCarry"), 10.0);
    world
        .entity_dynamics
        .insert_str("A3", dotnet_hash("DamageCarry"), 5.0);
    world.sync_views();

    let mut ctx = ExecutionContext::new("A1", "TestAbility");
    ctx.skill_target_ids = vec!["E1".to_string(), "A2".to_string()];
    ctx.current_skill_type = "Blast".to_string();
    ctx.current_attack_type = "Insert".to_string();
    ctx.param_strings = vec!["ExtraTag".to_string()];

    // TargetCompute Minus / Union / Intersect
    let minus_spec = serde_json::json!({
        "$type": "RPG.GameCore.TargetCompute",
        "ComputeType": "Minus",
        "Targets": [
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllLightTeam"},
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"}
        ]
    });
    assert_eq!(
        resolve_target_type(&world, Some(&minus_spec), &ctx),
        vec!["A2".to_string(), "A3".to_string()]
    );

    let inter_spec = serde_json::json!({
        "$type": "RPG.GameCore.TargetCompute",
        "ComputeType": "Intersect",
        "Targets": [
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllLightTeam"},
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"}
        ]
    });
    assert_eq!(
        resolve_target_type(&world, Some(&inter_spec), &ctx),
        vec!["A1".to_string()]
    );

    // TargetFilterTargetType
    let flt_spec = serde_json::json!({
        "$type": "RPG.GameCore.TargetSequence",
        "Sequence": [
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllLightTeam"},
            {"$type": "RPG.GameCore.TargetFilterTargetType", "ExcludeTargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"}}
        ]
    });
    assert_eq!(
        resolve_target_type(&world, Some(&flt_spec), &ctx),
        vec!["A2".to_string(), "A3".to_string()]
    );

    // TargetSortByActionOrder
    let ao_spec = serde_json::json!({
        "$type": "RPG.GameCore.TargetSequence",
        "Sequence": [
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllLightTeam"},
            {"$type": "RPG.GameCore.TargetSortByActionOrder"}
        ]
    });
    assert_eq!(
        resolve_target_type(&world, Some(&ao_spec), &ctx),
        vec!["A3".to_string(), "A1".to_string(), "A2".to_string()]
    );

    // TargetSortSequence: AITag (clamped to 5) then WeaknessMatch (Fire) then ActionOrder (A3 < A1)
    let seq_sort_spec = serde_json::json!({
        "$type": "RPG.GameCore.TargetSequence",
        "Sequence": [
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllLightTeam"},
            {
                "$type": "RPG.GameCore.TargetSortSequence",
                "SortSequence": [
                    {"$type": "RPG.GameCore.TargetSortByAITag", "AITagKey": "DamageCarry", "HighestFirst": true, "MaxClamp": {"FixedValue": {"Value": 5}}},
                    {"$type": "RPG.GameCore.TargetSortByWeaknessMatch", "Defenders": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"}, "MatchFirst": true},
                    {"$type": "RPG.GameCore.TargetSortByActionOrder"}
                ]
            }
        ]
    });
    assert_eq!(
        resolve_target_type(&world, Some(&seq_sort_spec), &ctx),
        vec!["A3".to_string(), "A1".to_string(), "A2".to_string()]
    );

    // TargetMapSkillTarget & TargetMapSkillSubTarget
    let st_spec = serde_json::json!({
        "$type": "RPG.GameCore.TargetSequence",
        "Sequence": [
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            {"$type": "RPG.GameCore.TargetMapSkillTarget"}
        ]
    });
    assert_eq!(resolve_target_type(&world, Some(&st_spec), &ctx), vec!["E1".to_string()]);
    let sst_spec = serde_json::json!({
        "$type": "RPG.GameCore.TargetSequence",
        "Sequence": [
            {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            {"$type": "RPG.GameCore.TargetMapSkillSubTarget"}
        ]
    });
    assert_eq!(resolve_target_type(&world, Some(&sst_spec), &ctx), vec!["A2".to_string()]);

    // ByCheckInsertAction & ByCurrentSkillEffect
    assert!(eval_predicate(
        &world,
        Some(&serde_json::json!({
            "$type": "RPG.GameCore.ByCheckInsertAction",
            "ActionTypeIs": "Insert",
            "CasterIs": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "CustomTagIs": "ExtraTag",
            "Selection": "Executing"
        })),
        &ctx
    )
    .unwrap());
    assert!(eval_predicate(
        &world,
        Some(&serde_json::json!({
            "$type": "RPG.GameCore.ByCurrentSkillEffect",
            "SkillEffectList": ["Blast", "AoEAttack"]
        })),
        &ctx
    )
    .unwrap());
    assert!(!eval_predicate(
        &world,
        Some(&serde_json::json!({
            "$type": "RPG.GameCore.ByCurrentSkillEffect",
            "SkillEffectList": ["Support"]
        })),
        &ctx
    )
    .unwrap());

    // SetDynamicValueByBattleTargetID
    world
        .execute_task(
            &serde_json::json!({
                "$type": "RPG.GameCore.SetDynamicValueByBattleTargetID",
                "BattleTargetIDKey": "_BTKey"
            }),
            &mut ctx,
        )
        .unwrap();
    assert_eq!(
        world.entity_dynamics.get_str("A1", dotnet_hash("_BTKey")),
        Some(0.0)
    );
}

#[test]
fn test_batch3_missing_operators_semantics() {
    let mut world = BattleWorld::new();
    let mut a1 = Entity::new(EntityId(1), "A1", 100.0, 1000.0, false);
    a1.element = "Fire".to_string();
    let mut e1 = Entity::new(EntityId(2), "E1", 100.0, 2000.0, true);
    e1.monster_id = 1005013;
    e1.weaknesses = vec!["Fire".to_string()];
    let mut e2 = Entity::new(EntityId(3), "E2", 100.0, 1500.0, true);
    e2.monster_id = 1005013;
    world.add_entity(a1);
    world.add_entity(e1);
    world.add_entity(e2);
    world.sync_views();

    let mut ctx = ExecutionContext::new("A1", "StageAbility");
    ctx.change_reason = "CasterDead".to_string();
    ctx.damage_tags = vec!["AdditionalDamage".to_string()];

    // VersusBar lifecycle
    world
        .execute_task(&serde_json::json!({"$type": "RPG.GameCore.SetVersusBar"}), &mut ctx)
        .unwrap();
    world
        .execute_task(
            &serde_json::json!({
                "$type": "RPG.GameCore.ModifyVersusBarProperty",
                "Team": "TeamLight",
                "ModifyOp": "Add",
                "ModifyValue": {"FixedValue": {"Value": 25}}
            }),
            &mut ctx,
        )
        .unwrap();
    assert_eq!(world.versus_bar.light_progress, 75.0);
    // Lock blocks edits until IsUnlock=true
    world
        .execute_task(&serde_json::json!({"$type": "RPG.GameCore.LockVersusBar"}), &mut ctx)
        .unwrap();
    world
        .execute_task(
            &serde_json::json!({
                "$type": "RPG.GameCore.ModifyVersusBarProperty",
                "Team": "TeamLight",
                "ModifyOp": "Set",
                "ModifyValue": {"FixedValue": {"Value": 10}}
            }),
            &mut ctx,
        )
        .unwrap();
    assert_eq!(world.versus_bar.light_progress, 75.0);
    world
        .execute_task(
            &serde_json::json!({"$type": "RPG.GameCore.LockVersusBar", "IsUnlock": true}),
            &mut ctx,
        )
        .unwrap();
    world
        .execute_task(
            &serde_json::json!({
                "$type": "RPG.GameCore.SetDynamicValueByVersusBar",
                "DynamicKey": "LightProgress",
                "Team": "TeamLight"
            }),
            &mut ctx,
        )
        .unwrap();
    world
        .execute_task(
            &serde_json::json!({
                "$type": "RPG.GameCore.SetDynamicValueByVersusBar",
                "DynamicKey": "LightRatio",
                "Team": "TeamLight",
                "ValueType": "ExRatio"
            }),
            &mut ctx,
        )
        .unwrap();
    assert_eq!(
        world.entity_dynamics.get_str("A1", dotnet_hash("LightProgress")),
        Some(75.0)
    );
    assert_eq!(
        world.entity_dynamics.get_str("A1", dotnet_hash("LightRatio")),
        Some(0.75)
    );

    // MechanismBar
    world
        .execute_task(
            &serde_json::json!({"$type": "RPG.GameCore.ChangeMechanismBarValue", "ID": 4, "DeltaValue": 2}),
            &mut ctx,
        )
        .unwrap();
    assert_eq!(world.mechanism_bars.get(&4).copied(), Some(2.0));

    // SetDynamicValueByTotalHPFromMonsterID
    world
        .execute_task(
            &serde_json::json!({
                "$type": "RPG.GameCore.SetDynamicValueByTotalHPFromMonsterID",
                "DynamicKey": "SumHP",
                "MonsterID": {"FixedValue": {"Value": 1005013}}
            }),
            &mut ctx,
        )
        .unwrap();
    assert_eq!(
        world.entity_dynamics.get_str("A1", dotnet_hash("SumHP")),
        Some(3500.0)
    );

    // Predicates (run before enemies leave the stage)
    assert!(eval_predicate(
        &world,
        Some(&serde_json::json!({
            "$type": "RPG.GameCore.ByIsEnemy",
            "TargetTypeA": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "TargetTypeB": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"}
        })),
        &ctx
    )
    .unwrap());
    assert!(eval_predicate(
        &world,
        Some(&serde_json::json!({
            "$type": "RPG.GameCore.ByTargetIsStanceWeakForCurrentHit",
            "AttackerType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"}
        })),
        &ctx
    )
    .unwrap());
    assert!(eval_predicate(
        &world,
        Some(&serde_json::json!({
            "$type": "RPG.GameCore.ByCheckModifierDeathSource",
            "DeathSource": "CasterDead"
        })),
        &ctx
    )
    .unwrap());
    assert!(eval_predicate(
        &world,
        Some(&serde_json::json!({"$type": "RPG.GameCore.ByIsIndirectDamage"})),
        &ctx
    )
    .unwrap());

    // CharacterLeaveStage + TargetFetchUnstageTarget
    world
        .execute_task(
            &serde_json::json!({
                "$type": "RPG.GameCore.CharacterLeaveStage",
                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"}
            }),
            &mut ctx,
        )
        .unwrap();
    let unstaged = resolve_target_type(
        &world,
        Some(&serde_json::json!({
            "$type": "RPG.GameCore.TargetSequence",
            "Sequence": [
                {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
                {"$type": "RPG.GameCore.TargetFetchUnstageTarget", "ReasonKey": "Vanish"}
            ]
        })),
        &ctx,
    );
    assert_eq!(unstaged, vec!["E1".to_string(), "E2".to_string()]);
}

#[test]
fn test_batch4_obfuscated_operators_semantics() {
    let mut world = BattleWorld::new();
    let a1 = Entity::new(EntityId(1), "A1", 100.0, 1000.0, false);
    world.add_entity(a1);
    world.sync_views();

    // Add a modifier with life_time = 2 on A1 for IDNEFFCGFFL test
    std::sync::Arc::make_mut(&mut world.bundle)
        .load_ability_json(
            "AddElationEchoPoint",
            r#"{"Modifiers":{"MBattleEvent_Elation_ElationEchoPointBuff":{"Stacking":"Replace"}}}"#,
        )
        .unwrap();
    world.modifier_engine.add_modifier(
        &world.bundle,
        crate::vm::modifier_engine::AddModifierParams {
            owner_id: "A1",
            caster_id: "A1",
            mod_name: "MBattleEvent_Elation_ElationEchoPointBuff",
            ability_name: "AddElationEchoPoint",
            life_time: Some(2.0),
            ..Default::default()
        },
        |_| 0.0,
    );

    let mut ctx = ExecutionContext::new("A1", "AddElationEchoPoint");
    ctx.param_entity_id = Some("A1".to_string());
    ctx.damage_tags = vec!["DirtyHPDamage".to_string()];
    ctx.change_reason = "PierceCost".to_string();

    // EPJLDNFONEE
    assert!(eval_predicate(
        &world,
        Some(&serde_json::json!({
            "$type": "EPJLDNFONEE",
            "LJKFAPCKIHF": ["DirtyHPDamage"]
        })),
        &ctx
    )
    .unwrap());
    assert!(!eval_predicate(
        &world,
        Some(&serde_json::json!({
            "$type": "EPJLDNFONEE",
            "LJKFAPCKIHF": ["OtherTag"]
        })),
        &ctx
    )
    .unwrap());

    // IMNNDJAAKBC
    assert!(!eval_predicate(
        &world,
        Some(&serde_json::json!({"$type": "IMNNDJAAKBC"})),
        &ctx
    )
    .unwrap());
    world.in_elation_time = true;
    assert!(eval_predicate(
        &world,
        Some(&serde_json::json!({"$type": "IMNNDJAAKBC"})),
        &ctx
    )
    .unwrap());

    // KKGGBIEDPKJ
    assert!(eval_predicate(
        &world,
        Some(&serde_json::json!({
            "$type": "KKGGBIEDPKJ",
            "GMPGDEINODK": "PierceCost"
        })),
        &ctx
    )
    .unwrap());

    // JCBAIKOADID
    assert!(!eval_predicate(
        &world,
        Some(&serde_json::json!({"$type": "JCBAIKOADID"})),
        &ctx
    )
    .unwrap());

    // IDNEFFCGFFL (reads LifeTime of modifier into ContextTaskTemplate local_dynamics)
    world
        .execute_task(
            &serde_json::json!({
                "$type": "IDNEFFCGFFL",
                "ACBKMOPHPLE": "LifeTime",
                "AMEKHLANFKP": "ContextTaskTemplate",
                "FHLJGDGMMHK": "_FinalLifeTime",
                "HILNFHCPEAD": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ParamEntity"},
                "IFNAGLOMHBK": {"Value": "MBattleEvent_Elation_ElationEchoPointBuff"}
            }),
            &mut ctx,
        )
        .unwrap();
    assert_eq!(
        ctx.local_dynamics.get(&dotnet_hash("_FinalLifeTime")).copied(),
        Some(2.0)
    );

    // BDDPLIAEAIN (ModifyElationEchoPoint on __LEVEL__)
    world
        .execute_task(
            &serde_json::json!({
                "$type": "BDDPLIAEAIN",
                "FHLJGDGMMHK": {"Value": "ElationEchoPoint"},
                "FKCKKFALPBK": "Add",
                "KHBBNDBJAFK": {"FixedValue": {"Value": 3.0}}
            }),
            &mut ctx,
        )
        .unwrap();
    assert_eq!(
        world
            .entity_dynamics
            .get_str("__LEVEL__", dotnet_hash("ElationEchoPoint")),
        Some(3.0)
    );
}

#[test]
fn test_track_action_tags_records_include_template_only_when_enabled() {
    let mut world = BattleWorld::new();
    let mut bundle = crate::vm::ir::CompiledAbilityBundle::new();
    bundle
        .global_templates
        .insert("Test_GrandPrize".to_string(), std::sync::Arc::from([]));
    bundle
        .compiled_global_templates
        .insert("Test_GrandPrize".to_string(), std::sync::Arc::from([]));
    world.bundle = std::sync::Arc::new(bundle);

    let mut ctx = ExecutionContext::new("UnitA".to_string(), "Ab".to_string());
    let task = serde_json::json!({
        "$type": "RPG.GameCore.IncludeTaskListTemplate",
        "Name": "Test_GrandPrize"
    });

    // Disabled by default -> zero tags recorded.
    assert!(!world.track_action_tags);
    world.execute_task(&task, &mut ctx).unwrap();
    assert!(world.action_template_tags.is_empty());

    // Enabled -> template name captured without duplicates.
    world.track_action_tags = true;
    world.execute_task(&task, &mut ctx).unwrap();
    world.execute_task(&task, &mut ctx).unwrap();
    assert_eq!(world.action_template_tags, vec!["Test_GrandPrize".to_string()]);
}
