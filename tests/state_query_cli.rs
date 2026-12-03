//! Stable, read-only JSON state-query contract exercised through the binary.
//! The fixtures mirror the relay's former direct SQLite consumers.

use std::path::Path;

use router_acp::state::{LogEntry, PersistedSession, Retention, StateStore};
use router_acp::state_layout::{StateLayout, tag_for_cwd};
use serde_json::{Value, json};

const DAY_START: i64 = 1_767_225_600; // 2026-01-01T00:00:00Z

fn write_config(path: &Path, state: &Path) {
    std::fs::write(
        path,
        format!(
            "state_file: {}\nhistory: 7d\nagents:\n  - name: mock\n    command:\n      type: stdio\n      command: mock-agent\n    model_selection: {{ type: config-option }}\n    models:\n      - {{ id: m1, cost_rank: 1 }}\n",
            state.display()
        ),
    )
    .unwrap();
}

fn session(parent: Option<&str>, kind: &str, title: &str, created_at: i64) -> PersistedSession {
    PersistedSession {
        agent: "mock".into(),
        model: "m1".into(),
        downstream_session_id: "downstream".into(),
        cwd: "/work".into(),
        parent_session_id: parent.map(str::to_string),
        kind: kind.into(),
        title: Some(title.into()),
        created_at: Some(created_at as u64),
        delegation_directive_injections: (kind == "primary") as u64,
        ..Default::default()
    }
}

