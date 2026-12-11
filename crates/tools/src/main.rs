//! Tools binary: `vox`, `mapcheck`, `replay`, `credits`, `bots` subcommands.
//! See docs/TOOLS.md. Errors are reported on stderr with a nonzero exit
//! code; nothing here panics on bad input.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tools::mapbench;
use tools::mapcheck;
use tools::{
    builtin_replay_scenario, parse_vox_file, replay_digest, vox_import_to_brmp_bytes, vox_stats,
    vox_stats_json,
};

const HELP: &str = "\
battle-royale tools
  vox [--json] <file.vox> [out.dump|.brmp] import a MagicaVoxel .vox model, print stats (+ optional dump/BRMP output)
  mapcheck <dump> [spawns.txt] validate a voxel dump (see `mapcheck --help`)
  mapbench [active|fixed|procedural] headless map stats: dims/faces/draw-call est/BRMP size (default active, honors BR_MAP)
  replay [--json] --selftest run the built-in replay scenario, print its digest
  credits [--json] [MANIFEST] print credits grouped by license (default assets/MANIFEST.csv)
  bots                 headless server+bots harness (server crate, see crates/server)
  help                 this text";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("help") | Some("--help") | Some("-h") | None => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        Some("bots") => {
            println!("bots: see crates/server --bots (in-process harness, server crate)");
            ExitCode::SUCCESS
        }
        Some("vox") => cmd_vox(&args[2..]),
        Some("mapcheck") => cmd_mapcheck(&args[2..]),
        Some("mapbench") => cmd_mapbench(&args[2..]),
        Some("replay") => cmd_replay(&args[2..]),
        Some("credits") => cmd_credits(&args[2..]),
        Some(other) => {
            eprintln!("unknown subcommand {other} (try `help`)");
            ExitCode::from(2)
        }
    }
}

fn cmd_mapbench(args: &[String]) -> ExitCode {
    // run_cli returns 0 (ok) or 2 (usage).
    ExitCode::from(mapbench::run_cli(args) as u8)
}

fn cmd_mapcheck(args: &[String]) -> ExitCode {
    // run_cli returns 0 (pass), 1 (validation errors) or 2 (usage/IO/format).
    ExitCode::from(mapcheck::run_cli(args) as u8)
}

