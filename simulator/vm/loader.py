"""官方 TurnBasedGameData 配置编译器与数值表加载器 (GameData Loader)。

职责：
1. 读取 `/tmp/tbgd/ExcelOutput/` 核心战斗数值表：
   - `AvatarConfig` / `AvatarSkillConfig` / `AvatarSkillTreeConfig` / `AvatarRankConfig`
   - `AvatarServantConfig` / `AvatarServantSkillConfig`
   - `EquipmentConfig` / `EquipmentSkillConfig`
   - `RelicSetConfig` / `RelicSetSkillConfig`
   - `MonsterConfig` / `MonsterSkillConfig`
2. 按 `ReadInfo` 自动解析角色、忆灵、光锥、遗器在任意等级/星魂/叠影下的全部 `DynamicValues` 浮点表；
3. 按需加载并索引 `ConfigCharacter`、`ConfigAbility`、`ConfigGlobalModifier`、`ConfigGlobalTaskListTemplate`，
   并在加载期安全裁剪纯表现层节点（Camera / Anim / Effect / Audio / ClientOnly）。
"""
from __future__ import annotations

import hashlib
import json
import os
import pickle
from dataclasses import dataclass, field
from typing import Any, Dict, FrozenSet, List, Mapping, Optional, Sequence, Set, Tuple

from .expr import dotnet_hash

_REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
_REPO_TBGD_ROOT = os.path.join(_REPO_ROOT, "data", "TurnBasedGameData")
DEFAULT_TBGD_ROOT = (
    _REPO_TBGD_ROOT
    if os.path.isdir(os.path.join(_REPO_TBGD_ROOT, "ExcelOutput"))
    else "/tmp/tbgd"
)

_ABILITY_INDEX_CACHE_VERSION = 5
_ABILITY_INDEX_MEM_CACHE: Dict[Tuple[Any, ...], Dict[str, Any]] = {}

# 上游 TurnBasedGameData JSON 导出器未包含 DynamicValues.Floats 中 ClientOnly 常量初始值；
# 仅对参与伤害/削韧分段（MaxLoopCount / HitSplitRatio）的缺失条目补齐实机精确段数。
_CLIENT_ONLY_ABILITY_DYNAMIC_FLOAT_DEFAULTS: Dict[int, float] = {
    1681150302: 5.0,
}

# 上游 TurnBasedGameData JSON 导出器未包含部分 Ability DynamicValues.Floats (ReadInfo.Type == "None") 的默认常量初值：
# -2014921304: 固定循环段数 5（Avatar_Moze_00_Insert_Phase01 / Rank06Extra 5*0.08 + 0.60 = 1.00，Feixiao BEAbility 等）
_ABILITY_NONE_DYNAMIC_FLOAT_DEFAULTS: Dict[int, float] = {
    -2014921304: 5.0,
}

# 上游 TurnBasedGameData JSON 导出器未包含部分 GlobalModifier DynamicValues.Floats (ReadInfo.Type == "None") 的默认常量初值：
# -905709724: MCommon_CTRL_Frozen 的解冻延后倍率 (0.5，与 MCommon_Element_Frozen 字面量 0.5 一致)
MODIFIER_DYNAMIC_FLOAT_DEFAULTS: Dict[int, float] = {
    -905709724: 0.5,
}

# 关卡/怪物纯表现、镜头、音效与元评分节点（供 stage_prunable_types 与 PRUNABLE_PRESENTATION_TYPES 复用唯一真源）
STAGE_PRUNABLE_ANIM_CAMERA_AUDIO_TYPES: Set[str] = {
    "RPG.GameCore.AnimSetParameter",
    "RPG.GameCore.CharacterReactionAnimConfig",
    "RPG.GameCore.LevelAudioState",
    "RPG.GameCore.MakeCharacterHUDVisible",
    "RPG.GameCore.ModifyDefaultTeamFormation",
    "RPG.GameCore.MoveToTargetList",
    "RPG.GameCore.ResetHeadLookAt",
    "RPG.GameCore.SetEffectAnimatorTrigger",
    "RPG.GameCore.SetSimulationSpeedEnable",
    "RPG.GameCore.SetTeamRootOffset",
    "RPG.GameCore.ShowAttackTime",
    "RPG.GameCore.TeamAction",  # 敌方集火/指挥连线 UI 指示（无战斗数值副作用）
    "RPG.GameCore.ShowBattleAlert",
    "RPG.GameCore.ShowBattleEventButton",
    "RPG.GameCore.ShowBossInfoBar",
    "RPG.GameCore.ShowSkillTextDialog",
    "RPG.GameCore.SkillExecutionStart",
    "RPG.GameCore.SetCharacterShowSummonUI",
    "RPG.GameCore.ShowBattleVersusBarCountDownEffect",
    "RPG.GameCore.SetCountDownWarning",
    "RPG.GameCore.AddChallengeBossInfoPanelState",
    "RPG.GameCore.RemoveChallengeBossInfoPanelState",
    "RPG.GameCore.OverrideEntityModifierPhaseCamera",
    "RPG.GameCore.PlayScreenTransfer",
    "RPG.GameCore.WaitAbilityStartTimeStamp",
    "RPG.GameCore.SetMonsterNameBoardMaxBuffCount",
    "RPG.GameCore.SetModifierOverrideNameForStatus",
    "RPG.GameCore.ReleaseCharacterHUDVisibleControl",
    "RPG.GameCore.AddTargetStancePreshowConfig",
    "RPG.GameCore.SwitchChallengeBossInfoPanelState",
    "RPG.GameCore.HideMonsterSkillInViewMode",
    "OPBLGCPAKKI",  # 怪物根节点/Origin位置视觉绑定（纯表现）
    "BJILOCGMKOO",  # 怪物演出动画/姿态复位（Monster_W5_JK_00_PowerOut 与 TriggerAnimState Idle 成对，纯表现）
    "OAKAGIALIDL",  # 怪物机制 UI 标题/描述弹窗提示（如 贪嗜的原欲，纯表现）
    "RPG.GameCore.ChangeSkillUIDisplay",  # BattleEvent 技能按钮图标/标签 UI 切换（纯表现）
    "RPG.GameCore.ChangeAnimEventConfig",  # 动画事件配置覆盖（纯表现）
    "RPG.GameCore.SetBaseHitStateSpeed",  # 受击动画播放速率（纯表现）
    "RPG.GameCore.SetBattleUIPauseEnvironmentInfo",  # 战斗暂停面板环境说明文本（纯表现）
    "RPG.GameCore.SetOverrideColliderCamera",  # 碰撞体视角镜头覆盖（纯表现）
    "EONGCCMIMIJ",  # 3D 骨骼节点旋转绑定（如 Main/Root_M/Face_JNT，纯表现）
    "EKGKJDKMOHD",  # 战斗通用提示条弹窗（BattleCommonlHint.prefab，纯表现）
    "IFHFADIDGGD",  # 贪欢的神颅二阶段轮盘 UI 表现节点（PAPLHBDJLMM / EKGDOELGLFK，纯表现）
    "KBFMLFJCDEI",  # 贪欢的神颅二阶段预估掉血 UI 预览节点（PPFJEOOPFMM / FBDCAKFILLA，纯 UI 表现）
}

STAGE_PRUNABLE_META_SCORING_TYPES: Set[str] = {
    "RPG.GameCore.CreateBattleTarget",
    "RPG.GameCore.NotifyFeverTimeInfoChange",
    "RPG.GameCore.NotifyVersusBarQuestChange",
    "RPG.GameCore.SetBattleAchievement",
    "RPG.GameCore.SetBattleScoringItem",
    "RPG.GameCore.SetBattleTargetProgress",
    "RPG.GameCore.ShowEvolveBuildGearSelectInBattle",
    "RPG.GameCore.ToggleSpecialSkillMark",
}

