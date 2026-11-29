//! The cross-process authority for provider credential repair and rejection.
//! Locks cover a single credential repair, never an adapter's session or turn.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::AuthAvailability;
use crate::config::AgentConfig;

const WAIT: Duration = Duration::from_secs(25);
const RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepairOutcome {
    Repaired,
    Rejected,
    Unknown,
}

#[derive(Serialize, Deserialize)]
struct Record {
    generation: String,
    epoch: String,
    outcome: RepairOutcome,
    attempted_at: String,
}

pub(crate) fn directory(agent: &AgentConfig) -> Option<PathBuf> {
    let dir = match crate::accounts::provider(agent)? {
        "claude" => agent.config_dir("CLAUDE_CONFIG_DIR", ".claude"),
        "codex" => agent.config_dir("CODEX_HOME", ".codex"),
        "grok" => agent.config_dir("GROK_HOME", ".grok"),
        "antigravity" => agent.config_dir("ANTIGRAVITY_GEMINI_DIR", ".gemini"),
        "kimi" => agent
            .env_var("KIMI_SHARE_DIR")
            .or_else(|| agent.env_var("KIMI_CODE_HOME"))
            .map(PathBuf::from)
            .or_else(|| {
                let home = PathBuf::from(agent.env_var("HOME")?);
                let legacy = home.join(".kimi");
                let current = home.join(".kimi-code");
                Some(if !legacy.exists() && current.exists() {
                    current
                } else {
                    legacy
                })
            }),
        _ => None,
    }?;
    Some(dir.canonicalize().unwrap_or(dir))
}

/// Where an adapter reads everything but its login: the provider CLI's
/// computer-wide directory (`~/.claude`, `~/.codex`, `~/.grok`, `~/.kimi`,
/// `~/.gemini`) under the seat's `HOME`. A router account directory
/// (`~/.config/router-acp/accounts/<seat>`) holds only that account's login
/// and identity, so switching accounts never changes skills, plugins or
/// settings. A seat configured with any other directory (a mounted volume, a
/// dedicated config) keeps using that directory for everything.
pub(crate) fn configuration_directory(agent: &AgentConfig, dir: &Path) -> PathBuf {
    let Some(home) = agent.env_var("HOME").map(PathBuf::from) else {
        return dir.to_path_buf();
    };
    let accounts = home.join(".config/router-acp/accounts");
    let accounts = accounts.canonicalize().unwrap_or(accounts);
    if !dir.starts_with(&accounts) {
        return dir.to_path_buf();
    }
    let shared = match crate::accounts::provider(agent) {
        Some("claude") => home.join(".claude"),
        Some("codex") => home.join(".codex"),
        Some("grok") => home.join(".grok"),
        Some("antigravity") => home.join(".gemini"),
        Some("kimi") => {
            let (legacy, current) = (home.join(".kimi"), home.join(".kimi-code"));
            if !legacy.exists() && current.exists() {
                current
            } else {
                legacy
            }
        }
        _ => return dir.to_path_buf(),
    };
    shared.canonicalize().unwrap_or(shared)
}

struct Credential {
    path: PathBuf,
    value: Value,
    generation: String,
}

pub(crate) struct RuntimeCredential {
    root: PathBuf,
    pub generation: String,
    /// For Claude: the configuration directory the runtime mirrors.
    claude_config: Option<PathBuf>,
    /// Held for the runtime's whole life. A sweep removes a sibling whose lock
    /// it can take, so a runtime left by a killed router is reclaimed.
    _lock: Option<File>,
}

/// The lock file inside each runtime directory.
const RUNTIME_LOCK: &str = ".router-acp-runtime.lock";
/// A runtime directory written before the lock existed is removed once nothing
/// near its top has changed for this long. A live adapter writes its session
/// files every turn.
const UNLOCKED_RUNTIME_IDLE: Duration = Duration::from_secs(6 * 60 * 60);

/// Removes every runtime under `parent` that no process holds. `Drop` removes a
/// runtime on a clean exit; a killed or restarted router never runs it, and
/// each grok runtime carried its own multi-gigabyte package caches.
pub(crate) fn sweep_runtimes(parent: &Path) -> usize {
    let Ok(listing) = std::fs::read_dir(parent) else {
        return 0;
    };
    let mut removed = 0;
    for entry in listing.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let lock = path.join(RUNTIME_LOCK);
        if lock.exists() {
            // The lock stays held while the directory is removed.
            if let Ok(file) = OpenOptions::new().write(true).open(&lock)
                && file.try_lock().is_ok()
                && std::fs::remove_dir_all(&path).is_ok()
            {
                removed += 1;
            }
            continue;
        }
        let idle = newest_change(&path)
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= UNLOCKED_RUNTIME_IDLE);
        if idle && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The newest modification time of a directory, its entries and their entries.
/// Two levels cover an adapter's session files without walking package caches.
fn newest_change(dir: &Path) -> Option<std::time::SystemTime> {
    let modified = |p: &Path| std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok();
    let mut newest = modified(dir)?;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        newest = newest.max(modified(&path).unwrap_or(newest));
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            for inner in std::fs::read_dir(&path).into_iter().flatten().flatten() {
                newest = newest.max(modified(&inner.path()).unwrap_or(newest));
            }
        }
    }
    Some(newest)
}

impl RuntimeCredential {
    fn create(owner: &Path) -> Result<Self, String> {
        let parent = crate::local_state::root()?.join("runtimes");
        crate::local_state::private_dir(&parent)?;
        // Publishing a lock file and acquiring it are separate operations.
        // Serialize that short allocation window with other sweeps so a
        // sibling cannot reclaim a runtime whose creator is about to lock it.
        let allocation = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(parent.join(".allocation.lock"))
            .map_err(|_| "Could not lock runtime allocation")?;
        allocation
            .lock()
            .map_err(|_| "Could not lock runtime allocation")?;
        sweep_runtimes(&parent);
        // Retain a readable owner label for diagnostics; UUIDs keep identical
        // basenames and simultaneous sessions isolated.
        let label: String = owner
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .take(48)
            .map(|c| {
                if c.is_ascii_alphanumeric() || "@._-".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let root = parent.join(format!("{label}-{}", uuid::Uuid::new_v4()));
        crate::local_state::private_dir(&root)?;
        let mut runtime = Self {
            root,
            generation: "missing".into(),
            claude_config: None,
            _lock: None,
        };
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(runtime.root.join(RUNTIME_LOCK))
            .map_err(|_| "Could not isolate adapter credentials")?;
        lock.lock()
            .map_err(|_| "Could not isolate adapter credentials")?;
        runtime._lock = Some(lock);
        Ok(runtime)
    }

    /// `(runtime root, mirrored configuration directory)` for a Claude
    /// runtime, where the MCP broker writes its private settings.
    pub(crate) fn claude_settings(&self) -> Option<(PathBuf, PathBuf)> {
        Some((self.root.clone(), self.claude_config.clone()?))
    }
}

impl Drop for RuntimeCredential {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Adapters receive access-only copies. Their built-in refreshers cannot
/// rotate or erase the manager's refresh token, or another session's store.
pub(crate) async fn runtime(
    agent: &AgentConfig,
    env: &mut Vec<(String, String)>,
) -> Result<Option<RuntimeCredential>, String> {
    let provider = crate::accounts::provider(agent).unwrap_or("unknown");
    if !matches!(
        provider,
        "claude" | "codex" | "grok" | "kimi" | "antigravity"
    ) {
        return Ok(None);
    }
    let template_args: &[String] = match &agent.model_selection {
        crate::config::ModelSelectionConfig::SpawnConfig { process_template } => {
            &process_template.args
        }
        _ => &[],
    };
    let probe_args = agent
        .auth_probe
        .as_ref()
        .map(|p| p.args.as_slice())
        .unwrap_or_default();
    if provider == "kimi"
        && agent
            .command
            .args
            .iter()
            .chain(template_args)
            .chain(probe_args)
            .any(|arg| {
                matches!(arg.as_str(), "--config" | "--config-file")
                    || arg.starts_with("--config=")
                    || arg.starts_with("--config-file=")
            })
    {
        return Err("Kimi credential isolation requires its default config location. Use KIMI_SHARE_DIR or KIMI_CODE_HOME for account configuration.".into());
    }
    env.retain(|(k, _)| !crate::accounts::AUTH_ENV.contains(&k.as_str()));
    // Grok gets an isolated HOME. Its credential helper must still use the
    // router's machine-local locks/records, rather than a second state tree.
    env.retain(|(k, _)| k != "XDG_STATE_HOME");
    env.push((
        "XDG_STATE_HOME".into(),
        crate::local_state::root()?
            .parent()
            .ok_or("Local state directory unavailable")?
            .to_string_lossy()
            .into_owned(),
    ));
    if provider == "claude" {
        let base = env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone());
        let path = claude_file_store_path(agent, base.as_deref())?;
        env.retain(|(k, _)| k != "PATH");
        env.push(("PATH".into(), path));
    }
    if matches!(
        availability(agent),
        AuthAvailability::Unauthenticated { .. }
    ) {
        return Err(
            "Authentication required: credential refresh was definitively rejected. Use /login."
                .into(),
        );
    }
    // Missing or unreadable credentials still get a private runtime. Falling
    // back to the adapter's default directory would create a second writer.
    let mut credential = read(agent);
    let expires = if provider == "antigravity" {
        // agy renews its own access token from the refresh token its runtime
        // copy carries (see `refresh`), so an expired one needs no repair here.
        None
    } else if provider == "kimi" {
        credential
            .as_ref()
            .and_then(|c| c.value.get("expires_at"))
            .and_then(Value::as_f64)
            .and_then(|seconds| chrono::DateTime::from_timestamp(seconds as i64, 0))
    } else if provider == "claude" {
        credential
            .as_ref()
            .and_then(|c| c.value.pointer("/claudeAiOauth/expiresAt"))
            .and_then(Value::as_i64)
            .and_then(chrono::DateTime::from_timestamp_millis)
    } else {
        credential
            .as_ref()
            .and_then(|c| c.value.pointer("/tokens/access_token"))
            .and_then(Value::as_str)
            .and_then(crate::accounts::jwt_claims)
            .and_then(|v| v.get("exp").and_then(Value::as_i64))
            .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
    };
    if expires.is_some_and(|e| e <= chrono::Utc::now() + chrono::Duration::minutes(1)) {
        let observed = request_generation(agent);
        if repair(agent, observed.as_deref()).await == RepairOutcome::Rejected {
            return Err("Credential refresh was rejected. Sign in again with /login.".into());
        }
        credential = Some(read(agent).ok_or("Credential unavailable after refresh")?);
    }
    let dir = directory(agent).ok_or("Credential directory unavailable")?;
    // Old versions put sockets and adapter state inside the syncable account
    // directory. Reclaim abandoned legacy runtimes, but leave live ones alone.
    let legacy = dir.join(".router-acp-runtime");
    sweep_runtimes(&legacy);
    let _ = std::fs::remove_dir(&legacy); // only succeeds when empty
    let mut runtime = RuntimeCredential::create(&dir)?;
    runtime.generation = credential
        .as_ref()
        .map(|c| marker(c, record(&dir).as_ref()))
        .unwrap_or_else(|| "missing".into());
    // The account directory supplies the login; everything else (skills,
    // plugins, settings, config.toml) is the computer-wide configuration.
    let config = configuration_directory(agent, &dir);
    let entries = match std::fs::read_dir(&config) {
        Ok(listing) => listing
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "Could not read adapter configuration")?,
        // A CLI that was never run here has no configuration yet.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Err("Could not read adapter configuration".into()),
    };
    for entry in entries {
        let name = entry.file_name();
        if name == ".credentials.json"
            || name == "auth.json"
            // An account's Claude identity is its own; written privately below.
            || (provider == "claude" && config != dir && name == ".claude.json")
            || ((provider == "kimi"
                && (name == "credentials" || name == "config.toml" || name == "config.json"))
                || (matches!(provider, "codex" | "grok") && name == "config.toml"))
            // Antigravity's login directory is rebuilt privately below. Gemini
            // CLI's former login files are another account's credentials.
            || (provider == "antigravity"
                && matches!(
                    name.to_string_lossy().as_ref(),
                    "antigravity-cli" | "oauth_creds.json" | "google_accounts.json"
                ))
            || matches!(
                name.to_string_lossy().as_ref(),
                "projects"
                    | "sessions"
                    | "archived_sessions"
                    | "history.jsonl"
                    | "session_log"
                    | "session.db"
                    | "sessions.db"
            )
            || name.to_string_lossy().starts_with(".router-acp-")
        {
            continue;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(entry.path(), runtime.root.join(name))
            .map_err(|_| "Could not preserve adapter configuration")?;
    }
    if matches!(provider, "codex" | "grok") {
        write_runtime_config(provider, &config, &runtime.root, agent.plugins)?;
    }
    if provider == "claude" && config != dir {
        write_claude_state(&config, &dir, &runtime.root)?;
    }
    if provider == "claude" {
        runtime.claude_config = Some(config.clone());
    }
    let mut value = credential.map(|c| c.value).unwrap_or_else(|| json!({}));
    if provider == "claude" {
        if let Some(object) = value
            .get_mut("claudeAiOauth")
            .and_then(Value::as_object_mut)
        {
            object.remove("refreshToken");
        }
        if let Some(token) = value
            .pointer("/claudeAiOauth/accessToken")
            .and_then(Value::as_str)
        {
            env.push(("CLAUDE_CODE_OAUTH_TOKEN".into(), token.into()));
        }
    } else if provider == "codex" && value.get("tokens").is_some() {
        value["auth_mode"] = "chatgptAuthTokens".into();
        value["tokens"]["refresh_token"] = "".into();
    }
    if provider == "antigravity" {
        antigravity_runtime(&config, &runtime.root, &value)?;
        for (name, setting) in [
            (
                "ANTIGRAVITY_GEMINI_DIR",
                runtime.root.to_string_lossy().into_owned(),
            ),
            (AGY_NO_UPDATE.0, AGY_NO_UPDATE.1.into()),
        ] {
            env.retain(|(key, _)| key != name);
            env.push((name.into(), setting));
        }
    } else if provider == "kimi" {
        let source = config.join("config.toml");
        let mut config: Value = if source.exists() {
            toml::from_str(
                &std::fs::read_to_string(&source).map_err(|_| "Kimi configuration unavailable")?,
            )
            .map_err(|_| "Invalid Kimi configuration")?
        } else {
            json!({})
        };
        let access = value.get("access_token").and_then(Value::as_str);
        // OAuthManager scans every provider and service. Remove all OAuth
        // references so it never loads keyring or a canonical refresh token.
        for group in ["providers", "services"] {
            if let Some(entries) = config.get_mut(group).and_then(Value::as_object_mut) {
                for entry in entries.values_mut().filter_map(Value::as_object_mut) {
                    if let Some(oauth) = entry.remove("oauth") {
                        let token = oauth
                            .get("key")
                            .and_then(Value::as_str)
                            .filter(|key| matches!(*key, "oauth/kimi-code" | "kimi-code"))
                            .and(access)
                            .unwrap_or("");
                        entry.remove("api_key_env");
                        entry.insert("api_key".into(), token.into());
                    }
                }
            }
        }
        let config =
            toml::to_string(&config).map_err(|_| "Could not isolate Kimi configuration")?;
        write_private_bytes(&runtime.root.join("config.toml"), config.as_bytes())?;
        for variable in ["KIMI_SHARE_DIR", "KIMI_CODE_HOME"] {
            env.retain(|(key, _)| key != variable);
            env.push((variable.into(), runtime.root.to_string_lossy().into()));
        }
        if let Some(access) = access {
            env.push(("KIMI_API_KEY".into(), access.into()));
        }
    } else if provider == "grok" {
        let home = agent.env_var("HOME").ok_or("HOME is unavailable")?;
        let isolated_home = runtime.root.join("home");
        std::fs::create_dir(&isolated_home).map_err(|_| "Could not isolate Grok authentication")?;
        #[cfg(unix)]
        {
            // Preserve tools without exposing another provider's auth store.
            // Package caches are shared too: a private HOME downloaded its own
            // NuGet, npm and uv caches, about 4 GB for every grok session.
            for name in [
                ".local",
                ".cargo",
                ".rustup",
                ".gitconfig",
                ".ssh",
                ".nuget",
                ".npm",
                ".dotnet",
                ".cache",
            ] {
                let source = Path::new(&home).join(name);
                if source.exists() {
                    std::os::unix::fs::symlink(source, isolated_home.join(name))
                        .map_err(|_| "Could not preserve Grok tools")?;
                }
            }
            std::fs::create_dir(isolated_home.join(".config"))
                .map_err(|_| "Could not preserve Grok tools")?;
            for name in ["gh", "linear", "gcloud"] {
                let source = Path::new(&home).join(".config").join(name);
                if source.exists() {
                    std::os::unix::fs::symlink(source, isolated_home.join(".config").join(name))
                        .map_err(|_| "Could not preserve Grok tools")?;
                }
            }
            std::os::unix::fs::symlink(&runtime.root, isolated_home.join(".grok"))
                .map_err(|_| "Could not isolate Grok authentication")?;
        }
        let binary = crate::transport::router_env()
            .iter()
            .find(|(k, _)| k == "ROUTER_ACP_BIN")
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| "router-acp".into());
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let helper = runtime.root.join(".router-acp-auth-provider");
        let script = format!(
            "#!/bin/sh\nexec {} credential-token --provider grok --directory {} --runtime-directory {}\n",
            quote(&binary),
            quote(&dir.to_string_lossy()),
            quote(&runtime.root.to_string_lossy()),
        );
        write_private_bytes(&helper, script.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700))
                .map_err(|_| "Could not isolate Grok authentication")?;
        }
        write_private(
            &runtime.root.join(".router-acp-token.json"),
            &json!({"generation":runtime.generation}),
        )?;
        env.retain(|(k, _)| k != "HOME" && k != "GROK_HOME" && k != "GROK_AUTH_PROVIDER_COMMAND");
        env.push(("HOME".into(), isolated_home.to_string_lossy().into()));
        env.push(("GROK_HOME".into(), runtime.root.to_string_lossy().into()));
        env.push((
            "GROK_AUTH_PROVIDER_COMMAND".into(),
            helper.to_string_lossy().into(),
        ));
    } else {
        write_private(
            &runtime.root.join(if provider == "claude" {
                ".credentials.json"
            } else {
                "auth.json"
            }),
            &value,
        )?;
        let variable = if provider == "claude" {
            "CLAUDE_CONFIG_DIR"
        } else {
            "CODEX_HOME"
        };
        env.retain(|(k, _)| k != variable);
        env.push((variable.into(), runtime.root.to_string_lossy().into()));
    }
    Ok(Some(runtime))
}

