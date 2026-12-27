//! The `main` of a simulation binary: the flags, the runs, the verdict.

use std::fmt::Write as _;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use super::super::builder::SimulationBuilder;
use super::super::context::ProviderBundle;
use super::super::report::SimulationReport;
use super::{cores, needs_one_thread, run};
use crate::SimulationError;
use crate::providers::SimProviders;

/// The always-assertion that the determinism canary fires on each replay.
const CANARY_MATCHED: &str = "determinism canary: replay matched the recorded draw sequence";

/// The failing seeds that get a replay command on stderr. The report lists
/// every one.
const REPLAYS_SHOWN: usize = 10;

/// The exit code of a wrong command line or a refused configuration.
const USAGE: u8 = 2;

type Judge = Box<dyn Fn(&SimulationReport) -> Result<(), String> + Sync>;

/// One campaign of a simulation binary, with what it must show. [`main`]
/// runs it.
///
/// A run passes when [`SimulationReport::exit_code`] is 0, it reached each
/// message of [`must_reach`](Self::must_reach), and
/// [`check`](Self::check) returns `Ok`.
pub struct Run<P: ProviderBundle = SimProviders> {
    name: &'static str,
    build: Box<dyn Fn() -> SimulationBuilder<P> + Sync>,
    must_reach: Vec<&'static str>,
    check: Option<Judge>,
    verdict: Judge,
    canary: usize,
}

impl<P: ProviderBundle> std::fmt::Debug for Run<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("name", &self.name)
            .field("must_reach", &self.must_reach)
            .field("canary", &self.canary)
            .finish_non_exhaustive()
    }
}

impl<P: ProviderBundle> Run<P> {
    /// The campaign that `build` describes, selected by `--run <name>`.
    ///
    /// `build` is called once on each thread, as in [`run`], and gives the
    /// default seed count with
    /// [`set_iterations`](SimulationBuilder::set_iterations).
    pub fn new(
        name: &'static str,
        build: impl Fn() -> SimulationBuilder<P> + Sync + 'static,
    ) -> Self {
        Self {
            name,
            build: Box::new(build),
            must_reach: Vec::new(),
            check: None,
            verdict: Box::new(passed),
            canary: 0,
        }
    }

    /// Fail the run unless it reaches each of `messages`
    /// ([`SimulationReport::reached`]).
    ///
    /// For an assertion that the simulator or a library owns: one that is
    /// never reached is absent from the report and fails nothing by itself.
    #[must_use]
    pub fn must_reach(mut self, messages: impl IntoIterator<Item = &'static str>) -> Self {
        self.must_reach.extend(messages);
        self
    }

    /// Judge the report of the whole campaign with `check` too, for example
    /// a floor on the share of the seeds that reach a state.
    #[must_use]
    pub fn check(
        mut self,
        check: impl Fn(&SimulationReport) -> Result<(), String> + Sync + 'static,
    ) -> Self {
        self.check = Some(Box::new(check));
        self
    }

    /// Judge the report with `verdict` in place of
    /// [`SimulationReport::exit_code`], for a campaign that must find a bug
    /// that was planted.
    #[must_use]
    pub fn verdict(
        mut self,
        verdict: impl Fn(&SimulationReport) -> Result<(), String> + Sync + 'static,
    ) -> Self {
        self.verdict = Box::new(verdict);
        self
    }

    /// After the campaign, run `seeds` seeds twice
    /// ([`check_determinism`](SimulationBuilder::check_determinism)).
    /// `--canary` gives another count. Needs factory workloads.
    #[must_use]
    pub fn canary(mut self, seeds: usize) -> Self {
        self.canary = seeds;
        self
    }

    /// The builder of this run under `options`.
    fn configured(&self, options: &Options) -> SimulationBuilder<P> {
        let mut builder = (self.build)();
        if options.replays() {
            return builder
                .set_debug_seeds(options.seed.clone())
                .set_iterations(options.seed.len());
        }
        if let Some(seeds) = options.seeds {
            builder = builder.set_iterations(seeds);
        }
        if let Some(base_seed) = options.base_seed {
            builder = builder.base_seed(base_seed);
        }
        if let Some(budget) = options.budget {
            builder = builder.wall_clock_budget(budget);
        }
        builder
    }

