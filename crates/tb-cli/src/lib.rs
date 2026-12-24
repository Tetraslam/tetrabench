//! Both binaries share the parser, transport and output policy.
mod adapters;
mod client;
mod inspect;
mod launch;
mod offline;
mod ops;
mod task;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use client::{Context, Daemon};
use serde_json::{Value, json};
use std::{env, io::IsTerminal, path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(
    name = "tb",
    version,
    about = "Run and compare agent benchmarks",
    disable_help_subcommand = true
)]
struct Cli {
    /// Emit JSON (JSON Lines for watch).
    #[arg(long, global = true)]
    json: bool,
    /// Skip daemon discovery and use local files and engines.
    #[arg(long, global = true)]
    offline: bool,
    /// Daemon HTTP endpoint or unix:///path/to/socket.
    #[arg(long, global = true, env = "TB_DAEMON")]
    daemon: Option<String>,
    /// Directory containing run directories.
    #[arg(long, global = true, env = "TB_RUNS_DIR")]
    runs_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(hide = true)]
    Worker { id: String },
    /// Run tasks, suites or a Cartesian sweep.
    Run(launch::Run),
    /// Compare variants in one named matrix run.
    Ablate {
        #[command(flatten)]
        run: launch::Run,
        /// An axis, e.g. model=a,b or mod=none,./config. Repeat to cross axes.
        #[arg(long, required = true)]
        vary: Vec<String>,
    },
    /// Follow a run through completion.
    Watch { run_id: String },
    /// Stop scheduling work and cancel active trials.
    Cancel { run_id: String },
    /// Retry incomplete trials in place.
    Resume { run_id: String },
    #[command(flatten)]
    Inspect(inspect::Inspect),
    /// Discover, author, audit and debug tasks.
    #[command(subcommand)]
    Task(task::Task),
    #[command(flatten)]
    Adapters(adapters::Adapters),
    #[command(flatten)]
    Ops(ops::Ops),
    /// Print shell completions.
    Completions {
        #[arg(value_parser=["bash","fish","zsh"])]
        shell: String,
    },
}

pub fn run() -> ExitCode {
    let machine = env::args_os()
        .skip(1)
        .take_while(|a| a != "--")
        .any(|a| a == "--json");
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if machine => {
            let code = e.exit_code();
            let key = if code == 0 { "text" } else { "error" };
            println!("{}", json!({(key):e.to_string()}));
            return ExitCode::from(code as u8);
        }
        Err(e) => e.exit(),
    };
    let worker = matches!(cli.command, Command::Worker { .. });
    match dispatch(cli) {
        Ok(value) => {
            if machine && !worker {
                println!("{value}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if machine {
                println!("{}", json!({"error":format!("{e:#}")}));
            } else {
                eprintln!("tb: {e:#}");
            }
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli) -> Result<Value> {
    if let Command::Completions { shell } = cli.command {
        let mut buf = Vec::new();
        clap_complete::generate(
            shell
                .parse::<clap_complete::Shell>()
                .expect("validated shell"),
            &mut Cli::command(),
            "tb",
            &mut buf,
        );
        let script = String::from_utf8(buf)?;
        if !cli.json {
            print!("{script}");
        }
        return Ok(json!({"shell":shell,"script":script}));
    }
    let ctx = Context::new(&cli)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            match cli.command {
                Command::Worker { id } => {
                    let (spec, budget) = serde_json::from_reader(std::io::stdin().lock())?;
                    launch::local(&ctx, &id, spec, budget, false).await
                }
                Command::Run(run) => launch::start(run, vec![], &ctx).await,
                Command::Ablate { run, vary } => launch::start(run, vary, &ctx).await,
                Command::Watch { run_id } => client::watch(&ctx, &run_id).await,
                Command::Cancel { run_id } => launch::control(&ctx, &run_id, "cancel").await,
                Command::Resume { run_id } => launch::control(&ctx, &run_id, "resume").await,
                Command::Task(cmd) => task::run(cmd, &ctx).await,
                Command::Adapters(cmd) => adapters::run(cmd, &ctx).await,
                Command::Inspect(cmd) => inspect::run(cmd, &ctx).await,
                Command::Ops(cmd) => ops::run(cmd, &ctx).await,
                Command::Completions { .. } => unreachable!(),
            }
        })
}

fn table(headers: &[&str], mut rows: Vec<Vec<String>>) {
    let color = std::io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
    let mut widths: Vec<_> = headers.iter().map(|s| s.chars().count()).collect();
    for row in &mut rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            if cell.contains(char::is_control) {
                *cell = cell.replace(char::is_control, " ");
            }
            *width = (*width).max(cell.chars().count());
        }
    }
    let header = headers.iter().map(|s| s.to_string()).collect();
    for row in std::iter::once(header).chain(rows) {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i != 0 {
                line.push_str("  ");
            }
            let tone = match (headers.get(i).copied(), cell.as_str()) {
                (Some("OK" | "AVAILABLE" | "STATUS"), "yes" | "passed" | "completed") => Some("32"),
                (Some("OK" | "AVAILABLE" | "STATUS"), "no" | "failed" | "errored") => Some("31"),
                _ => None,
            };
            if color && let Some(tone) = tone {
                line.push_str(&format!("\x1b[{tone}m{cell}\x1b[0m"));
            } else {
                line.push_str(cell);
            }
            if i + 1 < row.len() {
                line.extend(std::iter::repeat_n(
                    ' ',
                    widths[i].saturating_sub(cell.chars().count()),
                ));
            }
        }
        println!("{}", line.trim_end());
    }
}

#[test]
fn valid_command_tree() {
    Cli::command().debug_assert();
}
