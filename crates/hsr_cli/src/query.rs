//! Pure-Rust official TurnBasedGameData / AbilityIndex / .NET Hash lookup CLI (`hsr query`).
//! Replaces legacy `scripts/inspect_ability.py`.

use hsr_data::{AbilityIndex, GameDataLoader};
use hsr_kernel::expr::dotnet_hash;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::path::Path;

fn print_query_usage() {
    eprintln!(
        "Usage:
  hsr query <SymbolOrSubstr> [--list] [--limit <20>] [--max-chars <4000>] [--full]
  hsr query --hash <int> [<int> ...]
  hsr query --buff <id>
  hsr query --equip <id>
  hsr query --monster <id>
  hsr query --battle-event <id>"
    );
}

fn truncate_pretty(val: &Value, max_chars: usize, full: bool) -> String {
    let s = serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
    if full || s.len() <= max_chars {
        return s;
    }
    let mut end = max_chars.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... [truncated, {} total chars; pass --full to show all]",
        &s[..end],
        s.len()
    )
}

fn collect_strings_for_hash(
    val: &Value,
    wanted: &FxHashSet<i32>,
    sym_name: &str,
    hits: &mut FxHashMap<i32, FxHashMap<String, Vec<String>>>,
) {
    match val {
        Value::String(s) => {
            if !s.is_empty() && s.len() <= 128 {
                let h = dotnet_hash(s);
                if wanted.contains(&h) {
                    let entry = hits.entry(h).or_default().entry(s.clone()).or_default();
                    if entry.len() < 8 && !entry.iter().any(|x| x == sym_name) {
                        entry.push(sym_name.to_string());
                    }
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_strings_for_hash(item, wanted, sym_name, hits);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if !k.is_empty() && k.len() <= 128 {
                    let h = dotnet_hash(k);
                    if wanted.contains(&h) {
                        let entry = hits.entry(h).or_default().entry(k.clone()).or_default();
                        if entry.len() < 8 && !entry.iter().any(|x| x == sym_name) {
                            entry.push(sym_name.to_string());
                        }
                    }
                }
                collect_strings_for_hash(v, wanted, sym_name, hits);
            }
        }
        _ => {}
    }
}

fn query_hashes(idx: &AbilityIndex, hashes: &[i32]) -> i32 {
    let wanted: FxHashSet<i32> = hashes.iter().copied().collect();
    let mut hits: FxHashMap<i32, FxHashMap<String, Vec<String>>> = FxHashMap::default();

    for (name, val) in &idx.abilities {
        collect_strings_for_hash(val, &wanted, name, &mut hits);
    }
    for (name, val) in &idx.global_modifiers {
        collect_strings_for_hash(val, &wanted, name, &mut hits);
    }
    for (name, tasks) in &idx.global_templates {
        for t in tasks {
            collect_strings_for_hash(t, &wanted, name, &mut hits);
        }
    }

    for &h in hashes {
        println!("=== Hash {h} ===");
        if let Some(map) = hits.get(&h) {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for k in keys {
                let refs = &map[k];
                println!("  {k}  (refs: {})", refs.join(", "));
            }
        } else {
            println!("  (no matching key/string found in AbilityIndex)");
        }
    }
    0
}

fn query_excel_by_id(
    loader: &mut GameDataLoader,
    files: &[(&str, &str)],
    id: i64,
    max_chars: usize,
    full: bool,
) -> i32 {
    let mut found = 0usize;
    for &(file, field) in files {
        match loader.read_excel_rows(file) {
            Ok(rows) => {
                for row in rows {
                    if row.get(field).and_then(Value::as_i64) == Some(id) {
                        println!("=== {file} ({field}={id}) ===");
                        println!("{}", truncate_pretty(&row, max_chars, full));
                        found += 1;
                    }
                }
            }
            Err(e) => {
                eprintln!("[WARN] failed to read {file}: {e}");
            }
        }
    }
    if found == 0 {
        eprintln!("No rows matched ID {id}.");
        return 1;
    }
    0
}

pub fn run_query(repo_root: &Path, raw_args: &[String]) -> i32 {
    if raw_args.is_empty() || raw_args.iter().any(|a| a == "-h" || a == "--help") {
        print_query_usage();
        return 0;
    }

    let mut symbol: Option<String> = None;
    let mut list_only = false;
    let mut limit = 20usize;
    let mut max_chars = 4000usize;
    let mut full = false;
    let mut hashes: Vec<i32> = Vec::new();
    let mut buff_id: Option<i64> = None;
    let mut equip_id: Option<i64> = None;
    let mut monster_id: Option<i64> = None;
    let mut battle_event_id: Option<i64> = None;

    let mut i = 0usize;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--list" => list_only = true,
            "--full" => full = true,
            "--limit" => {
                i += 1;
                if let Some(v) = raw_args.get(i).and_then(|s| s.parse().ok()) {
                    limit = v;
                }
            }
            "--max-chars" => {
                i += 1;
                if let Some(v) = raw_args.get(i).and_then(|s| s.parse().ok()) {
                    max_chars = v;
                }
            }
            "--hash" => {
                while let Some(next) = raw_args.get(i + 1) {
                    if let Ok(h) = next.parse::<i32>() {
                        hashes.push(h);
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            "--buff" => {
                i += 1;
                buff_id = raw_args.get(i).and_then(|s| s.parse().ok());
            }
            "--equip" => {
                i += 1;
                equip_id = raw_args.get(i).and_then(|s| s.parse().ok());
            }
            "--monster" => {
                i += 1;
                monster_id = raw_args.get(i).and_then(|s| s.parse().ok());
            }
            "--battle-event" => {
                i += 1;
                battle_event_id = raw_args.get(i).and_then(|s| s.parse().ok());
            }
            arg if !arg.starts_with('-') && symbol.is_none() => {
                symbol = Some(arg.to_string());
            }
            other => {
                eprintln!("Unknown query argument: {other}");
                print_query_usage();
                return 2;
            }
        }
        i += 1;
    }

    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let mut loader = GameDataLoader::new(&data_root);

    if let Some(id) = buff_id {
        return query_excel_by_id(&mut loader, &[("MazeBuff.json", "ID")], id, max_chars, full);
    }
    if let Some(id) = equip_id {
        return query_excel_by_id(
            &mut loader,
            &[
                ("EquipmentConfig.json", "EquipmentID"),
                ("EquipmentSkillConfig.json", "SkillID"),
            ],
            id,
            max_chars,
            full,
        );
    }
    if let Some(id) = monster_id {
        return query_excel_by_id(
            &mut loader,
            &[
                ("MonsterConfig.json", "MonsterID"),
                ("MonsterTemplateConfig.json", "MonsterTemplateID"),
            ],
            id,
            max_chars,
            full,
        );
    }
    if let Some(id) = battle_event_id {
        return query_excel_by_id(
            &mut loader,
            &[
                ("BattleEventConfig.json", "BattleEventID"),
                ("BattleEventData.json", "BattleEventID"),
            ],
            id,
            max_chars,
            full,
        );
    }

    let idx = match AbilityIndex::load_from_root(&data_root) {
        Ok(idx) => idx,
        Err(e) => {
            eprintln!("Failed to load AbilityIndex: {e}");
            return 2;
        }
    };

    if !hashes.is_empty() {
        return query_hashes(&idx, &hashes);
    }

    let Some(q) = symbol else {
        print_query_usage();
        return 2;
    };
    let q_low = q.to_ascii_lowercase();

    // Exact match first across Ability / GlobalModifier / InnerModifier / GlobalTemplate / TargetAlias
    if let Some(val) = idx.abilities.get(&q) {
        let src = idx.symbol_sources.get(&q).map(String::as_str).unwrap_or("?");
        println!("=== Ability: {q} ({src}) ===");
        println!("{}", truncate_pretty(val, max_chars, full));
        return 0;
    }
    if let Some(val) = idx.global_modifiers.get(&q) {
        let src = idx.symbol_sources.get(&q).map(String::as_str).unwrap_or("?");
        println!("=== GlobalModifier: {q} ({src}) ===");
        println!("{}", truncate_pretty(val, max_chars, full));
        return 0;
    }
    if let Some((ab_name, src)) = idx.ability_modifier_sources.get(&q) {
        if let Some(mval) = idx
            .abilities
            .get(ab_name)
            .and_then(|a| a.get("Modifiers"))
            .and_then(|m| m.get(&q))
        {
            println!("=== InnerModifier: {q} in Ability {ab_name} ({src}) ===");
            println!("{}", truncate_pretty(mval, max_chars, full));
            return 0;
        }
    }
    if let Some(tasks) = idx.global_templates.get(&q) {
        let src = idx.symbol_sources.get(&q).map(String::as_str).unwrap_or("?");
        println!("=== GlobalTemplate: {q} ({src}) ===");
        println!("{}", truncate_pretty(&Value::Array(tasks.clone()), max_chars, full));
        return 0;
    }

    // Substring match
    let mut matches: Vec<(&str, String)> = Vec::new();
    for k in idx.abilities.keys() {
        if k.to_ascii_lowercase().contains(&q_low) {
            matches.push(("Ability", k.clone()));
        }
    }
    for k in idx.global_modifiers.keys() {
        if k.to_ascii_lowercase().contains(&q_low) {
            matches.push(("GlobalModifier", k.clone()));
        }
    }
    for k in idx.ability_modifier_sources.keys() {
        if k.to_ascii_lowercase().contains(&q_low) {
            matches.push(("InnerModifier", k.clone()));
        }
    }
    for k in idx.global_templates.keys() {
        if k.to_ascii_lowercase().contains(&q_low) {
            matches.push(("GlobalTemplate", k.clone()));
        }
    }
    matches.sort();

    if matches.is_empty() {
        eprintln!("No symbol matched '{q}'.");
        return 1;
    }

    println!("Matched {} symbols (showing up to {limit}):", matches.len());
    for (kind, name) in matches.iter().take(limit) {
        let src = idx
            .symbol_sources
            .get(name)
            .map(String::as_str)
            .or_else(|| {
                idx.ability_modifier_sources
                    .get(name)
                    .map(|(_, s)| s.as_str())
            })
            .unwrap_or("?");
        println!("  [{kind:<14}] {name}  ({src})");
    }

    if !list_only && matches.len() == 1 {
        let (_, only_name) = &matches[0];
        return run_query(repo_root, &[only_name.clone()]);
    }
    0
}