/// Set on every agy process the router starts (adapter, auth probe, login),
/// so agy never replaces itself with a version newer than the installed one.
/// Set in code rather than the preset's `command.env`: a configured `env`
/// list replaces the preset's.
pub(crate) const AGY_NO_UPDATE: (&str, &str) = ("AGY_CLI_DISABLE_AUTO_UPDATE", "1");

/// The `HOME` an Antigravity login runs with on macOS: an empty private
/// directory inside the login's own `--gemini-dir`.
///
/// agy stores its sign-in in the login Keychain through `/usr/bin/security`
/// (an absolute path, so no `PATH` shim like Claude's can stand in). With no
/// `~/Library/Keychains` under `HOME`, `security` finds no default keychain,
/// the write fails, and agy falls back to its file store,
/// `antigravity-cli/antigravity-oauth-token`: the file this router publishes
/// to the account directory, where every machine sharing the configuration
/// (Linux included) reads it. Only the login runs here; sessions keep the
/// real `HOME`, so the tools they run (git, gh) keep their Keychain logins.
pub(crate) fn keychainless_home(login_dir: &Path) -> Result<PathBuf, String> {
    let home = login_dir.join(".keychainless-home");
    crate::local_state::private_dir(&home)?;
    Ok(home)
}

/// agy has no directory variable; its state directory is the `--gemini-dir`
/// flag. The router names that directory `ANTIGRAVITY_GEMINI_DIR` like every
/// other provider's, and each agy spawn turns it into these arguments.
pub(crate) fn gemini_dir_args(env: &[(String, String)]) -> Vec<String> {
    env.iter()
        .rev()
        .find(|(key, _)| key == "ANTIGRAVITY_GEMINI_DIR")
        .map(|(_, dir)| vec!["--gemini-dir".into(), dir.clone()])
        .unwrap_or_default()
}

/// An Antigravity runtime is a whole `--gemini-dir`. Its `antigravity-cli/`
/// is a real private directory holding a private copy of the account's token
/// file, refresh token included: agy renews its access token itself and
/// writes it back there, and Google's refresh token does not rotate, so
/// concurrent runtimes renewing the same login never invalidate each other.
/// The rest of the shared `antigravity-cli/` is linked. That includes
/// conversation state (`conversations`, `brain`): `session/load` in a later
/// runtime must find an earlier session, and agy keeps one file or directory
/// per conversation, so concurrent runtimes never write the same entry.
fn antigravity_runtime(config: &Path, root: &Path, token: &Value) -> Result<(), String> {
    const SHARED: [&str; 2] = ["conversations", "brain"];
    let private = root.join("antigravity-cli");
    crate::local_state::private_dir(&private)?;
    // Create them before linking, or a first runtime would make private ones.
    // An account directory this machine cannot write (a read-only mount of a
    // configuration shared from another machine) keeps them in the runtime
    // instead: its sessions are then private to this runtime.
    let shared = SHARED.iter().all(|name| {
        crate::local_state::private_dir(&config.join("antigravity-cli").join(name)).is_ok()
    });
    if !shared {
        for name in SHARED {
            crate::local_state::private_dir(&private.join(name))?;
        }
    }
    #[cfg(unix)]
    for entry in std::fs::read_dir(config.join("antigravity-cli"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        if name.to_string_lossy() == "antigravity-oauth-token"
            || name.to_string_lossy().starts_with(".router-acp-")
            || (!shared && SHARED.iter().any(|s| name.to_string_lossy() == *s))
        {
            continue;
        }
        std::os::unix::fs::symlink(entry.path(), private.join(name))
            .map_err(|_| "Could not preserve Antigravity configuration")?;
    }
    if token.get("token").is_some() {
        write_private(&private.join("antigravity-oauth-token"), token)?;
    }
    Ok(())
}

fn write_runtime_config(
    provider: &str,
    dir: &Path,
    root: &Path,
    plugins: bool,
) -> Result<(), String> {
    let source = dir.join("config.toml");
    let mut config = if source.exists() {
        toml::from_str(
            &std::fs::read_to_string(&source)
                .map_err(|_| format!("{provider} configuration unavailable"))?,
        )
        .map_err(|_| format!("Invalid {provider} configuration"))?
    } else {
        toml::Value::Table(Default::default())
    };
    let root_table = config
        .as_table_mut()
        .ok_or_else(|| format!("Invalid {provider} configuration"))?;
    match provider {
        "codex" => {
            let features = root_table
                .entry("features")
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .ok_or("Invalid codex configuration")?;
            features.insert(
                "default_mode_request_user_input".into(),
                toml::Value::Boolean(true),
            );
            // Only an explicit opt-out is written: the user's own setting
            // otherwise passes through unchanged.
            if !plugins {
                features.insert("plugins".into(), toml::Value::Boolean(false));
            }
        }
        "grok" => {
            let folder_trust = root_table
                .entry("folder_trust")
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .ok_or("Invalid grok configuration")?;
            folder_trust.insert("enabled".into(), toml::Value::Boolean(false));

            let skills = root_table
                .entry("skills")
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .ok_or("Invalid grok configuration")?;
            merge_toml_strings(
                skills,
                "disabled",
                &["resume-codex", "resume-claude", "resume-cursor"],
            )?;
            merge_toml_strings(
                skills,
                "ignore",
                &[
                    "~/.grok/bundled/skills/resume-codex",
                    "~/.grok/bundled/skills/resume-claude",
                    "~/.grok/bundled/skills/resume-cursor",
                ],
            )?;
        }
        _ => return Ok(()),
    }
    let config = toml::to_string(&config)
        .map_err(|_| format!("Could not isolate {provider} configuration"))?;
    write_private_bytes(&root.join("config.toml"), config.as_bytes())
}

fn merge_toml_strings(
    table: &mut toml::map::Map<String, toml::Value>,
    key: &str,
    required: &[&str],
) -> Result<(), String> {
    let values = table
        .entry(key)
        .or_insert_with(|| toml::Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or("Invalid grok configuration")?;
    for required in required {
        if !values.iter().any(|value| value.as_str() == Some(*required)) {
            values.push(toml::Value::String((*required).into()));
        }
    }
    Ok(())
}

fn credential_path(agent: &AgentConfig) -> Option<PathBuf> {
    let provider = crate::accounts::provider(agent)?;
    Some(directory(agent)?.join(match provider {
        "claude" => ".credentials.json",
        "kimi" => "credentials/kimi-code.json",
        "antigravity" => "antigravity-cli/antigravity-oauth-token",
        _ => "auth.json",
    }))
}

fn read(agent: &AgentConfig) -> Option<Credential> {
    let provider = crate::accounts::provider(agent)?;
    let path = credential_path(agent)?;
    let value: Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    // Include refresh material so a login or refresh with an unchanged access
    // token still supersedes an older rejection. Never persist token values.
    let material = if provider == "claude" {
        value.get("claudeAiOauth")?
    } else {
        &value
    };
    let present = match provider {
        "claude" => [material.get("accessToken"), material.get("refreshToken")],
        "codex" => [
            value
                .pointer("/tokens/access_token")
                .or_else(|| value.get("OPENAI_API_KEY")),
            value.pointer("/tokens/refresh_token"),
        ],
        "grok" => {
            let auth = grok_auth(&value);
            [
                auth.and_then(|v| v.get("key")),
                auth.and_then(|v| v.get("refresh_token")),
            ]
        }
        "kimi" => [value.get("access_token"), value.get("refresh_token")],
        "antigravity" => [
            value.pointer("/token/access_token"),
            value.pointer("/token/refresh_token"),
        ],
        _ => return None,
    };
    if !present.into_iter().any(|v| {
        v.and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    }) {
        return None;
    }
    let generation = crate::usage_cache::fingerprint(&material.to_string());
    Some(Credential {
        path,
        value,
        generation,
    })
}

fn record(dir: &Path) -> Option<Record> {
    serde_json::from_slice(
        &std::fs::read(crate::local_state::account(dir).ok()?.join("auth.json")).ok()?,
    )
    .ok()
}

fn write_record(dir: &Path, record: &Record) -> Result<(), String> {
    let local = crate::local_state::account(dir)?;
    crate::local_state::private_dir(&local)?;
    write_private(&local.join("auth.json"), record)
}

fn marker(credential: &Credential, record: Option<&Record>) -> String {
    let epoch = record
        .filter(|r| r.generation == credential.generation)
        .map(|r| r.epoch.as_str())
        .unwrap_or("initial");
    format!("{}:{epoch}", credential.generation)
}

/// Capture shared repair state with the credential used by a request. A
/// sibling's successful repair invalidates this marker even if its access
/// token happens to remain unchanged.
pub fn request_generation(agent: &AgentConfig) -> Option<String> {
    let credential = read(agent)?;
    Some(marker(&credential, record(&directory(agent)?).as_ref()))
}

// Keep the token and its repair marker from the same read. Do not derive
// Debug: access tokens must never appear in diagnostics.
pub(crate) struct ClaudeAccess {
    pub token: String,
    pub generation: String,
}

/// Long-lived adapters retain their launch token. The HTTP boundary reads the
/// canonical store for every request instead, without locking model traffic.
pub(crate) async fn claude_access(agent: &AgentConfig) -> Result<ClaudeAccess, RepairOutcome> {
    claude_access_with(agent, |generation| async move {
        repair(agent, Some(&generation)).await
    })
    .await
}

async fn claude_access_with<F, Fut>(
    agent: &AgentConfig,
    repair_expiring: F,
) -> Result<ClaudeAccess, RepairOutcome>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = RepairOutcome>,
{
    let mut credential = read(agent).ok_or(RepairOutcome::Unknown)?;
    let dir = directory(agent).ok_or(RepairOutcome::Unknown)?;
    let previous = record(&dir).filter(|r| r.generation == credential.generation);
    if previous
        .as_ref()
        .is_some_and(|r| r.outcome == RepairOutcome::Rejected)
    {
        return Err(RepairOutcome::Rejected);
    }
    let expires = credential
        .value
        .pointer("/claudeAiOauth/expiresAt")
        .and_then(Value::as_i64)
        .and_then(chrono::DateTime::from_timestamp_millis);
    // Refresh during the last minute, but a transient failure must not discard
    // an access token the provider has not expired yet. A rejection or an
    // already-expired token cannot authorize the request.
    if let Some(expires_at) = expires
        && expires_at <= chrono::Utc::now() + chrono::Duration::minutes(1)
    {
        let outcome = repair_expiring(marker(&credential, previous.as_ref())).await;
        if outcome == RepairOutcome::Repaired {
            credential = read(agent).ok_or(RepairOutcome::Unknown)?;
        } else if outcome == RepairOutcome::Rejected || expires_at <= chrono::Utc::now() {
            return Err(outcome);
        }
    }
    let previous = record(&dir).filter(|r| r.generation == credential.generation);
    if previous
        .as_ref()
        .is_some_and(|r| r.outcome == RepairOutcome::Rejected)
    {
        return Err(RepairOutcome::Rejected);
    }
    let token = credential
        .value
        .pointer("/claudeAiOauth/accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or(RepairOutcome::Unknown)?
        .to_owned();
    Ok(ClaudeAccess {
        token,
        generation: marker(&credential, previous.as_ref()),
    })
}

pub(crate) fn access_generation(agent: &AgentConfig) -> Option<String> {
    let credential = read(agent)?;
    let token = match crate::accounts::provider(agent)? {
        "claude" => credential.value.pointer("/claudeAiOauth/accessToken"),
        "codex" => credential
            .value
            .pointer("/tokens/access_token")
            .or_else(|| credential.value.get("OPENAI_API_KEY")),
        "grok" => grok_auth(&credential.value)?.get("key"),
        "kimi" => credential.value.get("access_token"),
        "antigravity" => credential.value.pointer("/token/access_token"),
        _ => None,
    }?
    .as_str()?;
    Some(crate::usage_cache::fingerprint(token))
}

pub(crate) async fn observe_success(agent: &AgentConfig, access: &str) {
    let Ok(_lock) = lock(agent).await else {
        return;
    };
    if access_generation(agent).as_deref() != Some(access) {
        return;
    }
    record_success(agent);
}

pub(crate) async fn observe_request_success(agent: &AgentConfig, observed: &str) {
    let Ok(_lock) = lock(agent).await else {
        return;
    };
    if request_generation(agent).as_deref() != Some(observed) {
        return;
    }
    record_success(agent);
}

pub(crate) fn record_success(agent: &AgentConfig) {
    let Some(credential) = read(agent) else {
        return;
    };
    let Some(dir) = directory(agent) else {
        return;
    };
    let previous = record(&dir).filter(|r| r.generation == credential.generation);
    // Cached positive evidence cannot undo a definitive repair rejection.
    if previous
        .as_ref()
        .is_some_and(|r| r.outcome == RepairOutcome::Rejected)
    {
        return;
    }
    let epoch = previous
        .map(|r| r.epoch)
        .unwrap_or_else(|| "initial".into());
    let _ = write_record(
        &dir,
        &Record {
            generation: credential.generation,
            epoch,
            outcome: RepairOutcome::Repaired,
            attempted_at: chrono::Utc::now().to_rfc3339(),
        },
    );
}

/// Native login already holds the credential lock while its CLI publishes.
/// A successful login starts a new epoch even if the provider reuses tokens.
/// Claude CLI keeps its sign-in in `<CLAUDE_CONFIG_DIR>/.credentials.json`
/// wherever it has no OS keychain. On macOS it reaches the Keychain only by
/// running `security` from `PATH`, and falls back to that same file when a
/// write fails. The manager owns that one file on every platform, so Claude
/// runs with a `security` that holds no items (exit 44, errSecItemNotFound)
/// and refuses writes (exit 1, not the transient "locked" 36). Where
/// `security` does not exist (Linux, containers) the shim changes nothing.
const CLAUDE_SECURITY_SHIM: &str = "#!/bin/sh\n# router-acp: Claude credentials live in the router-owned .credentials.json.\ncase \"$1\" in find-generic-password) exit 44 ;; esac\n[ \"$1\" = -i ] && cat >/dev/null\nexit 1\n";

/// The `PATH` a Claude login or adapter runs with: the manager's `security`
/// shim first, then `base` (the configured `PATH`, else the router's own).
/// The shim lives with the router's state (`~/.local/state/router-acp/bin`),
/// not in an account directory, which holds only that account's login.
pub(crate) fn claude_file_store_path(
    agent: &AgentConfig,
    base: Option<&str>,
) -> Result<String, String> {
    let dir = PathBuf::from(agent.env_var("HOME").ok_or("HOME is unavailable")?)
        .join(".local/state/router-acp/bin");
    let shim = dir.join("security");
    if std::fs::read(&shim).ok().as_deref() != Some(CLAUDE_SECURITY_SHIM.as_bytes()) {
        std::fs::create_dir_all(&dir)
            .map_err(|_| "Could not prepare the Claude credential store")?;
        write_private_bytes(&shim, CLAUDE_SECURITY_SHIM.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700))
                .map_err(|_| "Could not prepare the Claude credential store")?;
        }
    }
    let base = base
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let joined = std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&base)))
        .map_err(|_| "Could not prepare the Claude credential store")?;
    Ok(joined.to_string_lossy().into_owned())
}

