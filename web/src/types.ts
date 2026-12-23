export type RoutePage = 'upload' | 'timeline' | 'battle' | 'sandbox';

export type ActionSide = 'ally' | 'enemy' | 'system';

export type ChallengeMode = 'MoC' | 'Peak' | 'AS' | 'PF' | 'Other';

export type ScoringMode = 'moc_cycle' | 'anomaly_av' | 'as_av' | 'pf_score';

export interface StatTriple {
  total: number;
  base: number;
  bonus: number;
}

export interface RelicSubAffixInfo {
  name: string;
  value?: number;
  is_pct?: boolean;
  count?: number;
  low_rolls?: number;
  mid_rolls?: number;
  high_rolls?: number;
}

export interface DbRelicInfo {
  slot: number;
  slot_name: string;
  set_id: number;
  set_name: string;
  level: number;
  main_affix_name: string;
  main_affix_val: number;
  is_main_pct: boolean;
  sub_affixes: RelicSubAffixInfo[];
}

export interface StatSourceInfo {
  source: string;
  category: string;
  stat_key: string;
  value: number;
  is_pct: boolean;
  in_battle_only: boolean;
}

export interface CharacterDbMatch {
  profile_name: string;
  relics: DbRelicInfo[];
  sources: Record<string, StatSourceInfo[]>;
  substat_summary?: {
    total_rolls: number;
    low_rolls: number;
    mid_rolls: number;
    high_rolls: number;
    quality_score: number;
    by_stat: Record<string, number>;
  } | null;
}

export interface CharacterCard {
  uid: number;
  slot: number;
  name: string;
  element: string;
  element_cn: string;
  path: string;
  path_cn: string;
  rarity: number;
  level: number;
  promotion: number;
  eidolon: number;
  enhanced: boolean;
  max_energy: number;
  initial_energy: number;
  aggro: number;
  light_cone: {
    id: number;
    name: string;
    rank: number;
    level: number;
    path: string;
    rarity: number;
  } | null;
  relic_sets: Array<{
    id: number;
    name: string;
    count: number;
  }>;
  stats: {
    hp: StatTriple;
    atk: StatTriple;
    def: StatTriple;
    spd: StatTriple;
    crit_rate: number;
    crit_dmg: number;
    break_effect: number;
    err: number;
    ehr: number;
    res: number;
    outgoing_healing: number;
    elation: number;
    dmg_boost: number;
    elem_dmg_boost: number;
  };
  db_match?: CharacterDbMatch | null;
}

export type TargetScope =
  | 'single_enemy'
  | 'blast'
  | 'all_enemies'
  | 'single_ally'
  | 'all_allies'
  | 'self'
  | 'bounce'
  | '';

export interface ActionEnergyChange {
  actor: string;
  before: number;
  after: number;
  delta: number;
}

export interface VisibleStatusBadge {
  id: string;
  name: string;
  type: 'Buff' | 'Debuff' | 'Other' | string;
  layer: number;
  life_time: number | null;
  caster?: string;
}

export interface ActionAllySnapshot {
  name: string;
  avatar_id: number;
  element: string;
  is_memosprite?: boolean;
  master_name?: string | null;
  alive: boolean;
  current_hp: number;
  max_hp: number;
  shield: number;
  energy: number;
  max_energy: number;
  speed?: number;
  remaining_av?: number | null;
  buff_count: number;
  buffs: VisibleStatusBadge[];
}

export interface ActionEnemySnapshot {
  name: string;
  is_boss: boolean;
  current_hp: number;
  max_hp: number;
  shield: number;
  current_toughness: number;
  max_toughness: number;
  is_broken: boolean;
  buff_count: number;
  buffs: VisibleStatusBadge[];
}

export interface ActionBattleState {
  sp: number | null;
  max_sp: number;
  allies: ActionAllySnapshot[];
  enemies: ActionEnemySnapshot[];
}

