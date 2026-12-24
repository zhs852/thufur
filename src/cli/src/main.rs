//! `thufur`: Thufur's command line. It runs one machine bundle per process
//! in place, creates and checks bundles, works on disk images, and serves
//! the app as its VMM worker.
mod about;
mod bundle;
mod discard;
mod disk;
mod mcp;
mod monitor;
mod run;
mod serial;
mod snapshot;
mod tools;
mod window;
#[cfg(windows)]
mod windows;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::{path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(
    name = "thufur",
    version,
    about = "Run Thufur virtual machines in place",
    after_long_help = "\
Each process runs one NAME.thufur bundle in place, the same bundles the app runs.
`thufur create` writes config.toml, the machine's only description, listing every key
with its choices, and `thufur check` validates an edit. `thufur help COMMAND` details
a command, and --version lists the formats and protocols this build reads."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Creates a blank machine bundle to edit and run.
    Create {
        /// The new bundle, conventionally NAME.thufur.
        path: PathBuf,
        #[command(flatten)]
        blank: bundle::Blank,
    },
    /// Checks a bundle and prints the machine it would run and what its
    /// configuration may choose.
    Check {
        path: PathBuf,
        /// Prints them as JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        resources: bundle::ResourceArgs,
    },
    /// Runs a bundle in this process until the guest powers off.
    ///
    /// Closing the window presses the power button, and a second close ends
    /// the machine. Ctrl-C quits, and a second one ends the process at once.
    #[command(after_long_help = monitor::HELP)]
    Run {
        path: PathBuf,
        #[command(flatten)]
        options: run::Options,
        #[command(flatten)]
        resources: bundle::ResourceArgs,
    },
    /// Runs a flat x86 image on the translator's minimal board until it
    /// powers off, printing what it writes to port 0xe9.
    ///
    /// The image loads at 0x8000 and starts in real mode. A write to port
    /// 0xf4 powers off.
    Flat {
        image: PathBuf,
        #[arg(long, default_value_t = 1)]
        cpus: u32,
        /// Guest memory in MiB.
        #[arg(long, default_value_t = 64)]
        memory: u32,
        /// Continues the saved state at PATH.
        #[arg(long)]
        restore: Option<PathBuf>,
        /// Takes requests line by line from `stdio` or `unix:PATH`.
        #[arg(long, value_parser = monitor::Monitor::parse)]
        monitor: Option<monitor::Monitor>,
        /// Waits for a debugger at `tcp:ADDRESS`.
        #[cfg_attr(unix, doc = " A local debugger can also use `unix:PATH`.")]
        #[arg(long)]
        gdb: Option<String>,
    },
    /// Creates, inspects, grows and converts disk images.
    #[command(subcommand)]
    Disk(disk::Command),
    /// Lists, takes, restores, renames and deletes a stopped bundle's snapshots.
    #[command(subcommand)]
    Snapshot(snapshot::Command),
    /// Serves agents over the Model Context Protocol on standard input and
    /// output.
    Mcp,
    /// Prints the licenses of Thufur and everything it ships.
    Licenses,
    /// Prints completions for a shell.
    Completion { shell: clap_complete::Shell },
    /// Serves the app as its VMM worker over standard input and output.
    #[command(hide = true)]
    Vm {
        /// Starts the machine on the translator.
        #[arg(long)]
        translate: bool,
    },
}

fn command() -> clap::Command {
    Cli::command().long_version(about::long_version())
}

fn main() -> ExitCode {
    #[cfg(windows)]
    if windows::started_as_helper() {
        return thufur_mcp::windows::main();
    }
    let cli = Cli::from_arg_matches(&command().get_matches()).unwrap_or_else(|e| e.exit());
    let result = match cli.command {
        Command::Create { path, blank } => bundle::create(&path, &blank),
        Command::Check {
            path,
            json,
            resources,
        } => bundle::check(&path, json, &resources),
        Command::Run {
            path,
            options,
            resources,
        } => run::run(&path, options, &resources),
        Command::Flat {
            image,
            cpus,
            memory,
            restore,
            monitor,
            gdb,
        } => run::flat(image, cpus, memory, restore, monitor, gdb),
        Command::Disk(command) => disk::disk(command),
        Command::Snapshot(command) => snapshot::run(command),
        Command::Mcp => mcp::serve(),
        Command::Licenses => about::licenses(),
        Command::Completion { shell } => {
            clap_complete::generate(shell, &mut command(), "thufur", &mut std::io::stdout());
            Ok(())
        }
        Command::Vm { translate } => run::worker(translate),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("thufur: {error}");
            ExitCode::FAILURE
        }
    }
}