/// Claude keeps the signed-in account (`oauthAccount`) in `.claude.json`
/// beside a great deal of other client state. An account directory keeps only
/// the identity; everything else is the computer-wide client's.
pub(crate) fn claude_identity(state: &Path) -> Option<Value> {
    let value: Value = serde_json::from_slice(&std::fs::read(state).ok()?).ok()?;
    value.get("oauthAccount").cloned()
}

/// Write `identity` as the whole of an account's `.claude.json`.
pub(crate) fn write_claude_identity(path: &Path, identity: Value) -> Result<(), String> {
    write_private(path, &json!({ "oauthAccount": identity }))
}

/// Replace a Claude runtime's `settings.json` symlink with a private copy
/// whose `disabledMcpjsonServers` also names the MCP broker's servers (Claude
/// Code rejects a listed project `.mcp.json` server before approving it), so a
/// session never starts the unauthenticated project copy beside the broker's.
/// Each Claude session is its own CLI process that reads settings at start,
/// so a rewrite before `session/new` applies to that session. The user's own
/// settings file is never written. A malformed settings file stays linked as
/// it was: Claude reports it, and suppression fails open.
pub(crate) fn write_claude_mcp_suppression(
    config: &Path,
    root: &Path,
    names: &[String],
) -> Result<(), String> {
    let mut settings = match std::fs::read(config.join("settings.json")) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(value @ Value::Object(_)) => value,
            _ => {
                tracing::warn!(
                    "Claude settings.json is not a JSON object; MCP duplicates not suppressed"
                );
                return Ok(());
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(_) => return Err("Could not read Claude settings".into()),
    };
    let object = settings.as_object_mut().expect("checked object");
    let mut disabled: Vec<Value> = object
        .get("disabledMcpjsonServers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for name in names {
        let name = Value::from(name.as_str());
        if !disabled.contains(&name) {
            disabled.push(name);
        }
    }
    object.insert("disabledMcpjsonServers".into(), Value::Array(disabled));
    if let Some(enabled) = object
        .get_mut("enabledMcpjsonServers")
        .and_then(Value::as_array_mut)
    {
        enabled.retain(|v| !v.as_str().is_some_and(|n| names.iter().any(|b| b == n)));
    }
    let target = root.join("settings.json");
    match std::fs::remove_file(&target) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Could not isolate Claude settings".into()),
    }
    write_private(&target, &settings)
}

/// Drop `names` from the runtime's `mcp-needs-auth-cache.json`. Only the
/// runtime's own file is edited: a link into the computer-wide configuration
/// is replaced by a private copy, so the native CLI's cache never changes.
pub(crate) fn forget_claude_mcp_needs_auth(
    root: &Path,
    names: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    let target = root.join("mcp-needs-auth-cache.json");
    let mut cache = match std::fs::read(&target) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(cache)) => cache,
            _ => serde_json::Map::new(),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("Could not read Claude's MCP needs-auth cache".into()),
    };
    if !names.iter().any(|name| cache.contains_key(name)) {
        return Ok(());
    }
    cache.retain(|name, _| !names.contains(name));
    match std::fs::remove_file(&target) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Could not isolate Claude's MCP needs-auth cache".into()),
    }
    write_private(&target, &Value::Object(cache))
}

/// The adapter's `.claude.json`: the computer-wide client state, signed in as
/// the account. A private copy, so the account's identity never leaks into
/// another account's sessions or the native CLI.
fn write_claude_state(config: &Path, dir: &Path, root: &Path) -> Result<(), String> {
    let identity = claude_identity(&dir.join(".claude.json"));
    let mut state: Value = std::fs::read(config.join(".claude.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({}));
    match identity {
        Some(identity) => state["oauthAccount"] = identity,
        None => {
            state.as_object_mut().map(|o| o.remove("oauthAccount"));
        }
    }
    if state.as_object().is_some_and(|o| o.is_empty()) {
        return Ok(());
    }
    write_private(&root.join(".claude.json"), &state)
}

/// Login CLIs may write logs, databases and locks too. Run them in local state;
/// the caller holds the canonical credential lock throughout login/publication.
pub(crate) fn login_runtime(
    agent: &AgentConfig,
) -> Result<(AgentConfig, RuntimeCredential), String> {
    let runtime =
        RuntimeCredential::create(&directory(agent).ok_or("Credential directory unavailable")?)?;
    let provider = crate::accounts::provider(agent).ok_or("Unknown login provider")?;
    let variable = match provider {
        "claude" => "CLAUDE_CONFIG_DIR",
        "codex" => "CODEX_HOME",
        "grok" => "GROK_HOME",
        "kimi" => "KIMI_SHARE_DIR",
        "antigravity" => "ANTIGRAVITY_GEMINI_DIR",
        _ => return Err("Unknown login provider".into()),
    };
    let mut login = agent.clone();
    login.command.env.push(crate::config::EnvVarConfig {
        name: variable.into(),
        value: runtime.root.to_string_lossy().into_owned(),
    });
    // Seed unrelated credential fields (for example Claude's MCP OAuth data)
    // without exposing the original file to a native login writer.
    let source = credential_path(agent).ok_or("Credential path unavailable")?;
    match std::fs::read(&source) {
        Ok(bytes) => {
            let dir = directory(agent).ok_or("Credential directory unavailable")?;
            let relative = source
                .strip_prefix(&dir)
                .map_err(|_| "Credential path unavailable")?;
            let path = runtime.root.join(relative);
            crate::local_state::private_dir(
                path.parent().ok_or("Credential directory unavailable")?,
            )?;
            write_private_bytes(&path, &bytes)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Could not prepare login credentials".into()),
    }
    Ok((login, runtime))
}

pub(crate) fn publish_login(login: &AgentConfig, agent: &AgentConfig) -> Result<(), String> {
    let credential = read(login).ok_or("Login completed without usable credentials")?;
    let source = directory(login).ok_or("Login directory unavailable")?;
    let dir = directory(agent).ok_or("Credential directory unavailable")?;
    let path = dir.join(
        credential
            .path
            .strip_prefix(&source)
            .map_err(|_| "Credential path unavailable")?,
    );
    crate::local_state::private_dir(path.parent().ok_or("Credential directory unavailable")?)?;
    write_private(&path, &credential.value)?;
    if crate::accounts::provider(agent) == Some("claude")
        && let Some(identity) = claude_identity(&source.join(".claude.json"))
    {
        write_claude_identity(&dir.join(".claude.json"), identity)?;
    }
    login_succeeded(agent)
}

pub(crate) fn login_succeeded(agent: &AgentConfig) -> Result<(), String> {
    let Some(credential) = read(agent) else {
        return Ok(());
    };
    let dir = directory(agent).ok_or("Credential directory unavailable")?;
    // Keep only Claude's account identity even when adopting an older store.
    if crate::accounts::provider(agent) == Some("claude")
        && configuration_directory(agent, &dir) != dir
        && let Some(identity) = claude_identity(&dir.join(".claude.json"))
    {
        write_claude_identity(&dir.join(".claude.json"), identity)?;
    }
    write_record(
        &dir,
        &Record {
            generation: credential.generation,
            epoch: uuid::Uuid::new_v4().to_string(),
            outcome: RepairOutcome::Repaired,
            attempted_at: chrono::Utc::now().to_rfc3339(),
        },
    )
}

/// Only a completed, current-generation repair can establish durable logout.
pub fn availability(agent: &AgentConfig) -> AuthAvailability {
    let Some(credential) = read(agent) else {
        return AuthAvailability::Unknown;
    };
    let Some(dir) = directory(agent) else {
        return AuthAvailability::Unknown;
    };
    match record(&dir)
        .filter(|r| r.generation == credential.generation)
        .map(|r| r.outcome)
    {
        Some(RepairOutcome::Repaired) => AuthAvailability::Authenticated,
        Some(RepairOutcome::Rejected) => AuthAvailability::Unauthenticated {
            reason: "Credential refresh was definitively rejected. Sign in again with /login."
                .into(),
        },
        _ => AuthAvailability::Unknown,
    }
}

/// Whether the canonical store contains usable credential material.
///
/// This is separate from availability: an unprobed credential is present but
/// still has unknown authentication status.
pub fn present(agent: &AgentConfig) -> bool {
    read(agent).is_some()
}

/// OS locks release on cancellation, crash and process exit. There is no
/// stale-age lock breaking that could permit two live repair owners.
pub(crate) async fn lock(agent: &AgentConfig) -> Result<crate::local_state::HeldLocks, String> {
    let dir = directory(agent).ok_or("Credential directory unavailable")?;
    lock_at(&dir).await
}

async fn lock_at(dir: &Path) -> Result<crate::local_state::HeldLocks, String> {
    std::fs::create_dir_all(dir).map_err(|_| "Credential directory unavailable")?;
    let local = crate::local_state::account(dir)?;
    crate::local_state::private_dir(&local)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(local.join("auth.lock"))
        .map_err(|_| "Credential repair lock unavailable")?;
    let mut files = vec![file];
    // An older router refreshes under the in-place lock. A legacy runtime
    // means one may be serving this account even if it has not locked yet.
    let older_router = dir.join(".router-acp-runtime").exists();
    if let Some(legacy) =
        crate::local_state::legacy_lock(&dir.join(".router-acp-auth.lock"), older_router)?
    {
        files.push(legacy);
    }
    crate::local_state::hold(files, WAIT)
        .await
        .map_err(|failure| match failure {
            crate::local_state::LockFailure::Unavailable => {
                "Credential repair lock unavailable".to_string()
            }
            crate::local_state::LockFailure::TimedOut => {
                "Timed out waiting for this credential's repair".to_string()
            }
        })
}

/// Fold an older router's in-place repair record into local state. Older
/// routers can still write it after an upgrade, so a later attempt wins; a
/// record copied in with portable configuration is older and never does.
pub(crate) fn migrate_record(dir: &Path) -> Result<(), String> {
    let legacy = dir.join(".router-acp-auth.json");
    let parse = |path: &Path| -> Option<(Record, chrono::DateTime<chrono::FixedOffset>)> {
        let record: Record = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let at = chrono::DateTime::parse_from_rfc3339(&record.attempted_at).ok()?;
        Some((record, at))
    };
    let local = crate::local_state::account(dir)?.join("auth.json");
    if let (Some((older_router, at)), Some((_, current))) = (parse(&legacy), parse(&local))
        && at > current
    {
        write_record(dir, &older_router)?;
    }
    crate::local_state::move_file(&legacy, &local)
}

fn write_private(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|_| "Could not publish credential repair")?;
    write_private_bytes(path, &bytes)
}

fn write_private_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    let _ = std::fs::remove_file(temp);
    result.map_err(|_| "Could not publish credential repair".into())
}

struct Refresh {
    outcome: RepairOutcome,
    value: Option<Value>,
}

/// `ROUTER_ACP_CREDENTIAL_REFRESH=off` (also `0`, `false`, `no`) makes this host a read-only
/// consumer of shared credentials: it never refreshes or rewrites a login. For a build agent
/// that mounts a workstation's synced router configuration read-only.
pub fn credential_refresh_enabled() -> bool {
    refresh_setting_enabled(
        std::env::var("ROUTER_ACP_CREDENTIAL_REFRESH")
            .ok()
            .as_deref(),
    )
}

fn refresh_setting_enabled(value: Option<&str>) -> bool {
    !value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        )
    })
}