    /// The canary campaign of `seeds` seeds under `options`.
    fn configured_canary(&self, options: &Options, seeds: usize) -> SimulationBuilder<P> {
        let builder = (self.build)().check_determinism();
        if options.replays() {
            return builder
                .set_debug_seeds(options.seed.clone())
                .set_iterations(options.seed.len());
        }
        let builder = builder.set_iterations(seeds);
        match options.base_seed {
            Some(base_seed) => builder.base_seed(base_seed),
            None => builder,
        }
    }

    /// Everything that is wrong with `report`, the report of the campaign.
    fn judge(&self, report: &SimulationReport, options: &Options) -> Vec<String> {
        // A few seeds reach little: a replay says whether they pass.
        if options.replays() {
            return no_failure(report).err().into_iter().collect();
        }
        let mut errors: Vec<String> = (self.verdict)(report).err().into_iter().collect();
        errors.extend(
            self.must_reach
                .iter()
                .filter(|message| !report.reached(message))
                .map(|message| format!("the run never reached \"{message}\"")),
        );
        if let Some(check) = &self.check {
            errors.extend(check(report).err());
        }
        errors
    }
}

/// The default verdict on a campaign.
fn passed(report: &SimulationReport) -> Result<(), String> {
    no_failure(report)?;
    if report.exit_code() == 0 {
        return Ok(());
    }
    Err(format!(
        "{} coverage violations, convergence timeout: {}",
        report.coverage_violations.len(),
        report.convergence_timeout
    ))
}

/// The verdict on seeds whose coverage does not count.
fn no_failure(report: &SimulationReport) -> Result<(), String> {
    if !report.is_failure() {
        return Ok(());
    }
    Err(format!(
        "{} seeds failed, {} assertion violations, {} dropped assertion allocations",
        report.seeds_failing.len(),
        report.assertion_violations.len(),
        report.dropped_assertion_allocations
    ))
}

/// The verdict on a canary campaign: it judges replays, not coverage, and
/// must have replayed something.
fn replays_match(report: &SimulationReport) -> Result<(), String> {
    no_failure(report)?;
    if report.reached(CANARY_MATCHED) {
        Ok(())
    } else {
        Err("the canary replayed no seed".into())
    }
}

/// What the command line asks for.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    runs: Vec<String>,
    seed: Vec<u64>,
    seeds: Option<usize>,
    base_seed: Option<u64>,
    jobs: Option<usize>,
    canary: Option<usize>,
    budget: Option<Duration>,
    report_json: Option<String>,
    help: bool,
}

impl Options {
    /// Read `args`, the arguments after the program name.
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let (flag, mut inline) = match arg.split_once('=') {
                Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
                None => (arg, None),
            };
            let mut value = || {
                inline
                    .take()
                    .or_else(|| args.next())
                    .ok_or_else(|| format!("{flag} needs a value"))
            };
            match flag.as_str() {
                "--run" => options.runs.push(value()?),
                "--seed" => options.seed.push(number(&flag, &value()?)?),
                "--seeds" => options.seeds = Some(count(&flag, &value()?)?),
                "--base-seed" => options.base_seed = Some(number(&flag, &value()?)?),
                "--jobs" => options.jobs = Some(count(&flag, &value()?)?),
                "--canary" => options.canary = Some(number(&flag, &value()?)?),
                "--budget" => {
                    options.budget = Some(Duration::from_secs(number(&flag, &value()?)?));
                }
                "--report-json" => options.report_json = Some(value()?),
                "--help" | "-h" => options.help = true,
                _ => return Err(format!("unknown argument {flag}")),
            }
            if inline.is_some() {
                return Err(format!("{flag} takes no value"));
            }
        }
        if options.replays()
            && (options.seeds.is_some() || options.base_seed.is_some() || options.budget.is_some())
        {
            return Err(
                "--seed replays the seeds it names: it does not go with --seeds, --base-seed \
                 or --budget"
                    .into(),
            );
        }
        Ok(options)
    }

    /// Whether the command line names the seeds to run.
    fn replays(&self) -> bool {
        !self.seed.is_empty()
    }
}

/// `value` as the number that `flag` takes.
fn number<T: FromStr>(flag: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{flag} {value}: not a number that it takes"))
}

/// `value` as a count that is not zero: zero seeds would pass without
/// running anything.
fn count(flag: &str, value: &str) -> Result<usize, String> {
    match number(flag, value)? {
        0 => Err(format!("{flag} must be at least 1")),
        count => Ok(count),
    }
}