export interface TimelineAction {
  seq: number;
  av: number;
  cycle: number;
  wave: number;
  side: ActionSide;
  actor: string;
  actor_uid: number | null;
  is_enemy: boolean;
  is_ult: boolean;
  is_aha: boolean;
  is_extra: boolean;
  is_followup: boolean;
  operable?: boolean;
  action_type: string;
  skill_id: number;
  skill_name: string;
  targets: string[];
  target_scope?: TargetScope;
  damage: number;
  damage_by_type: Record<string, number>;
  damage_by_target?: Record<string, number>;
  turn_index_for_actor: number | null;
  ult_index_for_actor: number | null;
  sp_after: number | null;
  sp_delta?: number;
  energy_changes?: ActionEnergyChange[];
  heal_total?: number;
  shield_total?: number;
  state_after?: ActionBattleState | null;
  note: string;
}

export interface UltAnchor {
  window?: string;
  actor?: string;
  action?: number;
  wave?: number;
  hold_never?: boolean;
}

export interface MemberPlan {
  member: string;
  rotation?: string;
  actions?: Record<string, 'skill' | 'basic'>;
  targets?: Record<string, string>;
  default_target?: string;
  ult_targets?: Record<string, string>;
  ult_delays?: Record<string, UltAnchor>;
  auto_ult?: boolean;
}

export interface PlanLock {
  actions?: Record<string, number>;
  ults?: Record<string, number>;
}

export interface RotationPlan {
  aim: string;
  members: MemberPlan[];
  ult_order?: string[];
  lock?: PlanLock;
}

export interface LogMeta {
  filename?: string;
  stage_id: number;
  stage_name: string;
  challenge_mode?: ChallengeMode | string;
  challenge_mode_label?: string;
  scoring_mode?: ScoringMode | string;
  scoring_mode_label?: string;
  maze_buff_ids?: number[];
  extra_maze_buff_ids?: number[];
  maze_buff_names?: string[];
  entry_element?: string | null;
  entry_toughness?: number;
  team_leader?: string | null;
  enemy_retarget_overrides?: Record<string, string>;
  wave_count?: number;
  max_cycles?: number;
  final_av: number;
  final_cycle: number;
  moc_cycles?: number;
  global_cycle?: number;
  final_wave_av?: number;
  wave_avs?: number[];
  final_wave?: number;
  cleared?: boolean;
  team_wiped?: boolean;
  total_damage: number;
  damage_in_150av?: number;
  peak_150av_damage?: {
    damage: number;
    start_av: number;
    end_av: number;
  };
  dpav: number;
  turn_count: number;
  ult_count: number;
  operable_count?: number;
  hits_taken?: number;
  support_skills?: number;
  downed_count?: number;
  remaining_hp_share?: number;
  enemy_names?: string[];
  technique_users?: string[];
}

export interface WorkspaceSession {
  meta: LogMeta;
  pre_battle_team: Record<string, unknown>[];
  characters: CharacterCard[];
  timeline: TimelineAction[];
  damage_by_owner: Record<string, number>;
  damage_by_type: Record<string, number>;
  inferred_plan: RotationPlan;
  diagnostics?: string[];
  source_kind?: 'log' | 'demo' | 'vm';
}

export interface AxisSnapshot {
  meta: LogMeta;
  timeline: TimelineAction[];
  damage_by_owner: Record<string, number>;
  damage_by_type: Record<string, number>;
  plan: RotationPlan | null;
  source: 'log' | 'sim';
}

export interface MemberSummary {
  name: string;
  uid: number;
  base_speed: number;
  in_battle_speed: number;
  turn_count: number;
  ult_count: number;
  extra_count: number;
  followup_count: number;
  damage: number;
  hit_count: number;
  damage_share: number;
  current_energy: number;
  max_energy: number;
  current_hp: number;
  max_hp: number;
}

export interface RemainingEnemyInfo {
  name: string;
  is_boss: boolean;
  current_hp: number;
  max_hp: number;
  is_infinite_hp: boolean;
  phase: number;
  max_phase: number;
  current_toughness: number;
  max_toughness: number;
  is_broken: boolean;
  level: number;
}

