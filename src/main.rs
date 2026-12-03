//! router-acp CLI: `serve --config ...` and the `mcp-delegate` stdio helper.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use router_acp::config::Config;

#[derive(Parser)]
#[command(
    name = "router-acp",
    version,
    about = "ACP session router over (agent, model) candidates"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Resolve explicit config, ROUTER_ACP_CONFIG, nearest project overlay,
    /// or the user's default file. Prints the selected absolute path.
    ConfigPath {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Serve the router as an ACP agent on stdio.
    Serve {
        /// Path to the YAML configuration file.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Keep router-owned account usage snapshots current for hosts that also
    /// run provider adapters directly, without an active router conversation.
    UsageMonitor {
        /// Path to the router configuration file. Reloaded before each poll.
        #[arg(long)]
        config: PathBuf,
    },
    /// Read sanitized router account status without spawning provider adapters.
    AccountStatus {
        #[arg(long)]
        config: PathBuf,
    },
    /// Sign the router in to one remote server from the project's `.mcp.json`
    /// (OAuth + PKCE in the browser). Every agent family's sessions then share
    /// that sign-in.
    McpLogin {
        /// The server's name in the project's `.mcp.json`.
        server: Option<String>,
        /// Project directory whose `.mcp.json` names the server (default: the
        /// current directory; the nearest file up to the git root is used).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Sign in to this MCP URL directly instead of a project entry.
        #[arg(long)]
        url: Option<String>,
        /// Print the sign-in URL without opening a browser.
        #[arg(long)]
        no_browser: bool,
        /// Host-delegated sign-in, step one: use this redirect URI instead of
        /// a loopback listener and print `{url, expiresAt}` as JSON.
        #[arg(long, conflicts_with = "callback_url")]
        redirect_uri: Option<String>,
        /// Host-delegated sign-in, step two: the full URL the browser was
        /// redirected to. Prints the server's status as JSON.
        #[arg(long)]
        callback_url: Option<String>,
    },
    /// Forget the router's sign-in for one project MCP server (or `--url`).
    McpLogout {
        server: Option<String>,
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long)]
        url: Option<String>,
    },
    /// Print the project's `.mcp.json` servers as JSON: how the router's
    /// broker handles each one and its sign-in state.
    McpStatus {
        #[arg(long)]
        project: Option<PathBuf>,
        /// Router configuration whose `mcp_credential_command` may serve a
        /// server the router has no sign-in for.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Call one tool on a project MCP server with the router's own sign-in and
    /// print the tool's result object as JSON on stdout.
    ///
    /// Exit status: 0 success; 1 usage or other error; 2 not signed in or
    /// reconnect needed (stderr names the state, never a token); 3 transient
    /// failure (network, token endpoint, 5xx, timeout); 4 the tool returned
    /// `isError: true` (its result is still printed).
    McpCall {
        /// The server's name in the project's `.mcp.json` (or any name with --url).
        server: String,
        /// The tool to call.
        tool: String,
        /// The tool arguments as one JSON object.
        #[arg(long, default_value = "{}")]
        args: String,
        /// Project directory whose `.mcp.json` names the server (default: the
        /// current directory; the nearest file up to the git root is used).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Call this MCP URL directly instead of a project entry.
        #[arg(long)]
        url: Option<String>,
        /// Bound on the whole call, in milliseconds.
        #[arg(long, default_value_t = 20_000)]
        timeout_ms: u64,
        /// Router configuration whose `mcp_credential_command` supplies a
        /// bearer when the router has no sign-in.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Print the router configuration as JSON: `{revision, config, effective}`.
    ConfigShow {
        #[arg(long)]
        config: PathBuf,
    },
    /// Replace the router configuration with the JSON document on stdin.
    /// Account entries stay as the router wrote them. Prints `{revision,
    /// config}`. Exit status 3 means it changed or is locked: re-read, retry.
    ConfigApply {
        #[arg(long)]
        config: PathBuf,
        /// Refuse the write unless the file is still at this revision.
        #[arg(long)]
        expect_revision: Option<String>,
        /// Validate and print the result without writing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Set one account's reserve percentages. Exit status 3: re-read, retry.
    AccountReserve {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        account: String,
        #[arg(long)]
        weekly: f64,
        #[arg(long)]
        session: f64,
    },
    /// Order one provider's accounts, first drained first. Name every
    /// connected account once. Exit status 3: re-read, retry.
    AccountOrder {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        provider: String,
        #[arg(long = "account", required = true)]
        accounts: Vec<String>,
    },
    /// Internal: access-only credential hook for a router-owned Grok adapter.
    CredentialToken {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        runtime_directory: PathBuf,
    },
    /// Internal: finish a credential rotation even if its caller disconnects.
    #[command(hide = true)]
    CredentialRepair {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        observed: String,
    },
    /// Send one message to a router session with no ACP client attached and
    /// stream the reply to stdout — e.g. a supervisor waking a parent session
    /// whose client is gone. The session keeps its provider session and the
    /// router's delegate tools.
    Prompt {
        #[arg(long)]
        config: PathBuf,
        /// Router session id (`rtr-…`) or the provider session id one is
        /// pinned to. Omit to open a new session.
        #[arg(long)]
        session: Option<String>,
        /// Working directory for a new or reloaded session (default: cwd).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Session mode to apply first, as a client would (e.g. `auto`).
        #[arg(long)]
        mode: Option<String>,
        /// The message to send.
        #[arg(long)]
        message: String,
    },
    /// Internal: stdio<->socket bridge for the delegate MCP server.
    /// Spawned by downstream agents as a stdio MCP server.
    McpDelegate {
        /// Unix-domain socket of the parent router.
        #[arg(long)]
        socket: PathBuf,
        /// Per-session token binding this helper to a router session.
        #[arg(long)]
        token: String,
    },
    /// Validate a configuration file and print the resolved candidates.
    CheckConfig {
        #[arg(long)]
        config: PathBuf,
    },
    /// Print a configuration reduced to what differs from router-acp's
    /// defaults (provider presets, implied account directories, section
    /// defaults). Refuses unless the result resolves identically.
    ConfigMinimize {
        #[arg(long)]
        config: PathBuf,
    },
    /// Inspect the session state database (routing decisions + token usage).
    Sessions {
        #[arg(long)]
        config: PathBuf,
        /// Show the interaction log for a specific router session id.
        #[arg(long)]
        session: Option<String>,
        /// Max sessions to list (default 20).
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Dump the FULL interaction log for one router session, including tool
    /// calls (which `Sessions --session` omits and the in-conversation
    /// log-transcript handoff drops entirely). Needs only the state DB, not a
    /// full router config, so a downstream agent picking up a handoff can run
    /// it standalone — this is the command a `terse_handoff` skill route
    /// hands the incoming model.
    Transcript {
        /// Path to the state DB (router.yaml's `state_file`, tilde-expanded).
        #[arg(long)]
        state: PathBuf,
        /// The router session id to dump.
        #[arg(long)]
        session: String,
        /// Max log entries to include (default: effectively unbounded).
        #[arg(long, default_value_t = 100_000)]
        limit: usize,
        /// Select one record kind before applying the limit (for example,
        /// managed_background_result to recover completed terminal diagnostics).
        #[arg(long)]
        kind: Option<String>,
    },
    /// Print the state DB's size facts (file, WAL, free pages, auto_vacuum,
    /// last maintenance tick) as JSON. Read-only; no row counts.
    StateStats {
        /// Path to the state DB (router.yaml's `state_file`, tilde-expanded).
        #[arg(long)]
        state: PathBuf,
    },
    /// One-off: rewrite the state DB with a full VACUUM and switch it to
    /// incremental auto_vacuum, so maintenance can shrink it from then on.
    /// Holds the write lock for the whole rewrite and needs free disk of
    /// about twice the DB size; set SQLITE_TMPDIR to a large disk.
    StateCompact {
        /// Path to the state DB (router.yaml's `state_file`, tilde-expanded).
        #[arg(long)]
        state: PathBuf,
    },
    /// Report adoption of the ordinary scoped delegation directive: how often
    /// it was injected, how often a real router delegate child was created,
    /// and whether a provider-native subagent bypassed the router.
    DelegationReport {
        #[arg(long)]
        config: PathBuf,
        /// Max prompted sessions to show (summary always covers all retained data).
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Resume a planner run whose router exited: move its works, holds,
    /// queued operator input and pending wakes into another session's run of
    /// the same checkout and mark it superseded. Safe while the receiving
    /// router runs (every write is revision-checked); refused while the old
    /// run still has a live owner. Prints the result as JSON.
    AdoptRun {
        /// Path to the state DB (router.yaml's `state_file`).
        #[arg(long, default_value = "~/.local/state/router-acp/sessions.db")]
        state: PathBuf,
        /// The router session id whose run is adopted.
        #[arg(long)]
        from: String,
        /// The router session id that takes it over.
        #[arg(long)]
        into: String,
        /// Finish an earlier adoption instead: move only the works a superseded
        /// `--from` kept because `--into` (or a run between them) held an
        /// unstarted copy of the same guide while `--from` held its tree.
        #[arg(long)]
        split_works: bool,
    },
    /// Send an agent-origin message to any active router session, or inspect
    /// its delivery receipt. A planner parent takes it through its durable run
    /// queue; any other session gets a router-owned turn at its next idle
    /// boundary (or one steer into a running turn). A delegate session
    /// (`<parent>::delegate-<id>`) is steered while it runs and gets the
    /// message at its next boundary otherwise, delivered by the router that
    /// runs its parent. Does not start or take over a session. `planner-input`
    /// remains an alias.
    #[command(name = "send-input", alias = "planner-input")]
    SendInput {
        #[arg(long, default_value = "~/.local/state/router-acp/sessions.db")]
        state: PathBuf,
        /// The router session, or a delegate session's state row
        /// `<parent>::delegate-<id>` (the id `state-query delegates` reports).
        /// For a delegate, --cwd may name its own checkout or its parent's.
        #[arg(long)]
        session: String,
        /// Stable caller-chosen id; retrying the same id never duplicates input.
        #[arg(long, required_unless_present_any = ["list", "drain"])]
        id: Option<String>,
        /// Expected checkout. Required for sending; ignored for status.
        #[arg(long, required_unless_present_any = ["status", "list"])]
        cwd: Option<PathBuf>,
        /// Read a UTF-8 message from this file (use - for stdin).
        #[arg(long, required_unless_present_any = ["status", "list", "delete", "drain"], conflicts_with_all = ["status", "list", "delete", "drain"])]
        message_file: Option<PathBuf>,
        /// Who is sending (e.g. "repair agent"). The operator sees it on the
        /// delivered message in the client, and the agent sees it in the frame.
        #[arg(long = "from", requires = "message_file")]
        sender: Option<String>,
        /// Steer into a planner parent's running turn at once, even while its
        /// tool calls run (a native steer may abort an edit) and inside the
        /// operator's `/implement` turn. Use only when the parent must act now.
        /// For a delegate (`<parent>::delegate-<id>`): steer into its running
        /// turn at once, even mid tool call; if its agent declines, cancel
        /// that turn and deliver the message as its next turn or input. Any
        /// other session: a declined steer cancels the running turn too.
        #[arg(long, requires = "message_file")]
        interrupt: bool,
        /// Read delivery/acknowledgment metadata without modifying state.
        #[arg(long)]
        status: bool,
        /// List unresolved input metadata, including already-delivered input.
        #[arg(long, conflicts_with_all = ["status", "delete", "drain"])]
        list: bool,
        /// Withdraw --id from delivery/reconciliation (preview unless --apply).
        #[arg(long, conflicts_with_all = ["status", "drain"])]
        delete: bool,
        /// Withdraw unresolved agent inputs (preview unless --apply).
        #[arg(long, conflicts_with_all = ["status", "id"])]
        drain: bool,
        /// Explicitly include human-origin inputs in a withdrawal.
        #[arg(long)]
        include_human: bool,
        #[arg(long)]
        reason: Option<String>,
        /// Apply --delete/--drain; requires --reason. Never interrupts a turn.
        #[arg(long, requires = "reason")]
        apply: bool,
    },
    /// Read router-owned state through the versioned, read-only JSON boundary.
    /// Hosts must use this instead of opening the SQLite database themselves.
    StateQuery {
        /// Path to the router configuration file. Its state path and history
        /// retention are both passed explicitly to the StateStore.
        #[arg(long)]
        config: PathBuf,
        #[command(subcommand)]
        query: StateQueryCommand,
    },
    /// Benchmark concurrent state writers. Prints one JSON report. Writes
    /// only beside `--state`; never point it at a live state file.
    #[command(hide = true)]
    StateBench {
        #[arg(long)]
        state: PathBuf,
        #[arg(long, default_value_t = 32)]
        processes: usize,
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        /// Checkout directories (one shard each) the workers are spread
        /// over. `1` makes every process share one file.
        #[arg(long, default_value_t = 8)]
        checkouts: usize,
        /// Write operations per second per process.
        #[arg(long, default_value_t = 200)]
        rate: u64,
    },
    /// Internal: one `state-bench` worker process.
    #[command(hide = true)]
    StateBenchWorker {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long)]
        seconds: u64,
        #[arg(long)]
        rate: u64,
        #[arg(long)]
        seed: u64,
    },
}

#[derive(Subcommand)]
enum StateQueryCommand {
    /// Version 1 of the stable JSON contract.
    V1 {
        #[command(subcommand)]
        query: StateQueryV1,
    },
}

#[derive(Subcommand)]
enum StateQueryV1 {
    /// Current parent tool receipts beside the saved resume note, without touching the owner.
    ParentOperations {
        #[arg(long)]
        session: String,
        #[arg(long)]
        min_revision: u64,
    },
    /// Selected durable work records, without resuming or interrupting the owner.
    PlannerWorks {
        #[arg(long)]
        session: String,
        #[arg(long)]
        min_revision: u64,
        #[arg(long, required = true, num_args = 1..)]
        work: Vec<String>,
    },
    /// Session metadata, including its title when one exists. Look it up by
    /// router session id, or by the provider's own session id with
    /// --downstream (optionally narrowed by --agent).
    Session {
        #[arg(
            long,
            required_unless_present = "downstream",
            conflicts_with = "downstream"
        )]
        session: Option<String>,
        #[arg(long)]
        downstream: Option<String>,
        #[arg(long, requires = "downstream")]
        agent: Option<String>,
    },
    /// A session title without its full metadata record.
    Title {
        #[arg(long)]
        session: String,
    },
    /// Delegate child session panels for one or more parents, including their
    /// filtered chronological logs. Repeat --session for every parent.
    Delegates {
        #[arg(long, required = true, num_args = 1..)]
        session: Vec<String>,
        /// Return each child's task and at most this many of its newest log
        /// rows, without streaming bookkeeping. Every row without it.
        #[arg(long)]
        log_limit: Option<usize>,
        /// A child whose log is returned whole despite --log-limit. Repeatable.
        #[arg(long)]
        whole_log: Vec<String>,
        /// Leave out children a later session of the same work replaced.
        #[arg(long)]
        live_only: bool,
    },
    /// Selected session log rows. Pass --kind to select one log kind.
    Logs {
        #[arg(long)]
        session: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        kind: Option<String>,
    },
    /// Kory-compatible usage and savings rows for an epoch-second range. The
    /// upper bound is exclusive, matching `fromSec` / `toEndSec`.
    Analytics {
        #[arg(long, alias = "from")]
        from_sec: Option<i64>,
        #[arg(long, alias = "to")]
        to_end_sec: Option<i64>,
    },
    /// Aggregate state health, including the configured retention window.
    Health,
    /// Existing ordinary delegation adoption report as stable JSON.
    DelegationReport {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Chronological transcript lookup for a router session.
    Transcript {
        #[arg(long)]
        session: String,
        #[arg(long, default_value_t = 100_000)]
        limit: usize,
    },
}

#[cfg(unix)]
async fn termination_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).ok();
    let mut intr = signal(SignalKind::interrupt()).ok();
    let wait_term = async {
        match term.as_mut() {
            Some(s) => s.recv().await,
            None => std::future::pending().await,
        }
    };
    let wait_intr = async {
        match intr.as_mut() {
            Some(s) => s.recv().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! { _ = wait_term => {}, _ = wait_intr => {} }
}

fn mcp_target(
    project: Option<PathBuf>,
    server: Option<String>,
    url: Option<String>,
) -> anyhow::Result<router_acp::mcp_oauth::RemoteServer> {
    let project = project.unwrap_or(std::env::current_dir()?);
    router_acp::mcp_oauth::resolve_target(&project, server.as_deref(), url.as_deref())
        .map_err(|e| anyhow::anyhow!(e))
}

/// Raise the soft open-file limit to the hard one. A router holds three pipes
/// per adapter process plus its sockets and state files, and macOS launchd
/// starts GUI shells at 256: past that every adapter spawn fails with EMFILE.
/// macOS refuses an unlimited soft value, so cap it at `kern.maxfilesperproc`.
#[cfg(unix)]
fn raise_open_file_limit() {
    // SAFETY: getrlimit/setrlimit only read and write the struct passed in.
    unsafe {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return;
        }
        let mut target = limit.rlim_max;
        #[cfg(target_os = "macos")]
        {
            let mut per_process: libc::c_int = 0;
            let mut size = std::mem::size_of::<libc::c_int>();
            let name = c"kern.maxfilesperproc";
            if libc::sysctlbyname(
                name.as_ptr(),
                (&mut per_process as *mut libc::c_int).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            ) == 0
                && per_process > 0
            {
                target = target.min(per_process as libc::rlim_t);
            }
        }
        if target > limit.rlim_cur {
            limit.rlim_cur = target;
            let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

fn main() -> anyhow::Result<()> {
    run()
}

#[tokio::main]
async fn run() -> anyhow::Result<()> {
    #[cfg(unix)]
    raise_open_file_limit();
    let cli = Cli::parse();
    match cli.command {
        Command::Serve { config } => {
            let config =
                router_acp::project_config::select(config.as_deref(), &std::env::current_dir()?)
                    .map_err(anyhow::Error::msg)?;
            // stdout carries the ACP protocol; all logging goes to stderr.
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "router_acp=info".into()),
                )
                .with_writer(std::io::stderr)
                .init();
            // Each seat owns its directory before anything reads its login.
            match router_acp::accounts::adopt_seat_directories(&config) {
                Ok(report) => report.iter().for_each(|line| tracing::info!("{line}")),
                Err(err) => tracing::warn!("{err}"),
            }
            // Then each login is one account.
            match router_acp::accounts::merge_same_login_accounts(&config) {
                Ok(report) => report.iter().for_each(|line| tracing::info!("{line}")),
                Err(err) => tracing::warn!("{err}"),
            }
            let cfg = Config::from_file(&config)?;
            router_acp::local_state::migrate(&cfg);
            export_router_env(&config);
            // Downstream agents run with workspace write access; they must die
            // when the router does. On a signal (goose's Ctrl+C) neither
            // destructors nor `kill_on_drop` run, so an in-flight agent can keep
            // going and even commit to the repo. Explicitly SIGKILL every
            // downstream process group on SIGINT/SIGTERM before exiting.
            #[cfg(unix)]
            tokio::spawn(async {
                termination_signal().await;
                router_acp::transport::kill_all_downstreams();
                std::process::exit(130);
            });
            let result =
                router_acp::session::serve(cfg, router_acp::transport::stdio_lines()).await;
            // Normal-exit / disconnect path: also a backstop against
            // `kill_on_drop` not firing during runtime teardown.
            router_acp::transport::kill_all_downstreams();
            match result {
                Ok(()) => Ok(()),
                Err(e) if router_acp::transport::is_disconnect(&e) => {
                    tracing::info!("client disconnected; shutting down");
                    Ok(())
                }
                Err(e) => Err(anyhow::anyhow!("router exited with error: {e}")),
            }
        }
        Command::ConfigPath { config, cwd } => {
            let cwd = match cwd {
                Some(cwd) => std::path::absolute(cwd)?,
                None => std::env::current_dir()?,
            };
            let path = router_acp::project_config::select(config.as_deref(), &cwd)
                .map_err(anyhow::Error::msg)?;
            println!("{}", path.display());
            Ok(())
        }
        Command::AccountStatus { config } => {
            let config = Config::from_file(&config)?;
            println!("{}", router_acp::account_usage::status(&config));
            Ok(())
        }
        Command::McpLogin {
            server,
            project,
            url,
            no_browser,
            redirect_uri,
            callback_url,
        } => {
            use router_acp::mcp_oauth;
            let target = mcp_target(project, server, url)?;
            let result = match (redirect_uri, callback_url) {
                (Some(uri), _) => mcp_oauth::login_start(&target, &uri)
                    .await
                    .map(|v| v.to_string()),
                (_, Some(url)) => mcp_oauth::login_finish(&target, &url)
                    .await
                    .map(|v| v.to_string()),
                _ => mcp_oauth::login_interactive(&target, !no_browser).await,
            };
            println!("{}", result.map_err(|e| anyhow::anyhow!(e))?);
            Ok(())
        }
        Command::McpLogout {
            server,
            project,
            url,
        } => {
            let target = mcp_target(project, server, url)?;
            let message = router_acp::mcp_oauth::logout(&target).map_err(|e| anyhow::anyhow!(e))?;
            println!("{message}");
            Ok(())
        }
        Command::McpStatus { project, config } => {
            let project = project.unwrap_or(std::env::current_dir()?);
            let root = router_acp::mcp_oauth::store_root();
            let helper = mcp_credential_command(config.as_deref())?;
            println!(
                "{}",
                router_acp::mcp_oauth::project_status_json(&project, &root, helper.as_ref()).await
            );
            Ok(())
        }
        Command::McpCall {
            server,
            tool,
            args,
            project,
            url,
            timeout_ms,
            config,
        } => {
            let helper = mcp_credential_command(config.as_deref())?;
            let arguments: serde_json::Value = serde_json::from_str(&args)
                .ok()
                .filter(serde_json::Value::is_object)
                .ok_or_else(|| anyhow::anyhow!("--args must be one JSON object"))?;
            let target = mcp_target(project, Some(server), url)?;
            let root = router_acp::mcp_oauth::store_root();
            let outcome = router_acp::mcp_broker::call_tool(
                &root,
                helper,
                &target,
                &tool,
                &arguments,
                std::time::Duration::from_millis(timeout_ms),
            )
            .await;
            match outcome {
                Ok(call) => {
                    println!("{}", call.result);
                    if call.is_error {
                        std::process::exit(4);
                    }
                    Ok(())
                }
                Err(failure) => {
                    eprintln!("router-acp mcp-call: {}", failure.message());
                    std::process::exit(failure.exit_code());
                }
            }
        }
        Command::ConfigShow { config } => admin_output(router_acp::config_admin::show(&config)),
        Command::ConfigApply {
            config,
            expect_revision,
            dry_run,
        } => {
            let mut input = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)?;
            let proposed: serde_json::Value = serde_json::from_str(&input)?;
            admin_output(router_acp::config_admin::apply(
                &config,
                proposed,
                expect_revision.as_deref(),
                dry_run,
            ))
        }
        Command::AccountReserve {
            config,
            account,
            weekly,
            session,
        } => {
            let result = router_acp::config_admin::set_reserve(&config, &account, weekly, session);
            if let Ok(shown) = &result
                && let Some(shadow) = shown.get("shadowedBy")
            {
                eprintln!(
                    "warning: {} sets {account}'s reserve_capacity to {}; a router started in \
                     this directory reads that file, so this change does not apply there",
                    shadow["path"].as_str().unwrap_or("a project overlay"),
                    shadow["reserveCapacity"]
                );
            }
            admin_output(result)
        }
        Command::AccountOrder {
            config,
            provider,
            accounts,
        } => admin_output(router_acp::config_admin::set_order(
            &config, &provider, &accounts,
        )),
        Command::CredentialToken {
            provider,
            directory,
            runtime_directory,
        } => {
            let token = router_acp::credentials::token_for_helper(
                &provider,
                &directory,
                std::env::var("GROK_AUTH_EXPIRED").as_deref() == Ok("1"),
                &runtime_directory,
            )
            .await
            .map_err(anyhow::Error::msg)?;
            println!("{token}");
            Ok(())
        }
        Command::CredentialRepair {
            provider,
            directory,
            observed,
        } => {
            let result =
                router_acp::credentials::repair_for_helper(&provider, &directory, &observed)
                    .await
                    .map_err(anyhow::Error::msg)?;
            anyhow::ensure!(
                result == router_acp::credentials::RepairOutcome::Repaired,
                "Credential repair unavailable"
            );
            Ok(())
        }
        Command::UsageMonitor { config } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "router_acp=info".into()),
                )
                .with_writer(std::io::stderr)
                .init();
            #[cfg(unix)]
            {
                // Dropping the poll future runs kill_on_drop for an in-flight
                // Codex reader. A default SIGTERM would orphan that child.
                tokio::select! {
                    result = router_acp::usage::monitor(config) => result,
                    _ = termination_signal() => Ok(()),
                }
            }
            #[cfg(not(unix))]
            router_acp::usage::monitor(config).await
        }
        Command::Prompt {
            config,
            session,
            cwd,
            mode,
            message,
        } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "router_acp=warn".into()),
                )
                .with_writer(std::io::stderr)
                .init();
            // Each seat owns its directory before anything reads its login.
            match router_acp::accounts::adopt_seat_directories(&config) {
                Ok(report) => report.iter().for_each(|line| tracing::info!("{line}")),
                Err(err) => tracing::warn!("{err}"),
            }
            // Then each login is one account.
            match router_acp::accounts::merge_same_login_accounts(&config) {
                Ok(report) => report.iter().for_each(|line| tracing::info!("{line}")),
                Err(err) => tracing::warn!("{err}"),
            }
            let cfg = Config::from_file(&config)?;
            router_acp::local_state::migrate(&cfg);
            export_router_env(&config);
            let cwd = match cwd {
                Some(cwd) => cwd,
                None => std::env::current_dir()?,
            };
            let result = router_acp::headless::run(
                cfg,
                router_acp::headless::PromptOptions {
                    session,
                    cwd,
                    message,
                    mode,
                },
            )
            .await;
            router_acp::transport::kill_all_downstreams();
            match result {
                Ok(stop) => {
                    eprintln!("router-acp: turn ended ({stop:?})");
                    Ok(())
                }
                Err(e) => Err(anyhow::anyhow!("prompt failed: {e}")),
            }
        }
        Command::McpDelegate { socket, token } => {
            router_acp::delegate_mcp::run_helper(&socket, &token)
                .await
                .map_err(|e| anyhow::anyhow!("mcp-delegate bridge failed: {e}"))
        }
        Command::ConfigMinimize { config } => {
            let raw = std::fs::read_to_string(&config)?;
            print!("{}", Config::minimize_yaml(&raw)?);
            Ok(())
        }
        Command::CheckConfig { config } => {
            let cfg = Config::from_file(&config)?;
            println!("configuration OK: {} agent(s)", cfg.agents.len());
            for id in cfg.declared_candidates() {
                let manual = if cfg.auto_eligible(&id) {
                    ""
                } else {
                    "  (explicit selection only)"
                };
                let pinned = match cfg.pinned_version(&id) {
                    Some(version) => format!("  → pinned version {}", version.api_model),
                    None => String::new(),
                };
                println!("  candidate: {id}{manual}{pinned}");
            }
            Ok(())
        }
        Command::Sessions {
            config,
            session,
            limit,
        } => {
            let cfg = Config::from_file(&config)?;
            let state = router_acp::state::StateStore::load(&cfg.state_file, cfg.retention());
            match session {
                Some(sid) => {
                    let Some(s) = state.get(&sid) else {
                        anyhow::bail!("no such session: {sid}");
                    };
                    println!("session {sid}");
                    println!("  candidate : {}/{}", s.agent, s.model);
                    println!(
                        "  kind      : {}{}",
                        s.kind,
                        s.parent_session_id
                            .map(|p| format!(" (parent {p})"))
                            .unwrap_or_default()
                    );
                    if let Some(prior) = &s.prior_session_id {
                        println!("  switched  : from downstream session {prior}");
                    }
                    if let Some(l) = &s.run_label {
                        println!("  run_label : {l}");
                    }
                    if let Some(t) = &s.title {
                        println!("  title     : {t}");
                    }
                    println!(
                        "  tokens    : in {} / out {} / total {} · context {}",
                        s.tokens_input, s.tokens_output, s.tokens_total, s.context_used
                    );
                    if s.llm_requests_total > 0 {
                        println!(
                            "  requests  : {} LLM calls · API-equivalent cost ${:.6}",
                            s.llm_requests_total, s.llm_request_cost_usd
                        );
                    }
                    if let Some(r) = &s.routing {
                        println!(
                            "  why       : {}",
                            r.get("reason").and_then(|v| v.as_str()).unwrap_or("—")
                        );
                    }
                    println!("  --- log ---");
                    for e in state.log_for(&sid, limit.max(1)) {
                        let est = if e.tokens_estimated { "~" } else { "" };
                        println!(
                            "  [{}/{}] {}  (in {}{est} / out {}{est})",
                            e.role,
                            e.kind,
                            e.summary.replace('\n', " "),
                            e.tokens_input,
                            e.tokens_output
                        );
                    }
                }
                None => {
                    let mut rows = state.all();
                    rows.truncate(limit.max(1));
                    println!("{} session(s) (newest first):", rows.len());
                    for (id, s) in rows {
                        let tree = if s.parent_session_id.is_some() {
                            "  └─ "
                        } else {
                            ""
                        };
                        println!(
                            "{tree}{id}  {}/{}  [{}]  tok {}  {}",
                            s.agent,
                            s.model,
                            s.kind,
                            s.tokens_total,
                            s.title.as_deref().unwrap_or("")
                        );
                    }
                }
            }
            Ok(())
        }
        Command::Transcript {
            state,
            session,
            limit,
            kind,
        } => {
            // No `--config` here by design (see the subcommand's doc comment):
            // this must run standalone from a bare state-file path, without a
            // resolved router.yaml. It opens the files read-only, so it never
            // prunes, migrates or writes, and it runs inside an agent sandbox
            // that denies writes to the state directory. A read-write open
            // there failed silently and printed "no log entries" for a live
            // session (Chordzy, 2026-11-01: a codex parent lost its history
            // on failover).
            let never_prune = router_acp::state::Retention {
                max_age: std::time::Duration::MAX,
            };
            let path = router_acp::config::expand_tilde(&state);
            let state =
                router_acp::state::StateStore::open_readonly(&path, never_prune).map_err(|e| {
                    anyhow::anyhow!("cannot open router state {} read-only: {e}", path.display())
                })?;
            let file = state.file_for(&session);
            let kinds: Vec<&str> = kind.as_deref().into_iter().collect();
            let entries = match state.try_log_for(&session, limit.max(1), &kinds) {
                Ok(Some(entries)) => entries,
                Ok(None) => anyhow::bail!(
                    "no state file for session {session}: {} does not exist (wrong --state \
                     path, or the session never existed)",
                    file.display()
                ),
                Err(e) => {
                    anyhow::bail!("cannot read session {session} from {}: {e}", file.display())
                }
            };
            if entries.is_empty() {
                if let Some(kind) = kind {
                    println!("no {kind} records for session {session} in {}", path.display());
                } else {
                    println!(
                    "no log entries for session {session} in {} (wrong --state path, or the \
                     session was pruned/never existed)",
                    path.display()
                    );
                }
                return Ok(());
            }
            println!(
                "transcript for session {session} ({} entries):\n",
                entries.len()
            );
            for e in entries {
                let est = if e.tokens_estimated { "~" } else { "" };
                let model = e.model.as_deref().unwrap_or("");
                println!(
                    "[{}/{}{}] {}  (in {}{est} / out {}{est})",
                    e.role,
                    e.kind,
                    if model.is_empty() {
                        String::new()
                    } else {
                        format!(" {model}")
                    },
                    e.summary.replace('\n', " "),
                    e.tokens_input,
                    e.tokens_output
                );
                if let Some(detail) = &e.detail {
                    println!("    detail: {detail}");
                }
            }
            Ok(())
        }
        Command::SendInput {
            state,
            session,
            id,
            cwd,
            message_file,
            sender,
            interrupt,
            status,
            list,
            delete,
            drain,
            include_human,
            reason,
            apply,
        } => {
            use router_acp::{planner_input, session_input};
            let path = router_acp::config::expand_tilde(&state);
            let retention = router_acp::state::Retention {
                max_age: std::time::Duration::MAX,
            };
            anyhow::ensure!(
                !(apply || include_human || reason.is_some()) || delete || drain,
                "--apply, --include-human and --reason require --delete or --drain"
            );
            // The session decides the queue: a planner run owns its input,
            // every other session uses the per-session documents.
            let planner = |store: &router_acp::state::StateStore| {
                anyhow::ensure!(store.get(&session).is_some(), "router session missing");
                session_input::planner_session(store, &session).map_err(anyhow::Error::msg)
            };
            let report = if list || delete || drain {
                let store = if apply {
                    anyhow::ensure!(
                        !router_acp::state::StateStore::state_absent(&path),
                        "router state does not exist"
                    );
                    router_acp::state::StateStore::load(&path, retention)
                } else {
                    router_acp::state::StateStore::open_readonly(&path, retention)?
                };
                let planner = planner(&store)?;
                if list {
                    if planner {
                        serde_json::to_value(
                            planner_input::list(&store, &session).map_err(anyhow::Error::msg)?,
                        )?
                    } else {
                        serde_json::to_value(
                            session_input::list(&store, &session).map_err(anyhow::Error::msg)?,
                        )?
                    }
                } else {
                    let cwd = cwd.expect("clap requires cwd");
                    let reason = reason.as_deref().unwrap_or("");
                    if planner {
                        serde_json::to_value(
                            planner_input::withdraw(
                                &store,
                                &session,
                                &cwd,
                                id.as_deref(),
                                include_human,
                                reason,
                                apply,
                            )
                            .map_err(anyhow::Error::msg)?,
                        )?
                    } else {
                        serde_json::to_value(
                            session_input::withdraw(
                                &store,
                                &session,
                                &cwd,
                                id.as_deref(),
                                include_human,
                                reason,
                                apply,
                            )
                            .map_err(anyhow::Error::msg)?,
                        )?
                    }
                }
            } else if status {
                let store = router_acp::state::StateStore::open_readonly(&path, retention)?;
                let id = id.as_deref().expect("clap requires id");
                if planner(&store)? {
                    serde_json::to_value(
                        planner_input::status(&store, &session, id).map_err(anyhow::Error::msg)?,
                    )?
                } else {
                    serde_json::to_value(
                        session_input::status(&store, &session, id).map_err(anyhow::Error::msg)?,
                    )?
                }
            } else {
                use std::io::Read;
                let file = message_file.expect("clap requires a message file");
                let reader: Box<dyn Read> = if file.as_os_str() == "-" {
                    Box::new(std::io::stdin())
                } else {
                    Box::new(std::fs::File::open(file)?)
                };
                let mut message = String::new();
                reader.take(65537).read_to_string(&mut message)?;
                anyhow::ensure!(
                    !router_acp::state::StateStore::state_absent(&path),
                    "router state does not exist"
                );
                let store = router_acp::state::StateStore::load(&path, retention);
                let cwd = cwd.expect("clap requires cwd");
                let id = id.as_deref().expect("clap requires id");
                if planner(&store)? {
                    serde_json::to_value(
                        planner_input::send_from(
                            &store,
                            &session,
                            &cwd,
                            id,
                            &message,
                            sender.as_deref(),
                            interrupt,
                        )
                        .map_err(anyhow::Error::msg)?,
                    )?
                } else {
                    serde_json::to_value(
                        session_input::send_from(
                            &store,
                            &session,
                            &cwd,
                            id,
                            &message,
                            sender.as_deref(),
                            interrupt,
                        )
                        .map_err(anyhow::Error::msg)?,
                    )?
                }
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Command::AdoptRun {
            state,
            from,
            into,
            split_works,
        } => {
            // Never prune from this command (see Transcript).
            let never_prune = router_acp::state::Retention {
                max_age: std::time::Duration::MAX,
            };
            let path = router_acp::config::expand_tilde(&state);
            let store = router_acp::state::StateStore::load(&path, never_prune);
            let report = if split_works {
                router_acp::planner_adopt::readopt_split_works(&store, &from, &into)
            } else {
                router_acp::planner_adopt::adopt(&store, &from, &into)
            }
            .map_err(anyhow::Error::msg)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            eprintln!("router-acp · {}", report.summary());
            Ok(())
        }
        Command::StateStats { state } => {
            let path = router_acp::config::expand_tilde(&state);
            let stats = router_acp::maintenance::stats(&path)?;
            println!("{}", serde_json::to_string_pretty(&stats)?);
            Ok(())
        }
        Command::StateCompact { state } => {
            let path = router_acp::config::expand_tilde(&state);
            let (before, after) = router_acp::maintenance::compact(&path)?;
            println!(
                "compacted {}: {before} -> {after} bytes (file + WAL); auto_vacuum is incremental",
                path.display()
            );
            Ok(())
        }
        Command::DelegationReport { config, limit } => {
            let cfg = Config::from_file(&config)?;
            let state = router_acp::state::StateStore::load(&cfg.state_file, cfg.retention());
            let report = state.delegation_report(limit);

            println!(
                "ordinary delegation adoption report ({} prompted sessions)\n",
                report.prompted_sessions
            );
            for session in &report.sessions {
                println!(
                    "{}  {}/{}  injections {} | delegates {} | native bypasses {}",
                    &session.router_session_id[..session.router_session_id.len().min(20)],
                    session.agent,
                    session.model,
                    session.directive_injections,
                    session.delegates,
                    session.native_bypass_calls,
                );
            }
            println!("\n── summary ──");
            println!("  prompted sessions      : {}", report.prompted_sessions);
            println!("  directive injections   : {}", report.directive_injections);
            let adoption_percent = report
                .sessions_that_delegated
                .saturating_mul(100)
                .checked_div(report.prompted_sessions)
                .unwrap_or(0);
            println!(
                "  sessions that delegated: {} ({}%)",
                report.sessions_that_delegated, adoption_percent
            );
            println!("  native bypass calls    : {}", report.native_bypass_calls);
            println!(
                "  cost: parents ${:.2} + delegates ${:.2} = ${:.2}",
                report.parent_cost_usd,
                report.delegate_cost_usd,
                report.parent_cost_usd + report.delegate_cost_usd
            );
            Ok(())
        }
        Command::StateQuery { config, query } => {
            let cfg = Config::from_file(&config)?;
            let StateQueryCommand::V1 { query } = query;
            if matches!(query, StateQueryV1::Health)
                && router_acp::state::StateStore::state_absent(&cfg.state_file)
            {
                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({
                        "version": router_acp::state::STATE_QUERY_VERSION,
                        "command": "health",
                        "data": {"stateExists": false},
                    }))?
                );
                return Ok(());
            }
            let store =
                router_acp::state::StateStore::open_readonly(&cfg.state_file, cfg.retention())?;
            let (command, data) = match query {
                StateQueryV1::ParentOperations {
                    session,
                    min_revision,
                } => (
                    "parent_operations",
                    store
                        .parent_operations(&session, min_revision)
                        .map_err(anyhow::Error::msg)?,
                ),
                StateQueryV1::PlannerWorks {
                    session,
                    min_revision,
                    work,
                } => {
                    let (revision, document) = store
                        .planner_run(&session)
                        .map_err(anyhow::Error::msg)?
                        .ok_or_else(|| anyhow::anyhow!("planner run is absent"))?;
                    if revision < min_revision {
                        return Err(anyhow::anyhow!("planner state predates the host request"));
                    }
                    let mut selected = serde_json::Map::new();
                    for id in work {
                        let value = document
                            .get("works")
                            .and_then(|works| works.get(&id))
                            .ok_or_else(|| anyhow::anyhow!("selected planner work is absent"))?;
                        selected.insert(id, value.clone());
                    }
                    (
                        "planner_works",
                        serde_json::json!({
                            "session_id": session, "run_revision": revision, "selected_works": selected,
                            "run_status": document.get("status"),
                            "owner": document.get("owner"),
                            "superseded_by": document.get("superseded_by"),
                        }),
                    )
                }
                StateQueryV1::Session {
                    session,
                    downstream,
                    agent,
                } => {
                    let session = match downstream {
                        Some(downstream) => store.find_by_downstream(agent.as_deref(), &downstream),
                        None => session,
                    };
                    (
                        "session",
                        serde_json::json!({"session": session.and_then(|id| store.session_metadata(&id))}),
                    )
                }
                StateQueryV1::Title { session } => (
                    "title",
                    serde_json::json!({"session_id": session, "title": store.session_metadata(&session).and_then(|record| record.session.title)}),
                ),
                StateQueryV1::Delegates {
                    session,
                    log_limit,
                    whole_log,
                    live_only,
                } => (
                    "delegates",
                    serde_json::json!({"children": store.delegate_children(
                        &session,
                        &router_acp::state::DelegateLogs {
                            recent: log_limit,
                            whole: whole_log,
                            live_only,
                        },
                    )?}),
                ),
                StateQueryV1::Logs {
                    session,
                    limit,
                    kind,
                } => (
                    "logs",
                    serde_json::json!({"session_id": session, "kind": kind, "entries": store.selected_logs(&session, limit, kind.as_deref())?}),
                ),
                StateQueryV1::Analytics {
                    from_sec,
                    to_end_sec,
                } => (
                    "analytics",
                    serde_json::to_value(store.analytics(router_acp::state::AnalyticsRange {
                        from_sec,
                        to_end_sec,
                    })?)?,
                ),
                StateQueryV1::Health => ("health", serde_json::to_value(store.health()?)?),
                StateQueryV1::DelegationReport { limit } => (
                    "delegation_report",
                    serde_json::to_value(store.delegation_report(limit))?,
                ),
                StateQueryV1::Transcript { session, limit } => (
                    "transcript",
                    serde_json::json!({"session_id": session, "entries": store.transcript(&session, limit)?}),
                ),
            };
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "version": router_acp::state::STATE_QUERY_VERSION,
                    "command": command,
                    "data": data,
                }))?
            );
            Ok(())
        }
        Command::StateBench {
            state,
            processes,
            seconds,
            checkouts,
            rate,
        } => {
            let report = router_acp::state_bench::run(
                &router_acp::config::expand_tilde(&state),
                processes,
                seconds,
                checkouts,
                rate,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Command::StateBenchWorker {
            state,
            cwd,
            seconds,
            rate,
            seed,
        } => {
            let report = router_acp::state_bench::worker(&state, &cwd, seconds, rate, seed)?;
            println!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
    }
}

/// Tell every adapter this router spawns where it came from, so tools running
/// inside an adapter (a host's hooks) can recognize a router-hosted session and
/// wake it again through `router-acp prompt --config <this config>`.
fn export_router_env(config: &std::path::Path) {
    let mut env = Vec::new();
    // Preserve the project marker when the selected file is a symlink.
    if let Ok(path) = std::path::absolute(config) {
        env.push(("ROUTER_ACP_CONFIG".to_string(), path.display().to_string()));
    }
    if let Ok(exe) = std::env::current_exe() {
        env.push(("ROUTER_ACP_BIN".to_string(), exe.display().to_string()));
    }
    router_acp::transport::set_router_env(env);
}

/// Print a configuration command's JSON result. A conflict exits 3 so a host
/// can tell "re-read and retry" from a rejected configuration.
fn admin_output(
    result: Result<serde_json::Value, router_acp::config_admin::AdminError>,
) -> anyhow::Result<()> {
    match result {
        Ok(value) => {
            println!("{value}");
            Ok(())
        }
        Err(router_acp::config_admin::AdminError::Conflict(message)) => {
            eprintln!("{message}");
            std::process::exit(3);
        }
        Err(err) => Err(anyhow::anyhow!("{err}")),
    }
}

/// The `mcp_credential_command` of `--config`, when one is given.
fn mcp_credential_command(
    config: Option<&std::path::Path>,
) -> anyhow::Result<Option<router_acp::config::McpCredentialCommand>> {
    let Some(path) = config else {
        return Ok(None);
    };
    let cfg = router_acp::config::Config::from_file(path)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    Ok(cfg.mcp_credential_command)
}
