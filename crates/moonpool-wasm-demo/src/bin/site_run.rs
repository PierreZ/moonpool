//! Run configs of the site's engine natively and print each run as JSON, one
//! line per config: `cargo run -p moonpool-wasm-demo --bin site-run -- '{"seed":7}'`.
//! A config written `explore:{...}` is an exploration of the dungeon
//! (`explore::ExploreConfig`), and prints its tree; `journal:{...}` is a
//! seed of the journal page (`journal::JournalRunConfig`).
//!
//! `scripts/check-site-wasm.sh` compares these lines with the same configs
//! run on wasm32 under node.

fn main() {
    for config in std::env::args().skip(1) {
        let json = if let Some(explore) = config.strip_prefix("explore:") {
            moonpool_wasm_demo::explore::explore_json(explore, None)
        } else if let Some(journal) = config.strip_prefix("journal:") {
            moonpool_wasm_demo::journal::journal_json(journal)
        } else {
            moonpool_wasm_demo::run_json(&config)
        };
        println!("{json}");
    }
}