export interface SimulateResponse {
  meta: LogMeta;
  damage_by_owner: Record<string, number>;
  hits_by_owner?: Record<string, number>;
  damage_by_type: Record<string, number>;
  member_summaries?: MemberSummary[];
  remaining_enemies?: RemainingEnemyInfo[];
  action_counts: Record<string, number>;
  ult_counts: Record<string, number>;
  extra_counts?: Record<string, number>;
  followup_counts?: Record<string, number>;
  timeline: TimelineAction[];
  plan: RotationPlan;
  diagnostics: string[];
}

export interface CatalogLightCone {
  id: number;
  name: string;
  path: string;
  path_cn: string;
  rarity: number;
}

export interface CatalogRelicSet {
  id: number;
  name: string;
  is_planar: boolean;
}

export interface CatalogResponse {
  light_cones: CatalogLightCone[];
  relic_sets: CatalogRelicSet[];
}

export interface SandboxSimulateResponse extends SimulateResponse {
  sandbox: {
    enemy_count: number;
    enemy_level: number;
    weakness_match: boolean;
    base_res: number;
    enemy_toughness: number;
    always_broken?: boolean;
    ignore_elation_debt?: boolean;
    av_budget: number;
    optimized: boolean;
    best_policies: Record<string, string>;
    ally_targets?: string[];
  };
}

export interface SavedSandboxTimelineStep {
  seq: number;
  av: number;
  cycle: number;
  wave: number;
  actor: string;
  action_type: string;
  skill_name: string;
  targets: string[];
  damage: number;
  sp_after: number | null;
}

export interface SavedSandboxRun {
  id: string;
  label: string;
  created_at: number;
  enemy_count: 1 | 3 | 5;
  enemy_level: number;
  av_budget: number;
  weakness_match: boolean;
  always_broken?: boolean;
  crit_mode: string;
  optimized: boolean;
  total_damage: number;
  dpav100: number;
  damage_in_150av: number;
  peak_150av_damage: number;
  peak_150av_range: string;
  damage_by_owner: Record<string, number>;
  hits_by_owner: Record<string, number>;
  damage_by_type: Record<string, number>;
  best_policies: Record<string, string>;
  timeline?: SavedSandboxTimelineStep[];
  config_snapshot?: string;
}

export interface SavedTeam {
  id: string;
  name: string;
  signature: string;
  created_at: number;
  meta: LogMeta;
  characters: CharacterCard[];
  pre_battle_team: Record<string, unknown>[];
  inferred_plan: RotationPlan;
}

export interface ReconcileSummary {
  stage_id: number;
  total_err: number;
  max_turn_err: number;
  turn_matched: number;
  turn_total: number;
  ult_matched: number;
  ult_total: number;
  enemy_hit_mismatches_count: number;
  sp_granted: number;
  ult_energy_granted: number;
  golden_total_damage: number;
  sim_total_damage: number;
  passed: boolean;
}

export interface SampleLogItem {
  filename: string;
  stage_id: number;
  stage_name: string;
  challenge_mode?: ChallengeMode | string;
  challenge_mode_label?: string;
  scoring_mode?: ScoringMode | string;
  scoring_mode_label?: string;
  team_names: string[];
  size_kb: number;
  is_golden: boolean;
}

export interface SearchOutcomeSummary {
  cleared: boolean;
  downed_count: number;
  final_av: number;
  final_cycle: number;
  moc_cycles?: number;
  final_wave_av?: number;
  wave_avs?: number[];
  scoring_mode?: ScoringMode | string;
  remaining_hp_share: number;
  total_damage: number;
  hits_taken: number;
  support_skills: number;
  override_count: number;
}

export interface BasicReason {
  member: string;
  category: string;
  key: string;
  value: string;
  reason: string;
}

export interface HitSensitivityItem {
  hit_index: number;
  av: number;
  cycle: number;
  wave: number;
  attacker_name: string;
  baseline_target: string;
  baseline_probability: number;
  candidates: string[];
  risk_level: 'high' | 'medium' | 'low';
  max_av_delta: number;
  min_av_delta: number;
  max_damage_delta: number;
  clear_rate_at_hit: number;
  alternatives: Array<{
    target_name: string;
    probability: number;
    cleared: boolean;
    team_wiped: boolean;
    final_av: number;
    final_cycle: number;
    total_damage: number;
    av_delta: number;
    damage_delta: number;
    status_changed: boolean;
    timeline_diverged: boolean;
  }>;
}

