//! Automated Rotation Legality Auditor (`hsr_kernel::audit`).
//!
//! Validates a completed `TurnSimulator` trajectory (`sim.turn_log`) against official
//! skill metadata and combat invariants so searched rotations cannot silently exploit
//! missing kit restrictions:
//! - Negative SP (`sp_after < 0`)
//! - Self-targeting on `FriendSelect` skills with `AvoidSelf = true`
//! - Targeting memosprites on `FriendSelect` skills with `AllowFriendServant = "Forbidden"`
//! - Targeting enemy/non-existent units on `FriendSelect` skills
//! - Empty player ability name on `Basic`/`Skill`/`Ultimate`
//! - Informational notices for `0.00 AV` bursts and same-AV repeated primary actions

use crate::simulator::TurnSimulator;
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuditSeverity {
    Error,
    Warning,
    Notice,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditIssue {
    pub severity: AuditSeverity,
    pub code: String,
    pub av: f64,
    pub wave: i32,
    pub actor: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditReport {
    pub passed: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub notice_count: usize,
    pub issues: Vec<AuditIssue>,
}

fn infer_skill_key_for_action<'a>(
    sim: &'a TurnSimulator,
    actor: &str,
    action_kind: &str,
    ability_name: &str,
) -> Option<&'a str> {
    let ss = sim.skill_sets.get(actor)?;
    if !ability_name.is_empty() {
        for (k, ab) in &ss.skill_abilities_by_key {
            if ab == ability_name {
                return Some(k.as_str());
            }
        }
    }
    match action_kind {
        "Basic" => Some("Skill01"),
        "Skill" => Some("Skill02"),
        "Ultimate" => Some("Skill03"),
        _ => None,
    }
}