pub async fn repair(agent: &AgentConfig, observed: Option<&str>) -> RepairOutcome {
    let kimi_host = agent
        .env_var("KIMI_CODE_OAUTH_HOST")
        .or_else(|| agent.env_var("KIMI_OAUTH_HOST"))
        .unwrap_or_else(|| "https://auth.kimi.com".into());
    durable_repair(agent, observed, move |value, provider| async move {
        if provider == "kimi" {
            refresh_kimi(value, &kimi_host).await
        } else {
            refresh(value, provider).await
        }
    })
    .await
}

// Cancelling a session must not cancel an in-flight token rotation. The
// detached task publishes the result before releasing this credential's lock.
async fn durable_repair<F, Fut>(
    agent: &AgentConfig,
    observed: Option<&str>,
    action: F,
) -> RepairOutcome
where
    F: FnOnce(Value, String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Refresh> + Send,
{
    let agent = agent.clone();
    let observed = observed.map(str::to_owned);
    tokio::spawn(async move { repair_with(&agent, observed.as_deref(), action).await })
        .await
        .unwrap_or(RepairOutcome::Unknown)
}

async fn repair_with<F, Fut>(
    agent: &AgentConfig,
    observed: Option<&str>,
    action: F,
) -> RepairOutcome
where
    F: FnOnce(Value, String) -> Fut,
    Fut: std::future::Future<Output = Refresh>,
{
    repair_with_policy(agent, observed, action, credential_refresh_enabled()).await
}

async fn repair_with_policy<F, Fut>(
    agent: &AgentConfig,
    observed: Option<&str>,
    action: F,
    refresh_enabled: bool,
) -> RepairOutcome
where
    F: FnOnce(Value, String) -> Fut,
    Fut: std::future::Future<Output = Refresh>,
{
    // A host that reads another machine's synced credentials must never rotate them: a refresh
    // replaces the provider's refresh token, so the machine that owns the login would be signed
    // out even when this host cannot write the result back (a read-only mount fails only after
    // the provider already rotated, since the repair lock is machine-local). With refresh off,
    // the host uses access tokens as it finds them, and an expired one stays unavailable until
    // the owning machine's refresh syncs in. It still reads what synced in: material that differs
    // from the failed request's is that refresh, so the caller retries with it (2026-11-11: a
    // read-only CI agent answered "Managed credential temporarily unavailable" for good, since this
    // branch returned before reading the newer login another machine had already written). It takes
    // no lock: the mount is read-only and nothing here writes.
    if !refresh_enabled {
        let Some(credential) = read(agent) else {
            return RepairOutcome::Unknown;
        };
        let previous = directory(agent)
            .and_then(|dir| record(&dir))
            .filter(|r| r.generation == credential.generation);
        let current = marker(&credential, previous.as_ref());
        return match observed {
            Some(failed) if failed != current => RepairOutcome::Repaired,
            _ => RepairOutcome::Unknown,
        };
    }
    let Some(dir) = directory(agent) else {
        return RepairOutcome::Unknown;
    };
    let Ok(_lock) = lock_at(&dir).await else {
        return RepairOutcome::Unknown;
    };
    // Every waiter re-reads both material and result after acquiring the lock.
    let Some(credential) = read(agent) else {
        return RepairOutcome::Unknown;
    };
    let previous = record(&dir).filter(|r| r.generation == credential.generation);
    let current = marker(&credential, previous.as_ref());
    if observed.is_none() {
        return RepairOutcome::Unknown;
    }
    if observed != Some(current.as_str()) {
        return previous
            .map(|r| r.outcome)
            .unwrap_or(RepairOutcome::Repaired);
    }
    if let Some(previous) = previous {
        if previous.outcome == RepairOutcome::Rejected {
            return RepairOutcome::Rejected;
        }
        if previous.outcome == RepairOutcome::Unknown
            && chrono::DateTime::parse_from_rfc3339(&previous.attempted_at).is_ok_and(|at| {
                chrono::Utc::now()
                    .signed_duration_since(at)
                    .to_std()
                    .unwrap_or_default()
                    < RETRY_DELAY
            })
        {
            return RepairOutcome::Unknown;
        }
    }
    let provider = crate::accounts::provider(agent)
        .unwrap_or("unknown")
        .to_string();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        action(credential.value.clone(), provider),
    )
    .await;
    let mut result = result.unwrap_or(Refresh {
        outcome: RepairOutcome::Unknown,
        value: None,
    });
    // A newer provider/login write wins over either a success or a rejection.
    let Some(current) = read(agent) else {
        return RepairOutcome::Unknown;
    };
    if current.generation != credential.generation {
        return RepairOutcome::Repaired;
    }
    if let Some(value) = result.value.take()
        && write_private(&credential.path, &value).is_err()
    {
        return RepairOutcome::Unknown;
    }
    let Some(current) = read(agent) else {
        return RepairOutcome::Unknown;
    };
    let state = Record {
        generation: current.generation,
        epoch: uuid::Uuid::new_v4().to_string(),
        outcome: result.outcome.clone(),
        attempted_at: chrono::Utc::now().to_rfc3339(),
    };
    if write_record(&dir, &state).is_err() {
        return RepairOutcome::Unknown;
    }
    result.outcome
}

async fn refresh(mut value: Value, provider: String) -> Refresh {
    if provider == "grok" {
        return refresh_grok(value).await;
    }
    // The router never refreshes an Antigravity login: Google's token endpoint
    // needs agy's own client secret, which is not the router's to use. Each
    // runtime instead carries the refresh token and agy renews its own copy
    // (see `antigravity_runtime`). So no repair can confirm or reject this
    // login, and the answer is the outcome that never signs an account out.
    if provider == "antigravity" {
        return Refresh {
            outcome: RepairOutcome::Unknown,
            value: None,
        };
    }
    let (refresh_token, endpoint, client_id) = match provider.as_str() {
        "claude" => (
            value
                .pointer("/claudeAiOauth/refreshToken")
                .and_then(Value::as_str),
            "https://platform.claude.com/v1/oauth/token",
            "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
        ),
        "codex" => (
            value
                .pointer("/tokens/refresh_token")
                .and_then(Value::as_str),
            "https://auth.openai.com/oauth/token",
            "app_EMoamEEZ73f0CkXaXp7hrann",
        ),
        _ => {
            return Refresh {
                outcome: RepairOutcome::Unknown,
                value: None,
            };
        }
    };
    let Some(token) = refresh_token.filter(|t| !t.trim().is_empty()) else {
        // A session error alone cannot prove a key-only or unreadable login
        // revoked. Leave it unknown until an authoritative validation exists.
        return Refresh {
            outcome: RepairOutcome::Unknown,
            value: None,
        };
    };
    let response = reqwest::Client::new()
        .post(endpoint)
        .json(&json!({
            "grant_type": "refresh_token", "refresh_token": token, "client_id": client_id,
        }))
        .send()
        .await;
    let Ok(response) = response else {
        return Refresh {
            outcome: RepairOutcome::Unknown,
            value: None,
        };
    };
    let status = response.status();
    let Ok(body) = response.json::<Value>().await else {
        return Refresh {
            outcome: RepairOutcome::Unknown,
            value: None,
        };
    };
    if !status.is_success() {
        // Never persist/log provider bodies: they can contain credential data.
        let error = body
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| body.pointer("/error/code").and_then(Value::as_str));
        let definitive = status.is_client_error()
            && matches!(
                error,
                Some(
                    "invalid_grant"
                        | "refresh_token_expired"
                        | "refresh_token_reused"
                        | "refresh_token_invalidated"
                )
            );
        return Refresh {
            outcome: if definitive {
                RepairOutcome::Rejected
            } else {
                RepairOutcome::Unknown
            },
            value: None,
        };
    }
    let Some(access) = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
    else {
        return Refresh {
            outcome: RepairOutcome::Unknown,
            value: None,
        };
    };
    if provider == "claude" {
        value["claudeAiOauth"]["accessToken"] = access.into();
        if let Some(token) = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            value["claudeAiOauth"]["refreshToken"] = token.into();
        }
        if let Some(seconds) = body.get("expires_in").and_then(Value::as_i64) {
            value["claudeAiOauth"]["expiresAt"] = (chrono::Utc::now()
                + chrono::Duration::seconds(seconds))
            .timestamp_millis()
            .into();
        }
    } else {
        value["tokens"]["access_token"] = access.into();
        for field in ["refresh_token", "id_token"] {
            if let Some(token) = body
                .get(field)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                value["tokens"][field] = token.into();
            }
        }
        value["last_refresh"] = chrono::Utc::now().to_rfc3339().into();
    }
    Refresh {
        outcome: RepairOutcome::Repaired,
        value: Some(value),
    }
}

const GROK_LOGIN: &str = "https://accounts.x.ai/sign-in";
const GROK_LOGIN_PREFIX: &str = "https://auth.x.ai::";

/// Grok 1.0.46 keys logins by issuer and principal id. Older releases used
/// one fixed URL. Prefer the newest current-format entry, then accept legacy.
pub(crate) fn grok_auth(value: &Value) -> Option<&Value> {
    value
        .as_object()?
        .iter()
        .filter(|(key, auth)| is_current_grok_auth(key, auth))
        .max_by_key(|(_, auth)| {
            auth.get("create_time")
                .and_then(Value::as_str)
                .unwrap_or("")
        })
        .map(|(_, auth)| auth)
        .or_else(|| value.get(GROK_LOGIN))
}

fn grok_auth_key(value: &Value) -> Option<String> {
    value
        .as_object()?
        .iter()
        .filter(|(key, auth)| is_current_grok_auth(key, auth))
        .max_by_key(|(_, auth)| {
            auth.get("create_time")
                .and_then(Value::as_str)
                .unwrap_or("")
        })
        .map(|(key, _)| key.clone())
        .or_else(|| value.get(GROK_LOGIN).map(|_| GROK_LOGIN.to_string()))
}

/// The principal id that keys the current Grok login
/// (`https://auth.x.ai::<principal>`): the signed-in xAI user, the same on
/// every sign-in. A legacy login carries none.
pub(crate) fn grok_principal(value: &Value) -> Option<String> {
    let key = grok_auth_key(value)?;
    let principal = key.strip_prefix(GROK_LOGIN_PREFIX)?.trim();
    (!principal.is_empty()).then(|| principal.to_string())
}

fn is_current_grok_auth(key: &str, auth: &Value) -> bool {
    key.starts_with(GROK_LOGIN_PREFIX)
        && auth.as_object().is_some()
        && ["key", "refresh_token"].into_iter().any(|field| {
            auth.get(field)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
        })
}