_CORE_PRUNABLE_PRESENTATION_TYPES: Set[str] = {
    "RPG.GameCore.VCameraConfigChange",
    "RPG.GameCore.VCameraNoiseChange",
    "RPG.GameCore.WaitAnimState",
    "RPG.GameCore.WaitAnimEvent",
    "RPG.GameCore.TriggerAnimState",
    "RPG.GameCore.TriggerAnimStateWithCallback",
    "RPG.GameCore.TriggerEffect",
    "RPG.GameCore.TriggerEffectList",
    "RPG.GameCore.RemoveEffect",
    "RPG.GameCore.HideModifierEffect",
    "RPG.GameCore.FindClosestAttachPoint",
    "RPG.GameCore.SetEntityVisible",
    "RPG.GameCore.RadialBlurEffect",
    "RPG.GameCore.RadialBlurCurveEffect",
    "RPG.GameCore.ShowUIPage",
    "RPG.GameCore.ShowUI",
    "RPG.GameCore.SetActionBarItemAnimatorTrigger",
    "RPG.GameCore.GlobalTimeSlow",
    "RPG.GameCore.SetComfortZoneWidthOverride",
    "RPG.GameCore.SetCustomLocationConfig",
    "RPG.GameCore.SetEntityArtRotation",
    "RPG.GameCore.RetargetPerSequence",
    "RPG.GameCore.TriggerSound",
    "RPG.GameCore.TriggerSoundInAnim",
    "RPG.GameCore.LevelAudioSwitch",
    "RPG.GameCore.BattleAudioSwitch",
    "RPG.GameCore.CharacterPlayVO",
    "RPG.GameCore.SetCharacterEffect",
    "RPG.GameCore.LookAt",
    "RPG.GameCore.HeadLookAt",
    "RPG.GameCore.PlayTimeline",
    "RPG.GameCore.WaitTimelineFinish",
    "RPG.GameCore.StopTimeline",
    "RPG.GameCore.SetCamera",
    "RPG.GameCore.ShakeCamera",
    "RPG.GameCore.SetCloseupShot",
    "RPG.GameCore.HideUI",
    "RPG.GameCore.SetHUDVisible",
    "RPG.GameCore.ShowBattleUI",
    "RPG.GameCore.ChangeCharacterUIDisplay",
    "RPG.GameCore.TriggerUINotify",
    "RPG.GameCore.TriggerEnergyBarEffect",
    "RPG.GameCore.ShowBonusUIEffect",
    "RPG.GameCore.SkipPopupUIOffset",
    "RPG.GameCore.SetHeadButtonEff",
    "RPG.GameCore.ShowBattleSkillEnhanced",
    "RPG.GameCore.StackSkillDesc",
    "RPG.GameCore.ToggleSkillPreShow",
    "RPG.GameCore.PlayVideo",
    "RPG.GameCore.WaitSecond",
    "FFMONJGCKDI",  # 客户端等待时间片（与 WaitSecond 成对出现的纯表现延时）
    "RPG.GameCore.WaitFor",
    "RPG.GameCore.WaitSkillPerformAbilityFinish",
    "RPG.GameCore.MoveTeam",
    "RPG.GameCore.MoveToTargetPosition",
    "RPG.GameCore.SetEntityPosition",
    "RPG.GameCore.SetStanceHintEffect",
    "RPG.GameCore.SetHpBreakHint",
    "RPG.GameCore.HideLevelStage",
    "RPG.GameCore.ScaleCharacterModel",
    "RPG.GameCore.SetAttachmentScale",
    "RPG.GameCore.SetAttachmentVisibility",
    "RPG.GameCore.AlignTargetToTeamCenter",
    "RPG.GameCore.SyncCharLightAndCameraDir",
    "RPG.GameCore.SetTeamFormation",
    "RPG.GameCore.SetSkillTargetFormationByPos",
    "RPG.GameCore.SetCharacterAnimFollow",
    "RPG.GameCore.SetCharacterVisibilityFollow",
    "RPG.GameCore.SetCharacterCustomTeamFormation",
    "RPG.GameCore.ResetCharacterCustomTeamFormation",
    "RPG.GameCore.SetEntityForbidCameraDither",
    "RPG.GameCore.BlockCameraDitherUpdate",
    "RPG.GameCore.EnableHugeMonsterHalfDither",
    "RPG.GameCore.SwitchBattleArea",
    "RPG.GameCore.SetCharacterPartsVisibility",
    "RPG.GameCore.CharacterReplaceAnimatorController",
    "RPG.GameCore.GlobalMainIntensityEffect",
    "RPG.GameCore.SetBattleBGMState",
    "RPG.GameCore.ResetBattleBGMToStage",
    "RPG.GameCore.TargetTimeSlow",
    "RPG.GameCore.ClearEntityFollowAttachPoint",
    "RPG.GameCore.HideEntityForCurrentCamera",
    "RPG.GameCore.DebugLog",
    "RPG.GameCore.StopAim",
    "RPG.GameCore.TryStartConnectUltraSkillFrameCapture",
    "RPG.GameCore.ChangeActionEntityToObserveState",
    "RPG.GameCore.RevertActionEntityToObserveState",
    "RPG.GameCore.SetEntityFollowAttachPoint",
    "RPG.GameCore.SetCharacterScaleFollow",
    "RPG.GameCore.HideCharacterFilteredEffect",
    "RPG.GameCore.HideEntityInActionBarByDelay",
    "RPG.GameCore.AddBuffPerform",
    "RPG.GameCore.ModifierAttachEffect",
    "RPG.GameCore.ModifierOverrideOnHitEffect",
    "RPG.GameCore.ShowEntityFloatMessage",
    "RPG.GameCore.SkillPerformFinish",
    "RPG.GameCore.ShowActionBarEffect",
    "RPG.GameCore.TriggerUITopEffect",
    "RPG.GameCore.SetEnergyBarState",
    "RPG.GameCore.SetSummonerEnergyBarState",
    "RPG.GameCore.SetTargetAlwaysAutoBattle",
    "RPG.GameCore.SetTargetTeamLocation",
    "RPG.GameCore.SetTriggeredFormationAssetAutoCenter",
    "RPG.GameCore.PreloadBattleEventByID",
    "RPG.GameCore.CharacterChangeModel",
    "RPG.GameCore.ChangeCharacterConfigParam",
    "RPG.GameCore.ChangeMonsterHeadIcon",
    "RPG.GameCore.ChangeTargetModifierEffectState",
    "RPG.GameCore.HalfBoomerangProjectileData",
    "RPG.GameCore.MonsterEnergyBarTutorialConfig",
    "RPG.GameCore.BossInfoBarCustomizedTutorialConfig",
    "RPG.GameCore.OverrideSelectDarkTeamEntityCamera",
    "RPG.GameCore.OverrideSkillReadyCamera",
    "RPG.GameCore.SetEffectAnimatorParameter",
    "RPG.GameCore.SetBossPluralityHP",
    "RPG.GameCore.RefreshChangePhaseUI",
    "RPG.GameCore.StackStatusDesc",
    "RPG.GameCore.LinearProjectileData",
    "RPG.GameCore.ToggleUITop",
    "RPG.GameCore.OverrideMonsterRankScore",
    "RPG.GameCore.SetCharacterVisibleInViewMode",
    "RPG.GameCore.SetLocalOffsetAsMoveTarget",
    "RPG.GameCore.TutorialTaskUnlock",
    "RPG.GameCore.AudioSetRTPCValueByRatio",
    "RPG.GameCore.DisableHeadLookAtOverride",
    "RPG.GameCore.SetCharacterAlwaysIdleState",
    "RPG.GameCore.SetCharacterAtlasFaceEmotion",
    "RPG.GameCore.SetEntityForceVisible",
    "RPG.GameCore.ShowBattleScreenEffect",
    "RPG.GameCore.StartAim",
    "RPG.GameCore.SetTargetAssetPreloadState",
    "RPG.GameCore.SetComponentAssetLoadState",
    "RPG.GameCore.SetTargetCustomAssetPreloadState",
    "RPG.GameCore.AddGlobalDynamicOffset",
    "RPG.GameCore.AddGlobalDynamicOffsetIgnoreEntity",
    "RPG.GameCore.CharacterDisableLookAt",
    "RPG.GameCore.ClearEntityDamageText",
    "RPG.GameCore.ClearTargetTimeSlow",
    "RPG.GameCore.DisableCharacterVO",
    "RPG.GameCore.EnableSpecificModifierSpecialMark",
    "RPG.GameCore.FrameCaptureIfNeed",
    "RPG.GameCore.HideFieldEffect",
    "RPG.GameCore.ReleaseEnvProfile",
    "RPG.GameCore.RemoveGlobalTimeSlow",
    "RPG.GameCore.SetMonsterHUDVisibleType",
    "RPG.GameCore.MappingAttachPoint",
    "RPG.GameCore.SetColliderCenterFollowAttachPoint",
    "RPG.GameCore.SetFaceDirectionLocked",
    "RPG.GameCore.AbortModifierPhasePerform",
    "ACNFHAKPMIK",  # 纯镜头/白名单特效表现节点 (W5_AsatPramad_00_Skill08)
    "RPG.GameCore.SetBattleUIPanelState",
    "RPG.GameCore.SetEffectAnimatorState",
    "RPG.GameCore.SetEffectProgress",
    "CNLIMBPHJNP",  # 欢愉/花火UI计数提示同步（非战斗数值）
    "RPG.GameCore.SetSkillButtonAdditionalStatus",
    "RPG.GameCore.SetViewModeEnabled",
    "RPG.GameCore.ShowAvatarHUDSpecialEffect",
    "RPG.GameCore.ShowBattleAvatarPanel",
    "RPG.GameCore.ShowExpandElationItem",
    "RPG.GameCore.ShowFrameCaptureUI",
    "RPG.GameCore.TransitEnvProfile",
    "RPG.GameCore.LockBattleOperation",
    "RPG.GameCore.CreateAttachPoint",
    "RPG.GameCore.EnableEmotion",
    "RPG.GameCore.ModifierDetachEffect",
    "RPG.GameCore.ReplaceFrameCaptureUIByCondition",
    "RPG.GameCore.ShowBattleQTEUI",
    "RPG.GameCore.StartBattleQTE",
    "RPG.GameCore.SkipTriggerSound",
    "EJPOBFLDHIA",
    "LODGEMFGOHI",
    "AKNGLJOKHJN",
    "DGLBGFADHII",
    "OHPBLENCFAK",
    "LIGMIDILOAE",
    "GCACHGBMAKD",
    "MMBPCMGMMIH",
    "CAJDCGPFPBA",
    "MFHGBPDJJPE",
    "CGHBOOLNOOJ",
    "LLFEHBKEFDM",
    "MJAPKPPJNLF",
    "FCCIDFIMONC",
    "PHJFJAOILHD",
    "AIGHNCCAJPL",  # 自动战斗 AI 技能优先级覆写（BPSkillPriority 等，无战斗数值副作用）
    "AGPCKNGHOAH",  # 自动战斗 AI 技能优先级覆写移除（与 AIGHNCCAJPL 成对，无战斗数值副作用）
    "CLMMOEFOCNP",  # 纯 UI 提示状态切换（Skill11_Hint 等，无战斗数值副作用）
    "RPG.GameCore.SaveModelWhenDead",  # 死亡时保留模型表现（纯客户端视觉，无战斗数值副作用）
    "RPG.GameCore.HideSkillDisplayInfo",  # 隐藏技能展示信息（纯 UI 表现，无战斗数值副作用）
    "RPG.GameCore.PlayMonsterHPBarTween",  # 怪物血条渐变动画（纯 UI 表现，无战斗数值副作用）
    "RPG.GameCore.RPGColorGradingCurveEffect",
    "RPG.GameCore.MoveStageOnTargetForward",
    "RPG.GameCore.PlayCrossHairPreviewFadeIn",
    "RPG.GameCore.SetUltraSkillAssetPreload",
    "RPG.GameCore.SetTargetCrossHairVisible",
    "RPG.GameCore.SetDynamicAttachPointEffectAdaptionConfig",
    "RPG.GameCore.SetTargetDamageTextVisible",
    "RPG.GameCore.CameraFollowEntityTimeScale",
    "RPG.GameCore.SetCameraRootFollow",
    "RPG.GameCore.WaitFrame",
    "RPG.GameCore.WaitFrameForBattleServer",
    "RPG.GameCore.SetPhainonChargePointPreshow",
    "RPG.GameCore.SetPhainonChargePoint",
    "RPG.GameCore.SetDeathDragonLinjian",
    "RPG.GameCore.SetDeathDragonSkillButtonState",
    "RPG.GameCore.PauseEntityFollowAttach",
    "RPG.GameCore.EnableFieldEffectSoftZOffset",
    "RPG.GameCore.ModifyCharacterOutlineTargetRender",
    "RPG.GameCore.ShowUltraSkillAlternative",
    "RPG.GameCore.StopEffectFollow",
    "RPG.GameCore.SetModifierEffectVisible",
    "RPG.GameCore.TriggerAdditiveAnimState",
    "RPG.GameCore.TeamLookAt",
    "RPG.GameCore.WriteCustomValueToStatistic",
    "RPG.GameCore.SetNoShadowCaster",
    "RPG.GameCore.SetTargetEntityFadeWithAnim",
    "RPG.GameCore.SetGlobalShaderProperty",
    "RPG.GameCore.SetExcludeInMultiCharacterFormation",
    "RPG.GameCore.ShowSkillReadyCamera",
    "RPG.GameCore.SetLayerWeight",
    "RPG.GameCore.BattlePlayVideo",
    "RPG.GameCore.TriggerUINotifyWithTarget",
    "RPG.GameCore.SetEffectFrameCaptureMatTex",
    "RPG.GameCore.SetShenJunActionBar",
    "RPG.GameCore.LockAnimatorSpeed",
    "RPG.GameCore.RefreshWeaknessUI",
    "EJLHBEGHAME",  # VFX/镜头 HitBox（纯表现）
    "OEPOKOJHKEL",  # OrbitAgent 视觉轨道参数（纯表现）
    "BHJLLBNDCLL",  # OrbitAgent 视觉轨道绑定（纯表现）
    "MABKFJCEPFH",  # OrbitAgent 视觉轨道开关（纯表现）
    "KLJDOJPBEJC",  # MirrorTransitionCurve 镜头曲线（纯表现）
    "LMHLABELCDJ",  # 昔涟特殊形态/忆灵 UI 与角色展示状态切换（纯表现）
    "LAPKGFCDPCD",  # 昔涟/忆灵镜头场景切换，与 FCCIDFIMONC 成对（纯表现）
    "LDJMFMBBDFK",  # 昔涟镜面特效组绑定（Cyrene_TeamDark_Mirror*，纯表现）
    "LHOKPKHEBIK",  # 昔涟镜面特效 3D 位移/缩放配置（纯表现）
}