export interface HitSensitivityReport {
  stage_id: number;
  seed: number;
  total_enemy_hits: number;
  analyzed_hits: number;
  high_risk_count: number;
  mc_runs: number;
  mc_crit_mode: string | null;
  mc_clear_rate: number | null;
  mc_zero_cycle_rate: number | null;
  items: HitSensitivityItem[];
}

export interface OptimizeProgressEvent {
  phase: string;
  progress: number;
  message: string;
  challenge_mode?: ChallengeMode | string;
  scoring_mode?: ScoringMode | string;
  evaluations?: number;
  cache_hits?: number;
  early_stops?: number;
  workers_used?: number;
  elapsed_s?: number;
  llm_notes?: string[];
  best?: {
    cleared: boolean;
    final_cycle: number;
    final_av: number;
    final_wave_av?: number;
    moc_cycles?: number;
    remaining_hp_share?: number;
    total_damage: number;
    downed_count: number;
    override_count: number;
  };
}

export interface PlanDiffItem {
  member: string;
  field: string;
  label: string;
  before: string | null;
  after: string | null;
  kind: 'added' | 'removed' | 'changed';
}

export interface OptimizeSummary {
  status: 'improved' | 'simplified' | 'unchanged' | 'not_better';
  headline: string;
  detail: string;
  av_delta: number;
  cycle_delta: number;
  damage_delta: number;
  hits_delta: number;
  sp_delta: number;
  override_delta: number;
}

export interface OptimizeTopCandidate {
  phase: string;
  lane: number;
  outcome: SearchOutcomeSummary;
  override_count: number;
  diff_count: number;
}

export interface OptimizeResult {
  mode: 'local' | 'hybrid_llm';
  compare_source?: 'real_log' | 'vm_baseline';
  challenge_mode?: ChallengeMode | string;
  challenge_mode_label?: string;
  scoring_mode?: ScoringMode | string;
  scoring_mode_label?: string;
  baseline: SimulateResponse;
  optimized: SimulateResponse;
  baseline_outcome: SearchOutcomeSummary;
  vm_baseline_outcome?: SearchOutcomeSummary | null;
  optimized_outcome: SearchOutcomeSummary;
  baseline_plan?: RotationPlan;
  simplified_plan: RotationPlan;
  best_plan: RotationPlan;
  plan_diffs?: PlanDiffItem[];
  summary?: OptimizeSummary;
  top_candidates?: OptimizeTopCandidate[];
  reasons: BasicReason[];
  stats: {
    evaluations: number;
    cache_hits: number;
    early_stops: number;
    lanes_completed: number;
    cancelled: boolean;
    workers_used?: number;
    elapsed_s?: number;
  };
  llm_notes: string[];
  llm_error: string | null;
  sensitivity: HitSensitivityReport | null;
}

export interface StageModifierInfo {
  name: string;
  display_name?: string | null;
  desc?: string | null;
  status_type?: 'Buff' | 'Debuff' | 'Other' | string | null;
  can_dispel?: boolean | null;
  is_visible?: boolean;
  is_aura_host?: boolean;
  is_skill_icon?: boolean;
  layer: number;
  max_layer: number;
  life_time: number | null;
  caster: string;
}

export interface StageAllyUnit {
  name: string;
  avatar_id: number;
  element: string;
  path: string;
  is_memosprite: boolean;
  master_name: string | null;
  alive: boolean;
  current_hp: number;
  max_hp: number;
  shield: number;
  energy: number;
  max_energy: number;
  uses_special_sp?: boolean;
  extra_special_sp?: number;
  boost_points?: number;
  can_ult: boolean;
  ult_target_side?: 'ally' | 'enemy' | 'none';
  ult_candidates?: string[];
  speed: number;
  remaining_av: number | null;
  modifiers: StageModifierInfo[];
}