/// The text of `--help`.
fn help(program: &str, runs: &[&str]) -> String {
    format!(
        "Usage: {program} [flags]\n\n\
         Runs, all by default: {}\n\n\
         \x20 --run <name>          run this one alone (may be repeated)\n\
         \x20 --seed <seed>         replay this seed (may be repeated); coverage is not judged\n\
         \x20 --seeds <count>       the seeds of each run\n\
         \x20 --base-seed <seed>    the seed that the seeds derive from\n\
         \x20 --jobs <count>        threads (default: one per core)\n\
         \x20 --canary <count>      seeds to run twice after each run, 0 for none\n\
         \x20 --budget <seconds>    stop each run after this long\n\
         \x20 --report-json <path>  write the verdict and the reach of each run to this file\n",
        runs.join(", ")
    )
}

/// The command that starts this binary again. `cargo run` sets
/// `CARGO_PKG_NAME`, and the path of the binary says nothing on another
/// machine.
fn command(program: &str, package: Option<&str>) -> String {
    let Some(package) = package else {
        return program.to_owned();
    };
    let binary = std::path::Path::new(program)
        .file_stem()
        .map_or_else(|| program.into(), |stem| stem.to_string_lossy());
    format!("cargo run -p {package} --bin {binary} --")
}

/// The result of one campaign of a [`Run`].
struct Outcome {
    title: String,
    errors: Vec<String>,
    /// The commands that run a red campaign, or its failing seeds, again.
    replays: Vec<String>,
    report: SimulationReport,
}

impl Outcome {
    /// Judge `report` and print it.
    fn new(
        title: String,
        errors: Vec<String>,
        replay: &str,
        canary: bool,
        report: SimulationReport,
    ) -> Self {
        let suffix = if canary { " --canary 1" } else { "" };
        let replays = if errors.is_empty() {
            Vec::new()
        } else if report.seeds_failing.is_empty() {
            let mut command = format!("{replay} --base-seed {}", report.run_id);
            let count = if canary { "canary" } else { "seeds" };
            let _ = write!(command, " --{count} {}", report.iterations);
            vec![command]
        } else {
            report
                .seeds_failing
                .iter()
                .map(|seed| format!("{replay} --seed {seed}{suffix}"))
                .collect()
        };
        report.eprint();
        for error in &errors {
            eprintln!("ERROR: {title}: {error}");
        }
        for replay in replays.iter().take(REPLAYS_SHOWN) {
            eprintln!("  Replay: {replay}");
        }
        if replays.len() > REPLAYS_SHOWN {
            eprintln!("  and {} more seeds", replays.len() - REPLAYS_SHOWN);
        }
        Self {
            title,
            errors,
            replays,
            report,
        }
    }

    /// This outcome for `--report-json`. Seeds are text, because a JSON
    /// reader may keep a number as an `f64`.
    fn to_json(&self) -> serde_json::Value {
        let report = &self.report;
        let failing: Vec<_> = report
            .seeds_failing
            .iter()
            .map(|seed| {
                serde_json::json!({
                    "seed": seed.to_string(),
                    "cause": report.failure_causes.get(seed),
                })
            })
            .collect();
        serde_json::json!({
            "run": self.title,
            "passed": self.errors.is_empty(),
            "errors": self.errors,
            "replay": self.replays,
            "base_seed": report.run_id.to_string(),
            "seeds": report.iterations,
            "seeds_failing": failing,
            "assertion_violations": report.assertion_violations,
            "coverage_violations": report.coverage_violations,
            "convergence_timeout": report.convergence_timeout,
            "reach": report.reach,
            "budget_spent": report.wall_clock_budget_spent,
            "jobs": report.jobs,
            "elapsed_seconds": report.elapsed.as_secs_f64(),
        })
    }
}