fn query(config: &Path, args: &[&str]) -> Value {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_router-acp"))
        .args(["state-query", "--config", config.to_str().unwrap(), "v1"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "query failed: {output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_envelope(value: &Value, command: &str) {
    assert_eq!(value["version"], json!(1));
    assert_eq!(value["command"], command);
    assert!(value["data"].is_object());
}

#[test]
fn v1_state_queries_keep_kory_consumer_shapes_and_retention_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.db");
    let config = dir.path().join("router.yaml");
    write_config(&config, &state);

    let store = StateStore::load(
        &state,
        Retention {
            max_age: std::time::Duration::from_secs(7 * 24 * 60 * 60),
        },
    );
    let mut parent = session(None, "primary", "Parent title", DAY_START);
    parent.context_used = 13;
    store.upsert("parent".into(), parent);
    store.set_cost_usd("parent", 0.25);
    store.note_delegation_directive("parent");

    let mut child = session(Some("parent"), "delegate", "Child title", DAY_START + 60);
    child.context_used = 34;
    child.routing = Some(json!({"class":"Ops", "reason":"delegate state review"}));
    store.upsert("child".into(), child);
    store.upsert(
        "second-parent".into(),
        session(None, "primary", "Second parent", DAY_START + 120),
    );
    store.upsert(
        "out-of-range".into(),
        session(None, "other", "Out of range", DAY_START + 86_400),
    );

    store.log(
        "parent",
        &LogEntry {
            kind: "user_prompt".into(),
            role: "user".into(),
            summary: "inspect state".into(),
            tokens_input: 3,
            ..Default::default()
        },
    );
    store.log(
        "parent",
        &LogEntry {
            kind: "agent_response".into(),
            role: "agent".into(),
            summary: "state inspected".into(),
            detail: Some(json!({"text":"parent response"})),
            tokens_output: 5,
            ..Default::default()
        },
    );
    store.log(
        "child",
        &LogEntry {
            kind: "delegate_task".into(),
            role: "router".into(),
            summary: "inspect child state".into(),
            detail: Some(json!({"task":"inspect"})),
            tokens_input: 1,
            ..Default::default()
        },
    );
    store.log(
        "out-of-range",
        &LogEntry {
            kind: "user_prompt".into(),
            role: "user".into(),
            summary: "must be outside the exclusive range".into(),
            tokens_input: 99,
            ..Default::default()
        },
    );
    store.log(
        "child",
        &LogEntry {
            kind: "tool_call".into(),
            role: "tool".into(),
            summary: "large tool output".into(),
            detail: Some(json!({"large":"must not reach the delegate panel"})),
            ..Default::default()
        },
    );
    store.log(
        "child",
        &LogEntry {
            kind: "agent_response".into(),
            role: "agent".into(),
            summary: "child response".into(),
            detail: Some(json!({"text":"child response"})),
            tokens_output: 2,
            ..Default::default()
        },
    );
    drop(store);

    let conn = rusqlite::Connection::open(&state).unwrap();
    for (session_id, created_at, updated_at) in [
        ("parent", DAY_START, DAY_START + 20),
        ("child", DAY_START + 60, DAY_START + 50),
        ("second-parent", DAY_START + 120, DAY_START + 120),
        ("out-of-range", DAY_START + 86_400, DAY_START + 86_400),
    ] {
        conn.execute(
            "UPDATE sessions SET created_at=?2, updated_at=?3 WHERE router_session_id=?1",
            rusqlite::params![session_id, created_at, updated_at],
        )
        .unwrap();
    }
    for (session_id, kind, ts) in [
        ("parent", "user_prompt", DAY_START + 10),
        ("parent", "agent_response", DAY_START + 20),
        ("child", "delegate_task", DAY_START + 30),
        ("child", "tool_call", DAY_START + 40),
        ("child", "agent_response", DAY_START + 50),
        ("out-of-range", "user_prompt", DAY_START + 86_400),
    ] {
        conn.execute(
            "UPDATE session_log SET ts=?3 WHERE router_session_id=?1 AND kind=?2",
            rusqlite::params![session_id, kind, ts],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO llm_requests (request_id, router_session_id, agent, protocol, endpoint,
             pinned_model, model, routing_reason, routing_event, started_at,
             tokens_input, tokens_output, tokens_cache_read, tokens_cache_write)
         VALUES ('request-1', 'parent', 'mock', 'openai', 'responses',
             'mock/m1', 'mock/m1', 'routine', 'selected', ?1, 3, 5, 1, 2)",
        [DAY_START + 20],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO llm_requests (request_id, router_session_id, agent, protocol, endpoint,
             pinned_model, model, routing_reason, routing_event, started_at)
         VALUES ('request-2', 'out-of-range', 'mock', 'openai', 'responses',
             'mock/m1', 'mock/m1', 'routine', 'selected', ?1)",
        [DAY_START + 86_400],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO maintenance_lease (id, holder, expires_at, last_tick_at, last_result)
         VALUES (1, 'router-1', ?1, ?2, ?3)",
        rusqlite::params![DAY_START + 900, DAY_START + 30, r#"{"deferred":false}"#],
    )
    .unwrap();
    drop(conn);

    let session = query(&config, &["session", "--session", "parent"]);
    assert_envelope(&session, "session");
    assert_eq!(session["data"]["session"]["router_session_id"], "parent");
    assert_eq!(session["data"]["session"]["title"], "Parent title");

    let title = query(&config, &["title", "--session", "parent"]);
    assert_envelope(&title, "title");
    assert_eq!(
        title["data"],
        json!({"session_id":"parent", "title":"Parent title"})
    );

    // Matches relay/router-state.mjs: one call accepts every resumed parent,
    // has chronological logs, and only the panel detail allowlist survives.
    let delegates = query(
        &config,
        &[
            "delegates",
            "--session",
            "parent",
            "--session",
            "second-parent",
        ],
    );
    assert_envelope(&delegates, "delegates");
    assert_eq!(
        delegates["data"],
        json!({"children":[{
            "id":"child", "title":"Child title", "agent":"mock", "model":"m1",
            "createdAt":"2026-01-01T00:01:00Z", "updatedAt":"2026-01-01T00:00:50Z",
            "tokensTotal":3, "contextUsed":34,
            "routing":{"class":"Ops", "reason":"delegate state review"},
            "hasResponse":true,
            "log":[
                {"ts":"2026-01-01T00:00:30Z", "kind":"delegate_task", "role":"router", "summary":"inspect child state", "detail":{"task":"inspect"}},
                {"ts":"2026-01-01T00:00:40Z", "kind":"tool_call", "role":"tool", "summary":"large tool output", "detail":null},
                {"ts":"2026-01-01T00:00:50Z", "kind":"agent_response", "role":"agent", "summary":"child response", "detail":{"text":"child response"}}
            ]
        }]})
    );

    let logs = query(
        &config,
        &["logs", "--session", "parent", "--kind", "agent_response"],
    );
    assert_envelope(&logs, "logs");
    assert_eq!(logs["data"]["entries"][0]["ts"], DAY_START + 20);
    assert_eq!(logs["data"]["entries"][0]["kind"], "agent_response");

    // Matches relay/analytics.mjs: sessions and daily buckets retain the
    // inclusive start / exclusive end range, then llm_requests feeds savings.
    let analytics = query(
        &config,
        &[
            "analytics",
            "--from-sec",
            &DAY_START.to_string(),
            "--to-end-sec",
            &(DAY_START + 86_400).to_string(),
        ],
    );
    assert_envelope(&analytics, "analytics");
    assert_eq!(
        analytics["data"],
        json!({
            "sessions":[
                {"id":"parent", "agent":"mock", "model":"m1", "kind":"primary", "runLabel":null,
                 "class":null, "reason":null, "createdAt":"2026-01-01T00:00:00Z", "updatedAt":"2026-01-01T00:00:20Z",
                 "tokensInput":3, "tokensOutput":5, "tokensTotal":8, "contextUsed":13, "costUsd":0.25},
                {"id":"child", "agent":"mock", "model":"m1", "kind":"delegate", "runLabel":null,
                 "class":"Ops", "reason":"delegate state review", "createdAt":"2026-01-01T00:01:00Z", "updatedAt":"2026-01-01T00:00:50Z",
                 "tokensInput":1, "tokensOutput":2, "tokensTotal":3, "contextUsed":34, "costUsd":0.0},
                {"id":"second-parent", "agent":"mock", "model":"m1", "kind":"primary", "runLabel":null,
                 "class":null, "reason":null, "createdAt":"2026-01-01T00:02:00Z", "updatedAt":"2026-01-01T00:02:00Z",
                 "tokensInput":0, "tokensOutput":0, "tokensTotal":0, "contextUsed":0, "costUsd":0.0}
            ],
            "daily":[
                {"date":"2026-01-01", "agent":"mock", "class":"Ops", "kind":"delegate", "tokensInput":1, "tokensOutput":2, "entries":3},
                {"date":"2026-01-01", "agent":"mock", "class":null, "kind":"primary", "tokensInput":3, "tokensOutput":5, "entries":2}
            ],
            "llmRequests":[{
                "pinned_model":"mock/m1", "model":"mock/m1", "protocol":"openai", "started_at":DAY_START + 20,
                "tokens_input":3, "tokens_output":5, "tokens_cache_read":1, "tokens_cache_write":2
            }]
        })
    );

    // Matches relay/status.mjs without a table-wide row count on each refresh.
    let health = query(&config, &["health"]);
    assert_envelope(&health, "health");
    let data = health["data"].as_object().unwrap();
    let mut keys: Vec<_> = data.keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "autoVacuum",
            "dbBytes",
            "dbPath",
            "freelistBytes",
            "maintenance",
            "retentionSeconds",
            "stateExists",
            "walBytes",
        ]
    );
    assert_eq!(health["data"]["retentionSeconds"], 7 * 24 * 60 * 60);
    assert_eq!(health["data"]["stateExists"], true);
    assert!(health["data"]["dbBytes"].as_u64().unwrap() > 0);
    assert_eq!(
        health["data"]["maintenance"],
        json!({
            "holder":"router-1", "lastTickAt":(DAY_START + 30) * 1000,
            "lastResult":{"deferred":false}
        })
    );

    let report = query(&config, &["delegation-report"]);
    assert_envelope(&report, "delegation_report");
    assert_eq!(report["data"]["prompted_sessions"], 1);
    assert_eq!(report["data"]["sessions_that_delegated"], 1);

    let transcript = query(&config, &["transcript", "--session", "parent"]);
    assert_envelope(&transcript, "transcript");
    assert_eq!(transcript["data"]["entries"].as_array().unwrap().len(), 2);
    assert_eq!(transcript["data"]["entries"][0]["ts"], DAY_START + 10);
}

/// Keys only: two outputs with this shape differ in values, never in schema.
fn shape(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), shape(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.first().map(shape).into_iter().collect()),
        _ => Value::Null,
    }
}

