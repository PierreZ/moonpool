use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Instant;

/// A simulation binary with its name and the crates to instrument with sancov.
#[derive(Clone, Copy)]
struct SimBinary {
    name: &'static str,
    package: &'static str,
    sancov_crates: &'static str,
    optimized: bool,
}

impl SimBinary {
    const fn new(name: &'static str, package: &'static str, sancov_crates: &'static str) -> Self {
        Self {
            name,
            package,
            sancov_crates,
            optimized: false,
        }
    }

    /// Build with `opt-level = 1`: the build takes about a minute longer and
    /// the seeds run several times faster, so it pays off for a campaign that
    /// simulates for minutes, not for one that simulates for seconds. Debug
    /// assertions and overflow checks stay on, and a seed gives the same run.
    const fn optimized(mut self) -> Self {
        self.optimized = true;
        self
    }

    /// A binary of the `moonpool-sim-examples` package, instrumenting that crate.
    const fn example(name: &'static str) -> Self {
        Self::new(name, SIM_EXAMPLES_PACKAGE, SIM_EXAMPLES_CRATE)
    }

    /// A binary of the `moonpool-rpc-sim` package, instrumenting the RPC
    /// crates. All of them are optimized, for the long qualification campaign:
    /// they run in one CI job and share one build.
    const fn rpc(name: &'static str) -> Self {
        Self::new(name, "moonpool-rpc-sim", "moonpool_rpc,moonpool_rpc_sim").optimized()
    }

    /// Display name without the `sim-` prefix.
    fn display_name(&self) -> &str {
        self.name.strip_prefix("sim-").unwrap_or(self.name)
    }
}

const SIM_EXAMPLES_CRATE: &str = "moonpool_sim_examples";
const SIM_EXAMPLES_PACKAGE: &str = "moonpool-sim-examples";
const WORKSPACE_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

const SIM_BINARIES: &[SimBinary] = &[
    SimBinary::example("sim-maze-explore"),
    // The dungeon's code lives in the site's crate (the page explores it in a
    // browser), so instrument that crate too: without it the explorer sees no
    // edge of the dungeon and has no coverage guidance.
    SimBinary::new(
        "sim-dungeon-explore",
        SIM_EXAMPLES_PACKAGE,
        "moonpool_sim_examples,moonpool_wasm_demo",
    )
    .optimized(),
    SimBinary::new(
        "sim-frontier-explore",
        "moonpool-explorer",
        "moonpool_explorer",
    ),
    SimBinary::example("sim-axum-web"),
    SimBinary::example("sim-metrics-service"),
    SimBinary::example("sim-topology"),
    SimBinary::example("sim-operator"),
    SimBinary::new(
        "sim-journal",
        SIM_EXAMPLES_PACKAGE,
        "moonpool_sim_examples,moonpool_journal",
    )
    .optimized(),
    SimBinary::new(
        "sim-helix",
        SIM_EXAMPLES_PACKAGE,
        "moonpool_sim_examples,moonpool_journal",
    )
    .optimized(),
    SimBinary::example("sim-shards").optimized(),
    // The site's small system. Its crate builds moonpool-sim without the
    // explorer (it compiles to wasm), so nothing provides the sancov hooks:
    // no instrumentation, the coverage signal is the assertions.
    SimBinary::new("sim-transfer", "moonpool-wasm-demo", ""),
    SimBinary::rpc("sim-rpc-foundations"),
    SimBinary::rpc("sim-rpc-delivery"),
    SimBinary::rpc("sim-rpc-interfaces"),
    SimBinary::rpc("sim-rpc-streams"),
    SimBinary::rpc("sim-rpc-security"),
    SimBinary::rpc("sim-rpc-tls"),
    SimBinary::rpc("sim-rpc-qualification"),
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if dispatch(&args) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn dispatch(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        Some("sim") => sim_dispatch(&args[1..]),
        Some("help" | "--help" | "-h") | None => {
            print_usage();
            true
        }
        Some(cmd) => {
            eprintln!("unknown command: {cmd}");
            print_usage();
            false
        }
    }
}

fn print_usage() {
    eprintln!("Usage: cargo xtask <command>");
    eprintln!();
    eprintln!("Commands:");
    eprintln!("  sim   Simulation binary management");
    eprintln!();
    eprintln!("Run 'cargo xtask sim --help' for simulation subcommands.");
}

