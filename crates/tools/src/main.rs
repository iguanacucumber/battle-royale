//! Tools binary: subcommands implemented by the tools subagent
//! (`bots`, `vox`, `fetch-assets` are documented in docs/TOOLS.md).

mod vox;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("bots") => {
            println!("bots: see crates/server --bots (in-process harness, server crate)")
        }
        Some("vox") => std::process::exit(vox::run(&args)),
        Some("help") | None => {
            println!(
                "battle-royale tools\n  bots           headless server+bots harness (server crate)\n  vox <file.vox> [out.dump] import MagicaVoxel .vox -> stats (+ optional dump)\n  replay         replay a recorded input stream through shared::step"
            );
        }
        Some(other) => {
            eprintln!("unknown subcommand {other} (try `help`)");
            std::process::exit(2);
        }
    }
}