fn populate(store: &StateStore, parent: &str) {
    let child = format!("{parent}::delegate-down");
    store.upsert(parent.into(), session(None, "primary", "Parent", DAY_START));
    store.save_planner_run(parent, 0, &json!({
      "status": "superseded", "superseded_by": "successor",
      "owner": {"pid": 123, "started_at_ms": 456}, "works": {
        "selected": {"artifact": {"revision": "artifact-sha", "integration_requirements": {"deployed-read": "Read the deployed result"}}},
        "unselected": {"artifact": {"revision": "other-sha"}}
    }})).unwrap();
    store.note_delegation_directive(parent);
    store.upsert(
        child.clone(),
        session(Some(parent), "delegate", "Child", DAY_START + 60),
    );
    for (sid, kind) in [
        (parent, "user_prompt"),
        (child.as_str(), "delegate_task"),
        (child.as_str(), "agent_response"),
    ] {
        store.log(
            sid,
            &LogEntry {
                kind: kind.into(),
                role: "router".into(),
                summary: kind.into(),
                detail: Some(json!({"text": kind})),
                tokens_input: 1,
                ..Default::default()
            },
        );
    }
}

#[test]
fn v1_shapes_match_for_legacy_and_sharded_sessions() {
    let week = Retention {
        max_age: std::time::Duration::from_secs(7 * 24 * 60 * 60),
    };
    let plain = tempfile::tempdir().unwrap();
    let plain_config = plain.path().join("router.yaml");
    write_config(&plain_config, &plain.path().join("state.db"));
    populate(
        &StateStore::load(&plain.path().join("state.db"), week),
        "rtr-parent",
    );

    let sharded = tempfile::tempdir().unwrap();
    let sharded_state = sharded.path().join("state.db");
    let sharded_config = sharded.path().join("router.yaml");
    write_config(&sharded_config, &sharded_state);
    let store = StateStore::load(&sharded_state, week);
    let parent = store
        .new_session_id(&sharded.path().join("checkout"))
        .unwrap();
    populate(&store, &parent);
    drop(store);
    let shard =
        StateLayout::new(&sharded_state).shard_path(&tag_for_cwd(&sharded.path().join("checkout")));
    assert!(shard.exists());

    // Reuse the state/CLI fixture: read real obligations without replacing an owner.
    let selected = query(
        &sharded_config,
        &[
            "planner-works",
            "--session",
            &parent,
            "--min-revision",
            "1",
            "--work",
            "selected",
        ],
    );
    assert_eq!(selected["data"]["session_id"], parent);
    // Recovery consumers need custody from the same snapshot as the works.
    // A historical run remains readable; its status must not become live authority.
    assert_eq!(selected["data"]["run_status"], "superseded");
    assert_eq!(
        selected["data"]["owner"],
        json!({"pid": 123, "started_at_ms": 456})
    );
    assert_eq!(selected["data"]["superseded_by"], "successor");
    assert_eq!(selected["data"]["run_revision"], 1);
    assert_eq!(
        selected["data"]["selected_works"]["selected"]["artifact"]["integration_requirements"]["deployed-read"],
        "Read the deployed result"
    );
    assert!(
        selected["data"]["selected_works"]
            .get("unselected")
            .is_none()
    );
    for (revision, work) in [("2", "selected"), ("1", "absent")] {
        assert!(
            !run(
                &sharded_config,
                &[
                    "planner-works",
                    "--session",
                    &parent,
                    "--min-revision",
                    revision,
                    "--work",
                    work
                ]
            )
            .status
            .success()
        );
    }

    let range = [
        "analytics".to_string(),
        "--from-sec".into(),
        DAY_START.to_string(),
        "--to-end-sec".into(),
        (DAY_START + 86_400).to_string(),
    ];
    for (plain_args, sharded_args) in ["session", "title", "delegates", "logs", "transcript"]
        .iter()
        .map(|command| {
            (
                vec![command.to_string(), "--session".into(), "rtr-parent".into()],
                vec![command.to_string(), "--session".into(), parent.clone()],
            )
        })
        .chain(
            [
                vec!["health".to_string()],
                vec!["delegation-report".into()],
                range.to_vec(),
            ]
            .into_iter()
            .map(|args| (args.clone(), args)),
        )
    {
        fn args(list: &[String]) -> Vec<&str> {
            list.iter().map(String::as_str).collect()
        }
        let expected = query(&plain_config, &args(&plain_args));
        let actual = query(&sharded_config, &args(&sharded_args));
        assert_eq!(shape(&actual), shape(&expected), "{sharded_args:?}");
        assert_ne!(
            actual["data"],
            json!({}),
            "{sharded_args:?} found the shard: {actual}"
        );
    }

    let delegates = query(&sharded_config, &["delegates", "--session", &parent]);
    assert_eq!(delegates["data"]["children"][0]["hasResponse"], true);
    let health = query(&sharded_config, &["health"]);
    let size = |path: &Path| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        health["data"]["dbBytes"],
        size(&sharded_state) + size(&shard),
        "{health}"
    );
    assert_eq!(
        health["data"]["dbPath"],
        sharded_state.display().to_string()
    );
}