fn sim_dispatch(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        Some("list") => sim_list(&args[1..]),
        Some("run") => sim_run(&args[1..]),
        Some("run-all") => sim_run_all(),
        Some("help" | "--help" | "-h") | None => {
            sim_help();
            true
        }
        Some(cmd) => {
            eprintln!("unknown sim subcommand: {cmd}");
            sim_help();
            false
        }
    }
}

fn sim_help() {
    eprintln!("Usage: cargo xtask sim <subcommand>");
    eprintln!();
    eprintln!("Subcommands:");
    eprintln!("  list [filter...]     List simulation binaries");
    eprintln!("  run <filter...>      Run binaries matching filter(s)");
    eprintln!("  run-all              Run all simulation binaries");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  cargo xtask sim list");
    eprintln!("  cargo xtask sim list maze");
    eprintln!("  cargo xtask sim run maze");
    eprintln!("  cargo xtask sim run-all");
}

/// Format a duration as a human-readable string.
fn fmt_duration(d: std::time::Duration) -> String {
    let total_ms = d.as_millis();
    if total_ms < 1000 {
        format!("{total_ms}ms")
    } else if total_ms < 60_000 {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        let mins = d.as_secs() / 60;
        let secs = d.as_secs() % 60;
        format!("{mins}m {secs:02}s")
    }
}

fn filter_binaries(filters: &[String]) -> Vec<SimBinary> {
    if filters.is_empty() {
        SIM_BINARIES.to_vec()
    } else {
        SIM_BINARIES
            .iter()
            .filter(|b| filters.iter().any(|f| b.name.contains(f.as_str())))
            .copied()
            .collect()
    }
}

fn sim_list(args: &[String]) -> bool {
    let binaries = filter_binaries(args);

    if binaries.is_empty() {
        eprintln!("No binaries match filters: {args:?}");
        return false;
    }

    for bin in &binaries {
        println!("{}", bin.display_name());
    }
    true
}

fn split_run_args(args: &[String]) -> (&[String], &[String]) {
    args.iter()
        .position(|argument| argument == "--")
        .map_or((args, &[]), |separator| {
            (&args[..separator], &args[separator + 1..])
        })
}

fn sim_run(args: &[String]) -> bool {
    let (filter_args, binary_args) = split_run_args(args);

    if filter_args.is_empty() {
        eprintln!("error: 'run' requires at least one filter argument");
        eprintln!();
        eprintln!("Usage: cargo xtask sim run <filter...> [-- <binary-args...>]");
        eprintln!("       cargo xtask sim run-all    (to run all binaries)");
        return false;
    }

    let binaries = filter_binaries(filter_args);

    if binaries.is_empty() {
        eprintln!("No binaries match filters: {filter_args:?}");
        return false;
    }

    run_binaries(&binaries, binary_args)
}

fn sim_run_all() -> bool {
    run_binaries(SIM_BINARIES, &[])
}

/// The target directory of one instrumentation set: `SANCOV_CRATES` is not
/// in cargo's fingerprint, so two binaries that instrument other crates must
/// never share a build, or the second gets the first one's instrumentation.
fn sancov_target_dir(sancov_crates: &str) -> String {
    let set: String = sancov_crates
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("target/sancov/{set}")
}

fn simulation_command(binary: &SimBinary, extra_args: &[String]) -> Command {
    let target_dir = sancov_target_dir(binary.sancov_crates);
    let mut command = Command::new("cargo");
    command
        .current_dir(Path::new(WORKSPACE_ROOT))
        .args([
            "run",
            "--package",
            binary.package,
            "--bin",
            binary.name,
            "--target-dir",
            &target_dir,
        ])
        .env("SANCOV_CRATES", binary.sancov_crates);
    if binary.optimized {
        command.env("CARGO_PROFILE_DEV_OPT_LEVEL", "1");
    }
    if !extra_args.is_empty() {
        command.arg("--").args(extra_args);
    }
    command
}

