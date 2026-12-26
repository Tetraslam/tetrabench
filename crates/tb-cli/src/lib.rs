//! Both binaries share the parser, transport and output policy.

fn credentials() -> &'static offline::Rewriter {
    static KEYS: std::sync::OnceLock<offline::Rewriter> = std::sync::OnceLock::new();
    KEYS.get_or_init(offline::Rewriter::provider_env)
}

fn emit(mut stream: impl std::io::Write, text: std::fmt::Arguments<'_>) {
    // Also covers human output, streamed events and task failures that exit
    // before the final JSON envelope.
    let result = if credentials().is_empty() {
        stream.write_fmt(text)
    } else {
        stream.write_all(credentials().text(&text.to_string()).as_bytes())
    };
    // A reader such as `head` can close early. Keep the verifier's exit status.
    if let Err(error) = result
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        std::eprintln!("tb: cannot write output: {error}");
    }
}

macro_rules! print {
    ($($args:tt)*) => { $crate::emit(std::io::stdout(), format_args!($($args)*)) };
}
macro_rules! eprint {
    ($($args:tt)*) => { $crate::emit(std::io::stderr(), format_args!($($args)*)) };
}
macro_rules! eprintln {
    () => { eprint!("\n") };
    ($($args:tt)*) => { eprint!("{}\n", format_args!($($args)*)) };
}
macro_rules! println {
    () => { print!("\n") };
    ($($args:tt)*) => { print!("{}\n", format_args!($($args)*)) };
}

mod adapters;
mod client;
mod inspect;
mod launch;
mod offline;
mod ops;
mod preamble;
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
    Run {
        /// Choose tasks and run settings interactively (requires a TTY).
        #[arg(short, long)]
        interactive: bool,
        #[command(flatten)]
        run: launch::RunArgs,
    },
    /// Compare variants in one named matrix run.
    Ablate {
        #[command(flatten)]
        run: launch::RunArgs,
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
    let credentials = credentials();
    let machine = env::args_os()
        .skip(1)
        .take_while(|a| a != "--")
        .any(|a| a == "--json");
    // Clap quotes rejected arguments, and successful arguments can become run metadata.
    if env::args_os()
        .skip(1)
        .any(|a| credentials.contains(a.as_encoded_bytes()))
    {
        return failure(machine, "credentials must be supplied by reference", 2);
    }
    let mut cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if machine || credentials.contains(e.to_string().as_bytes()) => {
            let code = e.exit_code();
            let message = credentials.text(&e.to_string());
            if !machine {
                return failure(false, &message, code as u8);
            }
            let key = if code == 0 { "text" } else { "error" };
            println!("{}", json!({(key):message}));
            return ExitCode::from(code as u8);
        }
        Err(e) => e.exit(),
    };
    if let Command::Run { interactive, run } = &mut cli.command {
        match run.picker_mode(
            *interactive,
            cli.json,
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        ) {
            Ok(enabled) => *interactive = enabled,
            Err(e) => return failure(machine, &e.to_string(), 2),
        }
    }
    if let Command::Ablate { run, .. } = &cli.command
        && run.missing_targets()
    {
        return failure(machine, "tb ablate requires a target or --tag", 2);
    }
    let worker = matches!(cli.command, Command::Worker { .. });
    match dispatch(cli) {
        Ok(value) => {
            if machine && !worker {
                println!("{value}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => failure(machine, &credentials.text(&format!("{e:#}")), 1),
    }
}

fn failure(machine: bool, message: &str, code: u8) -> ExitCode {
    if machine {
        println!("{}", json!({"error":message}));
    } else {
        eprintln!("tb: {message}");
    }
    ExitCode::from(code)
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
                Command::Run {
                    mut run,
                    interactive,
                } => {
                    if interactive && !run.pick(&ctx).await? {
                        return Ok(Value::Null);
                    }
                    launch::start(run, vec![], &ctx).await
                }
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

fn terminal_size() -> (usize, usize) {
    // SAFETY: ioctl receives a writable winsize, zero is valid for all fields.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(1, libc::TIOCGWINSZ, &mut size) < 0 || size.ws_row == 0 || size.ws_col == 0 {
            return (80, 24);
        }
        (size.ws_col.into(), size.ws_row.into())
    }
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