fn cmd_vox(args: &[String]) -> ExitCode {
    let json = args.iter().any(|a| a == "--json");
    let filtered: Vec<String> = args.iter().filter(|a| *a != "--json").cloned().collect();
    if filtered.is_empty() || filtered.len() > 2 {
        eprintln!("usage: tools vox [--json] <file.vox> [out.dump|.brmp]");
        return ExitCode::from(2);
    }
    let path = filtered[0].as_str();
    let out = filtered.get(1).map(|s| s.as_str());
    match parse_vox_file(Path::new(path)) {
        Ok(import) => {
            let s = vox_stats(&import);
            if json {
                println!("{}", vox_stats_json(&import, &s));
            } else {
                println!("file: {path}");
                println!(
                    "dims (grid x,y,z): {} x {} x {}",
                    s.dims.x, s.dims.y, s.dims.z
                );
                println!("voxels in XYZI: {}", import.voxel_count);
                println!("occupied cells: {}", s.voxel_count);
                println!("distinct colors used: {}", s.distinct_colors);
                println!(
                    "occupied bounds min {:?} max {:?}",
                    s.bounds.min, s.bounds.max
                );
                let used: Vec<String> = s
                    .palette_counts
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| **c > 0)
                    .map(|(i, c)| format!("{i}:{c}"))
                    .collect();
                if !used.is_empty() {
                    println!("palette counts (index:count): {}", used.join(" "));
                }
            }
            // File-write confirmations go to stderr in JSON mode so
            // stdout stays a single JSON object.
            let say = |msg: String| {
                if json {
                    eprintln!("{msg}");
                } else {
                    println!("{msg}");
                }
            };
            if let Some(out) = out {
                let out_path = Path::new(out);
                let is_brmp = out_path
                    .extension()
                    .map(|e| e.eq_ignore_ascii_case("brmp"))
                    .unwrap_or(false);
                if is_brmp {
                    // BRMP output: full palette + grid ids, readable by
                    // `mapcheck` and loadable via BR_MAP_FILE. Map name is
                    // the .vox file stem.
                    let name = Path::new(path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "vox-import".to_string());
                    let bytes = vox_import_to_brmp_bytes(&import, &name);
                    match std::fs::write(out_path, &bytes) {
                        Ok(()) => {
                            say(format!("wrote BRMP: {out} ({} bytes)", bytes.len()));
                            return ExitCode::SUCCESS;
                        }
                        Err(e) => {
                            eprintln!("vox: cannot write BRMP {out}: {e}");
                            return ExitCode::FAILURE;
                        }
                    }
                }
                match mapcheck::write_dump(&import.grid, out_path) {
                    Ok(len) => {
                        say(format!("wrote dump: {out} ({len} bytes)"));
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("vox: cannot write dump {out}: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("vox: {path}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// JSON rendering of the replay selftest result (digest as hex string,
/// matching the text `0x{digest:016x}` format).
fn replay_selftest_json(inputs: usize, digest: u64, final_pos: glam::Vec3) -> String {
    format!(
        "{{\n  \"inputs\": {inputs},\n  \"digest\": \"0x{digest:016x}\",\n  \"final_pos\": [{}, {}, {}]\n}}",
        final_pos.x, final_pos.y, final_pos.z
    )
}

fn cmd_replay(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--selftest") {
        let (inputs, world, cfg, spawn) = builtin_replay_scenario();
        let digest = replay_digest(&inputs, &world, &cfg, &spawn);
        let mut st = spawn;
        for inp in &inputs {
            st = shared::step(&st, inp, cfg.tick_dt(), &world, &cfg);
        }
        if args.iter().any(|a| a == "--json") {
            println!("{}", replay_selftest_json(inputs.len(), digest, st.pos));
        } else {
            println!("replay selftest: {} inputs", inputs.len());
            println!("digest: 0x{digest:016x}");
            println!("final pos: {:?}", st.pos);
        }
        ExitCode::SUCCESS
    } else {
        eprintln!("usage: tools replay [--json] --selftest");
        ExitCode::from(2)
    }
}

/// Minimal CSV row split honoring double quotes (manifest fields are simple;
/// full RFC 4180 quoting is handled well enough for owner-filled rows).
fn split_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if in_quotes && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// One manifest row, structured for both the text and JSON renderers.
#[derive(Debug, Clone, PartialEq)]
struct CreditRow {
    license: String,
    file: String,
    id: String,
    author: String,
    modified: String,
    attribution_required: bool,
}

fn render_credit_entry(row: &CreditRow) -> String {
    let mut entry = format!("- `{}`", row.file);
    if !row.id.is_empty() {
        entry.push_str(&format!(" (id `{}`)", row.id));
    }
    if !row.author.is_empty() {
        entry.push_str(&format!(" — {}", row.author));
    }
    if row.attribution_required {
        entry.push_str(" — **attribution required**");
    }
    if !row.modified.is_empty() {
        entry.push_str(&format!("; modified: {}", row.modified));
    }
    entry
}

fn credits_json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Render grouped credits as one JSON object (licenses sorted via
/// BTreeMap; entries keep manifest order within each license).
fn credits_to_json(manifest: &str, rows: &[CreditRow]) -> String {
    let mut by_license: BTreeMap<&str, Vec<&CreditRow>> = BTreeMap::new();
    for row in rows {
        by_license
            .entry(row.license.as_str())
            .or_default()
            .push(row);
    }
    let mut out = String::from("{\n");
    out.push_str(&format!(
        "  \"manifest\": \"{}\",\n",
        credits_json_escape(manifest)
    ));
    if by_license.is_empty() {
        out.push_str("  \"licenses\": []\n");
    } else {
        out.push_str("  \"licenses\": [\n");
        let group_count = by_license.len();
        for (gi, (license, entries)) in by_license.iter().enumerate() {
            out.push_str(&format!(
                "    {{\"license\": \"{}\", \"entries\": [",
                credits_json_escape(license)
            ));
            for (ei, e) in entries.iter().enumerate() {
                if ei > 0 {
                    out.push_str(", ");
                }
                out.push_str(&format!(
                    "{{\"file\": \"{}\", \"id\": \"{}\", \"author\": \"{}\", \"modified\": \"{}\", \"attribution_required\": {}}}",
                    credits_json_escape(&e.file),
                    credits_json_escape(&e.id),
                    credits_json_escape(&e.author),
                    credits_json_escape(&e.modified),
                    e.attribution_required,
                ));
            }
            out.push_str("]}");
            if gi + 1 < group_count {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("  ]\n");
    }
    out.push('}');
    out
}

fn cmd_credits(args: &[String]) -> ExitCode {
    let json = args.iter().any(|a| a == "--json");
    let filtered: Vec<String> = args.iter().filter(|a| *a != "--json").cloned().collect();
    if filtered.len() > 1 {
        eprintln!("usage: tools credits [--json] [MANIFEST]");
        return ExitCode::from(2);
    }
    let path: PathBuf = match filtered.first() {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from("assets/MANIFEST.csv"),
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            if json {
                println!(
                    "{{\"manifest\": \"{}\", \"error\": \"{}\", \"licenses\": []}}",
                    credits_json_escape(&path.display().to_string()),
                    credits_json_escape(&e.to_string())
                );
            } else {
                // Mirror tools/gen_credits.py on an empty/missing manifest:
                // a valid header-only credits listing, not a panic.
                println!("# Credits");
                println!();
                println!(
                    "_Generated from {} (file not readable: {e}). No assets are credited._",
                    path.display()
                );
            }
            return ExitCode::FAILURE;
        }
    };
    let mut lines = text.lines();
    let header = lines.next().unwrap_or("").to_string();
    let cols: Vec<String> = split_csv_line(&header)
        .iter()
        .map(|s| s.trim().to_string())
        .collect();
    let col = |name: &str| cols.iter().position(|c| c == name);
    let (lic_i, id_i, file_i, auth_i, mod_i, attr_i) = (
        col("license").unwrap_or(5),
        col("id").unwrap_or(0),
        col("file").unwrap_or(2),
        col("author").unwrap_or(4),
        col("modified").unwrap_or(8),
        col("attribution_required").unwrap_or(7),
    );

    let mut rows: Vec<CreditRow> = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let row = split_csv_line(line);
        let get = |i: usize| row.get(i).cloned().unwrap_or_default();
        let license = {
            let l = get(lic_i).trim().to_string();
            if l.is_empty() {
                "Unspecified".to_string()
            } else {
                l
            }
        };
        rows.push(CreditRow {
            license,
            file: get(file_i).trim().to_string(),
            id: get(id_i).trim().to_string(),
            author: get(auth_i).trim().to_string(),
            modified: get(mod_i).trim().to_string(),
            attribution_required: get(attr_i).trim().eq_ignore_ascii_case("yes")
                || get(attr_i).trim().eq_ignore_ascii_case("true"),
        });
    }

    if json {
        println!("{}", credits_to_json(&path.display().to_string(), &rows));
        return ExitCode::SUCCESS;
    }
    let mut by_license: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in &rows {
        by_license
            .entry(row.license.clone())
            .or_default()
            .push(render_credit_entry(row));
    }
    println!("# Credits");
    println!();
    println!(
        "_Generated from {} by `tools credits`. CC0-first policy: see assets/MISSING.md._",
        path.display()
    );
    if by_license.is_empty() {
        println!();
        println!("No assets recorded in the manifest yet.");
    }
    for (license, entries) in &by_license {
        println!();
        println!("## {license}");
        for e in entries {
            println!("{e}");
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_row() -> CreditRow {
        CreditRow {
            license: "CC0".to_string(),
            file: "a.ogg".to_string(),
            id: "x1".to_string(),
            author: "Ann \"A\"".to_string(),
            modified: "yes".to_string(),
            attribution_required: true,
        }
    }

    #[test]
    fn credit_entry_text_format() {
        assert_eq!(
            render_credit_entry(&sample_row()),
            "- `a.ogg` (id `x1`) — Ann \"A\" — **attribution required**; modified: yes"
        );
    }

    #[test]
    fn replay_selftest_json_shape() {
        let json = replay_selftest_json(600, 0xabc, glam::Vec3::new(1.5, 2.25, -3.0));
        assert!(json.contains("\"inputs\": 600"), "{json}");
        assert!(
            json.contains("\"digest\": \"0x0000000000000abc\""),
            "{json}"
        );
        assert!(json.contains("\"final_pos\": [1.5, 2.25, -3]"), "{json}");
    }

    #[test]
    fn credits_json_shape_and_escaping() {
        let mut bare = sample_row();
        bare.license = "MIT".to_string();
        bare.attribution_required = false;
        let json = credits_to_json("assets/MANIFEST.csv", &[sample_row(), bare]);
        assert!(
            json.contains("\"manifest\": \"assets/MANIFEST.csv\""),
            "{json}"
        );
        assert!(json.contains("\"license\": \"CC0\""), "{json}");
        assert!(json.contains("\"license\": \"MIT\""), "{json}");
        assert!(json.contains("Ann \\\"A\\\""), "{json}");
        assert!(json.contains("\"attribution_required\": true"), "{json}");
        assert!(json.contains("\"attribution_required\": false"), "{json}");
        let empty = credits_to_json("assets/MANIFEST.csv", &[]);
        assert!(empty.contains("\"licenses\": []"), "{empty}");
    }
}