fn run_binaries(binaries: &[SimBinary], extra_args: &[String]) -> bool {
    eprintln!(
        "Running {} simulation binaries (sancov enabled)",
        binaries.len()
    );
    eprintln!();

    let total_start = Instant::now();
    let mut failed = Vec::new();

    for bin in binaries {
        let name = bin.display_name();
        eprintln!("--- {name} ---");
        let bin_start = Instant::now();

        // Use a separate target dir so cargo does not serve a cached
        // non-instrumented build (`SANCOV_CRATES` is not in its fingerprint).
        let status = simulation_command(bin, extra_args).status();
        let elapsed = fmt_duration(bin_start.elapsed());
        match status {
            Ok(status) if status.success() => eprintln!("--- {name} --- ({elapsed})\n"),
            Ok(status) => {
                let code = status.code().unwrap_or(-1);
                eprintln!("{name}: exited with code {code} ({elapsed})\n");
                failed.push(name);
            }
            Err(e) => {
                eprintln!("{name}: failed to launch: {e}\n");
                failed.push(name);
            }
        }
    }

    // Summary
    let total_elapsed = total_start.elapsed();
    eprintln!("=== Summary ===");
    eprintln!(
        "{} passed, {} failed, {} total ({})",
        binaries.len() - failed.len(),
        failed.len(),
        binaries.len(),
        fmt_duration(total_elapsed),
    );
    if !failed.is_empty() {
        eprintln!("Failed:");
        for name in &failed {
            eprintln!("  {name}");
        }
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        SIM_BINARIES, WORKSPACE_ROOT, filter_binaries, fmt_duration, sancov_target_dir,
        simulation_command, split_run_args,
    };

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn filters_match_names_and_accept_multiple_terms() {
        let matches = filter_binaries(&strings(&["maze", "topology"]));
        let names: Vec<_> = matches.iter().map(super::SimBinary::display_name).collect();
        assert_eq!(names, ["maze-explore", "topology"]);
        assert!(filter_binaries(&strings(&["missing"])).is_empty());
    }

    #[test]
    fn run_separator_keeps_binary_arguments_out_of_filters() {
        let args = strings(&["maze", "--", "--seed", "42"]);
        let (filters, binary_args) = split_run_args(&args);
        assert_eq!(filters, strings(&["maze"]));
        assert_eq!(binary_args, strings(&["--seed", "42"]));
    }

    #[test]
    fn each_instrumentation_set_has_its_own_target_dir() {
        assert_eq!(
            sancov_target_dir("moonpool_journal,moonpool_sim_examples"),
            "target/sancov/moonpool-journal-moonpool-sim-examples"
        );
        assert_ne!(sancov_target_dir("a"), sancov_target_dir("b"));
    }

    #[test]
    fn only_an_optimized_binary_raises_the_optimization_level() {
        for binary in SIM_BINARIES {
            let command = simulation_command(binary, &[]);
            let level = command
                .get_envs()
                .find(|(key, _)| *key == "CARGO_PROFILE_DEV_OPT_LEVEL")
                .and_then(|(_, value)| value);
            let expected = binary.optimized.then_some(std::ffi::OsStr::new("1"));
            assert_eq!(level, expected, "{}", binary.name);
        }
    }

    #[test]
    fn each_binary_runs_in_exactly_one_ci_job() {
        let workflow =
            std::fs::read_to_string(format!("{WORKSPACE_ROOT}/.github/workflows/rust.yml"))
                .expect("rust.yml is in the repository");
        let jobs: Vec<Vec<String>> = workflow
            .lines()
            .filter_map(|line| line.trim().strip_prefix("binaries: "))
            .map(|filters| filters.split_whitespace().map(str::to_owned).collect())
            .collect();
        for binary in SIM_BINARIES {
            let count = jobs
                .iter()
                .filter(|filters| {
                    filter_binaries(filters)
                        .iter()
                        .any(|b| b.name == binary.name)
                })
                .count();
            assert_eq!(
                count, 1,
                "CI jobs of the `sim` matrix that run {}",
                binary.name
            );
        }
    }

    #[test]
    fn durations_use_compact_units() {
        assert_eq!(fmt_duration(Duration::from_millis(999)), "999ms");
        assert_eq!(fmt_duration(Duration::from_millis(1_250)), "1.2s");
        assert_eq!(fmt_duration(Duration::from_secs(125)), "2m 05s");
    }

    #[test]
    fn child_cargo_is_anchored_to_the_workspace_and_package() {
        let command = simulation_command(&SIM_BINARIES[0], &strings(&["--seed", "42"]));
        assert_eq!(
            command.get_current_dir(),
            Some(std::path::Path::new(WORKSPACE_ROOT))
        );
        let args: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            strings(&[
                "run",
                "--package",
                "moonpool-sim-examples",
                "--bin",
                "sim-maze-explore",
                "--target-dir",
                sancov_target_dir(SIM_BINARIES[0].sancov_crates).as_str(),
                "--",
                "--seed",
                "42",
            ])
        );
    }
}