#[test]
fn v1_session_resolves_a_provider_session_id_in_any_state_file() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.db");
    let config = dir.path().join("router.yaml");
    write_config(&config, &state);
    let store = StateStore::load(
        &state,
        Retention {
            max_age: std::time::Duration::from_secs(7 * 24 * 60 * 60),
        },
    );
    store.upsert(
        "rtr-legacy".into(),
        PersistedSession {
            downstream_session_id: "legacy-down".into(),
            ..session(None, "primary", "Legacy", DAY_START)
        },
    );
    let parent = store.new_session_id(&dir.path().join("checkout")).unwrap();
    let child = format!("{parent}::delegate-down");
    store.upsert(
        parent.clone(),
        PersistedSession {
            downstream_session_id: "shard-parent-down".into(),
            ..session(None, "primary", "Parent", DAY_START)
        },
    );
    store.upsert(
        child.clone(),
        PersistedSession {
            downstream_session_id: "shard-child-down".into(),
            ..session(Some(&parent), "delegate", "Child", DAY_START + 60)
        },
    );
    drop(store);

    let lookup = |args: &[&str]| {
        let mut full = vec!["session"];
        full.extend_from_slice(args);
        let value = query(&config, &full);
        assert_envelope(&value, "session");
        value["data"]["session"].clone()
    };
    let legacy = lookup(&["--downstream", "legacy-down"]);
    assert_eq!(legacy["router_session_id"], "rtr-legacy");
    assert_eq!(legacy["kind"], "primary");
    let primary = lookup(&["--downstream", "shard-parent-down"]);
    assert_eq!(primary["router_session_id"], parent.as_str());
    assert_eq!(primary["kind"], "primary");
    let delegate = lookup(&["--downstream", "shard-child-down", "--agent", "mock"]);
    assert_eq!(delegate["router_session_id"], child.as_str());
    assert_eq!(delegate["kind"], "delegate");
    assert_eq!(
        lookup(&["--downstream", "shard-child-down", "--agent", "other"]),
        Value::Null
    );
    assert_eq!(lookup(&["--downstream", "unknown"]), Value::Null);
}

