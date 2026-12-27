//! `ulo`, the command-line tool of the `ulo` framework: `ulo new` writes a project, `ulo add` adds
//! a server, a database or a client to one, `ulo generate` writes a feature or one file into it,
//! and `ulo dev` runs a project and rebuilds and restarts it when its source changes.
//!
//! Installed with `cargo install ulo-cli --version 0.1.0-alpha.5`: without `--version`, cargo
//! installs no pre-release. The `dev` cargo feature, on by default, carries `ulo dev` and the
//! watcher it needs; `--no-default-features` builds the scaffolding commands alone. The templates
//! `new`, `add` and `generate` write are compiled into the binary from `src/templates/`.
//!
//! `new` and `add` ask for what is not named, and `add` confirms what it writes, only when stdin
//! and stdout are both terminals and `CI` is unset; `--yes` asks nothing.

use clap::error::ErrorKind;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
mod commands;
mod editor;

#[derive(Parser)]
#[command(name = "ulo")]
#[command(version)]
#[command(about = "Ulo Framework CLI", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a project holding what is named: `ulo new <name> http postgres nats`
    ///
    /// With nothing named, in a terminal, it asks what the project holds and confirms before
    /// writing.
    ///
    /// Under a Cargo workspace, the project is added to the nearest workspace root's `members`, as
    /// `cargo new` does, unless they already match it or its `exclude` covers it; when that manifest
    /// cannot be parsed or edited the project carries an empty `[workspace]` table instead.
    New(commands::new::NewArgs),
    /// Add to a project what `ulo new` takes: `ulo add nats postgres`
    ///
    /// The dependencies, the settings and the server or client are added, or nothing is. A sample
    /// handler is written while the starter `greetings` feature is as `ulo new` left it. In a
    /// terminal the changes are shown and confirmed, and with nothing named it asks what to add.
    Add(commands::add::AddArgs),
    /// Add a feature to a project: `ulo generate feature users`; or write one module, provider,
    /// controller, gateway or resolver file and print the lines that register it
    ///
    /// A feature takes `--http`, `--rpc`, `--ws` and `--grpc`, or else every transport the project
    /// serves. gRPC comes with `proto/<name>.proto`.
    #[command(visible_alias = "g")]
    Generate(commands::generate::GenerateArgs),
    /// Run the application, rebuilding and restarting on file changes
    #[cfg(feature = "dev")]
    Dev(commands::dev::DevArgs),
    /// The trampoline `ulo dev` starts each child through
    #[cfg(feature = "dev")]
    #[command(name = "__exec", hide = true)]
    Exec(commands::exec::ExecArgs),
}

/// The command line. `add` takes no word only in a terminal, where it asks for one; anywhere else
/// a missing word is clap's missing argument.
fn parse() -> Cli {
    let strict = Cli::command()
        .mut_subcommand("add", |add| add.mut_arg("what", |what| what.required_unless_present("list")));
    let error = match strict.try_get_matches() {
        Ok(matches) => return Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit()),
        Err(error) => error,
    };
    if error.kind() == ErrorKind::MissingRequiredArgument
        && commands::ask::terminal()
        && let Ok(cli) = Cli::try_parse()
        && matches!(&cli.command, Commands::Add(args) if args.asks())
    {
        return cli;
    }
    error.exit()
}

fn main() -> anyhow::Result<()> {
    match parse().command {
        // The trampoline's only work is the exec, so it starts no runtime and no threads.
        #[cfg(feature = "dev")]
        Commands::Exec(args) => commands::exec::execute(args),
        command => tokio::runtime::Runtime::new()?.block_on(run(command)),
    }
}

async fn run(command: Commands) -> anyhow::Result<()> {
    match command {
        Commands::New(args) => commands::new::execute(args).await,
        Commands::Add(args) => commands::add::execute(args).await,
        Commands::Generate(args) => commands::generate::execute(args).await,
        #[cfg(feature = "dev")]
        Commands::Dev(args) => commands::dev::execute(args).await,
        #[cfg(feature = "dev")]
        Commands::Exec(args) => commands::exec::execute(args),
    }
}