# ---------------------------------------------------------------------------
# Milestone 1C：经官方 JSON 结构证据定性为「纯表现 / 非战斗实体 / AI 偏好」的节点。
# 每条均附定性依据，避免以“看起来像表现层”为由静默丢弃 AST 语义。
# ---------------------------------------------------------------------------
MILESTONE_1C_PRESENTATION_TYPES: Set[str] = {
    # --- 1C 五项机械占位中经结构证据判定为非战斗数值的三项（StackCrazyAIBehavior 已转正为真实执行器） ---
    # 仅携带 PhaseAnimConfig（StandBy / Hit / HitH / ModifierBehaviorVisuals）模型动画集；
    # 机械阶段切换由已实现且已注册的 RPG.GameCore.SetMonsterPhase 承担，二者在官方配置中并存。
    "RPG.GameCore.CharacterChangePhase",
    # 怪物能量条 UI 状态：IconPath / PrefabPath / 颜色 / 点数样式 / ClickConfig；
    # 全仓 ConfigAbility 中不存在任何 By* 谓词读取能量条状态，且与已裁剪的
    # SetEnergyBarState / SetSummonerEnergyBarState 为同族节点。
    "RPG.GameCore.SetMonsterEnergyBarState",
    "RPG.GameCore.SetMonsterHitCountEnergyBarState",
    # 活动/侍者伙伴：ConfigPath 指向 CharacterConfig / ServantConfig，
    # 其 AbilityList / SkillAbilityList 均为空且无任何战斗属性与技能逻辑（如 Avatar_Svarog_00_Config
    # 仅保留空壳 SkillList 槽位）；全仓 TargetFetchPartner 消费点仅为 SetCharacterAnimFollow / TriggerAnimState。
    "RPG.GameCore.SummonPartner",
    # --- 怪物/角色模型、特效、材质、IK 与镜头表现 ---
    "RPG.GameCore.ClearActionBarHighlightEntity",  # 行动条高亮实体清理（纯 UI）
    "RPG.GameCore.HighlightEntityActionBar",  # 行动条高亮实体添加（纯 UI）
    "RPG.GameCore.SetCharacterEffectMaterialBlock",  # 角色特效材质块开关（纯表现）
    "RPG.GameCore.SetCharacterMaterialEffectEnable",  # 角色材质特效开关（纯表现）
    "RPG.GameCore.SetCharacterShaderSpeedEnable",  # 角色着色器速度开关（纯表现）
    "RPG.GameCore.HideEffectByCharacterType",  # 按角色类型隐藏特效（纯表现）
    "RPG.GameCore.SetEffectAnimSpeed",  # 特效动画速率（纯表现）
    "RPG.GameCore.SetAttachEffectTimeSlow",  # 挂点特效时间减速（纯表现）
    "RPG.GameCore.StartEffectAim",  # 特效瞄准表现（纯表现）
    "RPG.GameCore.AvatarIntensityEffect",  # 角色泛光强度（纯表现）
    "RPG.GameCore.SyncMonsterLightByCameraDir",  # 怪物灯光随镜头方向同步（纯表现）
    "RPG.GameCore.AutoMappingAttachPoint",  # 挂点自动映射（纯表现）
    "RPG.GameCore.DecoupleParentTransform",  # 父子变换解绑（纯表现）
    "RPG.GameCore.SwitchOverrideController",  # 动画控制器覆写切换（纯表现）
    "RPG.GameCore.UpdateMonsterFootIKMode",  # 怪物脚部 IK 模式（纯表现）
    "RPG.GameCore.SetTargetAnimSpeedScale",  # 目标动画速率缩放（纯表现）
    "RPG.GameCore.TriggerModelShake",  # 模型抖动（纯表现）
    "RPG.GameCore.TriggerAutoLayoutTransferPerform",  # 自动布局/镜头转移演出（纯表现）
    "RPG.GameCore.LensDistortionCurveEffect",  # 镜头畸变后处理（纯表现）
    "RPG.GameCore.SetMonsterViewPhase",  # 怪物图鉴/观察视角阶段（纯表现）
    # --- 战斗 HUD / 弹窗 / 提示 / 音频 ---
    "RPG.GameCore.ShowSkillCutIn",  # 技能 CutIn 演出（纯表现）
    "RPG.GameCore.SwitchBossHeadEffType",  # Boss 头顶特效类型（纯 UI）
    "RPG.GameCore.SetBattleItemProgressInfo",  # 战斗道具进度条 UI
    "RPG.GameCore.InitBattleItemProgressInfo",  # 战斗道具进度条 UI 初始化
    "RPG.GameCore.SetIronTombProgress",  # 铁墓进度 UI
    "RPG.GameCore.SetIronTombInfinityHPUI",  # 铁墓无限血量 UI
    "RPG.GameCore.LockUISkillOperation",  # 技能按钮操作锁定（纯 UI）
    "RPG.GameCore.CreateBattleEventQTEUI",  # 战斗事件 QTE 界面（纯 UI）
    "RPG.GameCore.SetDawnsEyeWeatherUI",  # 黎明之眼天气 UI
    "RPG.GameCore.WaitMissionTalkFinish",  # 等待任务对话播放完成（纯表现时序）
    "RPG.GameCore.ClearEntityFloatMessage",  # 清除实体浮动文字（纯 UI）
    "RPG.GameCore.ShowTargetHPBar",  # 目标血条显示（纯 UI）
    "RPG.GameCore.ShowBossHPValue",  # Boss 血量数值显示（纯 UI）
    "RPG.GameCore.SetMonsterHUDType",  # 怪物 HUD 样式（纯 UI）
    "RPG.GameCore.SetDamageTextStyle",  # 伤害飘字样式（纯 UI）
    "RPG.GameCore.ToggleHitCountUITop",  # 连击计数 UI 开关（纯 UI）
    "RPG.GameCore.SetActionBarRightDownMiniIcon",  # 行动条右下角小图标（纯 UI）
    "RPG.GameCore.ShowBattleTalkBGUI",  # 战斗对话背景 UI
    "RPG.GameCore.ShowBattleWhiteboxText",  # 白盒调试文本（纯 UI）
    "RPG.GameCore.ShowBattleEventTips",  # 战斗事件提示条（纯 UI）
    "RPG.GameCore.SetBattleTargetDialogOffset",  # 战斗目标对话偏移（纯 UI）
    "RPG.GameCore.ToastPile",  # Toast 提示堆叠（纯 UI）
    "RPG.GameCore.SetBtnBattleHintInfo",  # 战斗按钮提示信息（纯 UI）
    "RPG.GameCore.SetTargetModelDynamicLoadPriority",  # 模型动态加载优先级（纯资源调度）
    "RPG.GameCore.PreloadBattleEvent",  # 战斗事件资源预载（纯资源）
    "RPG.GameCore.UnloadBattleEvent",  # 战斗事件资源卸载（纯资源）
    "RPG.GameCore.MuteEntitySound",  # 实体静音（纯音频）
    "RPG.GameCore.MuteMonsterLastKill",  # 屏蔽终结一击慢动作镜头/演出（LastKill perform，纯表现）
    "RPG.GameCore.LevelAudioTrigger",  # 关卡音频触发（纯音频）
    "RPG.GameCore.AudioSetRTPCValue",  # 音频 RTPC 参数（纯音频）
    "RPG.GameCore.GetGapSecondsForSyncWithBgm",  # BGM 同步时间差查询（纯表现）
    "RPG.GameCore.SetMonsterPhasePointPrefab",  # 阶段点数预制体（纯 UI）
    # --- Milestone 1C 混淆 $type：由字段结构+调用点定性为纯表现 ---
    # ECNKCCNJNPJ 为动画状态名（Gilgamesh_PowerUp / ChimeraStartshow_Actor_ID*），纯动画触发。
    "PBEMMHIOJBO",
    # ANKBAKDHDJD 为血条可见域枚举（AllExceptBossBar），纯 HUD 显隐。
    "OFNAKNBLMHH",
    # ACJEBIJEHOK 为预览用技能类型标签（["Attack"] / ["Buff"]），仅怪物预览界面消费。
    "OHONOHOIOJA",
    # ECNKCCNJNPJ 为技能 UI 锚点（Skill04_UIPos），纯 UI 定位。
    "NGLKHNKNBDC",
    # 仅在 Avatar_SilverWolf999_00_Ability.json 中出现，GMDBHJKEAEI 读取
    # #CL_UI_Skill11_ItemIndex（hash=-1611899071）客户端 UI 索引（纯 UI 表现）。
    "BALFAPGPFGA",
}

# 经实证确认的纯表现/客户端无逻辑副作用节点，加载期裁剪以压缩 AST 体积
PRUNABLE_PRESENTATION_TYPES: Set[str] = (
    set(_CORE_PRUNABLE_PRESENTATION_TYPES)
    | STAGE_PRUNABLE_ANIM_CAMERA_AUDIO_TYPES
    | STAGE_PRUNABLE_META_SCORING_TYPES
    | MILESTONE_1C_PRESENTATION_TYPES
)


def prune_task_list(tasks: Any) -> List[Dict[str, Any]]:
    """递归裁剪纯表现层 Task 节点；保留所有逻辑 Task 与分支容器。"""
    if not isinstance(tasks, list):
        return []
    out: List[Dict[str, Any]] = []
    for item in tasks:
        if not isinstance(item, dict):
            continue
        t = item.get("$type", "")
        if t == "RPG.GameCore.TriggerAnimStateWithMove":
            events = item.get("EventList")
            if isinstance(events, list) and events:
                def _ev_time(ev: Any) -> float:
                    if isinstance(ev, Mapping):
                        nt = ev.get("NormalizedTime")
                        if isinstance(nt, Mapping) and not nt.get("IsDynamic"):
                            return float((nt.get("FixedValue") or {}).get("Value", 0.0) or 0.0)
                    return 0.0
                for ev in sorted((e for e in events if isinstance(e, Mapping)), key=_ev_time):
                    out.extend(prune_task_list(ev.get("TaskList", [])))
            continue
        if t in PRUNABLE_PRESENTATION_TYPES or t.endswith("ClientOnly"):
            continue
        cloned = dict(item)
        for key in ("TaskList", "SuccessTaskList", "FailedTaskList", "FailTaskList", "CallbackConfig", "OnProjectileHit", "OnHit", "DefaultTaskList", "OnBattleEventCreate"):
            if key in cloned and isinstance(cloned[key], list):
                cloned[key] = prune_task_list(cloned[key])
        for ckey in ("CaseList", "CaseTaskList"):
            if ckey in cloned and isinstance(cloned[ckey], list):
                new_cases = []
                for c in cloned[ckey]:
                    if isinstance(c, dict):
                        nc = dict(c)
                        if "TaskList" in nc and isinstance(nc["TaskList"], list):
                            nc["TaskList"] = prune_task_list(nc["TaskList"])
                        new_cases.append(nc)
                cloned[ckey] = new_cases
        if "OnSuccess" in cloned and isinstance(cloned["OnSuccess"], list):
            cloned["OnSuccess"] = prune_task_list(cloned["OnSuccess"])
        if "OnFail" in cloned and isinstance(cloned["OnFail"], list):
            cloned["OnFail"] = prune_task_list(cloned["OnFail"])
        out.append(cloned)
    return out