fn run(config: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_router-acp"))
        .args(["state-query", "--config", config.to_str().unwrap(), "v1"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn v1_health_reports_absent_state_explicitly_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    let state_dir = dir.path().join("state");
    write_config(&config, &state_dir.join("sessions.db"));

    // No state directory at all, then an empty one with an empty shards dir.
    for prepare in [false, true] {
        if prepare {
            std::fs::create_dir_all(state_dir.join("shards")).unwrap();
        }
        let health = query(&config, &["health"]);
        assert_envelope(&health, "health");
        assert_eq!(health["data"], json!({"stateExists": false}));
    }
    assert!(
        !state_dir.join("sessions.db").exists(),
        "health must not create state"
    );

    // Other queries still fail loudly without state.
    assert!(!run(&config, &["title", "--session", "x"]).status.success());
}

#[test]
fn v1_health_still_fails_for_corrupt_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    let state = dir.path().join("sessions.db");
    write_config(&config, &state);
    std::fs::write(
        &state,
        b"not a sqlite database, just bytes long enough to have a header",
    )
    .unwrap();
    let output = run(&config, &["health"]);
    assert!(!output.status.success(), "{output:?}");
}

#[cfg(unix)]
#[test]
fn v1_health_still_fails_when_the_state_directory_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    let state_dir = dir.path().join("state");
    std::fs::create_dir(&state_dir).unwrap();
    write_config(&config, &state_dir.join("sessions.db"));
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let probe = std::fs::symlink_metadata(state_dir.join("sessions.db"));
    let output = run(&config, &["health"]);
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    if probe.is_ok() || probe.unwrap_err().kind() != std::io::ErrorKind::PermissionDenied {
        return; // running as root: permissions are not enforced
    }
    assert!(!output.status.success(), "{output:?}");
}