export interface StageEnemyUnit {
  name: string;
  is_boss: boolean;
  alive: boolean;
  current_hp: number;
  max_hp: number;
  shield: number;
  current_toughness: number;
  max_toughness: number;
  is_broken: boolean;
  exo_toughness_active?: boolean;
  current_exo_toughness?: number;
  max_exo_toughness?: number;
  weaknesses: string[];
  speed: number;
  remaining_av: number | null;
  modifiers: StageModifierInfo[];
}

export interface ActionBarToken {
  name: string;
  display_name?: string | null;
  is_enemy: boolean;
  is_countdown: boolean;
  is_battle_event?: boolean;
  is_elation_event?: boolean;
  is_memosprite: boolean;
  remaining_av: number;
  is_active: boolean;
  element: string;
  avatar_id: number;
}

export type ManualPrompt =
  | {
      kind: 'turn_action';
      actor: string;
      is_natural_turn: boolean;
      sp_cost: number;
      can_skill: boolean;
      skill_locked?: boolean;
      in_continuous_hold?: boolean;
      skill_target_side: 'ally' | 'enemy' | 'none';
      skill_targets: string[];
      basic_target_side: 'ally' | 'enemy' | 'none';
      basic_targets: string[];
      turn_index: number;
    }
  | {
      kind: 'insert_action';
      actor: string;
      is_memosprite: boolean;
      allow_stop: boolean;
      can_skill: boolean;
      skill_locked?: boolean;
      in_continuous_hold?: boolean;
      skill_target_side: 'ally' | 'enemy' | 'none';
      skill_targets: string[];
      basic_target_side: 'ally' | 'enemy' | 'none';
      basic_targets: string[];
    }
  | {
      kind: 'auto_turn';
      actor: string;
      is_memosprite: boolean;
      is_enemy: boolean;
    }
  | {
      kind: 'ultimate_window';
      window: string;
      window_label: string;
      turn_actor: string;
      trigger_actor: string;
      ready_ults: Array<{
        actor: string;
        energy: number;
        max_energy: number;
        target_side: 'ally' | 'enemy' | 'none';
        candidates: string[];
      }>;
    };

export interface ManualDecision {
  kind: 'turn' | 'insert' | 'ult' | 'ult_now' | 'proceed';
  actor?: string;
  before_actor?: string;
  action?: 'skill' | 'basic' | 'stop';
  target?: string | null;
  casts?: Array<{ actor: string; target?: string | null }>;
}

export interface ManualCombatHit {
  target: string;
  damage: number;
  element: string;
  is_crit: boolean;
  toughness_damage: number;
}

export interface ManualTimelineEvent {
  seq: number;
  av: number;
  cycle: number;
  wave: number;
  side: ActionSide;
  actor: string;
  is_enemy: boolean;
  is_ult: boolean;
  action_type: string;
  skill_id: number;
  skill_name: string;
  skill_display_name?: string | null;
  damage: number;
  sp_after: number | null;
  sp_delta?: number | null;
  draw_result?: 'grand_prize' | 'minor_prize' | null;
  targets?: string[];
  hits?: ManualCombatHit[];
}

export interface ManualBattleState {
  av: number;
  cycle: number;
  wave: number;
  sp: number;
  max_sp: number;
  has_elation_team?: boolean;
  elation_points: number;
  in_elation_time: boolean;
  use_rng?: boolean;
  rng_seed?: number;
  total_damage: number;
  cleared: boolean;
  team_wiped: boolean;
  active_actor: string;
  allies: StageAllyUnit[];
  enemies: StageEnemyUnit[];
  action_bar: ActionBarToken[];
  timeline: ManualTimelineEvent[];
  prompt: ManualPrompt | null;
}

export interface ManualStepResponse {
  status: 'awaiting_decision' | 'finished';
  state: ManualBattleState;
  decisions_consumed: number;
  recorded_decisions: Array<Record<string, unknown>>;
  derived_plan: RotationPlan;
}