async fn refresh_kimi(mut value: Value, host: &str) -> Refresh {
    let unknown = || Refresh {
        outcome: RepairOutcome::Unknown,
        value: None,
    };
    let Some(token) = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return unknown();
    };
    let Ok(response) = reqwest::Client::new()
        .post(format!("{}/api/oauth/token", host.trim_end_matches('/')))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", token),
            ("client_id", "17e5f671-d194-4dfb-9706-5516cb48c098"),
        ])
        .send()
        .await
    else {
        return unknown();
    };
    let status = response.status();
    let Ok(body) = response.json::<Value>().await else {
        return unknown();
    };
    if !status.is_success() {
        return Refresh {
            outcome: if status.is_client_error()
                && body.get("error").and_then(Value::as_str) == Some("invalid_grant")
            {
                RepairOutcome::Rejected
            } else {
                RepairOutcome::Unknown
            },
            value: None,
        };
    }
    let Some(access) = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return unknown();
    };
    value["access_token"] = access.into();
    for field in ["refresh_token", "scope", "token_type"] {
        if let Some(field_value) = body
            .get(field)
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            value[field] = field_value.into();
        }
    }
    if let Some(seconds) = body
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s > 0.0)
    {
        value["expires_in"] = seconds.into();
        value["expires_at"] = (chrono::Utc::now() + chrono::Duration::seconds(seconds as i64))
            .timestamp()
            .into();
    }
    Refresh {
        outcome: RepairOutcome::Repaired,
        value: Some(value),
    }
}

async fn refresh_grok(mut value: Value) -> Refresh {
    let unknown = || Refresh {
        outcome: RepairOutcome::Unknown,
        value: None,
    };
    let Some(auth_key) = grok_auth_key(&value) else {
        return unknown();
    };
    let auth = &value[&auth_key];
    let Some(token) = auth
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return unknown();
    };
    let Some(issuer) = auth
        .get("oidc_issuer")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return unknown();
    };
    let Some(client_id) = auth
        .get("oidc_client_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return unknown();
    };
    let client = reqwest::Client::new();
    let Ok(response) = client
        .get(format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        ))
        .send()
        .await
    else {
        return unknown();
    };
    if !response.status().is_success() {
        return unknown();
    }
    let Ok(discovery) = response.json::<Value>().await else {
        return unknown();
    };
    let Some(endpoint) = discovery.get("token_endpoint").and_then(Value::as_str) else {
        return unknown();
    };
    let Ok(response) = client
        .post(endpoint)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", token),
            ("client_id", client_id),
        ])
        .send()
        .await
    else {
        return unknown();
    };
    let status = response.status();
    let Ok(body) = response.json::<Value>().await else {
        return unknown();
    };
    if !status.is_success() {
        return Refresh {
            outcome: if status.is_client_error()
                && body.get("error").and_then(Value::as_str) == Some("invalid_grant")
            {
                RepairOutcome::Rejected
            } else {
                RepairOutcome::Unknown
            },
            value: None,
        };
    }
    let Some(access) = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return unknown();
    };
    value[&auth_key]["key"] = access.into();
    if let Some(token) = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    {
        value[&auth_key]["refresh_token"] = token.into();
    }
    if let Some(seconds) = body.get("expires_in").and_then(Value::as_i64) {
        value[&auth_key]["expires_at"] = (chrono::Utc::now() + chrono::Duration::seconds(seconds))
            .to_rfc3339()
            .into();
    }
    Refresh {
        outcome: RepairOutcome::Repaired,
        value: Some(value),
    }
}