def prune_modifier_dict(mod: Mapping[str, Any]) -> Dict[str, Any]:
    """裁剪 Modifier 内 `_CallbackList` / `TaskListTemplate` / `OnAbilityPropertyChange` 的表现节点。"""
    cloned = dict(mod)
    if "_CallbackList" in cloned and isinstance(cloned["_CallbackList"], list):
        new_cbs = []
        for entry in cloned["_CallbackList"]:
            if not isinstance(entry, dict):
                continue
            ne = dict(entry)
            ne["CallbackConfig"] = prune_task_list(entry.get("CallbackConfig", []))
            new_cbs.append(ne)
        cloned["_CallbackList"] = new_cbs
    if "TaskListTemplate" in cloned and isinstance(cloned["TaskListTemplate"], list):
        new_tpls = []
        for tpl in cloned["TaskListTemplate"]:
            if not isinstance(tpl, dict):
                continue
            nt = dict(tpl)
            nt["TaskList"] = prune_task_list(tpl.get("TaskList", []))
            new_tpls.append(nt)
        cloned["TaskListTemplate"] = new_tpls
    if "OnAbilityPropertyChange" in cloned and isinstance(cloned["OnAbilityPropertyChange"], list):
        new_apc = []
        for apc in cloned["OnAbilityPropertyChange"]:
            if not isinstance(apc, dict):
                continue
            na = dict(apc)
            new_ranges = []
            for rng in apc.get("Ranges", []):
                if not isinstance(rng, dict):
                    continue
                nr = dict(rng)
                for hook in ("OnEnterRange", "OnExitRange", "OnChange"):
                    if hook in nr and isinstance(nr[hook], list):
                        nr[hook] = prune_task_list(nr[hook])
                new_ranges.append(nr)
            na["Ranges"] = new_ranges
            new_apc.append(na)
        cloned["OnAbilityPropertyChange"] = new_apc
    if "OnDynamicValueChange" in cloned and isinstance(cloned["OnDynamicValueChange"], list):
        new_dvc = []
        for dvc in cloned["OnDynamicValueChange"]:
            if not isinstance(dvc, dict):
                continue
            nd = dict(dvc)
            new_ranges = []
            for rng in dvc.get("Ranges", []):
                if not isinstance(rng, dict):
                    continue
                nr = dict(rng)
                for hook in ("OnEnterRange", "OnExitRange", "OnChange"):
                    if hook in nr and isinstance(nr[hook], list):
                        nr[hook] = prune_task_list(nr[hook])
                new_ranges.append(nr)
            nd["Ranges"] = new_ranges
            new_dvc.append(nd)
        cloned["OnDynamicValueChange"] = new_dvc
    return cloned


def prune_ability(ability: Mapping[str, Any]) -> Dict[str, Any]:
    """裁剪单个 Ability 的 TaskList 与 Modifiers。"""
    cloned = dict(ability)
    if "OnStart" in cloned and isinstance(cloned["OnStart"], list):
        cloned["OnStart"] = prune_task_list(cloned["OnStart"])
    if "OnAdd" in cloned and isinstance(cloned["OnAdd"], list):
        cloned["OnAdd"] = prune_task_list(cloned["OnAdd"])
    if "TaskListTemplate" in cloned and isinstance(cloned["TaskListTemplate"], list):
        new_tpls = []
        for tpl in cloned["TaskListTemplate"]:
            if isinstance(tpl, dict):
                nt = dict(tpl)
                nt["TaskList"] = prune_task_list(tpl.get("TaskList", []))
                new_tpls.append(nt)
        cloned["TaskListTemplate"] = new_tpls
    if "Modifiers" in cloned and isinstance(cloned["Modifiers"], dict):
        cloned["Modifiers"] = {
            name: prune_modifier_dict(m)
            for name, m in cloned["Modifiers"].items()
            if isinstance(m, dict)
        }
    return cloned


@dataclass
class CompiledCharacterSpec:
    """角色或忆灵在指定星魂与技能等级下的已编译配置与数值上下文。"""
    unit_id: int
    is_servant: bool
    config: Dict[str, Any]
    abilities: Dict[str, Dict[str, Any]]
    global_modifiers: Dict[str, Dict[str, Any]]
    global_templates: Dict[str, List[Dict[str, Any]]]
    dynamic_floats: Dict[int, float]
    skill_levels: Dict[int, int]
    eidolon: int = 0
    unlocked_ranks: Set[int] = field(default_factory=set)
    servant_id: Optional[int] = None
    extra_passive_abilities: Tuple[str, ...] = ()
    uses_special_sp: bool = False
    enhanced: bool = False
    ability_stance_lists: Dict[str, Tuple[float, ...]] = field(default_factory=dict)
    disabled_traces: FrozenSet[str] = field(default_factory=frozenset)


def _build_ability_stance_lists(
    skill_ids: Sequence[Any],
    eff_levels: Mapping[int, int],
    skill_rows: Optional[Mapping[Tuple[int, int], Dict[str, Any]]],
    skill_ability_list: Sequence[Mapping[str, Any]],
) -> Dict[str, Tuple[float, ...]]:
    """Build ``ability_name -> ShowStanceList`` tuple mapping from Excel skill rows and ConfigCharacter SkillAbilityList."""
    rows = skill_rows or {}
    trigger_to_stance: Dict[str, Tuple[float, ...]] = {}
    for raw_sid in skill_ids:
        sid = int(raw_sid)
        row = rows.get((sid, eff_levels.get(sid, 1))) or rows.get((sid, 1))
        if not isinstance(row, Mapping):
            continue
        tkey = str(row.get("SkillTriggerKey") or "")
        ssl = row.get("ShowStanceList") or []
        if not tkey or not ssl:
            continue
        trigger_to_stance[tkey] = tuple(
            float(v.get("Value", 0.0) if isinstance(v, Mapping) else (v or 0.0))
            for v in ssl
        )
    out: Dict[str, Tuple[float, ...]] = {}
    for item in skill_ability_list:
        sk_key = str(item.get("Skill") or "")
        stance_tuple = trigger_to_stance.get(sk_key)
        if stance_tuple is None:
            continue
        for ab_name in item.get("AbilityList", ()):
            if ab_name:
                out[str(ab_name)] = stance_tuple
    return out


def _node_uses_special_sp(node: Any) -> bool:
    """递归检测 ConfigAbility AST 是否使用 CurrentSpecialSP / ModifySpecialSP。"""
    if isinstance(node, dict):
        if node.get("$type") in ("RPG.GameCore.ModifySpecialSP", "RPG.GameCore.ByCompareSpecialSPRatio"):
            return True
        if node.get("Property") in ("CurrentSpecialSP", "MaxSpecialSP"):
            return True
        return any(_node_uses_special_sp(v) for v in node.values())
    if isinstance(node, list):
        return any(_node_uses_special_sp(x) for x in node)
    return False