fn transcript(state: &Path, session: &str) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_router-acp"))
        .args(["transcript", "--state", state.to_str().unwrap()])
        .args(["--session", session, "--limit", "5"])
        .output()
        .unwrap()
}

/// The handoff's `transcript` command runs inside an agent sandbox that can
/// deny writes to the state directory. It opens read-only, so a live session
/// whose files it may not write is still read, and every failure is stated
/// instead of printed as "no log entries" (Chordzy, 2026-11-01).
#[cfg(unix)]
#[test]
fn transcript_reads_unwritable_live_state_and_names_every_failure() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.db");
    let store = StateStore::load(
        &state,
        Retention {
            max_age: std::time::Duration::from_secs(7 * 24 * 60 * 60),
        },
    );
    let parent = store.new_session_id(&dir.path().join("checkout")).unwrap();
    populate(&store, &parent);
    store.flush_log_or_warn();
    // The writer stays open, as a running router does, so -wal and -shm exist.
    let layout = StateLayout::new(&state);
    let shard = layout.shard_path(&tag_for_cwd(&dir.path().join("checkout")));
    let mode =
        |path: &Path, bits| std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits));
    let files: Vec<_> = std::fs::read_dir(&layout.shards_dir)
        .unwrap()
        .chain(std::fs::read_dir(dir.path()).unwrap())
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    for file in &files {
        mode(file, 0o444).unwrap();
    }
    mode(&layout.shards_dir, 0o555).unwrap();
    mode(dir.path(), 0o555).unwrap();
    let read_only = std::fs::OpenOptions::new()
        .write(true)
        .open(&shard)
        .is_err();
    let readable = transcript(&state, &parent);
    let missing = transcript(&state, "rtr-00000000000000000000000000000000-absent");
    mode(dir.path(), 0o755).unwrap();
    mode(&layout.shards_dir, 0o755).unwrap();
    for file in &files {
        mode(file, 0o644).unwrap();
    }
    drop(store);
    if !read_only {
        return; // running as root: permissions are not enforced
    }
    let out = String::from_utf8_lossy(&readable.stdout);
    assert!(readable.status.success(), "{readable:?}");
    assert!(
        out.contains("(1 entries)") && out.contains("user_prompt"),
        "{out}"
    );
    assert!(!missing.status.success(), "{missing:?}");
    let err = String::from_utf8_lossy(&missing.stderr);
    assert!(err.contains("does not exist"), "{err}");
    assert!(!err.contains("no log entries"), "{err}");

    // An unreadable shard is an error naming the file, never an empty transcript.
    mode(&shard, 0o000).unwrap();
    let unreadable = transcript(&state, &parent);
    mode(&shard, 0o644).unwrap();
    assert!(!unreadable.status.success(), "{unreadable:?}");
    let err = String::from_utf8_lossy(&unreadable.stderr);
    assert!(
        err.contains("cannot read session") && err.contains(shard.to_str().unwrap()),
        "{err}"
    );
}
