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
  replay --selftest    run the built-in replay scenario, print its digest
  credits [MANIFEST]   print credits grouped by license (default assets/MANIFEST.csv)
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
        Some("credits") => cmd_credits(args.get(2)),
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

fn cmd_replay(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--selftest") {
        let (inputs, world, cfg, spawn) = builtin_replay_scenario();
        let digest = replay_digest(&inputs, &world, &cfg, &spawn);
        println!("replay selftest: {} inputs", inputs.len());
        println!("digest: 0x{digest:016x}");
        println!("final pos: {:?}", {
            let mut st = spawn;
            for inp in &inputs {
                st = shared::step(&st, inp, cfg.tick_dt(), &world, &cfg);
            }
            st.pos
        });
        ExitCode::SUCCESS
    } else {
        eprintln!("usage: tools replay --selftest");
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

fn cmd_credits(manifest_arg: Option<&String>) -> ExitCode {
    let path: PathBuf = match manifest_arg {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from("assets/MANIFEST.csv"),
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            // Mirror tools/gen_credits.py on an empty/missing manifest:
            // a valid header-only credits listing, not a panic.
            println!("# Credits");
            println!();
            println!(
                "_Generated from {} (file not readable: {e}). No assets are credited._",
                path.display()
            );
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

    let mut by_license: BTreeMap<String, Vec<String>> = BTreeMap::new();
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
        let mut entry = format!("- `{}`", get(file_i).trim());
        if !get(id_i).trim().is_empty() {
            entry.push_str(&format!(" (id `{}`)", get(id_i).trim()));
        }
        if !get(auth_i).trim().is_empty() {
            entry.push_str(&format!(" — {}", get(auth_i).trim()));
        }
        if get(attr_i).trim().eq_ignore_ascii_case("yes")
            || get(attr_i).trim().eq_ignore_ascii_case("true")
        {
            entry.push_str(" — **attribution required**");
        }
        if !get(mod_i).trim().is_empty() {
            entry.push_str(&format!("; modified: {}", get(mod_i).trim()));
        }
        by_license.entry(license).or_default().push(entry);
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
