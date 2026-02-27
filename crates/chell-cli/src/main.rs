mod commands;

use anyhow::Result;
use clap::{Parser, Subcommand};
use commands::shared::GlobalOpts;
use std::fs::OpenOptions;
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

#[derive(Parser)]
#[command(name = "chell", about = "Chell CLI — Remote terminal streaming")]
#[command(version)]
struct Cli {
    /// Skip permission checks (passed through to agent subprocesses)
    #[arg(long = "dangerously-skip-permissions", global = true)]
    dangerously_skip_permissions: bool,

    /// Alias for --dangerously-skip-permissions
    #[arg(long = "yolo", global = true, hide = true)]
    yolo: bool,

    /// Desktop terminal ID (for desktop app integration)
    #[arg(long = "desktop-terminal-id", global = true)]
    desktop_terminal_id: Option<String>,

    /// Workspace display name
    #[arg(long = "workspace-name", global = true)]
    workspace_name: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Authenticate with Auth0
    Auth {
        /// Use device-code flow (for headless/SSH environments)
        #[arg(long)]
        headless: bool,

        #[command(subcommand)]
        subcommand: Option<AuthSubcommand>,
    },
    /// Start a terminal session
    Terminal {
        /// Shell to use (bash, zsh, fish, or custom path)
        #[arg(short, long)]
        shell: Option<String>,

        /// Working directory
        #[arg(short, long)]
        dir: Option<String>,

        /// Resume an existing session by ID
        #[arg(long)]
        resume: Option<String>,
    },
    /// Start a Claude Code agent session
    Claude {
        /// Resume an existing session by ID
        #[arg(long)]
        resume: Option<String>,

        /// Working directory
        #[arg(short, long)]
        dir: Option<String>,
    },
    /// Start a Codex agent session
    Codex {
        /// Resume an existing session by ID
        #[arg(long)]
        resume: Option<String>,

        /// Working directory
        #[arg(short, long)]
        dir: Option<String>,
    },
    /// Start a Gemini CLI agent session
    Gemini {
        /// Resume an existing session by ID
        #[arg(long)]
        resume: Option<String>,

        /// Working directory
        #[arg(short, long)]
        dir: Option<String>,
    },
    /// Send a push notification
    Notify {
        /// Notification message
        message: Option<String>,

        /// Hook mode: read JSON from stdin (for Claude Code --permission-hook)
        #[arg(long)]
        hook: bool,
    },
    /// Run diagnostics
    Doctor,
    /// Check for and install CLI updates
    Update {
        /// Only check if an update is available
        #[arg(long)]
        check: bool,
        /// Skip confirmation prompt and install immediately
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Internal MCP server (spawned by Claude Code, not user-facing)
    #[command(name = "mcp-server", hide = true)]
    McpServer {
        /// Path to write title updates
        #[arg(long)]
        title_file: String,
    },
}

#[derive(Subcommand)]
enum AuthSubcommand {
    /// Clear stored credentials
    Logout,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Pick log file based on command type:
    // - Session commands (claude, terminal, etc.) → session.log
    // - Utility commands (notify, mcp-server, etc.) → latest.log
    // Both overwritten each run — max 2 files ever.
    let log_name = match &cli.command {
        Commands::Claude { .. }
        | Commands::Terminal { .. }
        | Commands::Codex { .. }
        | Commands::Gemini { .. } => "session.log",
        _ => "latest.log",
    };

    let log_dir = commands::config::chell_home().join("logs");
    std::fs::create_dir_all(&log_dir).ok();

    // Append instead of truncate so rapid restarts don't wipe the previous run's logs.
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join(log_name))
        .ok();

    // Default to INFO when RUST_LOG is not set (from_default_env alone defaults
    // to ERROR, which silently drops all our debug!/info! output).
    let env_filter = EnvFilter::try_from_default_env()
        // Default to debug for Chell crates when RUST_LOG is not set.
        .unwrap_or_else(|_| EnvFilter::new("info,chell_cli=debug,chell_relay=debug,chell_terminal=debug"));

    if let Some(file) = file {
        let subscriber = tracing_subscriber::registry()
            .with(env_filter)
            .with(
                fmt::layer()
                    .with_writer(std::sync::Mutex::new(file))
                    .with_ansi(false)
                    .with_target(true),
            );
        subscriber.init();
    } else {
        let subscriber = tracing_subscriber::registry()
            .with(env_filter);
        subscriber.init();
    }

    let global_opts = GlobalOpts {
        skip_permissions: cli.dangerously_skip_permissions || cli.yolo,
        desktop_terminal_id: cli.desktop_terminal_id,
        workspace_name: cli.workspace_name,
    };

    let should_auto_update = matches!(
        &cli.command,
        Commands::Terminal { .. }
            | Commands::Claude { .. }
            | Commands::Codex { .. }
            | Commands::Gemini { .. }
    );

    if should_auto_update {
        if let Err(err) = commands::update::maybe_auto_update_and_reexec().await {
            eprintln!("[update] auto-update failed, continuing without update: {err}");
        }
    }

    match cli.command {
        Commands::Auth {
            headless,
            subcommand,
        } => match subcommand {
            Some(AuthSubcommand::Logout) => commands::auth::logout().await,
            None => commands::auth::login(headless).await,
        },
        Commands::Terminal {
            shell,
            dir,
            resume,
        } => commands::terminal::run(shell, dir, resume, &global_opts).await,
        Commands::Claude { resume, dir } => {
            commands::claude::run(resume, dir, &global_opts).await
        }
        Commands::Codex { resume, dir } => {
            commands::codex::run(resume, dir, &global_opts).await
        }
        Commands::Gemini { resume, dir } => {
            commands::gemini::run(resume, dir, &global_opts).await
        }
        Commands::Notify { message, hook } => commands::notify::run(message, hook).await,
        Commands::Doctor => commands::doctor::run().await,
        Commands::Update { check, yes } => commands::update::run(check, yes).await,
        Commands::McpServer { title_file } => commands::mcp_server::run(title_file).await,
    }
}