/// The `main` of a simulation binary: read the command line, run the
/// campaigns of `runs` that it selects, print each report, and return the
/// exit code.
///
/// Every run is run and judged, also after a red one. For each failing seed,
/// stderr gives the command that replays it.
///
/// | Flag | Effect |
/// |---|---|
/// | `--run <name>` | Run this one alone (may be repeated). An unknown name is refused |
/// | `--seed <seed>` | Replay this seed (may be repeated); its coverage is not judged |
/// | `--seeds <count>` | The seeds of each run |
/// | `--base-seed <seed>` | The seed that the seeds of each run derive from |
/// | `--jobs <count>` | The threads of [`run`]. By default [`cores`], and 1 for a campaign that needs one thread |
/// | `--canary <count>` | The seeds that run twice after each run; 0 for none. With `--seed`, 1 or more runs these seeds twice |
/// | `--budget <seconds>` | [`wall_clock_budget`](SimulationBuilder::wall_clock_budget) of each run, its canary not included |
/// | `--report-json <path>` | Write the verdict of each run, with its [`reach`](SimulationReport::reach), to this file |
///
/// The exit code is 0 when every run passed, 1 when one did not, and 2 for a
/// wrong command line, a refused configuration or a report file that cannot
/// be written. The log goes to stdout at the `WARN` level, unless the binary
/// installed a `tracing` subscriber before.
///
/// ```rust,no_run
/// # use async_trait::async_trait;
/// # use moonpool_sim::{SimContext, SimulationResult, Workload};
/// # struct Client;
/// # #[async_trait]
/// # impl Workload for Client {
/// #     fn name(&self) -> &str { "client" }
/// #     async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> { Ok(()) }
/// # }
/// use moonpool_sim::{SimulationBuilder, campaign};
///
/// fn main() -> std::process::ExitCode {
///     campaign::main([campaign::Run::new("client", || {
///         SimulationBuilder::new()
///             .workload_factory(|| Box::new(Client))
///             .set_iterations(100)
///     })
///     .canary(8)])
/// }
/// ```
///
/// # Panics
///
/// Panics as [`run`] does.
pub fn main<P: ProviderBundle>(runs: impl IntoIterator<Item = Run<P>>) -> ExitCode {
    crate::init_sim_tracing(tracing::Level::WARN);
    let runs: Vec<_> = runs.into_iter().collect();
    let mut args = std::env::args();
    let program = args.next().unwrap_or_else(|| "simulation".into());
    let command = command(&program, std::env::var("CARGO_PKG_NAME").ok().as_deref());
    ExitCode::from(execute(&command, args, &runs))
}

/// [`main`] on `args`, started by `command`. Returns the exit code.
fn execute<P: ProviderBundle>(
    command: &str,
    args: impl IntoIterator<Item = String>,
    runs: &[Run<P>],
) -> u8 {
    let names: Vec<&str> = runs.iter().map(|run| run.name).collect();
    let outcome = Options::parse(args).and_then(|options| {
        if options.help {
            eprint!("{}", help(command, &names));
            return Ok(0);
        }
        let selected = select(runs, &options)?;
        run_all(command, &options, &selected)
    });
    outcome.unwrap_or_else(|error| {
        eprintln!("ERROR: {error}\n\n{}", help(command, &names));
        USAGE
    })
}

/// The runs that `options` selects, in the order of `runs`.
fn select<'a, P: ProviderBundle>(
    runs: &'a [Run<P>],
    options: &Options,
) -> Result<Vec<&'a Run<P>>, String> {
    if let Some(unknown) = options
        .runs
        .iter()
        .find(|name| runs.iter().all(|run| run.name != name.as_str()))
    {
        return Err(format!("there is no run named {unknown}"));
    }
    let selected: Vec<_> = runs
        .iter()
        .filter(|run| options.runs.is_empty() || options.runs.iter().any(|name| name == run.name))
        .collect();
    if selected.is_empty() {
        return Err("this binary has no run".into());
    }
    Ok(selected)
}

/// Run and judge each of `runs`, then write the JSON report.
fn run_all<P: ProviderBundle>(
    command: &str,
    options: &Options,
    runs: &[&Run<P>],
) -> Result<u8, String> {
    let refused = |run: &Run<P>, error: SimulationError| format!("{}: {error}", run.name);
    let mut outcomes = Vec::new();
    for entry in runs {
        let replay = format!("{command} --run {}", entry.name);

        eprintln!("=== {} ===", entry.name);
        let report = campaign(options, || entry.configured(options))
            .map_err(|error| refused(entry, error))?;
        let errors = entry.judge(&report, options);
        outcomes.push(Outcome::new(
            entry.name.to_owned(),
            errors,
            &replay,
            false,
            report,
        ));

        // A replay runs its seeds twice only when it is asked to.
        let default = if options.replays() { 0 } else { entry.canary };
        let canary = options.canary.unwrap_or(default);
        if canary == 0 {
            continue;
        }
        let title = format!("{} (determinism canary)", entry.name);
        eprintln!("=== {title} ===");
        let report = campaign(options, || entry.configured_canary(options, canary))
            .map_err(|error| refused(entry, error))?;
        let errors = replays_match(&report).err().into_iter().collect();
        eprintln!("(a canary campaign judges replays, not coverage)");
        outcomes.push(Outcome::new(title, errors, &replay, true, report));
    }

    let red: Vec<&str> = outcomes
        .iter()
        .filter(|outcome| !outcome.errors.is_empty())
        .map(|outcome| outcome.title.as_str())
        .collect();
    if let Some(path) = &options.report_json {
        let json = serde_json::json!({
            "passed": red.is_empty(),
            "runs": outcomes.iter().map(Outcome::to_json).collect::<Vec<_>>(),
        });
        std::fs::write(path, format!("{json:#}\n"))
            .map_err(|error| format!("--report-json {path}: {error}"))?;
    }
    if red.is_empty() {
        return Ok(0);
    }
    eprintln!(
        "ERROR: {} of {} campaigns failed: {}",
        red.len(),
        outcomes.len(),
        red.join(", ")
    );
    Ok(1)
}