/// Grok's external-auth hook receives only access tokens. Each private runtime
/// keeps its own receipt because Grok does not hand credentials back to this
/// hook. Concurrent runtimes therefore report the generation they used.
pub async fn token_for_helper(
    provider: &str,
    dir: &Path,
    expired: bool,
    runtime_dir: &Path,
) -> Result<Value, String> {
    let agent = helper_agent(provider, dir)?;
    let receipt_path = runtime_dir.join(".router-acp-token.json");
    let receipt: Option<Value> = serde_json::from_slice(
        &std::fs::read(&receipt_path).map_err(|_| "Grok runtime receipt unavailable")?,
    )
    .ok();
    let observed = receipt
        .as_ref()
        .and_then(|v| v.get("generation"))
        .and_then(Value::as_str);
    if expired {
        // Grok can kill its external hook before a slow refresh finishes.
        // Run rotation in a separate process group so it can still publish
        // the rotated token and unlock, even if this hook is terminated.
        let mut command = tokio::process::Command::new(
            std::env::current_exe().map_err(|_| "Credential manager unavailable")?,
        );
        command
            .args(["credential-repair", "--provider", provider, "--directory"])
            .arg(dir)
            .arg("--observed")
            .arg(observed.unwrap_or("missing"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        command.process_group(0);
        let status = command
            .spawn()
            .map_err(|_| "Credential manager unavailable")?
            .wait()
            .await
            .map_err(|_| "Credential repair unavailable")?;
        if !status.success() {
            return Err(
                "Credential repair unavailable. Use /login if the router reports rejection.".into(),
            );
        }
    }
    if matches!(
        availability(&agent),
        AuthAvailability::Unauthenticated { .. }
    ) {
        return Err("Credential refresh rejected. Sign in again with /login.".into());
    }
    let credential = read(&agent).ok_or("Grok credential unavailable")?;
    let auth = grok_auth(&credential.value).ok_or("Grok credential unavailable")?;
    let access = auth
        .get("key")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or("Grok access credential unavailable")?;
    let expires_in = crate::accounts::jwt_claims(access)
        .and_then(|claims| claims.get("exp").and_then(Value::as_i64))
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        .map(|expires| {
            expires
                .signed_duration_since(chrono::Utc::now())
                .num_seconds()
                .max(1)
        })
        .or_else(|| {
            auth.get("expires_at")
                .and_then(Value::as_str)
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|expires| {
                    expires
                        .signed_duration_since(chrono::Utc::now())
                        .num_seconds()
                        .max(1)
                })
        })
        .unwrap_or(3600);
    write_private(
        &receipt_path,
        &json!({"generation":request_generation(&agent)}),
    )?;
    Ok(json!({"access_token":access,"expires_in":expires_in,"issuer":"router-acp"}))
}

fn helper_agent(provider: &str, dir: &Path) -> Result<AgentConfig, String> {
    let (variable, value) = match provider {
        "grok" => ("GROK_HOME", dir),
        "kimi" => ("KIMI_SHARE_DIR", dir),
        _ => return Err("Unsupported credential helper".into()),
    };
    let config = json!({"agents":[{"name":provider, "command":{"type":"stdio","command":provider, "env":[{"name":variable,"value":value}]}, "model_selection":{"type":"config-option"},"models":[{"id":provider,"cost_rank":1}]}]});
    let config = crate::config::Config::from_yaml(
        &serde_yaml::to_string(&config)
            .map_err(|_| "Credential helper configuration unavailable")?,
    )
    .map_err(|_| "Credential helper configuration unavailable")?;
    Ok(config.agents[0].clone())
}

/// Internal worker for the short-lived Grok hook. It shares the same
/// per-credential repair lock and generation rules as every router session.
pub async fn repair_for_helper(
    provider: &str,
    dir: &Path,
    observed: &str,
) -> Result<RepairOutcome, String> {
    let agent = helper_agent(provider, dir)?;
    Ok(repair(&agent, Some(observed)).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The lever the Antigravity login relies on: under this HOME, macOS
    // `security` has no default keychain to write agy's sign-in into.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_antigravity_login_home_has_no_keychain() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = keychainless_home(dir.path()).unwrap();
        assert!(home.starts_with(dir.path()));
        assert_eq!(
            std::fs::metadata(&home).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
        let out = std::process::Command::new("/usr/bin/security")
            .arg("default-keychain")
            .env("HOME", &home)
            .output()
            .unwrap();
        assert!(!out.status.success(), "a default keychain was found");
    }

    #[tokio::test]
    async fn credential_repair_excludes_an_older_router_on_the_same_account() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("accounts/claude@test");
        // An older router is serving this account but has not refreshed yet.
        std::fs::create_dir_all(dir.join(".router-acp-runtime/session")).unwrap();
        let held = lock_at(&dir).await.unwrap();
        let older = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(".router-acp-auth.lock"))
            .unwrap();
        assert!(older.try_lock().is_err());
        drop(held);
        assert!(older.try_lock().is_ok());
    }

    #[test]
    fn concurrent_runtime_allocation_never_sweeps_a_live_directory() {
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        let runtime =
                            RuntimeCredential::create(Path::new("concurrent-test")).unwrap();
                        std::thread::yield_now();
                        std::fs::write(runtime.root.join("live"), "live").unwrap();
                    }
                });
            }
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_runtime_and_login_leave_the_whole_config_tree_copyable() {
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};
        fn copy_tree(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_tree(&entry.path(), &target);
                } else {
                    assert!(
                        entry.file_type().unwrap().is_file(),
                        "config contains runtime state"
                    );
                    assert!(!entry.file_name().to_string_lossy().ends_with(".lock"));
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }
        for provider in ["claude", "codex", "grok", "kimi", "antigravity"] {
            let (home, mut agent) = fixture(provider);
            let config = home.path().join(".config/router-acp");
            let account = config.join("accounts").join(format!("{provider}@test"));
            std::fs::create_dir_all(account.parent().unwrap()).unwrap();
            std::fs::rename(directory(&agent).unwrap(), &account).unwrap();
            let variable = match provider {
                "claude" => "CLAUDE_CONFIG_DIR",
                "codex" => "CODEX_HOME",
                "grok" => "GROK_HOME",
                "kimi" => "KIMI_SHARE_DIR",
                _ => "ANTIGRAVITY_GEMINI_DIR",
            };
            agent.command.env.push(crate::config::EnvVarConfig {
                name: variable.into(),
                value: account.to_string_lossy().into_owned(),
            });
            let canonical = read(&agent).unwrap();
            let before = std::fs::read(&canonical.path).unwrap();
            let held = lock(&agent).await.unwrap();
            let config_lock =
                crate::accounts::ConfigLock::acquire(config.join("router.yaml")).unwrap();
            let view = runtime(&agent, &mut vec![]).await.unwrap().unwrap();
            assert!(
                view.root
                    .starts_with(crate::local_state::root().unwrap().join("runtimes"))
            );
            assert_eq!(
                std::fs::metadata(&view.root).unwrap().permissions().mode() & 0o777,
                0o700
            );
            // A short alias keeps the Unix socket address within macOS's limit.
            let alias = tempfile::tempdir_in("/tmp").unwrap();
            std::os::unix::fs::symlink(&view.root, alias.path().join("r")).unwrap();
            let socket = UnixListener::bind(alias.path().join("r/control.sock")).unwrap();
            let (login, login_runtime) = login_runtime(&agent).unwrap();
            std::fs::write(login_runtime.root.join("machine.lock"), "local").unwrap();
            std::fs::write(login_runtime.root.join("session.db"), "local").unwrap();
            publish_login(&login, &agent).unwrap();
            assert_eq!(std::fs::read(&canonical.path).unwrap(), before);
            let copied = tempfile::tempdir().unwrap();
            copy_tree(&config, &copied.path().join("config"));
            assert!(!account.join(".router-acp-runtime").exists());
            assert!(!account.join("machine.lock").exists());
            assert!(!account.join("session.db").exists());
            let root = view.root.clone();
            drop((socket, view, login_runtime, held, config_lock));
            assert!(!root.exists());
        }
    }

    /// A runtime a dead router left behind is removed; one a live process holds,
    /// and an unlocked one changed recently, are kept.
    #[test]
    fn sweep_removes_only_unheld_runtimes() {
        let parent = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let dir = parent.path().join(name);
            std::fs::create_dir_all(dir.join("home/.nuget")).unwrap();
            dir
        };
        let lock_in = |dir: &Path| {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join(RUNTIME_LOCK))
                .unwrap()
        };
        let held = make("held");
        let holder = lock_in(&held);
        holder.lock().unwrap();
        let abandoned = make("abandoned");
        drop(lock_in(&abandoned));
        let recent = make("recent-unlocked");
        let old = make("old-unlocked");
        let past = std::time::SystemTime::now() - UNLOCKED_RUNTIME_IDLE - Duration::from_secs(60);
        for path in [old.join("home/.nuget"), old.join("home"), old.clone()] {
            File::open(&path).unwrap().set_modified(past).unwrap();
        }

        assert_eq!(sweep_runtimes(parent.path()), 2);
        assert!(held.exists(), "a held runtime was removed");
        assert!(
            recent.exists(),
            "a recently changed unlocked runtime was removed"
        );
        assert!(!abandoned.exists(), "an unheld runtime was kept");
        assert!(!old.exists(), "an idle unlocked runtime was kept");
        // Model a descriptor retained during concurrent process creation. Closing
        // one descriptor need not release its shared lock; explicitly release the
        // fixture's ownership before asserting that the sweeper can reclaim it.
        let inherited = holder.try_clone().unwrap();
        holder.unlock().unwrap();
        drop(holder);
        assert_eq!(sweep_runtimes(parent.path()), 1);
        assert!(!held.exists(), "a released runtime was kept");
        drop(inherited);
    }

    /// An account directory holds only its login; switching accounts must not
    /// change the computer-wide skills, plugins or settings an adapter sees.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_account_adapter_gets_its_login_and_the_computer_wide_configuration() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let shared = home.join(".claude");
        std::fs::create_dir_all(shared.join("skills/review")).unwrap();
        std::fs::write(shared.join("settings.json"), "{}").unwrap();
        std::fs::write(
            shared.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"cli@example.test"},"machineID":"m"}"#,
        )
        .unwrap();
        std::fs::write(
            shared.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"cli-access","refreshToken":"cli-refresh"}}"#,
        )
        .unwrap();
        let account = home.join(".config/router-acp/accounts/claude@1");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(account.join(".credentials.json"), r#"{"claudeAiOauth":{"accessToken":"account-access","refreshToken":"account-refresh","expiresAt":4070908800000}}"#).unwrap();
        std::fs::write(
            account.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"account@example.test"}}"#,
        )
        .unwrap();
        let yaml = format!(
            "agents:\n  - name: claude@1\n    command: {{type: stdio, command: mock-agent, env: [{{name: HOME, value: {}}}, {{name: CLAUDE_CONFIG_DIR, value: {}}}]}}\n    model_selection: {{type: config-option}}\n    models: [{{id: model, cost_rank: 1}}]\n",
            home.display(),
            account.display()
        );
        let agent = crate::config::Config::from_yaml(&yaml)
            .unwrap()
            .agents
            .remove(0);
        let mut env = vec![];
        let view = runtime(&agent, &mut env).await.unwrap().unwrap();
        assert_eq!(
            std::fs::read_link(view.root.join("skills")).unwrap(),
            shared.join("skills")
        );
        assert_eq!(
            std::fs::read_link(view.root.join("settings.json")).unwrap(),
            shared.join("settings.json")
        );
        let login = std::fs::read_to_string(view.root.join(".credentials.json")).unwrap();
        assert!(
            login.contains("account-access") && !login.contains("cli-access"),
            "the account's login, not the CLI's"
        );
        assert!(env.contains(&("CLAUDE_CODE_OAUTH_TOKEN".into(), "account-access".into())));
        // Computer-wide client state, signed in as the account, in a private copy.
        let state: Value =
            serde_json::from_slice(&std::fs::read(view.root.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(state["machineID"], "m");
        assert_eq!(
            state["oauthAccount"]["emailAddress"],
            "account@example.test"
        );
        assert!(
            !std::fs::symlink_metadata(view.root.join(".claude.json"))
                .unwrap()
                .is_symlink()
        );
        let mut kept: Vec<_> = std::fs::read_dir(&account)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [".claude.json", ".credentials.json"],
            "nothing is linked into the account directory"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_runs_with_a_keychain_shim_so_it_writes_the_managed_file() {
        let (root, mut agent) = fixture("claude");
        // The shim belongs to this HOME's router state, never the real one.
        agent.command.env.push(crate::config::EnvVarConfig {
            name: "HOME".into(),
            value: root.path().to_string_lossy().into_owned(),
        });
        let path = claude_file_store_path(&agent, Some("/usr/bin:/bin")).unwrap();
        let dirs: Vec<_> = std::env::split_paths(&path).collect();
        let shim_dir = root.path().join(".local/state/router-acp/bin");
        assert!(
            !directory(&agent).unwrap().join(".router-acp-bin").exists(),
            "an account directory holds only its login and usage"
        );
        assert_eq!(dirs[0], shim_dir, "the shim shadows /usr/bin/security");
        assert_eq!(
            &dirs[1..],
            [PathBuf::from("/usr/bin"), PathBuf::from("/bin")]
        );
        let run = |args: &[&str]| {
            std::process::Command::new(shim_dir.join("security"))
                .args(args)
                .stdin(std::process::Stdio::null())
                .status()
                .unwrap()
                .code()
        };
        // Claude reads "not found" as absent; a non-transient write failure
        // sends it to its `.credentials.json` fallback.
        assert_eq!(
            run(&["find-generic-password", "-a", "u", "-w", "-s", "s"]),
            Some(44)
        );
        assert_eq!(
            run(&[
                "add-generic-password",
                "-U",
                "-a",
                "u",
                "-s",
                "s",
                "-X",
                "00"
            ]),
            Some(1)
        );
        assert_eq!(run(&["-i"]), Some(1));
        assert_eq!(run(&["show-keychain-info"]), Some(1));
        // A runtime launch carries the shim; the adapter's directory skips it.
        let mut env = vec![("PATH".to_string(), "/usr/bin".to_string())];
        let _runtime = runtime(&agent, &mut env).await.unwrap();
        let launched = env.iter().find(|(k, _)| k == "PATH").unwrap();
        assert!(
            launched.1.starts_with(&shim_dir.display().to_string()),
            "{launched:?}"
        );
        assert_eq!(env.iter().filter(|(k, _)| k == "PATH").count(), 1);
    }

    #[tokio::test]
    async fn claude_requests_share_expiry_repair_and_read_the_new_token() {
        let (_root, agent) = fixture("claude");
        let mut original = read(&agent).unwrap();
        original.value["claudeAiOauth"]["expiresAt"] = 0.into();
        write_private(&original.path, &original.value).unwrap();
        let refreshes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requests = (0..12).map(|_| {
            let agent = agent.clone();
            let refreshes = refreshes.clone();
            async move {
                let repair_agent = &agent;
                claude_access_with(&agent, |observed| async move {
                    durable_repair(
                        repair_agent,
                        Some(&observed),
                        move |mut value, _| async move {
                            refreshes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            value["claudeAiOauth"]["accessToken"] = "synthetic-rotated".into();
                            value["claudeAiOauth"]["expiresAt"] = 4070908800000u64.into();
                            Refresh {
                                outcome: RepairOutcome::Repaired,
                                value: Some(value),
                            }
                        },
                    )
                    .await
                })
                .await
                .unwrap()
            }
        });
        for access in futures::future::join_all(requests).await {
            assert_eq!(access.token, "synthetic-rotated");
            assert_eq!(Some(access.generation), request_generation(&agent));
        }
        assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            claude_access(&agent).await.unwrap().token,
            "synthetic-rotated"
        );
    }

    #[tokio::test]
    async fn claude_request_does_not_use_missing_or_rejected_credentials() {
        let (_root, agent) = fixture("claude");
        let generation = request_generation(&agent).unwrap();
        let outcome = durable_repair(&agent, Some(&generation), |_, _| async {
            Refresh {
                outcome: RepairOutcome::Rejected,
                value: None,
            }
        })
        .await;
        assert_eq!(outcome, RepairOutcome::Rejected);
        assert!(matches!(
            claude_access(&agent).await,
            Err(RepairOutcome::Rejected)
        ));
        std::fs::remove_file(read(&agent).unwrap().path).unwrap();
        assert!(matches!(
            claude_access(&agent).await,
            Err(RepairOutcome::Unknown)
        ));
    }

    #[tokio::test]
    async fn claude_request_keeps_unexpired_token_when_refresh_is_unknown() {
        let (_root, agent) = fixture("claude");
        let mut credential = read(&agent).unwrap();
        let soon = (chrono::Utc::now() + chrono::Duration::seconds(30)).timestamp_millis();
        credential.value["claudeAiOauth"]["accessToken"] = "synthetic-current".into();
        credential.value["claudeAiOauth"]["expiresAt"] = soon.into();
        write_private(&credential.path, &credential.value).unwrap();
        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        let refresh = |agent: AgentConfig, attempts: std::sync::Arc<AtomicUsize>| {
            move |observed: String| {
                let attempts = attempts.clone();
                async move {
                    durable_repair(&agent, Some(&observed), move |_, _| {
                        let attempts = attempts.clone();
                        async move {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            Refresh {
                                outcome: RepairOutcome::Unknown,
                                value: None,
                            }
                        }
                    })
                    .await
                }
            }
        };
        let access = claude_access_with(&agent, refresh(agent.clone(), attempts.clone()))
            .await
            .unwrap();
        assert_eq!(access.token, "synthetic-current");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        // The unknown result is fresh, so the next request reuses it and the token.
        let access = claude_access_with(&agent, refresh(agent.clone(), attempts.clone()))
            .await
            .unwrap();
        assert_eq!(access.token, "synthetic-current");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        let mut credential = read(&agent).unwrap();
        credential.value["claudeAiOauth"]["expiresAt"] = 0.into();
        write_private(&credential.path, &credential.value).unwrap();
        assert!(matches!(
            claude_access_with(&agent, refresh(agent.clone(), attempts)).await,
            Err(RepairOutcome::Unknown)
        ));
    }
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixture(provider: &str) -> (tempfile::TempDir, AgentConfig) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(format!(".{provider}"));
        std::fs::create_dir(&dir).unwrap();
        let variable = match provider {
            "claude" => "CLAUDE_CONFIG_DIR",
            "codex" => "CODEX_HOME",
            "kimi" => "KIMI_SHARE_DIR",
            "antigravity" => "ANTIGRAVITY_GEMINI_DIR",
            _ => "HOME",
        };
        let env_dir = if provider == "grok" {
            root.path()
        } else {
            &dir
        };
        // Every fixture runs under its own HOME, so router state such as the
        // Claude keychain shim never lands in the real one.
        let home = if variable == "HOME" {
            String::new()
        } else {
            format!(", {{name: HOME, value: {}}}", root.path().display())
        };
        let yaml = format!(
            "agents:\n  - name: {provider}\n    command: {{type: stdio, command: mock-agent, env: [{{name: {variable}, value: {}}}{home}]}}\n    model_selection: {{type: config-option}}\n    models: [{{id: model, cost_rank: 1}}]\n",
            env_dir.display()
        );
        let config = crate::config::Config::from_yaml(&yaml).unwrap();
        let value = match provider {
            "claude" => {
                json!({"claudeAiOauth":{"accessToken":"synthetic-access","refreshToken":"synthetic-refresh","expiresAt":4070908800000u64},"mcpOAuth":{"keep":true}})
            }
            "codex" => {
                json!({"tokens":{"access_token":"synthetic-access","refresh_token":"synthetic-refresh","id_token":"id","account_id":"account"}})
            }
            "kimi" => {
                std::fs::create_dir(dir.join("credentials")).unwrap();
                std::fs::write(
                    dir.join("config.toml"),
                    r#"
default_model = "kimi-k2"
[models.kimi-k2]
provider = "kimi"
model = "kimi-k2"
max_context_size = 256000
[providers.kimi]
type = "kimi"
base_url = "https://api.kimi.com/coding/v1"
api_key = ""
oauth = { storage = "file", key = "oauth/kimi-code" }
[services.moonshot_search]
base_url = "https://api.kimi.com/search"
api_key = ""
oauth = { storage = "keyring", key = "oauth/kimi-code" }
"#,
                )
                .unwrap();
                json!({"access_token":"synthetic-access", "refresh_token":"synthetic-refresh", "expires_at":4070908800u64})
            }
            "antigravity" => {
                std::fs::create_dir(dir.join("antigravity-cli")).unwrap();
                json!({"token":{"access_token":"synthetic-access","token_type":"Bearer","refresh_token":"synthetic-refresh","expiry":"2099-01-01T00:00:00Z","expires_in":3599},"auth_method":"oauth-personal","id_token_email":"person@example.com"})
            }
            _ => json!({GROK_LOGIN:{"key":"synthetic-access","refresh_token":"synthetic-refresh"}}),
        };
        write_private(
            &dir.join(match provider {
                "claude" => ".credentials.json",
                "kimi" => "credentials/kimi-code.json",
                "antigravity" => "antigravity-cli/antigravity-oauth-token",
                _ => "auth.json",
            }),
            &value,
        )
        .unwrap();
        (root, config.agents[0].clone())
    }

    #[tokio::test]
    async fn grok_symlinked_store_keeps_helper_and_runtime_isolation() {
        let (root, agent) = fixture("grok");
        let legacy = root.path().join(".grok");
        let durable = root.path().join("durable-grok");
        std::fs::rename(&legacy, &durable).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&durable, &legacy).unwrap();
        let before = std::fs::read(durable.join("auth.json")).unwrap();
        let mut first_env = vec![("GROK_HOME".into(), durable.to_string_lossy().into())];
        let mut second_env = first_env.clone();
        let (first, second) = tokio::join!(
            runtime(&agent, &mut first_env),
            runtime(&agent, &mut second_env)
        );
        let first = first.unwrap().unwrap();
        let second = second.unwrap().unwrap();
        assert_ne!(first.root, second.root);
        for (view, env) in [(&first, &first_env), (&second, &second_env)] {
            assert_eq!(
                env.iter()
                    .filter(|(key, _)| key == "GROK_HOME")
                    .collect::<Vec<_>>(),
                vec![&("GROK_HOME".into(), view.root.to_string_lossy().into())]
            );
            let token = token_for_helper("grok", &durable, false, &view.root)
                .await
                .unwrap();
            assert_eq!(token["access_token"], "synthetic-access");
            assert!(token.get("refresh_token").is_none());
            assert!(!view.root.join("auth.json").exists());
        }
        assert_eq!(std::fs::read(durable.join("auth.json")).unwrap(), before);
        let helper = helper_agent("grok", &durable).unwrap();
        assert_eq!(directory(&agent), directory(&helper));
        let held = lock(&agent).await.unwrap();
        assert!(!lockable_elsewhere(
            &crate::local_state::account(&directory(&helper).unwrap())
                .unwrap()
                .join("auth.lock")
        ));
        drop(held);
    }

    #[test]
    fn grok_reads_current_principal_key_and_retains_legacy_support() {
        let current = json!({
            "https://auth.x.ai::older": {
                "key": "older-access",
                "refresh_token": "older-refresh",
                "create_time": "2026-10-07T00:00:00Z"
            },
            "https://auth.x.ai::current": {
                "key": "current-access",
                "refresh_token": "current-refresh",
                "create_time": "2026-10-08T00:00:00Z",
                "email": "grok@example.test"
            }
        });
        assert_eq!(grok_auth(&current).unwrap()["key"], "current-access");
        assert_eq!(
            grok_auth_key(&current).as_deref(),
            Some("https://auth.x.ai::current")
        );

        let legacy = json!({GROK_LOGIN: {"key": "legacy-access"}});
        assert_eq!(grok_auth(&legacy).unwrap()["key"], "legacy-access");
        assert_eq!(grok_auth_key(&legacy).as_deref(), Some(GROK_LOGIN));

        let (_root, agent) = fixture("grok");
        std::fs::write(
            directory(&agent).unwrap().join("auth.json"),
            serde_json::to_vec(&current).unwrap(),
        )
        .unwrap();
        assert!(request_generation(&agent).is_some());
        record_success(&agent);
        assert_eq!(availability(&agent), AuthAvailability::Authenticated);
    }

    #[test]
    fn codex_runtime_turns_plugins_off_only_when_the_agent_opts_out() {
        let features = |source: &str, plugins: bool| {
            let dir = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.toml"), source).unwrap();
            write_runtime_config("codex", dir.path(), root.path(), plugins).unwrap();
            let written: toml::Value =
                toml::from_str(&std::fs::read_to_string(root.path().join("config.toml")).unwrap())
                    .unwrap();
            written["features"].clone()
        };
        let user = "model = \"gpt-test\"\n[features]\napps = true\nplugins = true\n";

        let off = features(user, false);
        assert_eq!(off["plugins"].as_bool(), Some(false));
        assert_eq!(off["apps"].as_bool(), Some(true));
        assert_eq!(features("", false)["plugins"].as_bool(), Some(false));

        // Left on, the user's own choice passes through either way.
        assert_eq!(features(user, true)["plugins"].as_bool(), Some(true));
        assert!(features("", true).get("plugins").is_none());
        assert_eq!(
            features("[features]\nplugins = false\n", true)["plugins"].as_bool(),
            Some(false)
        );
    }

    #[tokio::test]
    async fn router_runtime_config_is_private_complete_and_preserves_custom_toml() {
        for provider in ["codex", "grok"] {
            let (_root, agent) = fixture(provider);
            let canonical = directory(&agent).unwrap().join("config.toml");
            let source = match provider {
                "codex" => {
                    r#"outside = "keep"
[features]
custom = "keep"
[custom]
flag = 7
"#
                }
                "grok" => {
                    r#"outside = "keep"
[folder_trust]
enabled = true
scope = "custom"
[skills]
disabled = ["resume-codex", "custom-disabled"]
ignore = ["custom/path"]
custom_setting = "keep"
[custom]
flag = 7
"#
                }
                _ => unreachable!(),
            };
            std::fs::write(&canonical, source).unwrap();
            let before = std::fs::read(&canonical).unwrap();

            let mut first_env = vec![];
            let mut second_env = vec![];
            let first = runtime(&agent, &mut first_env).await.unwrap().unwrap();
            let second = runtime(&agent, &mut second_env).await.unwrap().unwrap();
            let first_config = first.root.join("config.toml");
            let second_config = second.root.join("config.toml");
            assert_ne!(first.root, second.root);
            assert!(
                !std::fs::symlink_metadata(&first_config)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(
                !std::fs::symlink_metadata(&second_config)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(&canonical).unwrap(), before);

            let config: toml::Value =
                toml::from_str(&std::fs::read_to_string(&first_config).unwrap()).unwrap();
            assert_eq!(config["outside"].as_str(), Some("keep"));
            assert_eq!(config["custom"]["flag"].as_integer(), Some(7));
            match provider {
                "codex" => {
                    assert_eq!(config["features"]["custom"].as_str(), Some("keep"));
                    assert_eq!(
                        config["features"]["default_mode_request_user_input"].as_bool(),
                        Some(true)
                    );
                }
                "grok" => {
                    assert_eq!(config["folder_trust"]["scope"].as_str(), Some("custom"));
                    assert_eq!(config["folder_trust"]["enabled"].as_bool(), Some(false));
                    assert_eq!(config["skills"]["custom_setting"].as_str(), Some("keep"));
                    let disabled = config["skills"]["disabled"].as_array().unwrap();
                    for name in [
                        "resume-codex",
                        "resume-claude",
                        "resume-cursor",
                        "custom-disabled",
                    ] {
                        assert!(disabled.iter().any(|value| value.as_str() == Some(name)));
                    }
                    assert_eq!(
                        disabled
                            .iter()
                            .filter(|value| value.as_str() == Some("resume-codex"))
                            .count(),
                        1
                    );
                    let ignored = config["skills"]["ignore"].as_array().unwrap();
                    for path in [
                        "~/.grok/bundled/skills/resume-codex",
                        "~/.grok/bundled/skills/resume-claude",
                        "~/.grok/bundled/skills/resume-cursor",
                        "custom/path",
                    ] {
                        assert!(ignored.iter().any(|value| value.as_str() == Some(path)));
                    }
                }
                _ => unreachable!(),
            }

            let second_before = std::fs::read(&second_config).unwrap();
            write_private_bytes(&first_config, b"[runtime]\nchanged = true\n").unwrap();
            assert_eq!(std::fs::read(&canonical).unwrap(), before);
            assert_eq!(std::fs::read(&second_config).unwrap(), second_before);
        }
    }

    #[tokio::test]
    async fn provider_session_state_is_private_to_each_runtime() {
        for provider in ["claude", "codex", "grok", "kimi", "antigravity"] {
            let (_root, agent) = fixture(provider);
            let canonical = directory(&agent).unwrap();
            for name in [
                "projects",
                "sessions",
                "archived_sessions",
                "history.jsonl",
                "session_log",
                "session.db",
                "sessions.db",
            ] {
                std::fs::create_dir_all(canonical.join(name)).unwrap();
            }

            let mut env = vec![];
            let runtime = runtime(&agent, &mut env).await.unwrap().unwrap();
            for name in [
                "projects",
                "sessions",
                "archived_sessions",
                "history.jsonl",
                "session_log",
                "session.db",
                "sessions.db",
            ] {
                assert!(
                    !runtime.root.join(name).exists(),
                    "{provider} leaked {name}"
                );
                assert!(
                    canonical.join(name).is_dir(),
                    "{provider} changed canonical {name}"
                );
            }
        }
    }

    #[test]
    fn grok_home_precedes_legacy_home_and_uses_canonical_identity() {
        let (root, mut agent) = fixture("grok");
        let custom = root.path().join("custom-store");
        std::fs::create_dir(&custom).unwrap();
        agent.command.env.push(crate::config::EnvVarConfig {
            name: "GROK_HOME".into(),
            value: custom.to_string_lossy().into(),
        });
        assert_eq!(directory(&agent), Some(custom.canonicalize().unwrap()));
    }

    #[test]
    fn credential_presence_is_independent_of_authentication_evidence() {
        let (_root, agent) = fixture("kimi");
        assert!(present(&agent));
        assert_eq!(availability(&agent), AuthAvailability::Unknown);

        std::fs::remove_file(
            directory(&agent)
                .unwrap()
                .join("credentials/kimi-code.json"),
        )
        .unwrap();
        assert!(!present(&agent));
        assert_eq!(availability(&agent), AuthAvailability::Unknown);
    }

    #[tokio::test]
    async fn concurrent_errors_share_one_successful_repair_for_every_provider() {
        for provider in ["claude", "codex", "grok", "kimi", "antigravity"] {
            let (_root, agent) = fixture(provider);
            let observed = request_generation(&agent).unwrap();
            let calls = AtomicUsize::new(0);
            let action = |value, _| async {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                Refresh {
                    outcome: RepairOutcome::Repaired,
                    value: Some(value),
                }
            };
            let (first, second) = tokio::join!(
                repair_with(&agent, Some(&observed), action),
                repair_with(&agent, Some(&observed), action)
            );
            assert_eq!(
                (first, second),
                (RepairOutcome::Repaired, RepairOutcome::Repaired)
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(availability(&agent), AuthAvailability::Authenticated);
            // Even unchanged access tokens have a new shared repair epoch.
            assert_ne!(
                request_generation(&agent).as_deref(),
                Some(observed.as_str())
            );
            let stale = repair_with(&agent, Some(&observed), |_, _| async {
                panic!("stale error attempted another refresh")
            })
            .await;
            assert_eq!(stale, RepairOutcome::Repaired);
        }
    }

    #[tokio::test]
    async fn only_definitive_refresh_failure_rejects_and_waiters_share_it() {
        let (_root, agent) = fixture("claude");
        let observed = request_generation(&agent).unwrap();
        let calls = AtomicUsize::new(0);
        let action = |_, _| async {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            Refresh {
                outcome: RepairOutcome::Rejected,
                value: None,
            }
        };
        let (first, second) = tokio::join!(
            repair_with(&agent, Some(&observed), action),
            repair_with(&agent, Some(&observed), action)
        );
        assert_eq!(
            (first, second),
            (RepairOutcome::Rejected, RepairOutcome::Rejected)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            availability(&agent),
            AuthAvailability::Unauthenticated { .. }
        ));
        assert!(crate::accounts::registered(&agent));
    }

    /// A read-only consumer (`ROUTER_ACP_CREDENTIAL_REFRESH=off`) never calls the provider and never
    /// rewrites the shared login, so the workstation that owns it is never signed out by a rotation.
    #[tokio::test]
    async fn a_read_only_host_never_refreshes_or_writes_shared_credentials() {
        let (_root, agent) = fixture("claude");
        let observed = request_generation(&agent).unwrap();
        let before = read(&agent).unwrap().value;
        let outcome = repair_with_policy(
            &agent,
            Some(&observed),
            |_, _| async { panic!("a read-only host called the provider's token endpoint") },
            false,
        )
        .await;
        assert_eq!(outcome, RepairOutcome::Unknown);
        assert_eq!(
            read(&agent).unwrap().value,
            before,
            "the shared login was rewritten"
        );
        for off in ["off", "OFF", "0", "false", " no "] {
            assert!(!refresh_setting_enabled(Some(off)), "{off}");
        }
        for on in [None, Some(""), Some("on"), Some("1")] {
            assert!(refresh_setting_enabled(on), "{on:?}");
        }
    }

    /// A read-only consumer picks up the login another machine refreshed and synced in, without
    /// rotating anything itself: a failed request's material that no longer matches the stored one
    /// is repaired. Before, it stayed "temporarily unavailable" until the process restarted.
    #[tokio::test]
    async fn a_read_only_host_picks_up_a_refresh_synced_from_another_machine() {
        let (_root, agent) = fixture("claude");
        let failed = request_generation(&agent).unwrap();
        let file = directory(&agent).unwrap().join(".credentials.json");
        assert!(file.exists(), "fixture credential at {}", file.display());
        std::fs::write(
            &file,
            r#"{"claudeAiOauth":{"accessToken":"synced-access","refreshToken":"synced-refresh","expiresAt":4070908800000},"mcpOAuth":{"keep":true}}"#,
        )
        .unwrap();
        let never =
            |_, _| async { panic!("a read-only host called the provider's token endpoint") };
        assert_eq!(
            repair_with_policy(&agent, Some(&failed), never, false).await,
            RepairOutcome::Repaired
        );
        let current = request_generation(&agent).unwrap();
        assert_eq!(
            repair_with_policy(&agent, Some(&current), never, false).await,
            RepairOutcome::Unknown,
            "the material that just failed is not a repair"
        );
    }

    #[tokio::test]
    async fn transient_failure_and_missing_evidence_never_reject() {
        let (_root, agent) = fixture("codex");
        assert_eq!(repair(&agent, None).await, RepairOutcome::Unknown);
        let observed = request_generation(&agent).unwrap();
        let first = repair_with(&agent, Some(&observed), |_, _| async {
            Refresh {
                outcome: RepairOutcome::Unknown,
                value: None,
            }
        })
        .await;
        assert_eq!(first, RepairOutcome::Unknown);
        assert_eq!(availability(&agent), AuthAvailability::Unknown);
        let current = request_generation(&agent).unwrap();
        let repeated = repair_with(&agent, Some(&current), |_, _| async {
            panic!("transient repair cooldown ignored")
        })
        .await;
        assert_eq!(repeated, RepairOutcome::Unknown);
    }

    #[tokio::test]
    async fn cached_success_does_not_clear_definitive_rejection() {
        let (_root, agent) = fixture("claude");
        let observed = request_generation(&agent).unwrap();
        let access = access_generation(&agent).unwrap();
        repair_with(&agent, Some(&observed), |_, _| async {
            Refresh {
                outcome: RepairOutcome::Rejected,
                value: None,
            }
        })
        .await;
        observe_success(&agent, &access).await;
        assert!(matches!(
            availability(&agent),
            AuthAvailability::Unauthenticated { .. }
        ));
        let mut newer = read(&agent).unwrap();
        newer.value["claudeAiOauth"]["accessToken"] = "replacement-access".into();
        write_private(&newer.path, &newer.value).unwrap();
        observe_success(&agent, &access_generation(&agent).unwrap()).await;
        assert_eq!(availability(&agent), AuthAvailability::Authenticated);
    }

    #[tokio::test]
    async fn newer_credential_wins_over_delayed_rejection_or_success() {
        for outcome in [RepairOutcome::Rejected, RepairOutcome::Repaired] {
            let (_root, agent) = fixture("claude");
            let observed = request_generation(&agent).unwrap();
            let current = read(&agent).unwrap();
            let result = repair_with(&agent, Some(&observed), |mut value, _| async move {
                value["claudeAiOauth"]["accessToken"] = "new-synthetic-access".into();
                write_private(&current.path, &value).unwrap();
                Refresh {
                    outcome,
                    value: Some(current.value),
                }
            })
            .await;
            assert_eq!(result, RepairOutcome::Repaired);
            assert_eq!(
                read(&agent).unwrap().value["claudeAiOauth"]["accessToken"],
                "new-synthetic-access"
            );
            assert!(!matches!(
                availability(&agent),
                AuthAvailability::Unauthenticated { .. }
            ));
        }
    }

    #[tokio::test]
    async fn different_accounts_repair_independently() {
        let (_root1, a) = fixture("claude");
        let (_root2, b) = fixture("claude");
        let _held = lock(&a).await.unwrap();
        let observed = request_generation(&b).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            repair_with(&b, Some(&observed), |value, _| async {
                Refresh {
                    outcome: RepairOutcome::Repaired,
                    value: Some(value),
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(result, RepairOutcome::Repaired);
    }

    #[tokio::test]
    async fn cancelling_a_waiter_does_not_cancel_token_publication() {
        let (_root, agent) = fixture("claude");
        let observed = request_generation(&agent).unwrap();
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let waiter = tokio::spawn({
            let agent = agent.clone();
            let observed = observed.clone();
            let started = started.clone();
            let release = release.clone();
            async move {
                durable_repair(&agent, Some(&observed), move |mut value, _| async move {
                    started.notify_one();
                    release.notified().await;
                    value["claudeAiOauth"]["accessToken"] = "rotated-access".into();
                    Refresh {
                        outcome: RepairOutcome::Repaired,
                        value: Some(value),
                    }
                })
                .await
            }
        });
        started.notified().await;
        waiter.abort();
        let _ = waiter.await;
        release.notify_one();
        // A concurrent request still waits on the original repair and reuses
        // its published result. Its action must never rotate a second time.
        let result = repair_with(&agent, Some(&observed), |_, _| async {
            panic!("cancelled session released the repair lock early")
        })
        .await;
        assert_eq!(result, RepairOutcome::Repaired);
        assert_eq!(
            read(&agent).unwrap().value["claudeAiOauth"]["accessToken"],
            "rotated-access"
        );
    }

    #[tokio::test]
    async fn missing_credentials_do_not_expose_an_adapter_default_store() {
        for provider in ["claude", "codex", "grok", "kimi", "antigravity"] {
            let (_root, agent) = fixture(provider);
            let canonical = read(&agent).unwrap().path;
            std::fs::remove_file(&canonical).unwrap();
            let mut env = crate::accounts::AUTH_ENV
                .into_iter()
                .map(|key| (key.into(), "ambient-token".into()))
                .collect();
            let view = runtime(&agent, &mut env).await.unwrap().unwrap();
            let variable = match provider {
                "claude" => "CLAUDE_CONFIG_DIR",
                "codex" => "CODEX_HOME",
                "kimi" => "KIMI_SHARE_DIR",
                "antigravity" => "ANTIGRAVITY_GEMINI_DIR",
                _ => "HOME",
            };
            let directory = env
                .iter()
                .find(|(key, _)| key == variable)
                .unwrap()
                .1
                .clone();
            assert!(Path::new(&directory).starts_with(&view.root));
            assert!(
                !env.iter()
                    .any(|(key, _)| crate::accounts::AUTH_ENV.contains(&key.as_str()))
            );
            assert!(!canonical.exists());
            assert_eq!(availability(&agent), AuthAvailability::Unknown);
        }
    }

    #[tokio::test]
    async fn runtime_success_cannot_confirm_a_newer_canonical_login() {
        let (_root, agent) = fixture("claude");
        let mut env = vec![];
        let view = runtime(&agent, &mut env).await.unwrap().unwrap();
        let mut current = read(&agent).unwrap();
        current.value["claudeAiOauth"]["accessToken"] = "different-access".into();
        write_private(&current.path, &current.value).unwrap();
        observe_request_success(&agent, &view.generation).await;
        assert_eq!(availability(&agent), AuthAvailability::Unknown);
    }

    #[tokio::test]
    async fn os_lock_is_shared_with_other_processes_and_released_on_drop() {
        let (_root, agent) = fixture("claude");
        let held = lock(&agent).await.unwrap();
        let path = crate::local_state::account(&directory(&agent).unwrap())
            .unwrap()
            .join("auth.lock");
        assert!(!lockable_elsewhere(&path));
        drop(held);
        assert!(lockable_elsewhere(&path));
    }

    /// Whether an independent opener (another router process, or this one
    /// through a separate open file description) can take the credential lock
    /// now. `File::try_lock` is `flock(2)` on Unix, which locks per open file
    /// description, so this is the contention another process sees, without
    /// depending on util-linux's `flock`, which macOS does not ship.
    fn lockable_elsewhere(path: &Path) -> bool {
        let other = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        match other.try_lock() {
            Ok(()) => true,
            Err(std::fs::TryLockError::WouldBlock) => false,
            Err(e) => panic!("lock probe failed: {e:?}"),
        }
    }

    #[tokio::test]
    async fn adapters_cannot_overwrite_or_refresh_canonical_credentials() {
        for provider in ["claude", "codex", "grok", "kimi", "antigravity"] {
            let (_root, agent) = fixture(provider);
            let original = read(&agent).unwrap();
            let before = std::fs::read(&original.path).unwrap();
            let mut env = vec![];
            let view = runtime(&agent, &mut env).await.unwrap().unwrap();
            if provider == "grok" {
                let helper = env
                    .iter()
                    .find_map(|(k, v)| (k == "GROK_AUTH_PROVIDER_COMMAND").then_some(v))
                    .unwrap();
                assert_eq!(
                    Path::new(helper),
                    view.root.join(".router-acp-auth-provider")
                );
                let metadata = std::fs::metadata(helper).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
                }
                let output = std::process::Command::new(helper).output().unwrap();
                assert!(output.status.success());
                let returned: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert!(returned.get("refresh_token").is_none());
                let returned =
                    token_for_helper("grok", &directory(&agent).unwrap(), false, &view.root)
                        .await
                        .unwrap();
                assert!(returned.get("refresh_token").is_none());
            } else if provider == "kimi" {
                let private = view.root.join("config.toml");
                let text = std::fs::read_to_string(&private).unwrap();
                let config: Value = toml::from_str(&text).unwrap();
                assert!(config["providers"]["kimi"].get("oauth").is_none());
                assert!(config["services"]["moonshot_search"].get("oauth").is_none());
                assert_eq!(config["providers"]["kimi"]["api_key"], "synthetic-access");
                assert_eq!(
                    config["services"]["moonshot_search"]["api_key"],
                    "synthetic-access"
                );
                assert!(!text.contains("synthetic-refresh"));
                assert!(!view.root.join("credentials").exists());
                write_private_bytes(&private, b"").unwrap();
            } else if provider == "antigravity" {
                // agy renews its own copy, so the copy keeps the refresh token;
                // its writes never reach the account's file.
                let private = view.root.join("antigravity-cli/antigravity-oauth-token");
                let copy: Value =
                    serde_json::from_slice(&std::fs::read(&private).unwrap()).unwrap();
                assert_eq!(copy["token"]["refresh_token"], "synthetic-refresh");
                write_private(&private, &json!({})).unwrap();
            } else {
                let private = view.root.join(original.path.file_name().unwrap());
                let text = std::fs::read_to_string(&private).unwrap();
                assert!(!text.contains("synthetic-refresh"));
                if provider == "codex" {
                    let runtime: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(runtime["auth_mode"], "chatgptAuthTokens");
                    assert_eq!(runtime["tokens"]["refresh_token"], "");
                }
                write_private(&private, &json!({})).unwrap();
            }
            assert_eq!(std::fs::read(&original.path).unwrap(), before);
            let path = view.root.clone();
            drop(view);
            assert!(!path.exists());
        }
    }

    #[tokio::test]
    async fn codex_runtime_marks_expiring_access_token_as_externally_managed() {
        let (_root, agent) = fixture("codex");
        let canonical = read(&agent).unwrap();
        let expiring = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": "eyJhbGciOiJub25lIn0.eyJleHAiOjF9.signature",
                "refresh_token": "canonical-refresh",
                "id_token": "id",
                "account_id": "account"
            },
            "last_refresh": "2020-01-01T00:00:00Z"
        });
        write_private(&canonical.path, &expiring).unwrap();
        let before = std::fs::read(&canonical.path).unwrap();

        let view = runtime(&agent, &mut vec![]).await.unwrap().unwrap();
        let projected: Value =
            serde_json::from_slice(&std::fs::read(view.root.join("auth.json")).unwrap()).unwrap();

        assert_eq!(projected["auth_mode"], "chatgptAuthTokens");
        assert_eq!(
            projected["tokens"]["access_token"],
            expiring["tokens"]["access_token"]
        );
        assert_eq!(projected["tokens"]["refresh_token"], "");
        assert_eq!(std::fs::read(&canonical.path).unwrap(), before);
    }

    #[tokio::test]
    async fn shared_status_contains_fingerprints_and_private_permissions() {
        let (_root, agent) = fixture("claude");
        let observed = request_generation(&agent).unwrap();
        repair_with(&agent, Some(&observed), |_, _| async {
            Refresh {
                outcome: RepairOutcome::Rejected,
                value: None,
            }
        })
        .await;
        let path = crate::local_state::account(&directory(&agent).unwrap())
            .unwrap()
            .join("auth.json");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("synthetic-access") && !text.contains("synthetic-refresh"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[tokio::test]
    async fn kimi_refresh_uses_native_form_protocol_and_only_rejects_invalid_grant() {
        use axum::{Form, Json, Router, http::StatusCode, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/api/oauth/token", post(|Form(form): Form<std::collections::HashMap<String, String>>| async move {
            assert_eq!(form["client_id"], "17e5f671-d194-4dfb-9706-5516cb48c098");
            assert_eq!(form["grant_type"], "refresh_token");
            match form["refresh_token"].as_str() {
                "invalid" => (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_grant"}))),
                "transient" => (StatusCode::UNAUTHORIZED, Json(json!({"error":"temporarily_unavailable"}))),
                _ => (StatusCode::OK, Json(json!({"access_token":"rotated-access", "refresh_token":"rotated-refresh", "expires_in":3600}))),
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (token, expected) in [
            ("valid", RepairOutcome::Repaired),
            ("invalid", RepairOutcome::Rejected),
            ("transient", RepairOutcome::Unknown),
        ] {
            let result = refresh_kimi(json!({"refresh_token":token}), &host).await;
            assert_eq!(result.outcome, expected);
            if let Some(value) = result.value {
                assert_eq!(value["access_token"], "rotated-access");
                assert_eq!(value["refresh_token"], "rotated-refresh");
                assert!(value["expires_at"].as_i64().unwrap() > chrono::Utc::now().timestamp());
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn kimi_cannot_bypass_private_configuration_in_a_spawn_or_probe() {
        let (_root, agent) = fixture("kimi");
        for kind in 0..3 {
            let mut agent = agent.clone();
            let args = vec!["--config-file".into(), "/canonical/config.toml".into()];
            match kind {
                0 => agent.command.args = args,
                1 => {
                    agent.model_selection = crate::config::ModelSelectionConfig::SpawnConfig {
                        process_template: serde_yaml::from_str(
                            "args: [--config-file, /canonical/config.toml, acp]",
                        )
                        .unwrap(),
                    }
                }
                _ => {
                    agent.auth_probe = Some(crate::config::AuthProbeConfig {
                        command: "kimi".into(),
                        args,
                        timeout_ms: 2000,
                        unauthenticated_patterns: vec![],
                    })
                }
            }
            let result = runtime(&agent, &mut vec![]).await;
            assert!(matches!(result, Err(message) if message.contains("default config location")));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn antigravity_runtime_is_a_private_gemini_dir_with_its_own_token_copy() {
        use std::os::unix::fs::PermissionsExt;
        let (_root, agent) = fixture("antigravity");
        let canonical = directory(&agent).unwrap();
        std::fs::write(canonical.join("antigravity-cli/settings.json"), "{}").unwrap();
        std::fs::create_dir(canonical.join("antigravity-cli/conversations")).unwrap();
        std::fs::write(canonical.join("config"), "shared").unwrap();
        std::fs::write(canonical.join("oauth_creds.json"), "{}").unwrap();
        let mut env = vec![];
        let view = runtime(&agent, &mut env).await.unwrap().unwrap();
        let root = view.root.to_string_lossy().into_owned();
        assert_eq!(gemini_dir_args(&env), ["--gemini-dir", root.as_str()]);
        assert!(env.contains(&(AGY_NO_UPDATE.0.into(), AGY_NO_UPDATE.1.into())));
        let private = view.root.join("antigravity-cli");
        let meta = std::fs::symlink_metadata(&private).unwrap();
        assert!(meta.is_dir() && meta.permissions().mode() & 0o777 == 0o700);
        let token = private.join("antigravity-oauth-token");
        let meta = std::fs::symlink_metadata(&token).unwrap();
        assert!(meta.is_file() && meta.permissions().mode() & 0o777 == 0o600);
        let copy: Value = serde_json::from_slice(&std::fs::read(&token).unwrap()).unwrap();
        assert_eq!(copy, read(&agent).unwrap().value);
        assert!(
            std::fs::symlink_metadata(private.join("settings.json"))
                .unwrap()
                .is_symlink()
        );
        assert!(
            std::fs::symlink_metadata(private.join("conversations"))
                .unwrap()
                .is_symlink()
        );
        assert!(
            std::fs::symlink_metadata(private.join("brain"))
                .unwrap()
                .is_symlink()
        );
        assert!(
            std::fs::symlink_metadata(view.root.join("config"))
                .unwrap()
                .is_symlink()
        );
        assert!(!view.root.join("oauth_creds.json").exists());
    }

    // A CI pod mounts the operator's configuration read-only: the session
    // still starts, with its conversations private to the runtime.
    #[cfg(unix)]
    #[tokio::test]
    async fn antigravity_runtime_starts_from_an_account_it_cannot_write() {
        use std::os::unix::fs::PermissionsExt;
        let (_root, agent) = fixture("antigravity");
        let shared = directory(&agent).unwrap().join("antigravity-cli");
        std::fs::write(shared.join("settings.json"), "{}").unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut env = vec![];
        let view = runtime(&agent, &mut env).await;
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();
        let view = view.unwrap().unwrap();
        let private = view.root.join("antigravity-cli");
        for name in ["conversations", "brain"] {
            let meta = std::fs::symlink_metadata(private.join(name)).unwrap();
            assert!(meta.is_dir() && !meta.is_symlink(), "{name} is private");
            assert!(!shared.join(name).exists(), "{name} was not created in the account");
        }
        assert!(
            std::fs::symlink_metadata(private.join("settings.json"))
                .unwrap()
                .is_symlink()
        );
        let copy: Value =
            serde_json::from_slice(&std::fs::read(private.join("antigravity-oauth-token")).unwrap())
                .unwrap();
        assert_eq!(copy, read(&agent).unwrap().value);
    }

    #[tokio::test]
    async fn antigravity_is_never_refreshed_by_the_router() {
        let (_root, agent) = fixture("antigravity");
        let result = refresh(read(&agent).unwrap().value, "antigravity".into()).await;
        assert_eq!(result.outcome, RepairOutcome::Unknown);
        assert!(result.value.is_none());
    }

    #[test]
    fn antigravity_login_publishes_the_agy_token_file() {
        let (_root, agent) = fixture("antigravity");
        let (login, login_runtime) = login_runtime(&agent).unwrap();
        assert_eq!(
            directory(&login).unwrap(),
            login_runtime.root.canonicalize().unwrap()
        );
        let token = login_runtime
            .root
            .join("antigravity-cli/antigravity-oauth-token");
        assert!(token.is_file(), "the existing login is seeded");
        let signed_in = json!({"token":{"access_token":"new-access","token_type":"Bearer","refresh_token":"new-refresh","expiry":"2099-01-01T00:00:00Z","expires_in":3599},"auth_method":"oauth-personal","id_token_email":"new@example.com"});
        write_private(&token, &signed_in).unwrap();
        publish_login(&login, &agent).unwrap();
        assert_eq!(read(&agent).unwrap().value, signed_in);
        assert_eq!(availability(&agent), AuthAvailability::Authenticated);
    }
}
