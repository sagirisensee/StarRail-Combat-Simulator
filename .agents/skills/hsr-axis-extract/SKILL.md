---
name: hsr-axis-extract
description: >-
  Cheap, fast, token-minimal HSR combat axis extraction ("扒轴") from Bilibili/NGA/Hoyolab
  sources, local V2 JSONL battle logs, or feifeifox exports. Use when asked to extract,
  transcribe, or summarize a 0T/low-AV rotation/axis, hold timing, or pro player script
  and verify it with `hsr freerun`.
---

# HSR Axis Extraction ("扒轴") — Token-Minimal Workflow

Goal: extract an accurate, verifiable action sequence (`E/A/Q`, targets, ult-hold anchors, openings) using **minimum LLM tokens**. Always start at Tier 1; only escalate if the cheaper tier lacks the action sequence.

## Tiered Extraction Policy (Strict Order)

### Tier 1 — Text & Metadata First (Lowest Token Cost)
Never feed raw video or screenshots into the LLM when text exists:
1. Check **Bilibili description, pinned comment, chapter notes**, or **NGA / Hoyolab / TapTap** text guides via `search_web` first.
2. If a video URL is given and has captions/subtitles, fetch text locally with zero media tokens:
   ```bash
   yt-dlp --skip-download --write-subs --write-auto-sub --sub-langs "zh.*,en.*" -o "/tmp/axis_sub.%(ext)s" "<URL>"
   # Strip timestamps/tags and deduplicate repeated caption lines
   python3 -c 'import re,sys; s=open(sys.argv[1]).read(); s=re.sub(r"\d\d:\d\d:\d\d[.,]\d+.*|<[^>]+>|WEBVTT","",s); print("\n".join(dict.fromkeys(l.strip() for l in s.splitlines() if l.strip())))' /tmp/axis_sub*.vtt
   ```
3. Also fetch Bilibili video metadata only (`yt-dlp --dump-json --skip-download "<URL>" | jq '{title, description, chapters}'`).
4. Note whether the source is **speedrun/RNG-dependent (凹受击/凹暴击)**, **eidolon/LC-locked** (e.g. `DDD S5`, `E2`), or **stage-buff-specific**.

### Tier 2 — Local Structured Logs & Simulator Exports
**NEVER** dump raw JSONL, HTML, or bundled JS blobs into LLM context. Filter locally to action-level events only:
- **Local V2 JSONL battle log** (preferred when available):
  ```bash
  ./target/release/hsr inspect <case> --av <av> --av-window 1.0
  ./target/release/hsr reconcile <case> -v --av <av> --av-budget <av+1> --timeline
  ```
- **Quick local summary from V2 JSONL** (wave/AV/actor/skill/target only):
  ```bash
  jq -r 'select(.type=="TurnStart" or .type=="Action" or .type=="Skill" or .type=="Ult") | "\(.av // "")\t\(.type)\t\(.actor // .src // "")\t\(.skill // "")\t\(.target // "")"' <file.jsonl> | head -n 120
  ```
- **feifeifox JSON export**: extract only `team` (id/eidolon/lightcone/speed) and compact action/ultDelay fields via `jq` — drop relics, textmaps, and UI state.

### Tier 3 — Targeted Visual Fallback (Last Resort Only)
Only when neither text/captions nor structured logs contain the rotation:
- Extract **sparse low-res frames** only at cut/action transitions (e.g. `0.5–1 fps`, `scale=640:-1`), **never** full-video multimodal ingestion.
- Sample around the exact missing window using `-ss <start> -to <end>`:
  ```bash
  ffmpeg -ss 00:00:10 -to 00:00:45 -i "<video>" -vf "fps=0.5,scale=640:-1" -q:v 5 /tmp/axis_f_%03d.jpg
  ```
- Inspect the minimum frames needed to resolve ambiguous `E` vs `A`, ult timing, or target swaps, then discard `/tmp/axis_*`.

## Canonical Compact Output Schema

Always output **one dense Markdown table** (no verbose play-by-play prose):

```text
Setup: <stage_id/mode> | <team: char(Ex/LC Sx/SPD)> | opener=<slot|none> | tech=<on/off or per-slot> | assumptions=<e.g. S5 DDD, hit-RNG>
```

| wave | av | slot | act | target | hold_anchor | note |
|---:|---:|---|---|---|---|---|
| 1 | 0.0 | S1 | Q | self | start | opener buff |
| 1 | 52.1 | S2 | E | E1 | — | implant/break |
| 1 | 52.1 | S3 | Q | all | after:S2:A1 | DDD post-turn |

Conventions:
- `act`: `A` (basic), `E` (skill), `EA` (enhanced basic), `EE` (enhanced skill), `Q` (ult), `M` (memosprite), `EL` (elation/Aha skill), `T` (technique).
- `hold_anchor`: `—` (immediate), `after:<slot>:<A#|Q#>`, `during:<slot>:<A#>` (before cast), `after:break`, `after:phase`, `after:wave:<w>`, `after:aha:<#>`, `after:memo:<slot>:<#>`, `before:enemy:<#>`, `hold` (never cast in window).
- Record **only non-obvious inflection points** below the table (max 5 bullets):
  - **Break**: DDD stagger timing, exo-toughness / chip-to-break holds, Fugue/weakness-ignore target choice (DPS vs AoE sustain).
  - **Elation**: post-Aha-extra ult holds, hidden-score/Punchline threshold banks, support-ult → carry-ult pairing.
  - **Remembrance**: memosprite summon/self-destruct anchors, vuln-before-memo-turn (`during`), team-energy-activator ult timing, `Fever` SP rhythm.
  - **DoT**: same-AV apply→buff→detonate order, pre-enemy-turn (`before:enemy`) detonation inserts, zone uptime across waves.
  - **SP / Energy gaps**: note where an extracted action relies on unguaranteed enemy hit-energy or crit/target RNG.

## Verification Loop (Mandatory When Matching a Local Case)

After extracting an axis for a stage present in our repo:
1. Run our Rust simulator (with `--av-budget` / `--av` capped tight during iteration):
   ```bash
   ./target/release/hsr freerun --from-log <case> --av <target_av+5> --policy "<Name=EA,...>" --timeline
   ```
   (Or encode full script via `--config <path.json>` dumped from `--dump-config`.)
2. Check **Legality Audit**, AV drift, SP balance, and energy sufficiency at every `Q` / `hold_anchor`.
3. Flag discrepancies explicitly as **panel/SPD diff**, **RNG hit-energy**, **stage-buff diff**, or **sim mechanic gap** — never silently invent missing energy/SP.