/// Run legality & sanity audits over `sim.turn_log`.
pub fn audit_turn_log(sim: &TurnSimulator) -> AuditReport {
    let mut issues: Vec<AuditIssue> = Vec::new();
    let mut enemy_names: FxHashSet<&str> = FxHashSet::default();
    let mut servant_names: FxHashSet<&str> = FxHashSet::default();
    let mut player_avatars: FxHashSet<&str> = FxHashSet::default();

    for e in &sim.world.entities {
        if e.is_enemy {
            enemy_names.insert(e.name.as_str());
        } else if e.is_memosprite {
            servant_names.insert(e.name.as_str());
        } else if !e.is_countdown && !e.is_battle_event && !e.is_stage_controller {
            player_avatars.insert(e.name.as_str());
        }
    }

    // Track same-AV primary actions per actor in chronological order: (wave, av_centi, actor) -> (count, last_ability)
    let mut same_av_primary: std::collections::BTreeMap<(i32, i64, String), (usize, String)> =
        std::collections::BTreeMap::new();
    let mut zero_av_ults: Vec<(String, f64, i32)> = Vec::new();

    for ev in &sim.turn_log {
        let is_player_avatar = player_avatars.contains(ev.actor_name.as_str());
        if !is_player_avatar {
            continue;
        }

        // 1. SP underflow check
        if ev.sp_after < 0 {
            issues.push(AuditIssue {
                severity: AuditSeverity::Error,
                code: "SP_UNDERFLOW".to_string(),
                av: ev.av,
                wave: ev.wave,
                actor: ev.actor_name.clone(),
                message: format!(
                    "{} 释放 {} 后战技点为负 ({})",
                    ev.actor_name, ev.ability_name, ev.sp_after
                ),
            });
        }

        // 2. Empty ability check on primary actions
        let is_primary = matches!(ev.action_kind.as_str(), "Basic" | "Skill" | "Ultimate");
        if is_primary && ev.ability_name.trim().is_empty() {
            issues.push(AuditIssue {
                severity: AuditSeverity::Warning,
                code: "EMPTY_ABILITY".to_string(),
                av: ev.av,
                wave: ev.wave,
                actor: ev.actor_name.clone(),
                message: format!("{} 的 {} 动作为空技能名", ev.actor_name, ev.action_kind),
            });
        }

        // 3. Official FriendSelect TargetInfo checks (AvoidSelf / AllowFriendServant / ally-only)
        if is_primary {
            if let Some(sk_key) =
                infer_skill_key_for_action(sim, &ev.actor_name, &ev.action_kind, &ev.ability_name)
            {
                if let Some(t_info) = sim
                    .skill_sets
                    .get(&ev.actor_name)
                    .and_then(|s| s.skill_target_infos.get(sk_key))
                {
                    if t_info.get("TargetType").and_then(Value::as_str) == Some("FriendSelect") {
                        let avoid_self = t_info
                            .get("AvoidSelf")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let forbid_sv = t_info
                            .get("AllowFriendServant")
                            .and_then(Value::as_str)
                            == Some("Forbidden");
                        for tgt in &ev.targets {
                            if avoid_self && tgt == &ev.actor_name {
                                issues.push(AuditIssue {
                                    severity: AuditSeverity::Error,
                                    code: "ILLEGAL_SELF_TARGET".to_string(),
                                    av: ev.av,
                                    wave: ev.wave,
                                    actor: ev.actor_name.clone(),
                                    message: format!(
                                        "{} 的 {}({sk_key}) 禁止指向自身 (AvoidSelf=true)",
                                        ev.actor_name, ev.action_kind
                                    ),
                                });
                            }
                            if forbid_sv && servant_names.contains(tgt.as_str()) {
                                issues.push(AuditIssue {
                                    severity: AuditSeverity::Error,
                                    code: "ILLEGAL_SERVANT_TARGET".to_string(),
                                    av: ev.av,
                                    wave: ev.wave,
                                    actor: ev.actor_name.clone(),
                                    message: format!(
                                        "{} 的 {}({sk_key}) 禁止指向忆灵 {tgt}",
                                        ev.actor_name, ev.action_kind
                                    ),
                                });
                            }
                            if enemy_names.contains(tgt.as_str()) {
                                issues.push(AuditIssue {
                                    severity: AuditSeverity::Error,
                                    code: "FRIEND_SELECT_ENEMY".to_string(),
                                    av: ev.av,
                                    wave: ev.wave,
                                    actor: ev.actor_name.clone(),
                                    message: format!(
                                        "{} 的友方单选技能 {}({sk_key}) 错误指向敌方 {tgt}",
                                        ev.actor_name, ev.action_kind
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }

        // 4. Notice: 0.00 AV Ultimates (worth verifying opening technique/energy in-game)
        if ev.action_kind == "Ultimate" && ev.av <= 0.001 && ev.wave == 1 {
            zero_av_ults.push((ev.actor_name.clone(), ev.av, ev.wave));
        }

        // 5. Notice: Same-AV repeated primary Skill/Basic (excluding Skill21 micro-steps and Skill11 Elation Time auto-triggers)
        if matches!(ev.action_kind.as_str(), "Skill" | "Basic")
            && !ev.ability_name.contains("Skill21")
            && !ev.ability_name.contains("Skill11")
        {
            let key = (ev.wave, (ev.av * 100.0).round() as i64, ev.actor_name.clone());
            let entry = same_av_primary
                .entry(key)
                .or_insert_with(|| (0, ev.ability_name.clone()));
            entry.0 += 1;
            entry.1 = ev.ability_name.clone();
        }
    }

    if !zero_av_ults.is_empty() {
        let names: Vec<String> = zero_av_ults.iter().map(|(a, _, _)| a.clone()).collect();
        issues.push(AuditIssue {
            severity: AuditSeverity::Notice,
            code: "ZERO_AV_ULT".to_string(),
            av: 0.0,
            wave: 1,
            actor: names.join("+"),
            message: format!(
                "0.00 AV 开局立即施放大招 ({})，实机请核对秘技/充能进战条件",
                names.join(", ")
            ),
        });
    }

    for ((wave, av_c, actor), (cnt, ab)) in same_av_primary {
        if cnt >= 2 {
            issues.push(AuditIssue {
                severity: AuditSeverity::Notice,
                code: "SAME_AV_MULTI_ACTION".to_string(),
                av: (av_c as f64) / 100.0,
                wave,
                actor: actor.clone(),
                message: format!(
                    "{} 在 W{} AV={:.2} 同动连出 {} 次 ({})，请确认拉条/再动机制",
                    actor,
                    wave,
                    (av_c as f64) / 100.0,
                    cnt,
                    ab
                ),
            });
        }
    }

    let error_count = issues
        .iter()
        .filter(|i| i.severity == AuditSeverity::Error)
        .count();
    let warning_count = issues
        .iter()
        .filter(|i| i.severity == AuditSeverity::Warning)
        .count();
    let notice_count = issues
        .iter()
        .filter(|i| i.severity == AuditSeverity::Notice)
        .count();

    AuditReport {
        passed: error_count == 0,
        error_count,
        warning_count,
        notice_count,
        issues,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{Entity, EntityId};
    use crate::simulator::{ActorSkillSet, TurnEventRecord};

    #[test]
    fn test_audit_detects_illegal_self_target_and_sp_underflow() {
        let mut sim = TurnSimulator::new();
        let mut sup = Entity::new(EntityId(1), "SupportA", 120.0, 3000.0, false);
        sup.is_enemy = false;
        sim.world.add_entity(sup);

        let mut ss = ActorSkillSet::default();
        ss.skill_abilities_by_key
            .insert("Skill02".to_string(), "SupportA_Skill02".to_string());
        ss.skill_target_infos.insert(
            "Skill02".to_string(),
            serde_json::json!({
                "TargetType": "FriendSelect",
                "AvoidSelf": true
            }),
        );
        sim.skill_sets.insert("SupportA".to_string(), ss);

        sim.turn_log.push(TurnEventRecord {
            turn_id: 1,
            action_seq: 1,
            av: 10.0,
            cycle: 0,
            wave: 1,
            actor_name: "SupportA".to_string(),
            action_kind: "Skill".to_string(),
            ability_name: "SupportA_Skill02".to_string(),
            sp_after: -1,
            damage_dealt: 0.0,
            targets: vec!["SupportA".to_string()],
            action_tags: Vec::new(),
            dmg_log_start: 0,
            dmg_log_end: 0,
        });

        let report = audit_turn_log(&sim);
        assert!(!report.passed);
        assert_eq!(report.error_count, 2);
        assert!(report.issues.iter().any(|i| i.code == "SP_UNDERFLOW"));
        assert!(report.issues.iter().any(|i| i.code == "ILLEGAL_SELF_TARGET"));
    }
}