/// Run the campaign of `build` on the threads that `options` asks for, or on
/// every core when the campaign can use them.
fn campaign<P: ProviderBundle>(
    options: &Options,
    build: impl Fn() -> SimulationBuilder<P> + Sync,
) -> Result<SimulationReport, SimulationError> {
    let jobs = options.jobs.unwrap_or_else(|| {
        if needs_one_thread(&build()).is_some() {
            1
        } else {
            cores()
        }
    });
    run(jobs, build)
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::{RandomProvider, SimContext, SimulationResult, Workload, assert_always};

    /// Fails about one seed in eight.
    struct Client;

    #[async_trait]
    impl Workload for Client {
        fn name(&self) -> &'static str {
            "client"
        }

        async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
            let draw = ctx.random().random_range(0..8_u32);
            assert_always!(draw != 3, "the draw is not three");
            Ok(())
        }
    }

    fn green() -> Run {
        Run::new("green", || {
            SimulationBuilder::new()
                .workload_factory(|| Box::new(Quiet))
                .set_iterations(3)
        })
    }

    struct Quiet;

    #[async_trait]
    impl Workload for Quiet {
        fn name(&self) -> &'static str {
            "quiet"
        }

        async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
            let _: u64 = ctx.random().random();
            crate::assert_reachable!("quiet ran");
            Ok(())
        }
    }

    fn red() -> Run {
        Run::new("red", || {
            SimulationBuilder::new()
                .workload_factory(|| Box::new(Client))
                .base_seed(42)
                .set_iterations(100)
        })
    }

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn exit(line: &str, runs: &[Run]) -> u8 {
        execute("sim-test", args(line), runs)
    }

    /// The JSON report of `line`, and its exit code.
    fn json(line: &str, runs: &[Run]) -> (u8, serde_json::Value) {
        let file = tempfile::NamedTempFile::new().expect("a temporary file");
        let path = file.path().to_str().expect("a UTF-8 path");
        let code = exit(&format!("{line} --report-json {path}"), runs);
        let text = std::fs::read_to_string(path).expect("the report is written");
        (
            code,
            serde_json::from_str(&text).expect("the report is JSON"),
        )
    }

    #[test]
    fn the_flags_are_read_in_both_forms() {
        let options = Options::parse(args(
            "--run a --run=b --seeds=7 --base-seed 9 --jobs 2 --canary 0 --budget 60",
        ));
        assert_eq!(
            options,
            Ok(Options {
                runs: vec!["a".into(), "b".into()],
                seeds: Some(7),
                base_seed: Some(9),
                jobs: Some(2),
                canary: Some(0),
                budget: Some(Duration::from_secs(60)),
                ..Options::default()
            })
        );
    }

    #[test]
    fn a_wrong_command_line_runs_nothing() {
        for line in [
            "--seeds",
            "--seeds many",
            "--seeds 0",
            "--jobs 0",
            "--seed -1",
            "--help=yes",
            "--verbose",
            "green",
            "--run blue",
            "--run green --run blue",
            "--seed 1 --seeds 2",
            "--seed 1 --base-seed 2",
            "--seed 1 --budget 2",
        ] {
            assert_eq!(exit(line, &[green()]), USAGE, "{line}");
        }
        assert_eq!(exit("", &[]), USAGE);
        assert_eq!(exit("--help", &[green()]), 0);
    }

    #[test]
    fn a_refused_campaign_is_not_a_red_one() {
        let run = || {
            Run::new("sweep", || {
                SimulationBuilder::new()
                    .workload_factory(|| Box::new(Quiet))
                    .until_coverage_stable(2, 10)
            })
        };
        assert_eq!(exit("--jobs 2", &[run()]), USAGE);
        // Without --jobs, a campaign that needs one thread gets one.
        assert_eq!(exit("", &[run()]), 0);
        assert_eq!(exit("--seeds 4 --jobs 2", &[run()]), 0);
    }

    #[test]
    fn a_red_run_does_not_hide_the_others() {
        let (code, report) = json("", &[red(), green()]);
        assert_eq!(code, 1);
        assert_eq!(report["passed"], false);
        assert_eq!(report["runs"][0]["run"], "red");
        assert_eq!(report["runs"][0]["passed"], false);
        assert_eq!(report["runs"][0]["seeds"], 100);
        assert_eq!(report["runs"][1]["run"], "green");
        assert_eq!(report["runs"][1]["passed"], true);
        assert_eq!(report["runs"][1]["reach"]["seeds"], 3);
        assert_eq!(report["runs"][1]["reach"]["sites"]["quiet ran"], 3);
        assert_eq!(exit("--run green", &[red(), green()]), 0);
    }

    #[test]
    fn the_printed_command_replays_the_seed() {
        let (_, report) = json("", &[red(), green()]);
        let red_run = &report["runs"][0];
        let failing = red_run["seeds_failing"].as_array().expect("a list");
        let replays = red_run["replay"].as_array().expect("a list");
        assert_ne!(failing.len(), 0);
        assert_eq!(failing.len(), replays.len());

        let command = replays[0].as_str().expect("a command");
        let line = command.strip_prefix("sim-test ").expect("the command");
        let (code, replay) = json(line, &[red(), green()]);
        assert_eq!(code, 1);
        assert_eq!(replay["runs"].as_array().map(Vec::len), Some(1));
        assert_eq!(replay["runs"][0]["seeds"], 1);
        assert_eq!(
            replay["runs"][0]["seeds_failing"],
            serde_json::json!([failing[0]])
        );
    }

    #[test]
    fn a_run_must_reach_its_messages() {
        assert_eq!(exit("", &[green().must_reach(["quiet ran"])]), 0);
        let missing = || green().must_reach(["quiet ran", "nobody says this"]);
        let (code, report) = json("", &[missing()]);
        assert_eq!(code, 1);
        assert_eq!(
            report["runs"][0]["errors"],
            serde_json::json!(["the run never reached \"nobody says this\""])
        );
        // One seed is not a campaign: only its own verdict counts.
        assert_eq!(exit("--seed 1", &[missing()]), 0);
    }

    #[test]
    fn a_run_is_judged_by_its_check_and_its_verdict() {
        assert_eq!(exit("", &[green().check(|_| Err("too few".into()))]), 1);
        let found = |report: &SimulationReport| {
            if report.seeds_failing.is_empty() {
                Err("no bug".into())
            } else {
                Ok(())
            }
        };
        assert_eq!(exit("", &[red().verdict(found)]), 0);
        assert_eq!(exit("", &[green().verdict(found)]), 1);
    }

    #[test]
    fn the_canary_runs_after_its_run() {
        let titles = |line: &str| {
            let (code, report) = json(line, &[green().canary(2)]);
            assert_eq!(code, 0);
            report["runs"]
                .as_array()
                .expect("a list")
                .iter()
                .map(|run| format!("{} {}", run["run"], run["seeds"]))
                .collect::<Vec<_>>()
        };
        let canary = "\"green (determinism canary)\"";
        assert_eq!(titles(""), ["\"green\" 3".into(), format!("{canary} 2")]);
        assert_eq!(titles("--canary 0"), ["\"green\" 3"]);
        assert_eq!(titles("--seed 5"), ["\"green\" 1"]);
        assert_eq!(
            titles("--seed 5 --canary 1"),
            ["\"green\" 1".into(), format!("{canary} 1")]
        );
    }

    #[test]
    fn the_replay_command_names_the_package_under_cargo_run() {
        assert_eq!(command("target/debug/sim-a", None), "target/debug/sim-a");
        assert_eq!(
            command("target/debug/sim-a", Some("examples")),
            "cargo run -p examples --bin sim-a --"
        );
    }
}