class GameDataLoader:
    """官方 TurnBasedGameData 按需索引与编译器（按 data_root 进程级单例缓存）。"""

    _SHARED_INSTANCES: Dict[str, "GameDataLoader"] = {}

    def __new__(cls, data_root: str = DEFAULT_TBGD_ROOT) -> "GameDataLoader":
        key = os.path.abspath(data_root)
        inst = cls._SHARED_INSTANCES.get(key)
        if inst is None:
            inst = super().__new__(cls)
            cls._SHARED_INSTANCES[key] = inst
        return inst

    def __init__(self, data_root: str = DEFAULT_TBGD_ROOT) -> None:
        if getattr(self, "_initialized", False):
            return
        self._initialized = True
        self.data_root = data_root
        self._excel_cache: Dict[str, Any] = {}
        self._ability_index_built = False
        self._ability_by_name: Dict[str, Dict[str, Any]] = {}
        self._global_mod_by_name: Dict[str, Dict[str, Any]] = {}
        self._global_target_alias_by_name: Dict[str, Dict[str, Any]] = {}
        self._global_tpl_by_name: Dict[str, List[Dict[str, Any]]] = {}
        self._symbol_sources: Dict[str, str] = {}
        self._ability_mod_index: Dict[str, Tuple[str, str]] = {}
        self._file_cache: Dict[str, Dict[str, Any]] = {}

        # Excel 索引（按需惰性构建）
        self._avatars: Optional[Dict[int, Dict[str, Any]]] = None
        self._enhanced_avatars: Optional[Dict[int, Dict[str, Any]]] = None
        self._avatar_skills: Optional[Dict[Tuple[int, int], Dict[str, Any]]] = None
        self._avatar_skill_max_lv: Optional[Dict[int, int]] = None
        self._avatar_trees: Optional[Dict[Tuple[int, int], Dict[str, List[Dict[str, Any]]]]] = None
        self._avatar_tree_points: Optional[Dict[Tuple[int, int], Dict[int, Dict[str, Any]]]] = None
        self._ranks: Optional[Dict[int, Dict[str, Any]]] = None
        self._servants: Optional[Dict[int, Dict[str, Any]]] = None
        self._servant_skills: Optional[Dict[Tuple[int, int], Dict[str, Any]]] = None
        self._servant_skill_max_lv: Optional[Dict[int, int]] = None
        self._equipments: Optional[Dict[int, Dict[str, Any]]] = None
        self._equip_skills: Optional[Dict[Tuple[int, int], Dict[str, Any]]] = None
        self._relic_skills: Optional[Dict[Tuple[int, int], Dict[str, Any]]] = None
        self._monsters: Optional[Dict[int, Dict[str, Any]]] = None
        self._monster_skills: Optional[Dict[int, Dict[str, Any]]] = None
        self._status_type_by_mod: Optional[Dict[str, str]] = None
        self._can_dispel_by_mod: Optional[Dict[str, bool]] = None
        self._elation_level_dmg: Optional[Dict[int, float]] = None
        self._elation_skill_priority: Optional[Dict[int, int]] = None
        self._common_skill_pools: Optional[Dict[str, Dict[str, Any]]] = None
        self._character_id_groups: Optional[Dict[str, FrozenSet[int]]] = None
        self._compiled_char_cache: Dict[Tuple[int, int, Tuple[Tuple[str, int], ...], bool], CompiledCharacterSpec] = {}

    def get_common_skill_pool(self, pool_name: str, *, strict: bool = False) -> Optional[Dict[str, Any]]:
        """按 UniqueName 查询官方 ConfigCommonSkillPool/*.json 中的通用技能池。"""
        pool_dir = os.path.join(self.data_root, "Config", "ConfigCommonSkillPool")
        if self._common_skill_pools is None:
            if not os.path.isdir(pool_dir):
                if strict:
                    raise FileNotFoundError(
                        f"Missing ConfigCommonSkillPool directory: {pool_dir} "
                        f"(requested pool '{pool_name}'). Ensure full TurnBasedGameData checkout."
                    )
                return None
            pools: Dict[str, Dict[str, Any]] = {}
            pool_paths: List[str] = []
            stack = [pool_dir]
            while stack:
                cur = stack.pop()
                try:
                    with os.scandir(cur) as it:
                        for entry in it:
                            if entry.is_dir(follow_symlinks=True):
                                stack.append(entry.path)
                            elif (
                                entry.is_file(follow_symlinks=True)
                                and entry.name.endswith(".json")
                                and not entry.name.endswith(".layout.json")
                            ):
                                pool_paths.append(entry.path)
                except OSError:
                    continue
            pool_paths.sort(key=lambda p: os.path.relpath(p, self.data_root).replace("\\", "/"))
            for p in pool_paths:
                try:
                    data = self._read_json(p)
                except Exception:
                    continue
                for item in (data.get("PoolList") or () if isinstance(data, Mapping) else ()):
                    if isinstance(item, Mapping):
                        uname = str(item.get("UniqueName") or "")
                        if uname and uname not in pools:
                            pools[uname] = dict(item)
            self._common_skill_pools = pools
        key = str(pool_name or "")
        pool = self._common_skill_pools.get(key)
        if pool is None and strict:
            raise KeyError(f"CommonSkillPool '{key}' not found under {pool_dir}")
        return pool

    def _read_json(self, rel_or_abs: str) -> Any:
        path = rel_or_abs if os.path.isabs(rel_or_abs) else os.path.join(self.data_root, rel_or_abs)
        if path in self._file_cache:
            return self._file_cache[path]
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
        self._file_cache[path] = data
        return data

    def _read_excel(self, filename: str) -> Any:
        if filename not in self._excel_cache:
            path = os.path.join(self.data_root, "ExcelOutput", filename)
            with open(path, encoding="utf-8") as f:
                self._excel_cache[filename] = json.load(f)
        return self._excel_cache[filename]

    # --- Excel 索引 ---
    def _ensure_avatars(self) -> None:
        if self._avatars is None:
            self._avatars = {int(r["AvatarID"]): r for r in self._read_excel("AvatarConfig.json")}

    def _ensure_enhanced_avatars(self) -> None:
        if self._enhanced_avatars is None:
            try:
                rows = self._read_excel("AvatarConfigEnhanced.json")
            except OSError:
                rows = []
            self._enhanced_avatars = {
                int(r["AvatarID"]): r
                for r in (rows if isinstance(rows, list) else [])
                if r.get("AvatarID") is not None
            }

    def get_avatar_config(self, avatar_id: int, *, enhanced: bool = False) -> Dict[str, Any]:
        """读取角色配置行；若 enhanced=True 且存在加强版配置，则合并覆盖 JsonPath/SkillList/RankIDList 等字段。"""
        self._ensure_avatars()
        aid = int(avatar_id)
        base = dict(self._avatars.get(aid) or {})
        if enhanced:
            self._ensure_enhanced_avatars()
            assert self._enhanced_avatars is not None
            enh = self._enhanced_avatars.get(aid)
            if enh:
                base.update(enh)
        return base

    def get_enhanced_skill_ids(self) -> Dict[int, Set[int]]:
        """返回 {avatar_id: set(加强版独有 SkillID)} 映射，用于从实机日志机械识别加强版角色。"""
        self._ensure_avatars()
        self._ensure_enhanced_avatars()
        assert self._avatars is not None and self._enhanced_avatars is not None
        out: Dict[int, Set[int]] = {}
        for aid, enh in self._enhanced_avatars.items():
            base = self._avatars.get(aid) or {}
            base_sids = {int(s) for s in (base.get("SkillList") or ())}
            enh_sids = {int(s) for s in (enh.get("SkillList") or ())}
            diff = enh_sids - base_sids
            if diff:
                out[aid] = diff
        return out

    def _ensure_avatar_skills(self) -> None:
        if self._avatar_skills is None:
            self._avatar_skills = {}
            self._avatar_skill_max_lv = {}
            for r in self._read_excel("AvatarSkillConfig.json"):
                sid = int(r["SkillID"])
                lv = int(r["Level"])
                self._avatar_skills[(sid, lv)] = r
                self._avatar_skill_max_lv[sid] = max(self._avatar_skill_max_lv.get(sid, 1), int(r.get("MaxLevel", lv)))

    def _ensure_avatar_trees(self) -> None:
        if self._avatar_trees is None or self._avatar_tree_points is None:
            self._avatar_trees = {}
            self._avatar_tree_points = {}
            for r in self._read_excel("AvatarSkillTreeConfig.json"):
                aid = int(r["AvatarID"])
                enh_id = int(r.get("EnhancedID") or 0)
                if int(r.get("Level", 1)) == 1:
                    self._avatar_tree_points.setdefault((aid, enh_id), {}).setdefault(int(r["PointID"]), r)
                tk = r.get("PointTriggerKey", "")
                if not tk:
                    continue
                by_key = self._avatar_trees.setdefault((aid, enh_id), {})
                by_key.setdefault(tk, []).append(r)
            for by_key in self._avatar_trees.values():
                for lst in by_key.values():
                    lst.sort(key=lambda x: int(x.get("Level", 1)))

    def _get_avatar_tree_map(self, avatar_id: int, *, enhanced: bool = False) -> Dict[str, List[Dict[str, Any]]]:
        """按角色是否开启加强态返回对应 PointTriggerKey -> 行列表映射（加强版覆盖基础版同名 Key）。"""
        self._ensure_avatar_trees()
        assert self._avatar_trees is not None
        aid = int(avatar_id)
        base_map = self._avatar_trees.get((aid, 0), {})
        if not enhanced:
            return dict(base_map)
        av = self.get_avatar_config(aid, enhanced=True)
        enh_id = int(av.get("EnhancedID") or 0)
        if enh_id <= 0:
            return dict(base_map)
        enh_map = self._avatar_trees.get((aid, enh_id), {})
        if not enh_map:
            return dict(base_map)
        merged = dict(base_map)
        merged.update(enh_map)
        return merged

    def _ensure_ranks(self) -> None:
        if self._ranks is None:
            self._ranks = {int(r["RankID"]): r for r in self._read_excel("AvatarRankConfig.json")}
            try:
                for r in self._read_excel("AvatarRankConfigLD.json"):
                    self._ranks.setdefault(int(r["RankID"]), r)
            except Exception:
                pass

    def get_rank_trigger_hashes(self, rank: int) -> FrozenSet[int]:
        """返回官方 AvatarRankConfig 中指定星魂阶数对应的所有 Trigger.Hash。"""
        cache = getattr(self, "_rank_trigger_hash_cache", None)
        if cache is None:
            self._ensure_ranks()
            by_rank: Dict[int, Set[int]] = {}
            for row in (self._ranks or {}).values():
                r_num = int(row.get("Rank", 0) or 0)
                trig = row.get("Trigger")
                if r_num > 0 and isinstance(trig, Mapping) and "Hash" in trig:
                    by_rank.setdefault(r_num, set()).add(int(trig["Hash"]))
            cache = {k: frozenset(v) for k, v in by_rank.items()}
            self._rank_trigger_hash_cache = cache
        return cache.get(int(rank), frozenset())

    def _ensure_servants(self) -> None:
        if self._servants is None:
            self._servants = {int(r["ServantID"]): r for r in self._read_excel("AvatarServantConfig.json")}

    def _ensure_servant_skills(self) -> None:
        if self._servant_skills is None:
            self._servant_skills = {}
            self._servant_skill_max_lv = {}
            for r in self._read_excel("AvatarServantSkillConfig.json"):
                sid = int(r["SkillID"])
                lv = int(r["Level"])
                self._servant_skills[(sid, lv)] = r
                self._servant_skill_max_lv[sid] = max(self._servant_skill_max_lv.get(sid, 1), int(r.get("MaxLevel", lv)))

    def _ensure_equipments(self) -> None:
        if self._equipments is None:
            self._equipments = {int(r["EquipmentID"]): r for r in self._read_excel("EquipmentConfig.json")}
            self._equip_skills = {
                (int(r["SkillID"]), int(r["Level"])): r
                for r in self._read_excel("EquipmentSkillConfig.json")
            }

    def _ensure_relics(self) -> None:
        if self._relic_skills is None:
            self._relic_skills = {
                (int(r["SetID"]), int(r["RequireNum"])): r
                for r in self._read_excel("RelicSetSkillConfig.json")
            }

    def _ensure_monsters(self) -> None:
        if self._monsters is None:
            self._monsters = {int(r["MonsterID"]): r for r in self._read_excel("MonsterConfig.json")}
            self._monster_skills = {int(r["SkillID"]): r for r in self._read_excel("MonsterSkillConfig.json")}

    def get_elation_basic_level_damage(self, level: int) -> float:
        """查询指定角色等级对应的官方 ElationBasicLevelDamage 基准值。"""
        if self._elation_level_dmg is None:
            table: Dict[int, float] = {}
            try:
                for row in self._read_excel("ElationBasicLevelDamage.json"):
                    lv = int(row.get("Level", 0) or 0)
                    val_obj = row.get("ElationBasicLevelDamage")
                    val = float(val_obj.get("Value", 0.0) if isinstance(val_obj, Mapping) else (val_obj or 0.0))
                    if lv > 0:
                        table[lv] = val
            except OSError:
                pass
            self._elation_level_dmg = table
        if level is not None and int(level) <= 0:
            return 0.0
        lv_i = max(1, int(level or 80))
        if lv_i in self._elation_level_dmg:
            return self._elation_level_dmg[lv_i]
        return self._elation_level_dmg.get(80, 7535.107)

    def get_elation_skill_priority(self, skill_id: int) -> int:
        """查询官方 ElationSkill.json 中的欢愉技出手顺位 PriorityValue（越小越先出手）。"""
        if self._elation_skill_priority is None:
            table: Dict[int, int] = {}
            try:
                for row in self._read_excel("ElationSkill.json"):
                    sid = int(row.get("ElationSkillID", 0) or 0)
                    if sid > 0:
                        raw_pv = row.get("PriorityValue")
                        table[sid] = int(raw_pv) if raw_pv is not None else 9999
            except OSError:
                pass
            self._elation_skill_priority = table
        return self._elation_skill_priority.get(int(skill_id), 9999)

    def get_character_id_group(self, group_name: str) -> FrozenSet[int]:
        """从官方 Config/GlobalConfig/GameCoreConstValue.json 查询 CharacterIDGroups 分组角色 ID 集合。"""
        if self._character_id_groups is None:
            groups: Dict[str, FrozenSet[int]] = {}
            try:
                data = self._read_json(os.path.join("Config", "GlobalConfig", "GameCoreConstValue.json"))
                if isinstance(data, Mapping):
                    for entry in data.get("CharacterIDGroups") or ():
                        if isinstance(entry, Mapping) and entry.get("Group"):
                            gname = str(entry["Group"])
                            groups[gname] = frozenset(int(x) for x in (entry.get("IDList") or ()))
            except OSError:
                pass
            self._character_id_groups = groups
        return self._character_id_groups.get(str(group_name or ""), frozenset())

    # --- ConfigAbility 索引 ---
    def _ingest_ability_file(self, path: str) -> None:
        data = self._read_json(path)
        if not isinstance(data, dict):
            return
        rel_path = os.path.relpath(path, self.data_root).replace("\\", "/")
        for ab in data.get("AbilityList", []):
            name = ab.get("Name")
            if name and name not in self._ability_by_name:
                pruned_ab = prune_ability(ab)
                self._ability_by_name[name] = pruned_ab
                self._symbol_sources.setdefault(name, rel_path)
                mods = pruned_ab.get("Modifiers")
                if isinstance(mods, dict):
                    for inner_mname in mods.keys():
                        if inner_mname and inner_mname not in self._ability_mod_index:
                            self._ability_mod_index[inner_mname] = (name, rel_path)
        for mname, mval in data.get("GlobalModifiers", {}).items():
            if mname and mname not in self._global_mod_by_name and isinstance(mval, dict):
                self._global_mod_by_name[mname] = prune_modifier_dict(mval)
                self._symbol_sources.setdefault(mname, rel_path)
        for aname, aval in data.get("GlobalTargetAlias", {}).items():
            if aname and aname not in self._global_target_alias_by_name and isinstance(aval, dict):
                self._global_target_alias_by_name[aname] = aval
                self._symbol_sources.setdefault(aname, rel_path)
        for tpl in data.get("GlobalTemplates", []):
            tname = tpl.get("Name")
            if tname and tname not in self._global_tpl_by_name:
                self._global_tpl_by_name[tname] = prune_task_list(tpl.get("TaskList", []))
                self._symbol_sources.setdefault(tname, rel_path)
        # ConfigGlobalTaskListTemplate 独立文件（单条或 TaskListTemplate 列表）
        if "TaskList" in data and "Name" in data:
            tname = data["Name"]
            if tname not in self._global_tpl_by_name:
                self._global_tpl_by_name[tname] = prune_task_list(data["TaskList"])
                self._symbol_sources.setdefault(tname, rel_path)
        for tpl in data.get("TaskListTemplate", []):
            if isinstance(tpl, dict) and tpl.get("Name"):
                tname = tpl["Name"]
                if tname not in self._global_tpl_by_name:
                    self._global_tpl_by_name[tname] = prune_task_list(tpl.get("TaskList", []))
                    self._symbol_sources.setdefault(tname, rel_path)
        # ConfigGlobalModifier 独立文件
        if "ModifierMap" in data and isinstance(data["ModifierMap"], dict):
            for mname, mval in data["ModifierMap"].items():
                if mname and mname not in self._global_mod_by_name and isinstance(mval, dict):
                    self._global_mod_by_name[mname] = prune_modifier_dict(mval)
                    self._symbol_sources.setdefault(mname, rel_path)

    def _ability_cache_path(self) -> str:
        abs_root = os.path.abspath(self.data_root)
        cache_dir = os.path.join(_REPO_ROOT, ".cache")
        if abs_root == os.path.abspath(_REPO_TBGD_ROOT):
            fname = "vm_ability_index_v1.pkl"
        else:
            digest = hashlib.sha1(abs_root.encode("utf-8")).hexdigest()[:10]
            fname = f"vm_ability_index_v1_{digest}.pkl"
        return os.path.join(cache_dir, fname)

    def _scan_ability_files(self) -> Tuple[List[str], int, int]:
        """扫描 ConfigAbility / ConfigGlobalModifier / ConfigGlobalTaskListTemplate 下 JSON 文件及 mtime 指纹。"""
        paths: List[str] = []
        max_mtime_ns = 0
        stack = [
            os.path.join(self.data_root, "Config", sub)
            for sub in ("ConfigAbility", "ConfigGlobalModifier", "ConfigGlobalTaskListTemplate")
        ]
        while stack:
            cur = stack.pop()
            try:
                with os.scandir(cur) as it:
                    for entry in it:
                        try:
                            if entry.is_dir(follow_symlinks=True):
                                stack.append(entry.path)
                            elif entry.is_file(follow_symlinks=True):
                                name = entry.name
                                if name.endswith(".json") and not name.endswith(".layout.json"):
                                    st = entry.stat()
                                    if st.st_mtime_ns > max_mtime_ns:
                                        max_mtime_ns = st.st_mtime_ns
                                    paths.append(entry.path)
                        except OSError:
                            continue
            except OSError:
                continue
        paths.sort(key=lambda p: os.path.relpath(p, self.data_root).replace("\\", "/"))
        return paths, len(paths), max_mtime_ns

    def _ability_index_fingerprint(self, file_count: int, max_mtime_ns: int) -> Tuple[Any, ...]:
        try:
            lst = os.stat(__file__)
            loader_sig = (int(lst.st_mtime_ns), int(lst.st_size))
        except OSError:
            loader_sig = (0, 0)
        return (
            _ABILITY_INDEX_CACHE_VERSION,
            os.path.abspath(self.data_root),
            loader_sig[0],
            loader_sig[1],
            int(file_count),
            int(max_mtime_ns),
        )

    def _apply_ability_payload(self, payload: Mapping[str, Any]) -> None:
        for attr, key in (
            ("_ability_by_name", "abilities"),
            ("_global_mod_by_name", "global_mods"),
            ("_global_target_alias_by_name", "global_target_aliases"),
            ("_global_tpl_by_name", "global_tpls"),
            ("_symbol_sources", "symbol_sources"),
            ("_ability_mod_index", "ability_mod_index"),
        ):
            merged = dict(payload.get(key) or {})
            existing = getattr(self, attr, None)
            if existing:
                merged.update(existing)
            setattr(self, attr, merged)

    def ensure_ability_index(self) -> None:
        if self._ability_index_built:
            return
        paths, file_count, max_mtime_ns = self._scan_ability_files()
        fingerprint = self._ability_index_fingerprint(file_count, max_mtime_ns)

        mem_hit = _ABILITY_INDEX_MEM_CACHE.get(fingerprint)
        if mem_hit is not None:
            self._apply_ability_payload(mem_hit)
            self._ability_index_built = True
            return

        cache_path = self._ability_cache_path()
        if os.path.isfile(cache_path):
            try:
                with open(cache_path, "rb") as f:
                    disk_payload = pickle.load(f)
                if isinstance(disk_payload, dict) and disk_payload.get("fingerprint") == fingerprint:
                    _ABILITY_INDEX_MEM_CACHE[fingerprint] = disk_payload
                    self._apply_ability_payload(disk_payload)
                    self._ability_index_built = True
                    return
            except (OSError, pickle.UnpicklingError, EOFError, ValueError, AttributeError):
                pass

        for p in paths:
            self._ingest_ability_file(p)

        payload = {
            "fingerprint": fingerprint,
            "abilities": dict(self._ability_by_name),
            "global_mods": dict(self._global_mod_by_name),
            "global_target_aliases": dict(self._global_target_alias_by_name),
            "global_tpls": dict(self._global_tpl_by_name),
            "symbol_sources": dict(self._symbol_sources),
            "ability_mod_index": dict(self._ability_mod_index),
        }
        _ABILITY_INDEX_MEM_CACHE[fingerprint] = payload
        try:
            os.makedirs(os.path.dirname(cache_path), exist_ok=True)
            tmp_path = f"{cache_path}.tmp.{os.getpid()}"
            with open(tmp_path, "wb") as f:
                pickle.dump(payload, f, protocol=pickle.HIGHEST_PROTOCOL)
            os.replace(tmp_path, cache_path)
        except OSError:
            pass
        self._ability_index_built = True

    def get_ability(self, name: str) -> Optional[Dict[str, Any]]:
        if not self._ability_index_built:
            self.ensure_ability_index()
        return self._ability_by_name.get(name)

    def get_global_modifier(self, name: str) -> Optional[Dict[str, Any]]:
        if not self._ability_index_built:
            self.ensure_ability_index()
        return self._global_mod_by_name.get(name)

    def get_global_template(self, name: str) -> Optional[List[Dict[str, Any]]]:
        if not self._ability_index_built:
            self.ensure_ability_index()
        return self._global_tpl_by_name.get(name)

    def get_global_target_alias(self, name: str) -> Optional[Dict[str, Any]]:
        if not self._ability_index_built:
            self.ensure_ability_index()
        return self._global_target_alias_by_name.get(name)

    def get_inner_modifier(self, mod_name: str) -> Optional[Tuple[str, str, Dict[str, Any]]]:
        """按内嵌 Modifier 名称返回 (ability_name, rel_path, modifier_dict)。"""
        if not self._ability_index_built:
            self.ensure_ability_index()
        entry = self._ability_mod_index.get(mod_name)
        if not entry:
            return None
        ability_name, rel_path = entry
        ab = self._ability_by_name.get(ability_name)
        if not isinstance(ab, Mapping):
            return None
        mods = ab.get("Modifiers")
        if not isinstance(mods, Mapping):
            return None
        mdef = mods.get(mod_name)
        if not isinstance(mdef, dict):
            return None
        return ability_name, rel_path, mdef

    def _ensure_status_config_tables(self) -> None:
        if getattr(self, "_status_type_by_mod", None) is not None and getattr(self, "_can_dispel_by_mod", None) is not None:
            return
        status_table: Dict[str, str] = {}
        dispel_table: Dict[str, bool] = {}
        excel_dir = os.path.join(self.data_root, "ExcelOutput")
        for fn in (
            "AvatarStatusConfig.json",
            "MonsterStatusConfig.json",
            "StatusConfig.json",
            "StatusConfigLD.json",
        ):
            path = os.path.join(excel_dir, fn)
            if not os.path.exists(path):
                continue
            rows = self._read_excel(fn)
            if not isinstance(rows, list):
                continue
            for row in rows:
                if not isinstance(row, Mapping):
                    continue
                mn = str(row.get("ModifierName") or "")
                if not mn:
                    continue
                st = str(row.get("StatusType") or "")
                if st and mn not in status_table:
                    status_table[mn] = st
                if mn not in dispel_table:
                    dispel_table[mn] = bool(row.get("CanDispel", False))
        self._status_type_by_mod = status_table
        self._can_dispel_by_mod = dispel_table

    def get_modifier_status_type(self, mod_name: str) -> str:
        """从官方 StatusConfig 系列表按 ModifierName 解析官方 StatusType（Buff/Debuff/Other）。"""
        self._ensure_status_config_tables()
        assert self._status_type_by_mod is not None
        return self._status_type_by_mod.get(mod_name, "")

    def get_modifier_can_dispel(self, mod_name: str) -> Optional[bool]:
        """从官方 StatusConfig 系列表按 ModifierName 解析官方 CanDispel（未收录返回 None）。"""
        self._ensure_status_config_tables()
        assert self._can_dispel_by_mod is not None
        return self._can_dispel_by_mod.get(mod_name)

    def parse_skill_tree_overrides(
        self,
        avatar_id: int,
        skill_tree: Mapping[Any, Any],
        *,
        enhanced: bool = False,
    ) -> Tuple[Dict[str, int], Tuple[str, ...]]:
        """将 V2 日志 skill_tree (PointID -> base level) 解析为 (trained_levels, disabled_traces)。"""
        st_map: Dict[int, int] = {}
        for k, v in skill_tree.items():
            lv = int(v)
            if lv > 0:
                st_map[int(k)] = lv
        if not st_map:
            return ({}, ())

        self._ensure_avatars()
        self._ensure_avatar_trees()
        assert self._avatar_tree_points is not None

        aid = int(avatar_id)
        enh_id = int(self.get_avatar_config(aid, enhanced=True).get("EnhancedID") or 0) if enhanced else 0
        point_rows = self._avatar_tree_points.get((aid, enh_id)) or self._avatar_tree_points.get((aid, 0), {})

        trained_levels: Dict[str, int] = {}
        disabled_traces: List[str] = []
        disabled_seen: Set[str] = set()
        for pid, row in point_rows.items():
            lv = st_map.get(pid, 0)
            up_skills = row.get("LevelUpSkillID") or ()
            if up_skills:
                if lv > 0:
                    for sid in up_skills:
                        trained_levels[str(int(sid))] = lv
            elif int(row.get("PointType") or 0) == 3:
                if lv <= 0:
                    tk = str(row.get("PointTriggerKey") or "").strip()
                    if tk and tk not in disabled_seen:
                        disabled_seen.add(tk)
                        disabled_traces.append(tk)
        return (trained_levels, tuple(disabled_traces))

    # --- 角色/忆灵/光锥/遗器参数解析 ---
    def compute_effective_skill_levels(
        self,
        avatar_id: int,
        eidolon: int = 0,
        trained_levels: Optional[Mapping[str, int]] = None,
        *,
        enhanced: bool = False,
    ) -> Dict[int, int]:
        """基于 AvatarConfig(+Enhanced) + AvatarRankConfig.SkillAddLevelList 计算全技能最终生效等级（含伴生忆灵技）。"""
        self._ensure_avatars()
        self._ensure_avatar_skills()
        self._ensure_servant_skills()
        self._ensure_ranks()

        av = self.get_avatar_config(int(avatar_id), enhanced=enhanced)
        trained = dict(trained_levels or {})
        levels: Dict[int, int] = {}

        # 1. 角色自身技能
        for sid in av.get("SkillList", []):
            sid = int(sid)
            max_lv = self._avatar_skill_max_lv.get(sid, 1)
            row = self._avatar_skills.get((sid, 1), {})
            tkey = row.get("SkillTriggerKey", "")
            atk_type = row.get("AttackType", "")
            # 默认按养成满级（普攻 6、战技/终结技/天赋 10、秘技/额外/阿哈技 1）
            is_fixed_lv1 = (
                max_lv <= 1
                or tkey == "SkillAha"
                or (max_lv == 2 and not row.get("LevelUpCostList"))
            )
            default_lv = 1 if is_fixed_lv1 else (6 if (atk_type == "Normal" or max_lv == 6) else 10)
            lv = trained.get(str(sid), trained.get(tkey, default_lv))
            levels[sid] = max(1, int(lv))

        # 2. 伴生忆灵技能 (11xxxx)
        servant_id = 10000 + int(avatar_id)
        self._ensure_servants()
        if servant_id in self._servants:
            sv = self._servants[servant_id]
            for sid in sv.get("SkillIDList", []):
                sid = int(sid)
                max_lv = self._servant_skill_max_lv.get(sid, 1)
                default_lv = 1 if max_lv <= 1 else 6
                lv = trained.get(str(sid), default_lv)
                levels[sid] = max(1, int(lv))

        # 3. E3/E5 SkillAddLevelList
        for rid in av.get("RankIDList", []):
            r = self._ranks.get(int(rid))
            if not r or int(r.get("Rank", 0)) > eidolon:
                continue
            for sid_str, delta in (r.get("SkillAddLevelList") or {}).items():
                sid = int(sid_str)
                if sid in levels:
                    levels[sid] += int(delta)
                else:
                    levels[sid] = 6 + int(delta)

        return levels

    def resolve_avatar_dynamic_floats(
        self,
        avatar_id: int,
        config_dict: Mapping[str, Any],
        eidolon: int = 0,
        skill_levels: Optional[Mapping[int, int]] = None,
        *,
        enhanced: bool = False,
        disabled_traces: Optional[Sequence[str]] = None,
    ) -> Dict[int, float]:
        """解析角色 ConfigCharacter.DynamicValues.Floats 中的所有 ReadInfo 为 {hash: float}。"""
        self._ensure_avatars()
        self._ensure_avatar_skills()
        self._ensure_avatar_trees()
        self._ensure_ranks()

        av = self.get_avatar_config(int(avatar_id), enhanced=enhanced)
        eff_levels = (
            dict(skill_levels)
            if skill_levels is not None
            else self.compute_effective_skill_levels(avatar_id, eidolon, enhanced=enhanced)
        )

        # 建立 SkillTriggerKey -> SkillRow 映射
        trigger_to_skill: Dict[str, Dict[str, Any]] = {}
        for sid in av.get("SkillList", []):
            sid = int(sid)
            lv = eff_levels.get(sid, 1)
            row = self._avatar_skills.get((sid, lv)) or self._avatar_skills.get((sid, 1))
            if row and row.get("SkillTriggerKey"):
                trigger_to_skill[row["SkillTriggerKey"]] = row

        # Rank01..Rank06 -> RankRow
        rank_map: Dict[str, Dict[str, Any]] = {}
        for rid in av.get("RankIDList", []):
            r = self._ranks.get(int(rid))
            if r:
                rank_map[f"Rank0{int(r['Rank'])}"] = r

        # PointB1.. -> TreeRow (取最高等级，严格区分基础/加强形态)
        tree_map = self._get_avatar_tree_map(int(avatar_id), enhanced=enhanced)
        disabled_set = {str(x).strip() for x in (disabled_traces or ()) if str(x).strip()}

        out: Dict[int, float] = {}
        floats = config_dict.get("DynamicValues", {}).get("Floats", {})
        for hash_str, entry in floats.items():
            h = int(hash_str)
            ri = entry.get("ReadInfo", {})
            rtype = ri.get("Type", "None")
            tkey = ri.get("TriggerKey", "")
            idx = int(ri.get("Index", 0))

            if rtype == "SkillParam":
                row = trigger_to_skill.get(tkey)
                if row:
                    plist = row.get("ParamList", [])
                    out[h] = float(plist[idx].get("Value", 0.0)) if idx < len(plist) else 0.0
                else:
                    out[h] = 0.0
            elif rtype == "SkillRank":
                r = rank_map.get(tkey)
                if r and int(r.get("Rank", 99)) <= int(eidolon):
                    plist = r.get("Param", [])
                    out[h] = float(plist[idx].get("Value", 0.0)) if idx < len(plist) else 0.0
                else:
                    out[h] = 0.0
            elif rtype == "SkillTreeParam":
                rows = [] if tkey in disabled_set else tree_map.get(tkey, [])
                if rows:
                    plist = rows[-1].get("ParamList", [])
                    out[h] = float(plist[idx].get("Value", 0.0)) if idx < len(plist) else 0.0
                else:
                    out[h] = 0.0
            else:
                # None / ClientOnly: 初始 0.0（运行时由 SetDynamicValue 写入）
                out[h] = 0.0
        return out

    def resolve_servant_dynamic_floats(
        self,
        servant_id: int,
        config_dict: Mapping[str, Any],
        owner_avatar_id: Optional[int] = None,
        eidolon: int = 0,
        skill_levels: Optional[Mapping[int, int]] = None,
    ) -> Dict[int, float]:
        """解析忆灵 ConfigCharacter.DynamicValues.Floats。"""
        self._ensure_servants()
        self._ensure_servant_skills()
        sv = self._servants[int(servant_id)]
        aid = owner_avatar_id or (int(servant_id) - 10000)
        eff_levels = dict(skill_levels) if skill_levels is not None else self.compute_effective_skill_levels(aid, eidolon)

        trigger_to_skill: Dict[str, Dict[str, Any]] = {}
        for sid in sv.get("SkillIDList", []):
            sid = int(sid)
            lv = eff_levels.get(sid, 6)
            row = self._servant_skills.get((sid, lv)) or self._servant_skills.get((sid, 1))
            if row and row.get("SkillTriggerKey"):
                trigger_to_skill[row["SkillTriggerKey"]] = row

        # 若忆灵也引用主人的 Rank/Tree/Skill 参数，合并主人上下文
        out = self.resolve_avatar_dynamic_floats(aid, config_dict, eidolon=eidolon, skill_levels=eff_levels)
        floats = config_dict.get("DynamicValues", {}).get("Floats", {})
        for hash_str, entry in floats.items():
            h = int(hash_str)
            ri = entry.get("ReadInfo", {})
            if ri.get("Type") == "SkillParam":
                tkey = ri.get("TriggerKey", "")
                idx = int(ri.get("Index", 0))
                if tkey in trigger_to_skill:
                    plist = trigger_to_skill[tkey].get("ParamList", [])
                    out[h] = float(plist[idx].get("Value", 0.0)) if idx < len(plist) else 0.0
        return out

    def resolve_ability_dynamic_floats(
        self,
        ability: Mapping[str, Any],
        *,
        equip_id: Optional[int] = None,
        superimposition: int = 1,
        relic_set_id: Optional[int] = None,
        relic_pieces: int = 4,
    ) -> Dict[int, float]:
        """解析光锥/遗器 Ability.DynamicValues.Floats 中的 SkillEquip / SkillRelic 参数。"""
        self._ensure_equipments()
        self._ensure_relics()

        out: Dict[int, float] = {}
        floats = ability.get("DynamicValues", {}).get("Floats", {})
        for hash_str, entry in floats.items():
            h = int(hash_str)
            ri = entry.get("ReadInfo", {})
            rtype = ri.get("Type", "None")
            tkey = ri.get("TriggerKey", "")
            idx = int(ri.get("Index", 0))

            if rtype == "SkillEquip" and equip_id is not None:
                eq = self._equipments.get(int(equip_id))
                sk_id = int(eq["SkillID"]) if eq else int(equip_id)
                row = self._equip_skills.get((sk_id, int(superimposition)))
                if row:
                    plist = row.get("ParamList", [])
                    out[h] = float(plist[idx].get("Value", 0.0)) if idx < len(plist) else 0.0
                else:
                    out[h] = 0.0
            elif rtype == "SkillRelic":
                sid = relic_set_id
                req_num = relic_pieces
                if "_" in tkey:
                    p0, p1 = tkey.split("_", 1)
                    sid = int(p0)
                    req_num = int(p1)
                if sid is not None:
                    row = self._relic_skills.get((int(sid), int(req_num)))
                    if row:
                        plist = row.get("AbilityParamList", [])
                        out[h] = float(plist[idx].get("Value", 0.0)) if idx < len(plist) else 0.0
                    else:
                        out[h] = 0.0
            else:
                out[h] = 0.0
        return out

    @staticmethod
    def resolve_ability_local_dynamic_floats(ability: Mapping[str, Any]) -> Dict[int, float]:
        """解析 Ability 自身 DynamicValues.Floats 中的显式常量或上游导表缺失的 ClientOnly 数值段数默认值。"""
        out: Dict[int, float] = {}
        floats = (ability.get("DynamicValues") or {}).get("Floats") or {}
        for hash_str, entry in floats.items():
            if not isinstance(entry, Mapping):
                continue
            h = int(hash_str)
            if "Value" in entry:
                raw_v = entry.get("Value")
                if isinstance(raw_v, Mapping):
                    out[h] = float(raw_v.get("Value", 0.0))
                elif raw_v is not None:
                    out[h] = float(raw_v)
                continue
            if "FixedValue" in entry:
                fv = entry.get("FixedValue")
                if isinstance(fv, Mapping):
                    out[h] = float(fv.get("Value", 0.0))
                elif fv is not None:
                    out[h] = float(fv)
                continue
            ri = entry.get("ReadInfo")
            if isinstance(ri, Mapping):
                rtype = ri.get("Type")
                if rtype == "ClientOnly" and h in _CLIENT_ONLY_ABILITY_DYNAMIC_FLOAT_DEFAULTS:
                    out[h] = _CLIENT_ONLY_ABILITY_DYNAMIC_FLOAT_DEFAULTS[h]
                elif rtype == "None" and h in _ABILITY_NONE_DYNAMIC_FLOAT_DEFAULTS:
                    out[h] = _ABILITY_NONE_DYNAMIC_FLOAT_DEFAULTS[h]
        return out

    def load_character(
        self,
        avatar_id: int,
        *,
        eidolon: int = 0,
        trained_levels: Optional[Mapping[str, int]] = None,
        enhanced: bool = False,
        disabled_traces: Optional[Sequence[str]] = None,
    ) -> CompiledCharacterSpec:
        """编译指定角色的配置、技能 AST、Modifier 与全参数上下文。"""
        def _clone_spec(spec: CompiledCharacterSpec) -> CompiledCharacterSpec:
            return CompiledCharacterSpec(
                unit_id=spec.unit_id,
                is_servant=spec.is_servant,
                config=spec.config,
                abilities=spec.abilities,
                global_modifiers=spec.global_modifiers,
                global_templates=spec.global_templates,
                dynamic_floats=dict(spec.dynamic_floats),
                skill_levels=dict(spec.skill_levels),
                eidolon=spec.eidolon,
                unlocked_ranks=set(spec.unlocked_ranks),
                servant_id=spec.servant_id,
                extra_passive_abilities=spec.extra_passive_abilities,
                uses_special_sp=spec.uses_special_sp,
                enhanced=spec.enhanced,
                ability_stance_lists=spec.ability_stance_lists,
                disabled_traces=spec.disabled_traces,
            )

        disabled_set = frozenset(str(x).strip() for x in (disabled_traces or ()) if str(x).strip())
        cache_key = (
            int(avatar_id),
            int(eidolon),
            tuple(sorted((str(k), int(v)) for k, v in (trained_levels or {}).items())),
            bool(enhanced),
            tuple(sorted(disabled_set)),
        )
        cached = self._compiled_char_cache.get(cache_key)
        if cached is not None:
            return _clone_spec(cached)

        self._ensure_avatars()
        self._ensure_servants()
        self.ensure_ability_index()

        av = self.get_avatar_config(int(avatar_id), enhanced=enhanced)
        cfg = self._read_json(av["JsonPath"])
        eff_levels = self.compute_effective_skill_levels(avatar_id, eidolon, trained_levels, enhanced=enhanced)
        dyn_floats = self.resolve_avatar_dynamic_floats(
            avatar_id, cfg, eidolon=eidolon, skill_levels=eff_levels, enhanced=enhanced, disabled_traces=disabled_set
        )

        # 收集该角色关联的所有 Ability（包含 SkillAbilityList 与 AbilityList）
        ability_names: List[str] = list(cfg.get("AbilityList", []))
        base_ability_set = set(ability_names)
        for item in cfg.get("SkillAbilityList", []):
            for ab_name in item.get("AbilityList", []):
                if ab_name not in ability_names:
                    ability_names.append(ab_name)

        # 收集 AvatarSkillTreeConfig.AbilityName 与已解锁 AvatarRankConfig.RankAbility
        self._ensure_avatar_trees()
        self._ensure_ranks()
        extra_passives: List[str] = []
        extra_seen: Set[str] = set()
        tree_map = self._get_avatar_tree_map(int(avatar_id), enhanced=enhanced)
        for tk, rows in tree_map.items():
            if tk in disabled_set:
                continue
            for row in rows:
                ab_n = str(row.get("AbilityName") or "").strip()
                anchor_n = str(row.get("Anchor") or "").strip()
                if ab_n in disabled_set or (anchor_n and anchor_n in disabled_set):
                    continue
                if ab_n and ab_n not in base_ability_set and ab_n not in extra_seen:
                    extra_seen.add(ab_n)
                    extra_passives.append(ab_n)
                    if ab_n not in ability_names:
                        ability_names.append(ab_n)
        for rid in av.get("RankIDList", []):
            r = self._ranks.get(int(rid))
            if not r or int(r.get("Rank", 99)) > int(eidolon):
                continue
            raw_rank_abs = r.get("RankAbility")
            rank_ab_list = raw_rank_abs if isinstance(raw_rank_abs, list) else ([raw_rank_abs] if raw_rank_abs else [])
            for ab_n in rank_ab_list:
                ab_s = str(ab_n or "").strip()
                if ab_s and ab_s not in base_ability_set and ab_s not in extra_seen:
                    extra_seen.add(ab_s)
                    extra_passives.append(ab_s)
                    if ab_s not in ability_names:
                        ability_names.append(ab_s)

        abilities: Dict[str, Dict[str, Any]] = {}
        for ab_name in ability_names:
            ab = self.get_ability(ab_name)
            if ab is not None:
                abilities[ab_name] = ab

        self._ensure_avatar_skills()
        ability_stance_lists = _build_ability_stance_lists(
            av.get("SkillList", []),
            eff_levels,
            self._avatar_skills,
            cfg.get("SkillAbilityList", []),
        )
        servant_id = 10000 + int(avatar_id)
        uses_special_sp = _node_uses_special_sp(abilities)
        spec = CompiledCharacterSpec(
            unit_id=int(avatar_id),
            is_servant=False,
            config=cfg,
            abilities=abilities,
            global_modifiers=self._global_mod_by_name,
            global_templates=self._global_tpl_by_name,
            dynamic_floats=dyn_floats,
            skill_levels=eff_levels,
            eidolon=eidolon,
            unlocked_ranks=set(range(1, eidolon + 1)),
            servant_id=servant_id if servant_id in self._servants else None,
            extra_passive_abilities=tuple(extra_passives),
            uses_special_sp=uses_special_sp,
            enhanced=bool(enhanced),
            ability_stance_lists=ability_stance_lists,
            disabled_traces=disabled_set,
        )
        self._compiled_char_cache[cache_key] = spec
        return _clone_spec(spec)

    def load_servant(
        self,
        servant_id: int,
        *,
        owner_avatar_id: Optional[int] = None,
        eidolon: int = 0,
        trained_levels: Optional[Mapping[str, int]] = None,
    ) -> CompiledCharacterSpec:
        """编译指定忆灵的配置、技能 AST 与全参数上下文。"""
        self._ensure_servants()
        self.ensure_ability_index()

        sv = self._servants[int(servant_id)]
        cfg = self._read_json(sv["Config"])
        aid = owner_avatar_id or (int(servant_id) - 10000)
        eff_levels = self.compute_effective_skill_levels(aid, eidolon, trained_levels)
        dyn_floats = self.resolve_servant_dynamic_floats(servant_id, cfg, owner_avatar_id=aid, eidolon=eidolon, skill_levels=eff_levels)

        ability_names: List[str] = list(cfg.get("AbilityList", []))
        for item in cfg.get("SkillAbilityList", []):
            for ab_name in item.get("AbilityList", []):
                if ab_name not in ability_names:
                    ability_names.append(ab_name)

        abilities: Dict[str, Dict[str, Any]] = {}
        for ab_name in ability_names:
            ab = self.get_ability(ab_name)
            if ab is not None:
                abilities[ab_name] = ab

        self._ensure_servant_skills()
        ability_stance_lists = _build_ability_stance_lists(
            sv.get("SkillIDList", []),
            eff_levels,
            self._servant_skills,
            cfg.get("SkillAbilityList", []),
        )
        return CompiledCharacterSpec(
            unit_id=int(servant_id),
            is_servant=True,
            config=cfg,
            abilities=abilities,
            global_modifiers=self._global_mod_by_name,
            global_templates=self._global_tpl_by_name,
            dynamic_floats=dyn_floats,
            skill_levels=eff_levels,
            eidolon=eidolon,
            unlocked_ranks=set(range(1, eidolon + 1)),
            servant_id=None,
            ability_stance_lists=ability_stance_lists,
        )

    def get_servant_base_inheritance(self, servant_id: int, eidolon: int = 0) -> Dict[str, Any]:
        """从 AvatarServantConfig 解析忆灵初始 HP / Speed 继承公式（#N 引用对应 HPSkill/SpeedSkill 参数）。"""
        self._ensure_servants()
        self._ensure_avatar_skills()
        sv = self._servants[int(servant_id)]
        aid = int(servant_id) - 10000
        eff_levels = self.compute_effective_skill_levels(aid, eidolon)

        def _parse_expr(val_str: Any, skill_id_key: str) -> float:
            s = str(val_str or "0").strip()
            if s.startswith("#"):
                idx = int(s[1:]) - 1
                sk_id = int(sv.get(skill_id_key, 0) or 0)
                lv = eff_levels.get(sk_id, 10)
                row = self._avatar_skills.get((sk_id, lv)) or self._avatar_skills.get((sk_id, 1))
                if row:
                    plist = row.get("ParamList", [])
                    return float(plist[idx].get("Value", 0.0)) if idx < len(plist) else 0.0
                return 0.0
            return float(s)

        return {
            "hp_base": _parse_expr(sv.get("HPBase"), "HPSkill"),
            "hp_inherit": _parse_expr(sv.get("HPInherit"), "HPSkill"),
            "speed_base": _parse_expr(sv.get("SpeedBase"), "SpeedSkill"),
            "speed_inherit": _parse_expr(sv.get("SpeedInherit"), "SpeedSkill"),
        }

    def get_relic_ability(self, set_id: int, pieces: int) -> Optional[Tuple[Dict[str, Any], Dict[int, float]]]:
        """获取遗器套装能力 AST 及其解析后的 SkillRelic 动态参数表。"""
        self._ensure_relics()
        row = self._relic_skills.get((int(set_id), int(pieces)))
        if not row or not row.get("AbilityName"):
            return None
        ab = self.get_ability(row["AbilityName"])
        if ab is None:
            return None
        dyn = self.resolve_ability_dynamic_floats(ab, relic_set_id=set_id, relic_pieces=pieces)
        return ab, dyn

    def get_equipment_ability(self, equip_id: int, superimposition: int = 1) -> Optional[Tuple[Dict[str, Any], Dict[int, float]]]:
        """获取光锥能力 AST 及其解析后的 SkillEquip 动态参数表。"""
        self._ensure_equipments()
        eq = self._equipments.get(int(equip_id))
        sk_id = int(eq["SkillID"]) if eq else int(equip_id)
        row = self._equip_skills.get((sk_id, int(superimposition)))
        if not row or not row.get("AbilityName"):
            return None
        ab = self.get_ability(row["AbilityName"])
        if ab is None:
            return None
        dyn = self.resolve_ability_dynamic_floats(ab, equip_id=equip_id, superimposition=superimposition)
        return ab, dyn
