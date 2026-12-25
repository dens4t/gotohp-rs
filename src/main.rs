mod config;
mod photos;
mod protocol;
mod queue;
mod speed;
mod upload;
mod web;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use config::{Config, Options};
use photos::Photos;
use std::{
    io::{BufRead, Read},
    path::{Path, PathBuf},
    process::ExitCode,
};
use upload::{Job, Stage};

#[derive(Parser)]
#[command(
    version,
    about = "Lightweight Google Photos uploader and local upload desk"
)]
struct Cli {
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Suggest upload workers from the connection's measured upload speed
    RecommendThreads {
        /// Upload speed in megabits per second
        upload_mbps: f64,
    },
    /// Open the local browser interface
    Serve {
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long)]
        no_open: bool,
    },
    /// Upload files or directories to the selected account
    Upload {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[command(flatten)]
        options: Options,
        /// Print a JSON summary and per-file results
        #[arg(long)]
        json: bool,
        /// Use plain text (the CLI always uses plain text unless --json is set)
        #[arg(long)]
        no_tui: bool,
    },
    /// Manage saved Google Photos accounts
    #[command(visible_alias = "credentials")]
    Creds {
        #[command(subcommand)]
        command: Credential,
    },
    /// Show version information
    Version,
}

#[derive(Subcommand)]
enum Credential {
    /// Save a credential or exchange an Embedded Setup cookie. Use - to read stdin.
    Add {
        value: String,
        #[arg(long, default_value = "")]
        proxy: String,
    },
    /// Show account emails and the active account
    #[command(visible_alias = "ls")]
    List,
    /// Select an account by email or unique substring
    #[command(visible_alias = "select")]
    Set { email: String },
    /// Remove a saved account
    #[command(visible_alias = "rm")]
    Remove { email: String },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if matches!(cli.command, Some(Command::Version)) {
        println!("gotohp-rs {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if let Some(Command::RecommendThreads { upload_mbps }) = cli.command {
        return match config::recommend_threads(upload_mbps) {
            Ok(workers) => {
                println!("{workers}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("Error: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let result = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("Start Rust runtime")
        .and_then(|runtime| runtime.block_on(run(cli)));
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<u8> {
    let path = config::path(cli.config)?;
    match cli.command {
        None => web::serve(path, 0, true).await?,
        Some(Command::Serve { port, no_open }) => web::serve(path, port, !no_open).await?,
        Some(Command::Creds { command }) => credentials(&path, command).await?,
        Some(Command::Upload {
            paths,
            options,
            json,
            no_tui: _,
        }) => return upload_cli(&path, paths, options, json).await,
        Some(Command::Version | Command::RecommendThreads { .. }) => unreachable!(),
    }
    Ok(0)
}

async fn credentials(path: &Path, command: Credential) -> Result<()> {
    let mut config = Config::load(path)?;
    match command {
        Credential::List => {
            let accounts = config.accounts();
            if accounts.is_empty() {
                println!("No accounts saved.");
            }
            for account in accounts {
                let marker = if account.email == config.selected() {
                    '*'
                } else {
                    ' '
                };
                let label = if account.token_binding {
                    " (token binding required)"
                } else {
                    ""
                };
                println!("{marker} {}{label}", account.email);
            }
            return Ok(());
        }
        Credential::Add { value, proxy } => {
            let secret = if value == "-" {
                let mut line = String::new();
                std::io::stdin().lock().take(65_539).read_line(&mut line)?;
                ensure!(
                    line.trim_end_matches(['\r', '\n']).len() <= 65_536,
                    "Credential exceeds 64 KiB"
                );
                line
            } else {
                value
            };
            let prepared = photos::prepare_credential(&secret, &proxy).await?;
            config = Config::load(path)?;
            let email = config.add(prepared)?;
            config.save(path)?;
            println!("Selected {email}");
        }
        Credential::Set { email } => {
            let email = config.select(&email)?;
            config.save(path)?;
            println!("Selected {email}");
        }
        Credential::Remove { email } => {
            config.remove(&email)?;
            config.save(path)?;
            println!("Removed {email}");
        }
    }
    Ok(())
}

async fn upload_cli(path: &Path, paths: Vec<PathBuf>, options: Options, json: bool) -> Result<u8> {
    options.validate()?;
    let config = Config::load(path)?;
    let photos = Photos::new(&config.credential(options.account.as_deref())?, &options)?;
    let job = Job::new("scanning");
    let token = job.cancel.clone();
    let signal = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            token.cancel();
        }
    });
    let token = job.cancel.clone();
    let scan_options = options.clone();
    let scan =
        tokio::task::spawn_blocking(move || upload::scan(paths, &scan_options, &token)).await?;
    if job.cancel.is_cancelled() {
        return Ok(130);
    }
    let files = scan?;
    let watch_job = job.clone();
    let reporter = (!json).then(|| {
        tokio::spawn(async move {
            let mut last = String::new();
            while watch_job.is_running() {
                let (summary, _) = watch_job.snapshot(0, 0);
                let line = format!(
                    "{}: {}/{} done, {} skipped, {} failed, {} bytes sent",
                    summary.phase,
                    summary.done,
                    summary.total,
                    summary.skipped,
                    summary.failed,
                    summary.sent
                );
                if line != last {
                    eprintln!("{line}");
                    last = line;
                }
                tokio::time::sleep(std::time::Duration::from_millis(750)).await;
            }
        })
    });
    upload::run(job.clone(), options, photos, files).await;
    if let Some(reporter) = reporter {
        reporter.abort();
    }
    signal.abort();
    let (summary, rows) = job.snapshot(0, usize::MAX);
    if json {
        serde_json::to_writer(
            std::io::stdout().lock(),
            &serde_json::json!({"summary": summary, "rows": rows}),
        )?;
        println!();
    } else {
        for row in rows {
            if !row.message.is_empty() && row.stage != Stage::Skipped {
                eprintln!("{}: {}", row.name, row.message);
            }
        }
        if !summary.message.is_empty() {
            eprintln!("{}", summary.message);
        }
        println!(
            "{} uploaded, {} skipped, {} failed, {} cancelled",
            summary.done, summary.skipped, summary.failed, summary.cancelled
        );
    }
    Ok(if summary.phase == "cancelled" {
        130
    } else if summary.failed != 0 || summary.phase == "error" {
        1
    } else {
        0
    })
}
