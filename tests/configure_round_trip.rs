use herdr_agent_quota::cache::CacheStore;
use herdr_agent_quota::cli::AgentSelection;
use herdr_agent_quota::configure::herdr::{add_quota_row, remove_quota_row};
use herdr_agent_quota::model::{Harness, Provider, ProviderSnapshot, UsageWindow, WindowKind};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::tempdir;

fn isolated_plugin_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_herdr-agent-usage"));
    // The statusLine hook starts a watcher when none is running. Cargo does
    // not export RUST_TEST_THREADS to that child, so without this the hook
    // publishes into the stub log beside the refresh the test is asserting.
    command
        .env_remove("HERDR_SOCKET_PATH")
        .env("HERDR_AGENT_QUOTA_NO_WATCH_NUDGE", "1");
    command
}

/// The Claude statusLine hook reads the account from `.claude.json` in
/// `CLAUDE_CONFIG_DIR` or `$HOME`. Point both away from the developer's own
/// profile, so a run never depends on who is signed in on this machine.
fn isolated_claude_hook(home: &Path) -> Command {
    let mut command = isolated_plugin_command();
    command
        .arg("claude-statusline")
        .env("HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR");
    command
}

fn sidebar_has_status_icon_rules(sidebar: &str) -> bool {
    sidebar.contains("$quota_icon")
        && sidebar.contains("fg = \"#f9e2af\"")
        && sidebar.contains("fg = \"#94e2d5\"")
        && !sidebar.contains("$quota_icon_working")
        && !sidebar.contains("$quota_icon_done")
}

fn report_sets_done_icon(text: &str) -> bool {
    (text.contains("--token quota_icon=") || text.contains(" quota_icon="))
        && text.contains('\u{2060}')
        && !text.contains("quota_icon_done=")
}

fn install_herdr_stub(state: &Path, agent_list: &str) -> (PathBuf, PathBuf) {
    let log = state.join("herdr.log");
    let executable = state.join("herdr");
    fs::write(
        &executable,
        format!(
            "#!/bin/sh\nif [ \"$1 $2\" = \"agent list\" ]; then\n  printf '%s\\n' '{}'\nelif [ \"$1 $2\" = \"pane read\" ]; then\n  printf '%s\\n' \"$*\" >> '{}'\nelif [ \"$1 $2\" = \"pane report-metadata\" ]; then\n  printf '%s\\n' \"$*\" >> '{}'\nelif [ \"$1 $2\" = \"notification show\" ]; then\n  printf '%s\\n' \"$*\" >> '{}'\nfi\n",
            agent_list,
            log.display(),
            log.display(),
            log.display()
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&executable).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&executable, permissions).unwrap();
    (executable, log)
}

fn future_reset_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after unix epoch")
        .as_secs()
        + 3_600
}

fn claude_statusline_windows(
    session_id: &str,
    five_hour_used: f64,
    seven_day_used: Option<f64>,
    reset: u64,
) -> String {
    match seven_day_used {
        Some(week_used) => format!(
            r#"{{"session_id":"{session_id}","rate_limits":{{"five_hour":{{"used_percentage":{five_hour_used},"resets_at":{reset}}},"seven_day":{{"used_percentage":{week_used},"resets_at":{reset}}}}}}}"#
        ),
        None => format!(
            r#"{{"session_id":"{session_id}","rate_limits":{{"five_hour":{{"used_percentage":{five_hour_used},"resets_at":{reset}}}}}}}"#
        ),
    }
}

fn run_claude_collector(state: &Path, herdr: &Path, input: &[u8]) {
    run_claude_collector_with_config_dir(state, herdr, input, None);
}

fn run_claude_collector_with_config_dir(
    state: &Path,
    herdr: &Path,
    input: &[u8],
    config_dir: Option<&Path>,
) {
    let mut command = isolated_claude_hook(state);
    command
        .env("HERDR_PLUGIN_STATE_DIR", state)
        .env("HERDR_BIN_PATH", herdr)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if let Some(config_dir) = config_dir {
        command.env("CLAUDE_CONFIG_DIR", config_dir);
    }
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
}

fn run_claude_statusline_output(state: &Path, input: &[u8]) -> std::process::Output {
    let mut child = isolated_claude_hook(state)
        .env("HERDR_PLUGIN_STATE_DIR", state)
        .env_remove("HERDR_PLUGIN_CONFIG_DIR")
        .env_remove("HERDR_AGENT_QUOTA_STATUSLINE_PACE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn run_claude_collector_with_timeout(state: &Path, input: &[u8], timeout: Duration) -> bool {
    let mut child = isolated_claude_hook(state)
        .env("HERDR_PLUGIN_STATE_DIR", state)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.success();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn hold_refresh_lock_in_child(state: &Path) -> std::process::Child {
    let lock_path = state.join("refresh.lock");
    let ready_path = state.join("refresh.lock.ready");
    let locker = Command::new("perl")
        .args([
            "-e",
            r#"use Fcntl qw(:flock); open my $f, '+>', $ARGV[0] or die $!; flock($f, LOCK_EX) or die $!; open my $r, '>', $ARGV[1] or die $!; print $r 'locked'; close $r; sleep 20"#,
            lock_path.to_str().unwrap(),
            ready_path.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !ready_path.exists() {
        assert!(
            Instant::now() < deadline,
            "refresh lock helper did not start"
        );
        thread::sleep(Duration::from_millis(10));
    }
    locker
}

fn pin_compact_layout(state: &Path) {
    CacheStore::new(state)
        .set_sidebar_layout(herdr_agent_quota::cli::SidebarLayout::Packed)
        .unwrap();
}

fn run_claude_refresh(state: &Path, herdr: &Path) {
    pin_compact_layout(state);
    let output = isolated_plugin_command()
        .args(["refresh", "--provider", "claude", "--force"])
        .env("HERDR_PLUGIN_STATE_DIR", state)
        .env("HERDR_BIN_PATH", herdr)
        .output()
        .unwrap();
    assert!(output.status.success());
}

#[test]
fn sidebar_configuration_is_idempotent_and_removes_plugin_rows() {
    let original = "[ui.sidebar.agents]\nrows = [[\"state_icon\", \"agent\"]]\n";
    let applied = add_quota_row(original).unwrap();
    assert!(applied.contains("key = \"prefix+shift+r\""));
    assert!(applied.contains("type = \"plugin_action\""));
    assert!(applied.contains("command = \"herdr-agent-usage.refresh\""));
    assert!(applied.contains("key = \"prefix+shift+q\""));
    assert!(applied.contains("command = \"herdr-agent-usage.open-settings\""));
    assert!(applied.contains("agent_panel_sort = \"spaces\" # herdr-agent-usage"));
    assert_eq!(add_quota_row(&applied).unwrap(), applied);
    assert_eq!(
        remove_quota_row(&applied).unwrap(),
        "[ui]\n[ui.sidebar.agents]\nrows = [[\"state_icon\", \"machine\", \"workspace\", \"tab\"], [\"agent\"]]\n"
    );
}

#[test]
fn sidebar_configuration_preserves_a_conflicting_refresh_key() {
    let original = concat!(
        "[[keys.command]]\n",
        "key = \"prefix+shift+r\"\n",
        "type = \"shell\"\n",
        "command = \"echo user-owned\"\n",
        "description = \"user refresh\"\n\n",
        "[ui.sidebar.agents]\n",
        "rows = [[\"state_icon\", \"agent\"]]\n"
    );
    let applied = add_quota_row(original).unwrap();
    assert_eq!(applied.matches("key = \"prefix+shift+r\"").count(), 1);
    assert!(applied.contains("command = \"echo user-owned\""));
    assert!(!applied.contains("command = \"herdr-agent-usage.refresh\""));
    assert_eq!(
        remove_quota_row(&applied).unwrap(),
        "[[keys.command]]\nkey = \"prefix+shift+r\"\ntype = \"shell\"\ncommand = \"echo user-owned\"\ndescription = \"user refresh\"\n\n[ui]\n\n[ui.sidebar.agents]\nrows = [[\"state_icon\", \"machine\", \"workspace\", \"tab\"], [\"agent\"]]\n"
    );
}

#[test]
fn sidebar_configuration_preserves_a_conflicting_settings_key() {
    let original = concat!(
        "[[keys.command]]\n",
        "key = \"prefix+shift+q\"\n",
        "type = \"shell\"\n",
        "command = \"echo user-owned\"\n",
        "description = \"user settings\"\n\n",
        "[ui.sidebar.agents]\n",
        "rows = [[\"state_icon\", \"agent\"]]\n"
    );
    let applied = add_quota_row(original).unwrap();
    assert_eq!(applied.matches("key = \"prefix+shift+q\"").count(), 1);
    assert!(applied.contains("command = \"echo user-owned\""));
    assert!(!applied.contains("command = \"herdr-agent-usage.open-settings\""));
    assert!(applied.contains("command = \"herdr-agent-usage.refresh\""));
    let removed = remove_quota_row(&applied).unwrap();
    assert!(removed.contains("command = \"echo user-owned\""));
    assert!(!removed.contains("herdr-agent-usage.refresh"));
}

#[test]
fn default_herdr_rows_become_plane_provider_usage_and_topic_lines() {
    let original = concat!(
        "[ui.sidebar.agents]\n",
        "rows = [[\"state_icon\", \"workspace\", \"tab\"], [\"agent\"]]\n"
    );
    let applied = add_quota_row(original).unwrap();
    assert!(applied.contains("$quota_provider_model"));
    assert!(applied.contains("bold = true"));
    for base in ["$quota_5h", "$quota_week", "$quota_week_inline"] {
        for band in ["normal", "warning", "danger", "unknown"] {
            assert!(applied.contains(&format!("{base}_{band}")), "{base}_{band}");
        }
        // `Severity` has no caution band, so no token can ever fill this row.
        assert!(
            !applied.contains(&format!("{base}_caution")),
            "{base}_caution is unreachable and must not be configured"
        );
    }
    assert!(!applied.contains("[\"$quota_summary\"]"));
    assert!(applied.contains("$quota_topic"));
    assert!(applied.contains("$quota_context"));
    assert!(applied.contains("$quota_provider_model"));
    assert!(!applied.contains("fg = \"#969eae\""));
    assert!(applied.find("$quota_provider_model").unwrap() < applied.find("$quota_topic").unwrap());
    assert!(applied.contains("$quota_cache"));
    assert!(applied.contains("$quota_cache_ttl"));
    assert!(applied.contains("$quota_cache_state"));
    assert!(!applied.contains("$quota_5h_label"));
    assert!(!applied.contains("$quota_5h_eta"));
    assert!(!applied.contains("fg = \"#c8cdd6\""));
    assert!(applied.contains("row_gap = 0 # herdr-agent-usage"));
    assert!(applied.find("$quota_topic").unwrap() < applied.find("$quota_5h_normal").unwrap());
    assert!(applied.contains("fg = \"#82d978\""));
    assert!(applied.contains("fg = \"#e4b957\""));
    assert!(!applied.contains("fg = \"#c6d768\""));
    assert!(!applied.contains("fg = \"#e2bd58\""));
    assert!(applied.contains("fg = \"#f16f7e\""));
    assert!(!applied.contains("fg = \"#eceef2\""));
    assert!(!applied.contains("selection_bg"));
    assert!(!applied.contains("active_row_bg"));
    assert!(!applied.contains("[ui.sidebar.agents.rows_by_agent]"));
    assert!(sidebar_has_status_icon_rules(&applied), "{applied}");
    assert!(applied.contains("fg = \"#e9e9f0\""));
    assert!(applied.contains("fg = \"#f9e2af\""));
    assert!(applied.contains("fg = \"#94e2d5\""));
}

#[test]
fn non_semantic_text_inherits_the_active_herdr_theme() {
    let applied =
        add_quota_row("[ui.sidebar.agents]\nrows = [[\"state_icon\", \"tab\", \"agent\"]]\n")
            .unwrap();
    let document = applied.parse::<toml_edit::DocumentMut>().unwrap();
    let rows = document["ui"]["sidebar"]["agents"]["rows"]
        .as_array()
        .unwrap();
    let inherited = [
        "$quota_topic",
        "$quota_cache",
        "$quota_cache_ttl",
        "$quota_context",
        "$quota_5h_unknown",
        "$quota_week_unknown",
        "$quota_week_inline_unknown",
    ];

    for token in inherited {
        let style = rows
            .iter()
            .filter_map(toml_edit::Value::as_array)
            .flat_map(|row| row.iter())
            .find(|item| configured_token(item) == Some(token))
            .and_then(toml_edit::Value::as_inline_table)
            .unwrap_or_else(|| panic!("missing styled token {token}"));
        assert!(
            !style.contains_key("fg"),
            "{token} must inherit Herdr's foreground: {style}"
        );
    }
}

#[test]
fn context_is_the_penultimate_row_and_model_shares_provider_style() {
    let applied =
        add_quota_row("[ui.sidebar.agents]\nrows = [[\"state_icon\", \"agent\"]]\n").unwrap();
    let document = applied.parse::<toml_edit::DocumentMut>().unwrap();
    let agents = &document["ui"]["sidebar"]["agents"];
    let rows = agents["rows"].as_array().unwrap();
    let context_index = rows
        .iter()
        .position(|row| {
            row.as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item.as_inline_table()
                        .and_then(|table| table.get("token"))
                        .and_then(toml_edit::Value::as_str)
                        .is_some_and(|token| token == "$quota_context")
                })
            })
        })
        .unwrap();
    let limit_index = rows
        .iter()
        .position(|row| {
            row.as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item.as_inline_table()
                        .and_then(|table| table.get("token"))
                        .and_then(toml_edit::Value::as_str)
                        .is_some_and(|token| token == "$quota_5h_normal")
                })
            })
        })
        .unwrap();
    assert_eq!(context_index + 1, limit_index);
    // Packed keeps 5h/7d/30d on one row. Agy's fourth and fifth buckets are
    // the two rows after it, and they collapse when those tokens are empty.
    assert!(row_contains_token(
        rows.get(limit_index + 1).unwrap(),
        "$quota_pool_normal"
    ));
    assert!(row_contains_token(
        rows.get(limit_index + 2).unwrap(),
        "$quota_pool_b_normal"
    ));
    let nest_gap_index = rows
        .iter()
        .position(|row| {
            row.as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item.as_inline_table()
                        .and_then(|table| table.get("token"))
                        .and_then(toml_edit::Value::as_str)
                        .is_some_and(|token| token == "$quota_nest_gap")
                })
            })
        })
        .unwrap();
    assert_eq!(limit_index + 3, nest_gap_index);
    assert_eq!(nest_gap_index + 1, rows.len());

    let identity = rows
        .iter()
        .find(|row| row_contains_token(row, "$quota_icon"))
        .and_then(toml_edit::Value::as_array)
        .unwrap();
    assert!(!identity
        .iter()
        .any(|item| item.as_str() == Some("state_icon")));
    assert!(!identity
        .iter()
        .any(|item| configured_token(item) == Some("$quota_icon_working")));
    assert!(!identity
        .iter()
        .any(|item| configured_token(item) == Some("$quota_icon_done")));
    for token in ["$quota_icon", "$quota_provider_model"] {
        let fg = identity
            .iter()
            .find(|item| configured_token(item) == Some(token))
            .and_then(toml_edit::Value::as_inline_table)
            .and_then(|table| table.get("fg"))
            .and_then(toml_edit::Value::as_str);
        assert_eq!(fg, Some("#e9e9f0"), "{token}");
    }
    assert!(agents.get("rows_by_agent").is_none(), "{applied}");
}

#[test]
fn provider_model_is_compact_and_every_provider_can_fold_week_without_five_hour() {
    let applied =
        add_quota_row("[ui.sidebar.agents]\nrows = [[\"state_icon\", \"agent\"]]\n").unwrap();
    let document = applied.parse::<toml_edit::DocumentMut>().unwrap();
    let agents = &document["ui"]["sidebar"]["agents"];
    let rows = agents["rows"].as_array().unwrap();
    let identity_row = rows
        .iter()
        .find(|row| row_contains_token(row, "$quota_provider_model"))
        .unwrap();
    let identity_tokens = identity_row.as_array().unwrap();
    assert_eq!(
        configured_token(identity_tokens.get(0).unwrap()),
        Some("$quota_icon")
    );
    assert!(
        identity_tokens
            .iter()
            .any(|item| configured_token(item) == Some("$quota_icon")),
        "identity row must carry the vendor mark: {identity_row}"
    );
    assert!(!identity_tokens
        .iter()
        .any(|item| configured_token(item) == Some("$quota_icon_working")));
    assert!(!identity_tokens
        .iter()
        .any(|item| configured_token(item) == Some("$quota_icon_done")));
    assert!(!identity_tokens.iter().any(|item| {
        matches!(
            configured_token(item),
            Some("$quota_provider") | Some("$quota_model")
        ) || item.as_str() == Some("state_icon")
    }));

    // Week fold lives on the shared packed rows — there are no per-agent copies.
    assert!(agents.get("rows_by_agent").is_none(), "{applied}");
    let context_row = rows
        .iter()
        .find(|row| row_contains_token(row, "$quota_context"))
        .unwrap()
        .as_array()
        .unwrap();
    assert!(
        context_row
            .iter()
            .any(|item| configured_token(item) == Some("$quota_week_inline_normal")),
        "shared rows should fold 7d onto context when 5h is empty"
    );
    assert!(
        context_row
            .iter()
            .all(|item| configured_token(item) != Some("$quota_5h_normal")),
        "5h must not sit on the context row"
    );
    assert!(
        rows.iter().any(|row| {
            row_contains_token(row, "$quota_week_normal")
                && row_contains_token(row, "$quota_5h_normal")
                && !row_contains_token(row, "$quota_context")
        }),
        "shared rows should keep 5h/7d on a dedicated limits row"
    );
}

#[test]
fn existing_provider_and_model_tokens_are_migrated_to_one_identity_token() {
    let applied = add_quota_row(
        r#"[ui.sidebar.agents]
rows = [["state_icon", "tab", { token = "$quota_provider" }, { token = "$quota_model" }]]
"#,
    )
    .unwrap();
    let document = applied.parse::<toml_edit::DocumentMut>().unwrap();
    let rows = document["ui"]["sidebar"]["agents"]["rows"]
        .as_array()
        .unwrap();
    let identity_row = rows
        .iter()
        .find(|row| row_contains_token(row, "$quota_provider_model"))
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(
        identity_row
            .iter()
            .filter(|item| configured_token(item) == Some("$quota_provider_model"))
            .count(),
        1
    );
    assert!(!identity_row.iter().any(|item| {
        matches!(
            configured_token(item),
            Some("$quota_provider") | Some("$quota_model")
        )
    }));
}

fn configured_token(value: &toml_edit::Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.as_inline_table()?.get("token")?.as_str())
}

fn row_contains_token(row: &toml_edit::Value, token: &str) -> bool {
    row.as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| configured_token(item) == Some(token))
    })
}

#[test]
fn configuration_removes_obsolete_session_summary_rows() {
    let original = concat!(
        "[ui.sidebar.agents]\n",
        "rows = [[\"state_icon\", \"agent\"], [\"$quota_topic\"], [\"$quota_session\"]]\n"
    );
    let applied = add_quota_row(original).unwrap();
    assert!(applied.contains("$quota_context"));
    assert!(!applied.contains("$quota_session"));
}

#[test]
fn sidebar_configuration_preserves_an_explicit_row_gap() {
    let original = concat!(
        "[ui.sidebar.agents]\n",
        "row_gap = 2\n",
        "rows = [[\"state_icon\", \"agent\"]]\n"
    );
    let applied = add_quota_row(original).unwrap();
    assert!(applied.contains("row_gap = 2"));
    assert!(!applied.contains("row_gap = 1"));
    assert_eq!(
        remove_quota_row(&applied).unwrap(),
        "[ui]\n[ui.sidebar.agents]\nrow_gap = 2\nrows = [[\"state_icon\", \"machine\", \"workspace\", \"tab\"], [\"agent\"]]\n"
    );
}

#[test]
fn sidebar_configuration_keeps_plugin_owned_gap_packed() {
    let original = concat!(
        "[ui.sidebar.agents]\n",
        "row_gap = 1 # herdr-agent-usage\n",
        "rows = [[\"state_icon\", \"agent\"]]\n"
    );
    let applied = add_quota_row(original).unwrap();
    assert!(applied.contains("row_gap = 0 # herdr-agent-usage"));
    assert!(!applied.contains("row_gap = 1"));
}

#[test]
fn claude_collector_is_silent_without_a_previous_statusline() {
    let state = tempdir().unwrap();
    let mut child = isolated_claude_hook(state.path())
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(include_bytes!("fixtures/claude/statusline-both.json"))
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn claude_statusline_pace_can_be_disabled_without_disabling_observations() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    fs::create_dir_all(&state).unwrap();
    fs::write(
        state.join("claude-statusline.original.json"),
        r#"{"type":"command","command":"printf custom"}"#,
    )
    .unwrap();
    let reset = future_reset_unix();
    let payload = format!(
        r#"{{"session_id":"pace-test","rate_limits":{{"five_hour":{{"used_percentage":58.0,"resets_at":{reset}}}}}}}"#
    );

    let default_on = run_claude_statusline_output(&state, payload.as_bytes());
    assert!(default_on.status.success());
    let stdout = String::from_utf8(default_on.stdout).unwrap();
    assert!(stdout.starts_with("custom ⏱ 5h "), "{stdout}");

    fs::write(state.join("statusline-pace"), "off\n").unwrap();
    let off = run_claude_statusline_output(&state, payload.as_bytes());
    assert!(off.status.success());
    assert_eq!(off.stdout, b"custom");
    assert!(
        state.join("claude-statusline.observation.json").exists(),
        "turning statusLine pace off must not disable quota observation"
    );
}

#[test]
fn claude_collector_does_not_wait_for_a_refresh_lock() {
    let state = tempdir().unwrap();
    let mut locker = hold_refresh_lock_in_child(state.path());

    assert!(run_claude_collector_with_timeout(
        state.path(),
        include_bytes!("fixtures/claude/statusline-both.json"),
        Duration::from_secs(2),
    ));
    assert!(state
        .path()
        .join("claude-statusline.observation.json")
        .exists());
    let _ = locker.kill();
    let _ = locker.wait();
}

#[test]
fn claude_collector_bounds_a_hanging_previous_statusline() {
    let state = tempdir().unwrap();
    fs::write(
        state.path().join("claude-statusline.original.json"),
        r#"{"type":"command","command":"sleep 20"}"#,
    )
    .unwrap();

    let started = Instant::now();
    assert!(run_claude_collector_with_timeout(
        state.path(),
        include_bytes!("fixtures/claude/statusline-both.json"),
        Duration::from_secs(4),
    ));
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn agy_collector_is_silent_without_a_previous_statusline() {
    let state = tempdir().unwrap();
    let mut child = isolated_plugin_command()
        .arg("agy-statusline")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(include_bytes!("fixtures/agy/statusline-both.json"))
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn claude_cache_is_published_by_refresh_event() {
    let state = tempdir().unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1","agent_session":{"value":"test-session"}}]}}"#,
    );
    let reset = future_reset_unix();
    run_claude_collector(
        state.path(),
        &herdr_stub,
        format!(
            r#"{{"session_id":"test-session","rate_limits":{{"five_hour":{{"used_percentage":58.0,"resets_at":{reset}}},"seven_day":{{"used_percentage":27.0,"resets_at":{reset}}}}}}}"#
        )
        .as_bytes(),
    );
    assert!(!herdr_log.exists());

    run_claude_refresh(state.path(), &herdr_stub);
    let report = fs::read_to_string(herdr_log).unwrap();
    assert!(!report.contains("pane read"));
    assert!(report.contains("quota_5h_warning=5h 42%"));
    assert!(report.contains("quota_week_normal=7d 73%"));
    assert!(!report.contains("quota_5h_label="));
    assert!(!report.contains("quota_week_label="));
}

#[test]
fn claude_statusline_without_rate_limits_clears_stale_quota_windows() {
    // A payload with no session id still clears the top-level `windows`
    // snapshot. Profile-scoped canonical quota is a different path: an empty
    // rate_limits payload on a *new* session must not wipe the account.
    let state = tempdir().unwrap();
    let (herdr_stub, _herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1"}]}}"#,
    );
    run_claude_collector(
        state.path(),
        &herdr_stub,
        include_bytes!("fixtures/claude/statusline-both.json"),
    );
    run_claude_collector(
        state.path(),
        &herdr_stub,
        br#"{"context_window":{"used_percentage":43.0}}"#,
    );
    run_claude_refresh(state.path(), &herdr_stub);

    let snapshot: serde_json::Value =
        serde_json::from_slice(&fs::read(state.path().join("claude-statusline.json")).unwrap())
            .unwrap();
    assert_eq!(snapshot["windows"].as_array().unwrap().len(), 0);
    assert_eq!(snapshot["context"]["used_percent"], 43.0);
}

#[test]
fn statusline_without_context_keeps_the_last_context_snapshot() {
    let state = tempdir().unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1","agent_session":{"value":"session-1"}}]}}"#,
    );
    run_claude_collector(
        state.path(),
        &herdr_stub,
        br#"{
            "session_id": "session-1",
            "context_window": {"used_percentage": 23.5},
            "rate_limits": {"seven_day": {"used_percentage": 27.0}}
        }"#,
    );
    run_claude_collector(
        state.path(),
        &herdr_stub,
        br#"{"session_id":"session-1","rate_limits":{"seven_day":{"used_percentage":28.0}}}"#,
    );

    run_claude_refresh(state.path(), &herdr_stub);
    let report = fs::read_to_string(herdr_log).unwrap();
    assert!(report.contains("quota_context=context 24%"));
    assert!(report.contains("quota_week_inline_normal=7d 72%"));
    assert!(!report.contains("quota_week_label="));
    assert!(!report.contains("quota_week_normal="));
}

#[test]
fn concurrent_claude_accounts_keep_their_own_quota_windows() {
    // Two Claude panes signed in to different accounts (a work and a personal
    // login in separate CLAUDE_CONFIG_DIR profiles) each send their own
    // statusLine ticks. Matching reset boundaries are not an identity: both
    // windows reset at the same unix second and must still stay isolated.
    // Sidebar percentages are remaining, not used: work 18%/10% used →
    // 82%/90% remaining; personal 82%/90% used → 18%/10%.
    let state = tempdir().unwrap();
    let work_config = state.path().join("claude-work");
    let personal_config = state.path().join("claude-personal");
    fs::create_dir_all(&work_config).unwrap();
    fs::create_dir_all(&personal_config).unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[
            {"agent":"claude","pane_id":"w1:p1","agent_session":{"value":"work-session"}},
            {"agent":"claude","pane_id":"w2:p1","agent_session":{"value":"personal-session"}}
        ]}}"#,
    );
    let reset = future_reset_unix();
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("work-session", 18.0, Some(10.0), reset).as_bytes(),
        Some(&work_config),
    );
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("personal-session", 82.0, Some(90.0), reset).as_bytes(),
        Some(&personal_config),
    );

    run_claude_refresh(state.path(), &herdr_stub);
    let report = fs::read_to_string(&herdr_log).unwrap();
    let work_report = report
        .lines()
        .find(|line| line.contains("w1:p1"))
        .expect("work pane reported");
    let personal_report = report
        .lines()
        .find(|line| line.contains("w2:p1"))
        .expect("personal pane reported");
    assert!(
        work_report.contains("quota_5h_normal=5h 82%"),
        "{work_report}"
    );
    assert!(
        work_report.contains("quota_week_normal=7d 90%"),
        "{work_report}"
    );
    assert!(
        personal_report.contains("quota_5h_danger=5h 18%"),
        "{personal_report}"
    );
    assert!(
        personal_report.contains("quota_week_danger=7d 10%"),
        "{personal_report}"
    );

    let observation =
        fs::read_to_string(state.path().join("claude-statusline.observation.json")).unwrap();
    assert!(
        !observation.contains(work_config.to_str().unwrap()),
        "cache must not store the raw Claude config path"
    );
    assert!(
        !observation.contains(personal_config.to_str().unwrap()),
        "cache must not store the raw Claude config path"
    );
}

#[test]
fn claude_panes_on_the_same_profile_keep_their_own_observations() {
    let state = tempdir().unwrap();
    let profile = state.path().join("claude-profile");
    fs::create_dir_all(&profile).unwrap();
    // Claude's global account metadata is a hint, not serving-account proof.
    // Even a plausible UUID must not authorize cross-session quota sharing.
    fs::write(
        profile.join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"same-looking-account","organizationUuid":"org-1"}}"#,
    )
    .unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[
            {"agent":"claude","pane_id":"w1:p1","agent_session":{"value":"session-c"}},
            {"agent":"claude","pane_id":"w2:p1","agent_session":{"value":"session-a"}}
        ]}}"#,
    );
    let reset = future_reset_unix();
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("session-c", 5.0, None, reset).as_bytes(),
        Some(&profile),
    );
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("session-a", 92.0, None, reset).as_bytes(),
        Some(&profile),
    );

    run_claude_refresh(state.path(), &herdr_stub);
    let report = fs::read_to_string(herdr_log).unwrap();
    let idle_report = report
        .lines()
        .find(|line| line.contains("w1:p1"))
        .expect("idle pane reported");
    let live_report = report
        .lines()
        .find(|line| line.contains("w2:p1"))
        .expect("live pane reported");
    assert!(
        idle_report.contains("quota_5h_normal=5h 95%"),
        "{idle_report}"
    );
    assert!(
        live_report.contains("quota_5h_danger=5h 8%"),
        "{live_report}"
    );
}

#[test]
fn idle_claude_statusline_tick_does_not_change_another_sessions_quota() {
    let state = tempdir().unwrap();
    let profile = state.path().join("claude-profile");
    fs::create_dir_all(&profile).unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[
            {"agent":"claude","pane_id":"w1:p1","agent_session":{"value":"session-c"}},
            {"agent":"claude","pane_id":"w2:p1","agent_session":{"value":"session-a"}}
        ]}}"#,
    );
    let reset = future_reset_unix();
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("session-c", 5.0, None, reset).as_bytes(),
        Some(&profile),
    );
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("session-a", 92.0, None, reset).as_bytes(),
        Some(&profile),
    );
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("session-c", 5.0, None, reset).as_bytes(),
        Some(&profile),
    );

    run_claude_refresh(state.path(), &herdr_stub);
    let report = fs::read_to_string(herdr_log).unwrap();
    let idle_report = report
        .lines()
        .find(|line| line.contains("w1:p1"))
        .expect("idle pane reported");
    let live_report = report
        .lines()
        .find(|line| line.contains("w2:p1"))
        .expect("live pane reported");
    assert!(
        idle_report.contains("quota_5h_normal=5h 95%"),
        "{idle_report}"
    );
    assert!(
        live_report.contains("quota_5h_danger=5h 8%"),
        "{live_report}"
    );
}

#[test]
fn replayed_idle_claude_quota_keeps_the_remaining_reading() {
    let state = tempdir().unwrap();
    let profile = state.path().join("claude-profile");
    fs::create_dir_all(&profile).unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[
            {"agent":"claude","pane_id":"w1:p1","agent_session":{"value":"session-c"}},
            {"agent":"claude","pane_id":"w2:p1","agent_session":{"value":"session-a"}}
        ]}}"#,
    );
    let reset = future_reset_unix();
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("session-c", 5.0, None, reset).as_bytes(),
        Some(&profile),
    );
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("session-a", 92.0, None, reset).as_bytes(),
        Some(&profile),
    );

    // Age only session-c's production-written observation. The following
    // statusLine tick repeats the same limits, which is still the current
    // report, so the remaining percentage comes back.
    let mailbox = state.path().join("claude-statusline.observation.json");
    let mut observation: serde_json::Value =
        serde_json::from_slice(&fs::read(&mailbox).unwrap()).unwrap();
    let old = CacheStore::now_unix().saturating_sub(3 * 60);
    for meta in observation["snapshot"]["session_quota_observations"]["session-c"]
        .as_array_mut()
        .unwrap()
    {
        meta["observed_at_unix"] = serde_json::json!(old);
    }
    fs::write(&mailbox, serde_json::to_vec(&observation).unwrap()).unwrap();

    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("session-c", 5.0, None, reset).as_bytes(),
        Some(&profile),
    );
    run_claude_refresh(state.path(), &herdr_stub);

    let report = fs::read_to_string(herdr_log).unwrap();
    let idle_report = report
        .lines()
        .find(|line| line.contains("w1:p1"))
        .expect("idle pane reported");
    let live_report = report
        .lines()
        .find(|line| line.contains("w2:p1"))
        .expect("live pane reported");
    assert!(
        idle_report.contains("quota_5h_normal=5h 95%"),
        "{idle_report}"
    );
    assert!(!idle_report.contains("5h stale"), "{idle_report}");
    assert!(idle_report.contains("quota_headroom=095"), "{idle_report}");
    assert!(
        live_report.contains("quota_5h_danger=5h 8%"),
        "{live_report}"
    );
}

#[test]
fn claude_new_session_without_rate_limits_cannot_borrow_profile_quota() {
    let state = tempdir().unwrap();
    let profile = state.path().join("claude-profile");
    fs::create_dir_all(&profile).unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[
            {"agent":"claude","pane_id":"w1:p1","agent_session":{"value":"session-a"}},
            {"agent":"claude","pane_id":"w2:p1","agent_session":{"value":"session-b"}}
        ]}}"#,
    );
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        claude_statusline_windows("session-a", 18.0, None, future_reset_unix()).as_bytes(),
        Some(&profile),
    );
    run_claude_collector_with_config_dir(
        state.path(),
        &herdr_stub,
        br#"{"session_id":"session-b"}"#,
        Some(&profile),
    );

    run_claude_refresh(state.path(), &herdr_stub);
    let report = fs::read_to_string(herdr_log).unwrap();
    let session_a = report
        .lines()
        .find(|line| line.contains("w1:p1"))
        .expect("session A reported");
    let session_b = report
        .lines()
        .find(|line| line.contains("w2:p1"))
        .expect("session B reported");
    assert!(session_a.contains("quota_5h_normal=5h 82%"), "{session_a}");
    assert!(
        !session_b.contains("quota_5h_unknown=5h N/A"),
        "{session_b}"
    );
    assert!(!session_b.contains("5h 82%"), "{session_b}");
}

#[test]
fn quota_refresh_does_not_report_metadata_to_a_scrolled_pane() {
    let state = tempdir().unwrap();
    let log = state.path().join("herdr.log");
    let herdr = state.path().join("herdr");
    fs::write(
        &herdr,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1 $2\" = \"agent list\" ]; then\n  printf '%s\\n' '{}'\nelif [ \"$1 $2\" = \"pane get\" ]; then\n  printf '%s\\n' '{}'\nfi\n",
            log.display(),
            r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1"}]}}"#,
            r#"{"result":{"pane":{"scroll":{"offset_from_bottom":12}}}}"#,
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&herdr).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&herdr, permissions).unwrap();

    run_claude_collector(
        state.path(),
        &herdr,
        include_bytes!("fixtures/claude/statusline-both.json"),
    );
    run_claude_refresh(state.path(), &herdr);
    let calls = fs::read_to_string(log).unwrap();
    assert!(calls.contains("pane get w1:p1"));
    assert!(!calls.contains("pane report-metadata"));
}

#[test]
fn a_scrolled_pane_completion_reports_only_icon_tokens() {
    let state = tempdir().unwrap();
    let log = state.path().join("herdr.log");
    let herdr = state.path().join("herdr");
    fs::write(
        &herdr,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1 $2\" = \"agent list\" ]; then\n  printf '%s\\n' '{}'\nelif [ \"$1 $2\" = \"pane get\" ]; then\n  printf '%s\\n' '{}'\nfi\n",
            log.display(),
            r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1","agent_status":"idle","tokens":{"quota_icon_working":"YELLOW","quota_5h_normal":"5h 80%"}}]}}"#,
            r#"{"result":{"pane":{"scroll":{"offset_from_bottom":12}}}}"#,
        ),
    )
    .unwrap();
    chmod_exec(&herdr);
    let output = isolated_plugin_command()
        .arg("event")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"pane_agent_status_changed","data":{"pane_id":"w1:p1","agent":"claude","status":"idle"}}"#,
        )
        .output()
        .unwrap();
    assert!(output.status.success());
    let calls = fs::read_to_string(log).unwrap();
    let reports = calls
        .lines()
        .filter(|line| line.contains("pane report-metadata w1:p1"))
        .collect::<Vec<_>>();
    assert_eq!(reports.len(), 1, "{calls}");
    assert!(report_sets_done_icon(reports[0]), "{calls}");
    assert!(!reports[0].contains("quota_5h"), "{calls}");
}

#[test]
fn focus_paints_icons_without_reading_the_pane_or_collectors() {
    let state = tempdir().unwrap();
    let log = state.path().join("herdr.log");
    let herdr = state.path().join("herdr");
    fs::write(
        &herdr,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1 $2\" = \"pane current\" ]; then\n  printf '%s\\n' '{}'\nelif [ \"$1 $2\" = \"agent list\" ]; then\n  printf '%s\\n' '{}'\nelif [ \"$1 $2\" = \"pane get\" ]; then\n  printf '%s\\n' '{}'\nfi\n",
            log.display(),
            r#"{"result":{"pane":{"agent":"claude","pane_id":"w1:p1"}}}"#,
            r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1","agent_status":"idle","tokens":{"quota_icon_done":"TEAL","quota_provider":"Claude","quota_provider_model":"Claude"}}]}}"#,
            r#"{"result":{"pane":{"scroll":{"offset_from_bottom":12}}}}"#,
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&herdr).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&herdr, permissions).unwrap();

    let output = isolated_plugin_command()
        .arg("focus")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env_remove("HERDR_PLUGIN_EVENT_JSON")
        .output()
        .unwrap();
    assert!(output.status.success());
    let calls = fs::read_to_string(log).unwrap();
    assert!(calls.contains("pane current"), "{calls}");
    assert!(!calls.contains("pane read"), "{calls}");
    let paint = calls
        .lines()
        .filter(|line| line.contains("pane report-metadata w1:p1"))
        .collect::<Vec<_>>();
    assert!(!paint.is_empty(), "{calls}");
    let joined = paint.join("\n");
    assert!(
        joined.contains("quota_icon=") || joined.contains("--token quota_icon="),
        "{joined}"
    );
    assert!(
        joined.contains("clear-token quota_icon_done")
            || joined.contains("--clear-token quota_icon_done"),
        "{joined}"
    );
    assert!(!joined.contains("quota_provider"), "{joined}");
    assert!(!joined.contains("quota_group"), "{joined}");
}

#[test]
fn agent_event_refreshes_and_reads_topics_only_for_its_provider() {
    let state = tempdir().unwrap();
    let log = state.path().join("herdr.log");
    let codex_log = state.path().join("codex.log");
    let herdr = state.path().join("herdr");
    let codex = state.path().join("codex");
    fs::write(
        &herdr,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1 $2\" = \"agent list\" ]; then\n  printf '%s\\n' '{}'\nelif [ \"$1 $2\" = \"pane get\" ]; then\n  printf '%s\\n' '{}'\nfi\n",
            log.display(),
            r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1"},{"agent":"grok","pane_id":"w1:p2"}]}}"#,
            r#"{"result":{"pane":{"scroll":{"offset_from_bottom":0}}}}"#,
        ),
    )
    .unwrap();
    fs::write(
        &codex,
        format!("#!/bin/sh\nprintf called > '{}'\n", codex_log.display()),
    )
    .unwrap();
    for executable in [&herdr, &codex] {
        let mut permissions = fs::metadata(executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(executable, permissions).unwrap();
    }
    run_claude_collector(
        state.path(),
        &herdr,
        include_bytes!("fixtures/claude/statusline-both.json"),
    );

    let output = isolated_plugin_command()
        .arg("event")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("GROK_HOME", state.path().join("missing-grok-home"))
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":{"pane":{"agent":"claude","pane_id":"w1:p1"}}}"#,
        )
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!codex_log.exists());
    let calls = fs::read_to_string(log).unwrap();
    assert!(calls.contains("pane read w1:p1"));
    assert!(!calls.contains("pane read w1:p2"));
}

fn chmod_exec(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn original_four_inventory_with_working_codex() -> &'static str {
    r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1","agent_status":"idle"},{"agent":"codex","pane_id":"w1:p2","agent_status":"working"},{"agent":"grok","pane_id":"w1:p3","agent_status":"idle"},{"agent":"agy","pane_id":"w1:p4","agent_status":"idle"},{"agent":"opencode","pane_id":"w1:p9","agent_status":"working"}]}}"#
}

fn install_logged_herdr_and_codex(
    state: &Path,
    agent_list: &str,
    pane_current: Option<&str>,
) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let herdr_log = state.join("herdr.log");
    let codex_log = state.join("codex.log");
    let herdr = state.join("herdr");
    let codex = state.join("codex");
    let pane_current_branch = pane_current
        .map(|json| {
            format!("elif [ \"$1 $2\" = \"pane current\" ]; then\n  printf '%s\\n' '{json}'\n")
        })
        .unwrap_or_default();
    fs::write(
        &herdr,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\nif [ \"$1 $2\" = \"agent list\" ]; then\n  printf '%s\\n' '{agents}'\n{pane_current}elif [ \"$1 $2\" = \"pane get\" ]; then\n  printf '%s\\n' '{scroll}'\nfi\n",
            log = herdr_log.display(),
            agents = agent_list,
            pane_current = pane_current_branch,
            scroll = r#"{"result":{"pane":{"scroll":{"offset_from_bottom":0}}}}"#,
        ),
    )
    .unwrap();
    fs::write(
        &codex,
        format!("#!/bin/sh\nprintf called > '{}'\n", codex_log.display()),
    )
    .unwrap();
    chmod_exec(&herdr);
    chmod_exec(&codex);
    (herdr, herdr_log, codex, codex_log)
}

fn run_event_binary(
    state: &Path,
    herdr: &Path,
    codex: &Path,
    event_json: &str,
) -> std::process::Output {
    run_event_binary_with_xdg(state, herdr, codex, event_json, &state.join("xdg-data"))
}

fn run_event_binary_with_xdg(
    state: &Path,
    herdr: &Path,
    codex: &Path,
    event_json: &str,
    xdg_data_home: &Path,
) -> std::process::Output {
    pin_compact_layout(state);
    isolated_plugin_command()
        .arg("event")
        .env("HERDR_PLUGIN_STATE_DIR", state)
        .env("HERDR_BIN_PATH", herdr)
        .env("CODEX_BIN_PATH", codex)
        .env("GROK_HOME", state.join("missing-grok-home"))
        .env("XDG_DATA_HOME", xdg_data_home)
        .env(
            "XDG_CACHE_HOME",
            xdg_data_home
                .parent()
                .unwrap_or(xdg_data_home)
                .join("xdg-cache"),
        )
        .env_remove("GROK_AUTH_FILE")
        .env_remove("OPENCODE_API_KEY")
        .env("HERDR_PLUGIN_EVENT_JSON", event_json)
        .output()
        .unwrap()
}

fn opencode_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/opencode")
        .join(name)
}

fn install_opencode_store(xdg_data_home: &Path, auth_name: &str, db_name: &str) {
    let dir = xdg_data_home.join("opencode");
    let cache = xdg_data_home
        .parent()
        .unwrap_or(xdg_data_home)
        .join("xdg-cache/opencode");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::copy(opencode_fixture(db_name), dir.join("opencode.db")).unwrap();
    fs::copy(opencode_fixture(auth_name), dir.join("auth.json")).unwrap();
    fs::copy(opencode_fixture("models.json"), cache.join("models.json")).unwrap();
}

fn plugin_quota_tokens() -> &'static str {
    r#"{"quota_provider":"Claude","quota_provider_model":"Claude","quota_5h_label":"5h","quota_5h_danger":"10%","quota_week_label":"7d","quota_week_warning":"20%"}"#
}

fn two_opencode_inventory(named_session: &str, named_tokens: &str) -> String {
    format!(
        r#"{{"result":{{"agents":[{{"agent":"opencode","pane_id":"w1:p9","agent_status":"working","agent_session":{{"agent":"opencode","value":"{named_session}"}},"tokens":{named_tokens}}},{{"agent":"opencode","pane_id":"w1:p10","agent_status":"idle","agent_session":{{"agent":"opencode","value":"{named_session}"}}}},{{"agent":"codex","pane_id":"w1:p2","agent_status":"working"}}]}}}}"#
    )
}

fn opencode_working_event(pane_id: &str) -> String {
    format!(
        r#"{{"event":"pane_agent_status_changed","data":{{"pane_id":"{pane_id}","agent":"opencode","status":"working"}}}}"#
    )
}

fn assert_named_opencode_event(herdr_log: &Path, named: &str, sibling: &str) {
    let calls = fs::read_to_string(herdr_log).unwrap_or_default();
    assert!(
        (1..=5).contains(&calls.matches("agent list").count()),
        "expected inventory plus group-membership list: {calls}"
    );
    assert!(
        calls.contains(&format!("pane read {named}")),
        "named pane was not read: {calls}"
    );
    assert!(
        calls.contains("pane read") && calls.contains("--source visible"),
        "named pane read must use visible: {calls}"
    );
    assert!(
        !calls.contains("recent"),
        "must not use recent pane sources: {calls}"
    );
    assert!(
        !calls.contains(&format!("pane read {sibling}")),
        "sibling pane was read: {calls}"
    );
    assert_no_sibling_quota_write(&calls, sibling);
}

fn original_four_untouched(state: &Path, codex_log: &Path) {
    assert!(
        !codex_log.exists(),
        "Codex stub was invoked: {}",
        fs::read_to_string(codex_log).unwrap_or_default()
    );
    for marker in [
        "codex-app-server.refresh",
        "grok-cli-billing.refresh",
        "claude-statusline.refresh",
        "agy-statusline.refresh",
        "codex-app-server.json",
        "grok-cli-billing.json",
        "claude-statusline.json",
        "agy-statusline.json",
        "codex-app-server.refresh.lock",
        "grok-cli-billing.refresh.lock",
        "claude-statusline.refresh.lock",
        "agy-statusline.refresh.lock",
    ] {
        assert!(!state.join(marker).exists(), "{marker} was written");
    }
}

fn assert_no_sibling_quota_write(calls: &str, sibling: &str) {
    let bad = calls.lines().any(|line| {
        line.contains(&format!("report-metadata {sibling}"))
            && (line.contains("quota_5h")
                || line.contains("quota_week")
                || line.contains("quota_provider")
                || line.contains("quota_model")
                || line.contains("quota_context")
                || line.contains("quota_cache"))
    });
    assert!(!bad, "sibling pane got a quota write: {calls}");
}

fn assert_no_original_four_collection(state: &Path, herdr_log: &Path, codex_log: &Path) {
    assert!(
        !codex_log.exists(),
        "Codex stub was invoked: {}",
        fs::read_to_string(codex_log).unwrap_or_default()
    );
    let calls = fs::read_to_string(herdr_log).unwrap_or_default();
    assert!(
        !calls.contains("pane read"),
        "unexpected pane read: {calls}"
    );
    // Group headers may rewrite `$quota_group` / `$quota_icon` on focus; that
    // is not a collector refresh.
    assert!(
        !calls.lines().any(|line| {
            line.contains("pane report-metadata")
                && (line.contains("quota_5h")
                    || line.contains("quota_week")
                    || line.contains("quota_month")
                    || line.contains("quota_context"))
        }),
        "unexpected quota window write: {calls}"
    );
    for marker in [
        "codex-app-server.refresh",
        "grok-cli-billing.refresh",
        "claude-statusline.refresh",
        "agy-statusline.refresh",
    ] {
        assert!(!state.join(marker).exists(), "{marker} was written");
    }
}

#[test]
fn opencode_working_event_publishes_only_the_named_local_identity() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-go.json", "sessions.db");
    let inventory = two_opencode_inventory("ses_go", "{}");
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    let output = run_event_binary_with_xdg(
        state.path(),
        &herdr,
        &codex,
        &opencode_working_event("w1:p9"),
        &xdg,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    thread::sleep(Duration::from_millis(200));
    original_four_untouched(state.path(), &codex_log);
    assert_named_opencode_event(&herdr_log, "w1:p9", "w1:p10");
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert_no_sibling_quota_write(&calls, "w1:p10");
    assert!(calls.contains("pane report-metadata w1:p9"), "{calls}");
    assert!(
        calls.contains("kimi-k2.5"),
        "named OpenCode pane must keep its model: {calls}"
    );
}

#[test]
fn unknown_agent_working_event_does_not_refresh_any_collector() {
    let state = tempdir().unwrap();
    let (herdr, herdr_log, codex, codex_log) = install_logged_herdr_and_codex(
        state.path(),
        original_four_inventory_with_working_codex(),
        None,
    );

    let output = run_event_binary(
        state.path(),
        &herdr,
        &codex,
        r#"{"event":"pane_agent_status_changed","data":{"pane_id":"w1:p8","agent":"amp","status":"working"}}"#,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    thread::sleep(Duration::from_millis(200));
    assert_no_original_four_collection(state.path(), &herdr_log, &codex_log);
}

#[test]
fn focus_event_uses_its_pane_even_when_the_current_focus_differs() {
    for pane_id in ["w1:p9", "w1:p99"] {
        let state = tempdir().unwrap();
        let (herdr, herdr_log, codex, codex_log) = install_logged_herdr_and_codex(
            state.path(),
            original_four_inventory_with_working_codex(),
            Some(r#"{"result":{"pane":{"agent":"codex","pane_id":"w1:p2"}}}"#),
        );
        let output = isolated_plugin_command()
            .arg("focus")
            .env("HERDR_PLUGIN_STATE_DIR", state.path())
            .env("HERDR_BIN_PATH", &herdr)
            .env("CODEX_BIN_PATH", &codex)
            .env("XDG_DATA_HOME", state.path().join("xdg-data"))
            .env_remove("OPENCODE_API_KEY")
            .env("HERDR_PLUGIN_EVENT_JSON", format!(
                r#"{{"event":"pane_focused","data":{{"type":"pane_focused","pane_id":"{pane_id}","workspace_id":"w1"}}}}"#
            ))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
        assert!(!calls.contains("pane current"), "{calls}");
        assert!(!calls.contains("pane read"), "{calls}");
        // Icon-only focus: inventory reads for paint, no collector spawn.
        assert!(
            (1..=6).contains(&calls.matches("agent list").count()),
            "{calls}"
        );
        assert_no_original_four_collection(state.path(), &herdr_log, &codex_log);
    }
}

#[test]
fn workspace_focus_uses_that_workspaces_layout_and_keeps_other_green_panes() {
    let state = tempdir().unwrap();
    let initial_attention =
        r#"{"working":["w5:pB"],"unseen":["w9:p1","w9:p6"],"last_focused":"w5:pB"}"#;
    fs::write(state.path().join("icon-attention.json"), initial_attention).unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"codex","pane_id":"w5:pB","agent_status":"working","focused":true,
         "tokens":{"quota_icon_working":"YELLOW","quota_provider":"Codex","quota_provider_model":"Codex"}},
        {"agent":"cursor","pane_id":"w9:p1","agent_status":"idle","focused":false,
         "tokens":{"quota_icon_done":"GREEN","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}},
        {"agent":"cursor","pane_id":"w9:p6","agent_status":"idle","focused":false,
         "tokens":{"quota_icon_done":"OTHER_GREEN","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}}
    ]}}"#;
    let (herdr, herdr_log, codex, _) = install_logged_herdr_and_codex(
        state.path(),
        inventory,
        Some(r#"{"result":{"pane":{"agent":"codex","pane_id":"w5:pB"}}}"#),
    );
    let snapshot = r#"{"result":{"snapshot":{"focused_workspace_id":"w9","focused_tab_id":"w9:t1","focused_pane_id":"w9:p1","workspaces":[{"workspace_id":"w9","active_tab_id":"w9:t1"}],"layouts":[{"workspace_id":"w9","tab_id":"w9:t1","focused_pane_id":"w9:p1"}]}}}"#;
    let mut script = fs::OpenOptions::new().append(true).open(&herdr).unwrap();
    writeln!(
        script,
        "if [ \"$1 $2\" = \"api snapshot\" ]; then printf '%s\\n' '{snapshot}'; fi"
    )
    .unwrap();
    drop(script);

    let output = isolated_plugin_command()
        .arg("focus")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"workspace_focused","data":{"type":"workspace_focused","workspace_id":"w9"}}"#,
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(
        calls.contains("pane report-metadata w9:p1")
            && calls.contains("--clear-token quota_icon_done"),
        "focused green pane must become white: {calls}"
    );
    assert!(
        !calls.contains("pane report-metadata w9:p6"),
        "other unseen green pane must stay green: {calls}"
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &fs::read(state.path().join("icon-attention.json")).unwrap()
        )
        .unwrap()["last_focused"],
        "w9:p1"
    );

    fs::write(state.path().join("icon-attention.json"), initial_attention).unwrap();
    fs::remove_file(&herdr_log).unwrap();
    let tab_output = isolated_plugin_command()
        .arg("focus")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"tab_focused","data":{"type":"tab_focused","tab_id":"w9:t1","workspace_id":"w9"}}"#,
        )
        .output()
        .unwrap();
    assert!(
        tab_output.status.success(),
        "{}",
        String::from_utf8_lossy(&tab_output.stderr)
    );
    let tab_calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(
        tab_calls.contains("pane report-metadata w9:p1")
            && !tab_calls.contains("pane report-metadata w9:p6"),
        "tab focus must clear only its focused pane: {tab_calls}"
    );
}

#[test]
fn delayed_workspace_focus_does_not_repaint_a_green_pane() {
    let state = tempdir().unwrap();
    fs::write(
        state.path().join("icon-attention.json"),
        r#"{"unseen":["w9:p1"],"last_focused":"w5:pB"}"#,
    )
    .unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w9:p1","agent_status":"idle","focused":false,
         "tokens":{"quota_icon_done":"GREEN","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}}
    ]}}"#;
    let (herdr, herdr_log, codex, _) = install_logged_herdr_and_codex(
        state.path(),
        inventory,
        Some(r#"{"result":{"pane":{"agent":"cursor","pane_id":"w9:p1"}}}"#),
    );
    let snapshot = r#"{"result":{"snapshot":{"focused_workspace_id":"w5","focused_tab_id":"w5:t1","workspaces":[{"workspace_id":"w9","active_tab_id":"w9:t1"}],"layouts":[{"tab_id":"w9:t1","focused_pane_id":"w9:p1"}]}}}"#;
    let mut script = fs::OpenOptions::new().append(true).open(&herdr).unwrap();
    writeln!(
        script,
        "if [ \"$1 $2\" = \"api snapshot\" ]; then printf '%s\\n' '{snapshot}'; fi"
    )
    .unwrap();
    drop(script);
    let output = isolated_plugin_command()
        .arg("focus")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"workspace_focused","data":{"workspace_id":"w9"}}"#,
        )
        .output()
        .unwrap();
    assert!(output.status.success());
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(!calls.contains("pane report-metadata"), "{calls}");
    let attention: serde_json::Value =
        serde_json::from_slice(&fs::read(state.path().join("icon-attention.json")).unwrap())
            .unwrap();
    assert_eq!(attention["last_focused"], "w5:pB");
    assert_eq!(attention["unseen"], serde_json::json!(["w9:p1"]));
}

#[test]
fn watcher_acknowledges_focus_change_even_without_a_focus_event() {
    let state = tempdir().unwrap();
    fs::write(
        state.path().join("icon-attention.json"),
        r#"{"unseen":["w1:p1","w1:p3"],"last_focused":"w1:p1"}"#,
    )
    .unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w1:p1","agent_status":"idle","focused":false,
         "tokens":{"quota_icon_done":"GREEN","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}},
        {"agent":"grok","pane_id":"w1:p2","agent_status":"idle","focused":true,
         "tokens":{"quota_icon":"WHITE","quota_provider":"Grok","quota_provider_model":"Grok"}},
        {"agent":"cursor","pane_id":"w1:p3","agent_status":"idle","focused":false,
         "tokens":{"quota_icon_done":"OTHER_GREEN","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}}
    ]}}"#;
    let (herdr, herdr_log, codex, _) =
        install_logged_herdr_and_codex(state.path(), inventory, None);
    let snapshot = r#"{"result":{"snapshot":{"focused_workspace_id":"w1","focused_tab_id":"w1:t1","focused_pane_id":"w1:p2"}}}"#;
    let mut script = fs::OpenOptions::new().append(true).open(&herdr).unwrap();
    writeln!(
        script,
        "if [ \"$1 $2\" = \"api snapshot\" ]; then printf '%s\\n' '{snapshot}'; fi"
    )
    .unwrap();
    drop(script);
    let mut watcher = isolated_plugin_command()
        .args([
            "watch",
            "--provider",
            "all",
            "--interval-seconds",
            "30",
            "--defer",
        ])
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut calls = String::new();
    while Instant::now() < deadline {
        calls = fs::read_to_string(&herdr_log).unwrap_or_default();
        if calls.contains("pane report-metadata w1:p1") {
            break;
        }
        if watcher.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = watcher.kill();
    let watcher_output = watcher.wait_with_output().unwrap();
    assert!(
        calls.contains("pane report-metadata w1:p1")
            && calls.contains("--clear-token quota_icon_done"),
        "missed focus must turn the previous pane white: {calls}; watcher: {}",
        String::from_utf8_lossy(&watcher_output.stderr)
    );
    assert!(
        !calls.contains("pane report-metadata w1:p3"),
        "unrelated green pane must remain green: {calls}"
    );
}

#[test]
fn watcher_keeps_a_focused_completion_green_until_focus_moves() {
    let state = tempdir().unwrap();
    fs::write(
        state.path().join("icon-attention.json"),
        r#"{"unseen":["w1:p1"],"last_focused":"w1:p1"}"#,
    )
    .unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w1:p1","agent_status":"idle","focused":true,
         "tokens":{"quota_icon_done":"GREEN","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}},
        {"agent":"grok","pane_id":"w1:p2","agent_status":"idle","focused":false,
         "tokens":{"quota_icon":"WHITE","quota_provider":"Grok","quota_provider_model":"Grok"}}
    ]}}"#;
    let (herdr, herdr_log, codex, _) =
        install_logged_herdr_and_codex(state.path(), inventory, None);
    let snapshot_path = state.path().join("snapshot.json");
    fs::write(
        &snapshot_path,
        r#"{"result":{"snapshot":{"focused_pane_id":"w1:p1"}}}"#,
    )
    .unwrap();
    let mut script = fs::OpenOptions::new().append(true).open(&herdr).unwrap();
    writeln!(
        script,
        "if [ \"$1 $2\" = \"api snapshot\" ]; then cat '{}'; fi",
        snapshot_path.display()
    )
    .unwrap();
    drop(script);
    let mut watcher = isolated_plugin_command()
        .args([
            "watch",
            "--provider",
            "all",
            "--interval-seconds",
            "30",
            "--defer",
        ])
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let first_poll_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < first_poll_deadline {
        if fs::read_to_string(&herdr_log)
            .unwrap_or_default()
            .contains("api snapshot")
        {
            break;
        }
        if watcher.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    thread::sleep(Duration::from_millis(1100));
    let before = fs::read_to_string(&herdr_log).unwrap_or_default();
    fs::write(
        &snapshot_path,
        r#"{"result":{"snapshot":{"focused_pane_id":"w1:p2"}}}"#,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut after = String::new();
    while Instant::now() < deadline {
        after = fs::read_to_string(&herdr_log).unwrap_or_default();
        if after.contains("pane report-metadata w1:p1") {
            break;
        }
        if watcher.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = watcher.kill();
    let watcher_output = watcher.wait_with_output().unwrap();
    assert!(
        !before.contains("pane report-metadata w1:p1"),
        "completion must remain green while still focused: {before}"
    );
    assert!(
        after.contains("pane report-metadata w1:p1")
            && after.contains("--clear-token quota_icon_done"),
        "focus loss must clear green: {after}; watcher: {}",
        String::from_utf8_lossy(&watcher_output.stderr)
    );
}

#[test]
fn watcher_paints_yellow_when_a_working_seq_advances_without_a_status_event() {
    let state = tempdir().unwrap();
    fs::write(
        state.path().join("icon-attention.json"),
        r#"{"seen":["wC:pH"],"seen_seq":{"wC:pH":4},"last_focused":"wC:pH"}"#,
    )
    .unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"grok","pane_id":"wC:pH","agent_status":"working","focused":true,
         "state_change_seq":5,
         "tokens":{"quota_icon":"MARK","quota_provider":"Grok","quota_provider_model":"Grok"}}
    ]}}"#;
    let (herdr, herdr_log, codex, _) =
        install_logged_herdr_and_codex(state.path(), inventory, None);
    let mut watcher = isolated_plugin_command()
        .args([
            "watch",
            "--provider",
            "all",
            "--interval-seconds",
            "30",
            "--defer",
        ])
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut calls = String::new();
    while Instant::now() < deadline {
        calls = fs::read_to_string(&herdr_log).unwrap_or_default();
        if calls.contains("pane report-metadata wC:pH") && calls.contains('\u{2061}') {
            break;
        }
        if watcher.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = watcher.kill();
    let watcher_output = watcher.wait_with_output().unwrap();
    assert!(
        calls.contains("pane report-metadata wC:pH") && calls.contains('\u{2061}'),
        "a newer working seq must paint yellow without a status event: {calls}; watcher: {}",
        String::from_utf8_lossy(&watcher_output.stderr)
    );
    let attention: serde_json::Value =
        serde_json::from_slice(&fs::read(state.path().join("icon-attention.json")).unwrap())
            .unwrap();
    assert_eq!(attention["working"], serde_json::json!(["wC:pH"]));
    assert!(
        attention.get("seen").is_none()
            || attention["seen"]
                .as_array()
                .is_some_and(|ids| ids.is_empty())
    );
}

#[test]
fn focusing_a_done_pane_clears_the_teal_icon_immediately() {
    let state = tempdir().unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w1:p1","agent_status":"done","focused":false,
         "tokens":{"quota_icon_done":"TEAL","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}},
        {"agent":"grok","pane_id":"w1:p2","agent_status":"idle","focused":false,
         "tokens":{"quota_icon":"x","quota_provider":"Grok","quota_provider_model":"Grok"}}
    ]}}"#;
    let (herdr, herdr_log, codex, codex_log) = install_logged_herdr_and_codex(
        state.path(),
        inventory,
        Some(r#"{"result":{"pane":{"agent":"grok","pane_id":"w1:p2"}}}"#),
    );
    let output = isolated_plugin_command()
        .arg("focus")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env_remove("OPENCODE_API_KEY")
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"pane_focused","data":{"type":"pane_focused","pane_id":"w1:p1","workspace_id":"w1"}}"#,
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    let paint = calls
        .lines()
        .filter(|line| line.contains("pane report-metadata w1:p1"))
        .collect::<Vec<_>>();
    assert!(
        !paint.is_empty(),
        "focus must republish the focused pane: {calls}"
    );
    let joined = paint.join("\n");
    assert!(
        joined.contains("quota_icon=") || joined.contains("--token quota_icon="),
        "must publish idle brand icon: {joined}"
    );
    assert!(
        joined.contains("clear-token quota_icon_done")
            || joined.contains("--clear-token quota_icon_done"),
        "must clear teal done twin: {joined}"
    );
    assert!(!calls.contains("pane read"), "{calls}");
    assert_no_original_four_collection(state.path(), &herdr_log, &codex_log);
}

#[test]
fn focusing_a_green_pane_clears_it_even_if_inventory_still_says_working() {
    let state = tempdir().unwrap();
    fs::write(
        state.path().join("icon-attention.json"),
        r#"{"unseen":["w1:p1"]}"#,
    )
    .unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w1:p1","agent_status":"working","focused":true,
         "tokens":{"quota_icon_done":"GREEN","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}}
    ]}}"#;
    let (herdr, herdr_log, codex, _) = install_logged_herdr_and_codex(
        state.path(),
        inventory,
        Some(r#"{"result":{"pane":{"agent":"cursor","pane_id":"w1:p1"}}}"#),
    );
    let output = isolated_plugin_command()
        .arg("focus")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"pane_focused","data":{"type":"pane_focused","pane_id":"w1:p1","workspace_id":"w1"}}"#,
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    let paint = calls
        .lines()
        .filter(|line| line.contains("pane report-metadata w1:p1"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        paint.contains("--token quota_icon="),
        "green pane must become white: {paint}"
    );
    assert!(
        paint.contains("--clear-token quota_icon_done"),
        "green token must clear: {paint}"
    );
}

#[test]
fn focus_change_clears_only_the_previous_green_pane() {
    let state = tempdir().unwrap();
    fs::write(
        state.path().join("icon-attention.json"),
        r#"{"last_focused":"w1:p1"}"#,
    )
    .unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w1:p1","tab_id":"w1:t1","agent_status":"done","focused":false,
         "tokens":{"quota_icon_done":"GREEN","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}},
        {"agent":"grok","pane_id":"w1:p2","tab_id":"w1:t1","agent_status":"idle","focused":true,
         "tokens":{"quota_icon":"WHITE","quota_provider":"Grok","quota_provider_model":"Grok"}},
        {"agent":"codex","pane_id":"w1:p3","tab_id":"w1:t1","agent_status":"done","focused":false,
         "tokens":{"quota_icon_done":"OTHER","quota_provider":"Codex","quota_provider_model":"Codex"}},
        {"agent":"codex","pane_id":"w1:p4","tab_id":"w1:t1","agent_status":"working","focused":false,
         "tokens":{"quota_icon_working":"YELLOW","quota_provider":"Codex","quota_provider_model":"Codex"}},
        {"agent":"cursor","pane_id":"w1:p5","tab_id":"w1:t2","agent_status":"done","focused":false,
         "tokens":{"quota_icon_done":"OTHER","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}}
    ]}}"#;
    let (herdr, herdr_log, codex, _) = install_logged_herdr_and_codex(
        state.path(),
        inventory,
        Some(r#"{"result":{"pane":{"agent":"grok","pane_id":"w1:p2"}}}"#),
    );
    let output = isolated_plugin_command()
        .arg("focus")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"pane_focused","data":{"type":"pane_focused","pane_id":"w1:p2","workspace_id":"w1"}}"#,
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    let sibling = calls
        .lines()
        .filter(|line| line.contains("pane report-metadata w1:p1"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        sibling.contains("--token quota_icon="),
        "previous green pane must become white: {calls}"
    );
    assert!(
        sibling.contains("--clear-token quota_icon_done"),
        "green token must clear: {calls}"
    );
    assert!(
        !calls.contains("pane report-metadata w1:p3"),
        "unseen green sibling in the same tab must stay green: {calls}"
    );
    assert!(
        !calls.contains("pane report-metadata w1:p5"),
        "other tab must stay green: {calls}"
    );
    let working_sibling = calls
        .lines()
        .filter(|line| line.contains("pane report-metadata w1:p4"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !working_sibling.contains("--token quota_icon="),
        "working sibling must stay yellow: {calls}"
    );
    assert!(
        !calls.contains("pane read"),
        "focus must read no terminal: {calls}"
    );
}

#[test]
fn focus_to_a_non_agent_pane_acknowledges_the_previous_agent() {
    let state = tempdir().unwrap();
    fs::write(
        state.path().join("icon-attention.json"),
        r#"{"unseen":["w1:p1"],"last_focused":"w1:p1"}"#,
    )
    .unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w1:p1","agent_status":"idle","focused":false,
         "tokens":{"quota_icon_done":"GREEN"}}
    ]}}"#;
    let (herdr, herdr_log, _, _) = install_logged_herdr_and_codex(state.path(), inventory, None);
    let output = isolated_plugin_command()
        .arg("focus")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"pane_focused","data":{"pane_id":"w1:p9","workspace_id":"w1"}}"#,
        )
        .output()
        .unwrap();
    assert!(output.status.success());
    let calls = fs::read_to_string(herdr_log).unwrap_or_default();
    assert!(
        calls.contains("pane report-metadata w1:p1")
            && calls.contains("--clear-token quota_icon_done"),
        "{calls}"
    );
    assert!(!calls.contains("pane report-metadata w1:p9"), "{calls}");
}

#[test]
fn completion_stays_teal_even_when_the_pane_was_already_focused() {
    let state = tempdir().unwrap();
    // Production trap: status hooks set HERDR_PANE_ID to the *event* pane, so
    // `herdr pane current` would return the finisher. Event must ignore that
    // and use the event pane. Same-tab idle must remain teal until a later
    // pane.focused event, whether or not it was already focused at finish.
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w1:p1","agent_status":"idle","focused":true,
         "tokens":{"quota_icon":"x","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}},
        {"agent":"cursor","pane_id":"w1:p2","agent_status":"working","focused":false,
         "tokens":{"quota_icon_working":"Y","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}}
    ]}}"#;
    let (herdr, herdr_log, codex, codex_log) = install_logged_herdr_and_codex(
        state.path(),
        inventory,
        // Deliberately lie like production: pane current == event pane.
        Some(r#"{"result":{"pane":{"agent":"cursor","pane_id":"w1:p2"}}}"#),
    );
    let output = isolated_plugin_command()
        .arg("event")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env("HERDR_PANE_ID", "w1:p2")
        .env_remove("OPENCODE_API_KEY")
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"pane_agent_status_changed","data":{"pane_id":"w1:p2","agent":"cursor","agent_status":"idle"}}"#,
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(
        !calls.contains("pane current"),
        "event must not call pane current (HERDR_PANE_ID trap): {calls}"
    );
    let paint = calls
        .lines()
        .filter(|line| line.contains("pane report-metadata w1:p2"))
        .collect::<Vec<_>>();
    assert!(!paint.is_empty(), "completion must publish: {calls}");
    let joined = paint.join("\n");
    assert!(
        !joined.contains("quota_icon_done=") && !joined.contains("--token quota_icon_done="),
        "nested vendor children omit the brand icon, so teal cannot land there: {joined}"
    );
    assert!(
        !calls
            .lines()
            .any(|line| line.contains("pane report-metadata w1:p1")
                && (line.contains("quota_icon_done=")
                    || line.contains("--token quota_icon_done="))),
        "shared vendor header stays idle, not teal: {calls}"
    );
    assert!(!calls.contains("pane read"), "{calls}");
    assert!(!codex_log.exists(), "codex stub must stay idle");

    // A finish in the already focused pane also paints teal.
    let state = tempdir().unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w1:p1","agent_status":"working","focused":true,
         "tokens":{"quota_icon_working":"Y","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}}
    ]}}"#;
    let (herdr, herdr_log, codex, codex_log) = install_logged_herdr_and_codex(
        state.path(),
        inventory,
        Some(r#"{"result":{"pane":{"agent":"cursor","pane_id":"w1:p1"}}}"#),
    );
    let output = isolated_plugin_command()
        .arg("event")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env("HERDR_PANE_ID", "w1:p1")
        .env_remove("OPENCODE_API_KEY")
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"pane_agent_status_changed","data":{"pane_id":"w1:p1","agent":"cursor","agent_status":"idle"}}"#,
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(
        !calls.contains("pane current"),
        "event must not call pane current: {calls}"
    );
    let paint = calls
        .lines()
        .filter(|line| line.contains("pane report-metadata w1:p1"))
        .collect::<Vec<_>>();
    assert!(
        !paint.is_empty(),
        "focused completion must publish: {calls}"
    );
    let joined = paint.join("\n");
    assert!(
        report_sets_done_icon(&joined),
        "focused completion must stay teal: {joined}"
    );
    assert!(!calls.contains("pane read"), "{calls}");
    assert!(!codex_log.exists(), "codex stub must stay idle");
}

#[test]
fn unfocused_idle_uses_working_set_when_the_yellow_icon_is_gone() {
    let state = tempdir().unwrap();
    // Watch often paints idle-white and clears `$quota_icon_working` before
    // the completion event runs. The working set must still force teal.
    fs::write(
        state.path().join("icon-attention.json"),
        r#"{"working":["w1:p2"]}"#,
    )
    .unwrap();
    let inventory = r#"{"result":{"agents":[
        {"agent":"cursor","pane_id":"w1:p1","agent_status":"idle","focused":true,
         "tokens":{"quota_icon":"x","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}},
        {"agent":"cursor","pane_id":"w1:p2","agent_status":"idle","focused":false,
         "tokens":{"quota_icon":"x","quota_provider":"Cursor","quota_provider_model":"Cursor/Auto"}}
    ]}}"#;
    let (herdr, herdr_log, codex, codex_log) = install_logged_herdr_and_codex(
        state.path(),
        inventory,
        Some(r#"{"result":{"pane":{"agent":"cursor","pane_id":"w1:p2"}}}"#),
    );
    let output = isolated_plugin_command()
        .arg("event")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env("HERDR_PANE_ID", "w1:p2")
        .env_remove("OPENCODE_API_KEY")
        .env(
            "HERDR_PLUGIN_EVENT_JSON",
            r#"{"event":"pane_agent_status_changed","data":{"pane_id":"w1:p2","agent":"cursor","agent_status":"idle"}}"#,
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(
        !calls.contains("pane current"),
        "event must not call pane current: {calls}"
    );
    let paint = calls
        .lines()
        .filter(|line| line.contains("pane report-metadata w1:p2"))
        .collect::<Vec<_>>();
    assert!(!paint.is_empty(), "completion must publish: {calls}");
    let joined = paint.join("\n");
    assert!(
        !joined.contains("quota_icon_done=") && !joined.contains("--token quota_icon_done="),
        "nested extra Cursor tab has no brand icon to keep teal: {joined}"
    );
    assert!(!calls.contains("pane read"), "{calls}");
    assert!(!codex_log.exists(), "codex stub must stay idle");
}

#[test]
fn focus_on_an_opencode_pane_does_not_refresh_collectors() {
    let state = tempdir().unwrap();
    let (herdr, herdr_log, codex, codex_log) = install_logged_herdr_and_codex(
        state.path(),
        original_four_inventory_with_working_codex(),
        Some(r#"{"result":{"pane":{"agent":"opencode","pane_id":"w1:p9"}}}"#),
    );

    let output = isolated_plugin_command()
        .arg("focus")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("GROK_HOME", state.path().join("missing-grok-home"))
        .env("XDG_DATA_HOME", state.path().join("xdg-data"))
        .env_remove("GROK_AUTH_FILE")
        .env_remove("OPENCODE_API_KEY")
        .env_remove("HERDR_PLUGIN_EVENT_JSON")
        .env_remove("HERDR_PANE_ID")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(calls.contains("pane current"), "{calls}");
    assert!(!calls.contains("pane read"), "{calls}");
    assert_no_original_four_collection(state.path(), &herdr_log, &codex_log);
}

/// The whole alert path, end to end: the threshold on disk, a snapshot below
/// it, and the one `herdr notification show` it is allowed to produce.
#[test]
fn a_low_quota_notifies_once_and_re_arms_only_after_recovering() {
    let state = tempdir().unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1","agent_session":{"value":"test-session"},"tokens":{}}]}}"#,
    );
    fs::create_dir_all(state.path()).unwrap();
    fs::write(state.path().join("low-quota-alert"), "20%").unwrap();

    let notifications = || {
        fs::read_to_string(&herdr_log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("notification show"))
            .count()
    };
    let quota = |five_hour: f64, seven_day: f64| {
        format!(
            r#"{{"session_id":"test-session","rate_limits":{{"five_hour":{{"used_percentage":{five_hour}}},"seven_day":{{"used_percentage":{seven_day}}}}}}}"#
        )
    };

    // The statusLine collector only caches; publishing, and so warning, is the
    // refresh that follows it.
    let observe = |used_five_hour: f64, used_seven_day: f64| {
        run_claude_collector(
            state.path(),
            &herdr_stub,
            quota(used_five_hour, used_seven_day).as_bytes(),
        );
        run_claude_refresh(state.path(), &herdr_stub);
    };

    // 88% of the weekly window spent leaves 12, which is under the threshold.
    observe(10.0, 88.0);
    assert_eq!(notifications(), 1, "{:?}", fs::read_to_string(&herdr_log));

    // Still low: nothing new to say.
    observe(20.0, 91.0);
    assert_eq!(notifications(), 1);

    // Back above the threshold, then below it again: one more warning.
    observe(10.0, 30.0);
    assert_eq!(notifications(), 1);
    observe(10.0, 95.0);
    assert_eq!(notifications(), 2);
}

/// The default has to be silence: a plugin that starts notifying after an
/// upgrade is a plugin people turn off.
#[test]
fn no_alert_threshold_means_no_notification_however_low_the_quota_is() {
    let state = tempdir().unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1","agent_session":{"value":"test-session"},"tokens":{}}]}}"#,
    );
    run_claude_collector(
        state.path(),
        &herdr_stub,
        br#"{"session_id":"test-session","rate_limits":{"five_hour":{"used_percentage":100.0},"seven_day":{"used_percentage":100.0}}}"#,
    );
    run_claude_refresh(state.path(), &herdr_stub);
    let log = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(!log.contains("notification show"), "{log}");
}

/// The pane's tokens are exactly what a previous publish left behind, sort key
/// included: this asserts the steady state, where nothing has changed and so
/// nothing may be written.
#[test]
fn claude_collector_does_not_republish_unchanged_quota() {
    // No recorded account: the pane keeps its own row, outside any group.
    assert_claude_quota_is_not_republished(None, "042990042");
}

/// The same steady state for a session whose hook recorded its account: the
/// pane is the head of its own one-pane group.
#[test]
fn claude_collector_does_not_republish_unchanged_quota_on_a_recorded_account() {
    let profile = tempdir().unwrap();
    fs::write(
        profile.path().join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"uuid-a","organizationUuid":"org-a"}}"#,
    )
    .unwrap();
    assert_claude_quota_is_not_republished(Some(profile.path()), "042000042");
}

fn assert_claude_quota_is_not_republished(profile: Option<&Path>, stack: &str) {
    let state = tempdir().unwrap();
    let (herdr_stub, herdr_log) = install_herdr_stub(
        state.path(),
        &format!(
            r#"{{"result":{{"agents":[{{"agent":"claude","pane_id":"w1:p1","agent_session":{{"value":"test-session"}},"tokens":{{"quota_group":"w1","quota_icon":"{}","quota_provider":"Claude","quota_provider_model":"Claude","quota_5h_warning":"5h 42%","quota_week_normal":"7d 73%","quota_headroom":"042","quota_stack":"{stack}","quota_nest_gap":"{}"}}}}]}}}}"#,
            "\u{e1a0}", "\u{200b}\u{2800}"
        ),
    );

    let input = br#"{
        "session_id":"test-session","rate_limits": {
            "five_hour": {"used_percentage": 58.0},
            "seven_day": {"used_percentage": 27.0}
        }
    }"#;
    run_claude_collector_with_config_dir(state.path(), &herdr_stub, input, profile);
    assert!(
        !herdr_log.exists()
            || !fs::read_to_string(&herdr_log)
                .unwrap()
                .contains("report-metadata"),
        "collector must not republish: {}",
        fs::read_to_string(&herdr_log).unwrap_or_default()
    );

    run_claude_refresh(state.path(), &herdr_stub);
    assert!(
        !herdr_log.exists()
            || !fs::read_to_string(&herdr_log)
                .unwrap()
                .contains("report-metadata"),
        "refresh must not republish unchanged quota: {}",
        fs::read_to_string(&herdr_log).unwrap_or_default()
    );
}

#[test]
fn sidebar_configuration_preserves_user_owned_opencode_rows() {
    let original = concat!(
        "[ui.sidebar.agents]\n",
        "rows = [[\"state_icon\", \"agent\"]]\n\n",
        "[ui.sidebar.agents.rows_by_agent]\n",
        "opencode = [[\"state_icon\", \"agent\"]]\n"
    );
    let applied = add_quota_row(original).unwrap();
    assert!(applied.contains("opencode = [[\"state_icon\", \"agent\"]]"));
    assert!(!applied.contains("codex ="), "{applied}");
    let removed = remove_quota_row(&applied).unwrap();
    assert!(removed.contains("opencode = [[\"state_icon\", \"agent\"]]"));
    assert!(!removed.contains("codex ="));
}

#[test]
fn sidebar_configuration_preserves_user_owned_pi_rows() {
    let original = concat!(
        "[ui.sidebar.agents]\n",
        "rows = [[\"state_icon\", \"agent\"]]\n\n",
        "[ui.sidebar.agents.rows_by_agent]\n",
        "pi = [[\"state_icon\", \"agent\"]]\n"
    );
    let applied = add_quota_row(original).unwrap();
    assert!(applied.contains("pi = [[\"state_icon\", \"agent\"]]"));
    assert!(!applied.contains("codex ="), "{applied}");
    let removed = remove_quota_row(&applied).unwrap();
    assert!(removed.contains("pi = [[\"state_icon\", \"agent\"]]"));
    assert!(!removed.contains("codex ="));
}

#[test]
fn opencode_go_event_is_named_pane_only_and_repeatable() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-go.json", "sessions.db");
    let inventory = two_opencode_inventory(
        "ses_go",
        &format!(
            r#"{{"quota_icon":"{}","quota_provider":"OpenCode Go","quota_model":"kimi-k2.5","quota_provider_model":"OpenCode Go/kimi-k2.5"}}"#,
            "\u{200b}  \u{e1a2}"
        ),
    );
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);
    let event = opencode_working_event("w1:p9");

    for _ in 0..2 {
        fs::write(&herdr_log, "").ok();
        let output = run_event_binary_with_xdg(state.path(), &herdr, &codex, &event, &xdg);
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        thread::sleep(Duration::from_millis(200));
        original_four_untouched(state.path(), &codex_log);
        assert_named_opencode_event(&herdr_log, "w1:p9", "w1:p10");
        let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
        assert!(!calls.contains("opencode.ai"), "{calls}");
        assert_no_sibling_quota_write(&calls, "w1:p10");
        // Inventory stubs do not persist metadata, so a group/icon reconcile
        // may still report; the Go collector must stay quiet.
        assert!(!calls.contains("opencode.ai"), "{calls}");
    }
}

/// OpenCode 2 writes new sessions to `session_v2`/`session_message` and leaves
/// the v1 tables to sessions created before the upgrade, so a v2-only pane must
/// resolve from the new layout instead of looking absent. The billing decision
/// itself is pinned by
/// `route::tests::opencode_v2_sessions_resolve_go_and_payg_from_the_new_tables`:
/// an event-level assertion cannot tell `Indeterminate` from a decided
/// resolution, because both clear a pane that already carries plugin quota.
#[test]
fn opencode_v2_session_publishes_its_exact_identity() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-payg.json", "sessions-v2.db");
    let inventory = two_opencode_inventory("ses_go", "{}");
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    let output = run_event_binary_with_xdg(
        state.path(),
        &herdr,
        &codex,
        &opencode_working_event("w1:p9"),
        &xdg,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    thread::sleep(Duration::from_millis(200));
    original_four_untouched(state.path(), &codex_log);
    assert_named_opencode_event(&herdr_log, "w1:p9", "w1:p10");
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    // w1:p10 is the vendor head (lower pane id), so the child keeps only its
    // model; the provider half of the identity is pinned by the route test.
    assert!(
        calls.contains("kimi-k2.5"),
        "v2 session identity was not published: {calls}"
    );
    assert_no_sibling_quota_write(&calls, "w1:p10");
}

#[test]
fn opencode_payg_event_clears_plugin_quota_once() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-payg.json", "sessions.db");
    let inventory = two_opencode_inventory("ses_payg", plugin_quota_tokens());
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    let output = run_event_binary_with_xdg(
        state.path(),
        &herdr,
        &codex,
        &opencode_working_event("w1:p9"),
        &xdg,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    thread::sleep(Duration::from_millis(200));
    original_four_untouched(state.path(), &codex_log);
    assert_named_opencode_event(&herdr_log, "w1:p9", "w1:p10");
    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        calls.contains("pane report-metadata w1:p9"),
        "expected one-time quota clear: {calls}"
    );
    assert!(
        calls.contains("--clear-token") && calls.contains("quota_5h"),
        "expected plugin quota tokens to be cleared: {calls}"
    );
    assert_no_sibling_quota_write(&calls, "w1:p10");
    assert!(!state
        .path()
        .join("opencode-go.opencode-store.refresh.lock")
        .exists());
}

#[test]
fn opencode_indeterminate_event_removes_unconfirmed_quota() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-one-key.json", "sessions.db");
    let inventory = two_opencode_inventory("ses_absent", plugin_quota_tokens());
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    let output = run_event_binary_with_xdg(
        state.path(),
        &herdr,
        &codex,
        &opencode_working_event("w1:p9"),
        &xdg,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    original_four_untouched(state.path(), &codex_log);
    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        (1..=5).contains(&calls.matches("agent list").count()),
        "{calls}"
    );
    assert!(calls.contains("pane read w1:p9"), "{calls}");
    assert!(!calls.contains("pane read w1:p10"), "{calls}");
    assert!(
        calls.contains("--clear-token quota_5h"),
        "indeterminate must remove unconfirmed quota: {calls}"
    );
}

#[test]
fn opencode_malformed_local_data_does_not_claim_previous_quota() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-malformed.json", "malformed.db");
    let inventory = two_opencode_inventory("ses_go", plugin_quota_tokens());
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    let output = run_event_binary_with_xdg(
        state.path(),
        &herdr,
        &codex,
        &opencode_working_event("w1:p9"),
        &xdg,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    original_four_untouched(state.path(), &codex_log);
    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        calls.contains("--clear-token quota_5h"),
        "malformed evidence must remove unconfirmed quota: {calls}"
    );
}

#[test]
fn opencode_mismatched_event_pane_is_a_noop() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-go.json", "sessions.db");
    let inventory = two_opencode_inventory("ses_go", plugin_quota_tokens());
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    let output = run_event_binary_with_xdg(
        state.path(),
        &herdr,
        &codex,
        r#"{"event":"pane_agent_status_changed","data":{"pane_id":"w1:p2","agent":"opencode","status":"working"}}"#,
        &xdg,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    original_four_untouched(state.path(), &codex_log);
    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        (1..=5).contains(&calls.matches("agent list").count()),
        "{calls}"
    );
    assert!(!calls.contains("pane read"), "{calls}");
    assert!(!calls.contains("pane report-metadata"), "{calls}");
}

/// Every file the plugin can write for an agent, so an on-demand install can
/// be checked for footprint rather than just for the row it added.
struct AgentHomes {
    state: PathBuf,
    herdr_config: PathBuf,
    claude_settings: PathBuf,
    agy_settings: PathBuf,
    grok_home: PathBuf,
    cursor_hooks: PathBuf,
}

impl AgentHomes {
    fn new(root: &Path) -> Self {
        Self {
            state: root.join("state"),
            herdr_config: root.join("herdr/config.toml"),
            claude_settings: root.join("claude/settings.json"),
            agy_settings: root.join("agy/settings.json"),
            grok_home: root.join("grok-home"),
            cursor_hooks: root.join("cursor/hooks.json"),
        }
    }

    fn configure(&self, args: &[&str]) -> std::process::Output {
        self.configure_with_env(args, &[])
    }

    fn configure_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
        fs::create_dir_all(&self.state).unwrap();
        let mut command = isolated_plugin_command();
        for (key, value) in env {
            command.env(key, value);
        }
        // These are integration-test inputs, never authority to mutate the
        // Herdr session from which `cargo test` happened to be launched.
        command.env_remove("HERDR_SOCKET_PATH");
        command
            .arg("configure")
            .args(args)
            .env("HOME", self.state.parent().unwrap())
            .env(
                "XDG_CONFIG_HOME",
                self.state.parent().unwrap().join(".config"),
            )
            .env(
                "XDG_DATA_HOME",
                self.state.parent().unwrap().join(".local/share"),
            )
            .env("HERDR_PLUGIN_STATE_DIR", &self.state)
            .env("HERDR_CONFIG_FILE", &self.herdr_config)
            .env("CLAUDE_SETTINGS_FILE", &self.claude_settings)
            .env("AGY_SETTINGS_FILE", &self.agy_settings)
            .env("GROK_HOME", &self.grok_home)
            .env("CURSOR_HOOKS_FILE", &self.cursor_hooks)
            .env("HERDR_BIN_PATH", self.state.join("herdr-absent"))
            .output()
            .unwrap()
    }

    fn sidebar(&self) -> String {
        fs::read_to_string(&self.herdr_config).unwrap_or_default()
    }
}

#[test]
fn configure_tests_do_not_reach_the_callers_live_herdr_socket() {
    let root = tempdir().unwrap();
    let socket = root.path().join("live-herdr.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::clone(&stop);
    let server = thread::spawn(move || loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut request = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut request)
                    .unwrap();
                writeln!(
                    stream,
                    r#"{{"result":{{"type":"agent_view","active":true}}}}"#
                )
                .unwrap();
                return Some(request);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if server_stop.load(Ordering::Relaxed) {
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept fake Herdr socket: {error}"),
        }
    });

    let homes = AgentHomes::new(root.path());
    let output = homes.configure_with_env(
        &["--apply", "--agent", "pi"],
        &[("HERDR_SOCKET_PATH", socket.to_str().unwrap())],
    );
    stop.store(true, Ordering::Relaxed);
    let request = server.join().unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        request, None,
        "an integration test changed the live Agent view: {request:?}"
    );
}

#[test]
fn installing_one_agent_leaves_every_other_agent_untouched() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());

    let output = homes.configure(&["--apply", "--agent", "claude"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let sidebar = homes.sidebar();
    // Default layouts publish shared rows only — no per-agent brand copies.
    assert!(sidebar_has_status_icon_rules(&sidebar), "{sidebar}");
    assert!(!sidebar.contains("state_icon"), "{sidebar}");
    assert!(!sidebar.contains("rows_by_agent"), "{sidebar}");
    for harness in AgentSelection::SUPPORTED {
        let other = style_row(harness);
        assert!(!sidebar.contains(&other), "{other} was written: {sidebar}");
    }

    // Someone who does not use Agy or Grok must end up with nothing of theirs
    // on disk, so nothing of theirs can start or interfere later.
    assert!(homes.claude_settings.exists(), "Claude was not configured");
    assert!(
        !homes.agy_settings.exists(),
        "an unselected Agy settings file was created"
    );
    assert!(
        !homes.grok_home.exists(),
        "an unselected Grok home was created"
    );
    assert!(
        !homes.cursor_hooks.exists(),
        "an unselected Cursor hooks file was created"
    );
}

#[test]
fn installing_only_pi_adds_only_its_sidebar_style() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let output = homes.configure(&["--apply", "--agent", "pi"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let sidebar = homes.sidebar();
    assert!(sidebar_has_status_icon_rules(&sidebar), "{sidebar}");
    assert!(!sidebar.contains("state_icon"), "{sidebar}");
    assert!(!sidebar.contains("rows_by_agent"), "{sidebar}");
    for harness in AgentSelection::SUPPORTED {
        let other = style_row(harness);
        assert!(!sidebar.contains(&other), "{other} was written: {sidebar}");
    }
    assert!(!homes.claude_settings.exists());
    assert!(!homes.agy_settings.exists());
    assert!(!homes.grok_home.exists());
    assert!(!homes.cursor_hooks.exists());
}

#[test]
fn uninstalling_one_agent_keeps_the_rest_working() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    assert!(homes.configure(&["--apply"]).status.success());
    assert!(homes.claude_settings.exists());

    let output = homes.configure(&["--uninstall", "--agent", "grok"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let sidebar = homes.sidebar();
    assert!(
        sidebar_has_status_icon_rules(&sidebar) && !sidebar.contains("state_icon"),
        "shared quota rows were lost: {sidebar}"
    );
    assert!(!sidebar.contains("grok ="), "grok survived: {sidebar}");
    assert!(
        homes.claude_settings.exists(),
        "removing Grok tore out the Claude statusLine"
    );
    assert!(
        homes.cursor_hooks.exists(),
        "removing Grok tore out the Cursor collector hooks"
    );
}

#[test]
fn uninstall_without_an_agent_still_removes_everything() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    assert!(homes.configure(&["--apply"]).status.success());
    assert!(!homes.sidebar().is_empty());

    assert!(homes.configure(&["--uninstall"]).status.success());
    let sidebar = homes.sidebar();
    assert!(
        !sidebar.contains("rows_by_agent"),
        "a managed row survived a full uninstall: {sidebar}"
    );
}

#[test]
fn a_partial_uninstall_can_be_repeated_and_then_completed() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    assert!(homes.configure(&["--apply"]).status.success());

    for _ in 0..2 {
        assert!(homes
            .configure(&["--uninstall", "--agent", "grok,agy"])
            .status
            .success());
        let sidebar = homes.sidebar();
        assert!(!sidebar.contains("grok ="));
        assert!(!sidebar.contains("agy ="));
        assert!(
            sidebar.contains("$quota_icon") && homes.claude_settings.exists(),
            "claude install was torn out: {sidebar}"
        );
    }

    assert!(homes.configure(&["--uninstall"]).status.success());
    assert!(!homes.sidebar().contains("rows_by_agent"));
}

#[test]
fn an_installer_can_narrow_the_selection_through_the_environment() {
    // Herdr plugin actions run a fixed command line, so install.sh has no way
    // to pass --agent; it sets this variable instead.
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let output =
        homes.configure_with_env(&["--apply"], &[("HERDR_AGENT_QUOTA_AGENTS", "codex,grok")]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let sidebar = homes.sidebar();
    assert!(sidebar_has_status_icon_rules(&sidebar), "{sidebar}");
    assert!(!sidebar.contains("state_icon"), "{sidebar}");
    assert!(!sidebar.contains("rows_by_agent"), "{sidebar}");
    assert!(!sidebar.contains("claude ="), "{sidebar}");
    assert!(!homes.claude_settings.exists());
    assert!(!homes.agy_settings.exists());
    assert!(!homes.cursor_hooks.exists());
}

#[test]
fn cursor_collector_hooks_preserve_herdr_session_start() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    fs::create_dir_all(homes.cursor_hooks.parent().unwrap()).unwrap();
    fs::write(
        &homes.cursor_hooks,
        r#"{
  "version": 1,
  "hooks": {
    "sessionStart": [{ "command": "bash '/tmp/herdr-agent-state.sh' session" }]
  }
}"#,
    )
    .unwrap();
    assert!(homes
        .configure(&["--apply", "--agent", "cursor"])
        .status
        .success());
    let hooks = fs::read_to_string(&homes.cursor_hooks).unwrap();
    assert!(hooks.contains("herdr-agent-state.sh"));
    assert!(hooks.contains("herdr-agent-usage-hooks.sh"));
    assert!(hooks.contains("afterAgentResponse"));
    assert!(hooks.contains("preCompact"));
    let script = homes.state.join("herdr-agent-usage-hooks.sh");
    let leftover = homes
        .cursor_hooks
        .parent()
        .unwrap()
        .join("herdr-agent-usage-hooks.sh");
    assert!(!leftover.exists(), "{leftover:?}");
    let script_text = fs::read_to_string(&script).unwrap();
    assert!(script_text.contains("cursor-hooks"));
    assert!(
        hooks.contains(homes.state.to_str().unwrap()),
        "wrapper must run from plugin state, not ~/.cursor: {hooks}"
    );

    assert!(homes
        .configure(&["--uninstall", "--agent", "cursor"])
        .status
        .success());
    let hooks = fs::read_to_string(&homes.cursor_hooks).unwrap();
    assert!(hooks.contains("herdr-agent-state.sh"));
    assert!(!hooks.contains("herdr-agent-usage-hooks.sh"));
    assert!(!script.exists());
}

#[test]
fn cursor_hooks_command_writes_a_session_mailbox() {
    let state = tempdir().unwrap();
    let mut child = isolated_plugin_command()
        .arg("cursor-hooks")
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"conversation_id":"50b33403-da5a-40f4-bb9e-5fc3566f91a4","model":"composer-2.5","input_tokens":20000,"cache_read_tokens":15000,"cache_write_tokens":0}"#,
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    let mailbox = state
        .path()
        .join("cursor-hooks/50b33403-da5a-40f4-bb9e-5fc3566f91a4.json");
    let observation: serde_json::Value =
        serde_json::from_slice(&fs::read(mailbox).unwrap()).unwrap();
    assert_eq!(observation["input_tokens"], 20000);
    assert_eq!(observation["cache_read_tokens"], 15000);
}

fn stub_missing_omp_integration(state: &Path) {
    fs::create_dir_all(state).unwrap();
    let herdr = state.join("herdr-absent");
    fs::write(
        &herdr,
        r#"#!/bin/sh
if [ "$1 $2" = "integration status" ]; then
  printf '%s\n' 'omp: not installed (/home/u/.omp/agent/extensions/herdr-agent-state.ts)'
  exit 0
fi
if [ "$1 $2 $3" = "integration install omp" ]; then
  printf '%s\n' 'omp extension directory not found at /home/u/.omp/agent/extensions. install omp first' >&2
  exit 1
fi
exit 0
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&herdr).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&herdr, permissions).unwrap();
}

/// A stubbed Herdr that reports omp as missing, records an install, and
/// answers the inventory call. `OMP_AGENT_DIR` names the directory an
/// installed omp would own, so one stub serves both machine states.
fn stub_omp_integration_machine(root: &Path) -> (PathBuf, PathBuf) {
    let executable = root.join("herdr-omp");
    let log = root.join("omp-install.log");
    fs::write(
        &executable,
        format!(
            r#"#!/bin/sh
case "$1 $2" in
  "integration status")
    printf '%s\n' "omp: not installed ($OMP_AGENT_DIR/extensions/herdr-agent-state.ts)"
    exit 0
    ;;
  "integration install")
    printf '%s\n' "$1 $2 $3" >> '{}'
    exit 0
    ;;
  "agent list")
    printf '%s\n' '{{"result":{{"agents":[]}}}}'
    exit 0
    ;;
esac
exit 0
"#,
            log.display()
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&executable).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&executable, permissions).unwrap();
    (executable, log)
}

/// `configure --apply` is a one-shot repair: a machine that installed omp
/// after this plugin skipped Herdr's omp integration once and never ran that
/// path again, so every omp pane afterwards was detected without a session and
/// showed no quota. Startup runs after every server restart, which is where
/// that skip is retried — and a machine without omp must stay silent.
#[test]
fn startup_repairs_the_omp_integration_once_omp_exists() {
    let root = tempdir().unwrap();
    let herdr = stub_omp_integration_machine(root.path());
    let run = |state: &Path, agent_dir: &Path| {
        fs::create_dir_all(state).unwrap();
        let mut command = isolated_plugin_command();
        command
            .args(["startup", "--provider", "all"])
            .env("HERDR_PLUGIN_STATE_DIR", state)
            .env("HERDR_PLUGIN_CONFIG_DIR", state)
            .env("HERDR_BIN_PATH", &herdr.0)
            .env("OMP_AGENT_DIR", agent_dir)
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path().join(".config"))
            .env("XDG_DATA_HOME", root.path().join(".local/share"))
            .env("CODEX_BIN_PATH", root.path().join("absent"))
            .env("GROK_AUTH_FILE", root.path().join("absent"))
            .env("DEVIN_CREDENTIALS_FILE", root.path().join("absent"))
            .env("MUSE_AUTH_PATH", root.path().join("absent"))
            .env("CURSOR_AUTH_FILE", root.path().join("absent"))
            .env("CURSOR_STATE_DB", root.path().join("absent"))
            .env_remove("HERDR_AGENT_QUOTA_AGENTS")
            .env("HERDR_AGENT_QUOTA_AGENT_ORDER", "default")
            .output()
            .unwrap()
    };

    let agent = root.path().join(".omp/agent");
    fs::create_dir_all(&agent).unwrap();
    let repaired = run(&root.path().join("state"), &agent);
    assert!(
        repaired.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&repaired.stderr)
    );
    let stdout = String::from_utf8_lossy(&repaired.stdout);
    assert!(
        stdout.contains("Installed Herdr's omp integration"),
        "{stdout}"
    );
    let installs = fs::read_to_string(&herdr.1).unwrap_or_default();
    assert!(
        installs.contains("integration install omp"),
        "startup did not install omp: {installs}"
    );

    fs::remove_file(&herdr.1).unwrap();
    let bare = run(&root.path().join("bare-state"), &root.path().join("no-omp"));
    assert!(bare.status.success());
    assert!(
        String::from_utf8_lossy(&bare.stdout).trim().is_empty(),
        "a machine without omp must stay quiet: {}",
        String::from_utf8_lossy(&bare.stdout)
    );
    assert!(
        !herdr.1.exists(),
        "startup installed omp without omp present"
    );
}

/// The Herdr configure action has no `--agent` flag, so a list saved before
/// Muse is what `is_full` sees. Without the upgrade that list is partial,
/// and a machine without omp dies before any sidebar row is written.
#[test]
fn a_saved_pre_muse_full_list_still_configures_when_omp_is_absent() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    stub_missing_omp_integration(&homes.state);
    let config = root.path().join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("agents"),
        "claude,codex,grok,agy,opencode,pi,omp,devin\n",
    )
    .unwrap();

    let output = homes.configure_with_env(
        &["--apply"],
        &[
            ("HERDR_PLUGIN_CONFIG_DIR", config.to_str().unwrap()),
            ("HERDR_AGENT_QUOTA_AGENTS", ""),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stderr: {stderr}\nstdout: {stdout}"
    );
    assert!(
        stdout.contains("Skipped omp"),
        "omp should be skipped on a full selection: {stdout}"
    );
    let sidebar = homes.sidebar();
    assert!(
        sidebar_has_status_icon_rules(&sidebar) && !sidebar.contains("state_icon"),
        "a once-complete list must still write shared quota rows: {sidebar}"
    );
    assert!(
        sidebar_has_agy_session_topic(&sidebar),
        "Agy keeps a topic-cell override and nothing else per agent: {sidebar}"
    );
    assert!(homes.claude_settings.exists(), "{sidebar}");
}

#[test]
fn an_explicit_pre_muse_subset_still_fails_when_omp_is_absent() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    stub_missing_omp_integration(&homes.state);
    let config = root.path().join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("agents"),
        "only,claude,codex,grok,agy,opencode,pi,omp,devin\n",
    )
    .unwrap();

    let output = homes.configure_with_env(
        &["--apply"],
        &[
            ("HERDR_PLUGIN_CONFIG_DIR", config.to_str().unwrap()),
            ("HERDR_AGENT_QUOTA_AGENTS", ""),
        ],
    );
    assert!(
        !output.status.success(),
        "an explicit omp subset must fail loudly when omp is absent"
    );
    let detail = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        detail.contains("omp extension directory not found"),
        "{detail}"
    );
    assert!(
        !homes.sidebar().contains("muse ="),
        "a failed configure must not write Muse rows: {}",
        homes.sidebar()
    );
}

#[test]
fn an_unusable_environment_selection_still_installs_everything() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    assert!(homes
        .configure_with_env(&["--apply"], &[("HERDR_AGENT_QUOTA_AGENTS", "nonsense")])
        .status
        .success());
    let sidebar = homes.sidebar();
    assert!(sidebar_has_status_icon_rules(&sidebar), "{sidebar}");
    assert!(!sidebar.contains("state_icon"), "{sidebar}");
    assert!(
        sidebar_has_agy_session_topic(&sidebar),
        "Agy keeps a topic-cell override and nothing else per agent: {sidebar}"
    );
    assert!(homes.claude_settings.exists());
    assert!(homes.agy_settings.exists());
    assert!(homes.cursor_hooks.exists());
}

fn style_row(harness: Harness) -> String {
    format!("{} =", AgentSelection::harness_name(harness))
}

#[test]
fn stacked_sidebar_layout_is_persisted_across_a_repair() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let output = homes.configure(&["--apply", "--sidebar-layout", "stacked"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        sidebar_is_stacked(&homes.sidebar()),
        "first apply was not stacked: {}",
        homes.sidebar()
    );

    assert!(homes.configure(&["--apply"]).status.success());
    assert!(
        sidebar_is_stacked(&homes.sidebar()),
        "repair dropped stacked: {}",
        homes.sidebar()
    );

    assert!(homes
        .configure(&["--apply", "--sidebar-layout", "packed"])
        .status
        .success());
    assert!(
        sidebar_is_packed(&homes.sidebar()),
        "explicit packed did not switch: {}",
        homes.sidebar()
    );
}

#[test]
fn pane_titles_default_on_and_persist_off_across_repair() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());

    assert!(homes.configure(&["--apply"]).status.success());
    assert!(sidebar_has_token(
        &homes.sidebar(),
        "terminal_title_stripped"
    ));
    assert!(sidebar_has_agy_session_topic(&homes.sidebar()));
    assert!(homes
        .configure(&["--apply", "--pane-titles", "off"])
        .status
        .success());
    assert!(!sidebar_has_token(
        &homes.sidebar(),
        "terminal_title_stripped"
    ));
    assert!(
        !homes.sidebar().contains("rows_by_agent"),
        "turning pane titles off drops the Agy topic override: {}",
        homes.sidebar()
    );
    assert!(homes.configure(&["--apply"]).status.success());
    assert!(!sidebar_has_token(
        &homes.sidebar(),
        "terminal_title_stripped"
    ));
    assert!(homes
        .configure(&["--apply", "--pane-titles", "on"])
        .status
        .success());
    assert!(sidebar_has_token(
        &homes.sidebar(),
        "terminal_title_stripped"
    ));
}

#[test]
fn sidebar_pacing_is_opt_in_and_persisted_across_a_repair() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());

    assert!(homes.configure(&["--apply"]).status.success());
    assert_eq!(
        fs::read_to_string(homes.state.join("sidebar-pacing")).unwrap(),
        "off"
    );

    assert!(homes
        .configure(&["--apply", "--sidebar-pacing", "on"])
        .status
        .success());
    assert_eq!(
        fs::read_to_string(homes.state.join("sidebar-pacing")).unwrap(),
        "on"
    );

    assert!(homes.configure(&["--apply"]).status.success());
    assert_eq!(
        fs::read_to_string(homes.state.join("sidebar-pacing")).unwrap(),
        "on"
    );
}

#[test]
fn statusline_pace_is_opt_out_and_persisted_across_a_repair() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let config = root.path().join("plugin-config");
    fs::create_dir_all(&config).unwrap();
    let config_str = config.to_str().unwrap();

    let output = homes.configure_with_env(&["--apply"], &[("HERDR_PLUGIN_CONFIG_DIR", config_str)]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(config.join("statusline-pace")).unwrap(),
        "on"
    );
    assert_eq!(
        fs::read_to_string(homes.state.join("statusline-pace")).unwrap(),
        "on"
    );

    let output = homes.configure_with_env(
        &["--apply", "--statusline-pace", "off"],
        &[("HERDR_PLUGIN_CONFIG_DIR", config_str)],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(config.join("statusline-pace")).unwrap(),
        "off"
    );
    assert_eq!(
        fs::read_to_string(homes.state.join("statusline-pace")).unwrap(),
        "off"
    );

    let output = homes.configure_with_env(&["--apply"], &[("HERDR_PLUGIN_CONFIG_DIR", config_str)]);
    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(config.join("statusline-pace")).unwrap(),
        "off"
    );
    assert_eq!(
        fs::read_to_string(homes.state.join("statusline-pace")).unwrap(),
        "off"
    );
}

#[test]
fn sidebar_pacing_can_be_selected_through_the_installer_environment() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let output =
        homes.configure_with_env(&["--apply"], &[("HERDR_AGENT_QUOTA_SIDEBAR_PACING", "on")]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(homes.state.join("sidebar-pacing")).unwrap(),
        "on"
    );
}

#[test]
fn an_installer_can_select_stacked_layout_through_the_environment() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let output = homes.configure_with_env(
        &["--apply"],
        &[("HERDR_AGENT_QUOTA_SIDEBAR_LAYOUT", "stacked")],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(sidebar_is_stacked(&homes.sidebar()), "{}", homes.sidebar());
}

#[test]
fn flush_row_gap_is_persisted_across_a_repair() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let output = homes.configure(&["--apply", "--row-gap", "0"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(homes.sidebar().contains("row_gap = 0 # herdr-agent-usage"));

    assert!(homes.configure(&["--apply"]).status.success());
    assert!(
        homes.sidebar().contains("row_gap = 0 # herdr-agent-usage"),
        "repair dropped flush gap: {}",
        homes.sidebar()
    );

    assert!(homes
        .configure(&["--apply", "--row-gap", "1"])
        .status
        .success());
    assert!(homes.sidebar().contains("row_gap = 0 # herdr-agent-usage"));
    assert!(!homes.sidebar().contains("row_gap = 1"));
}

#[test]
fn an_installer_can_select_flush_gap_through_the_plugin_config_dir() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let config_dir = root.path().join("plugin-config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("row-gap"), "0\n").unwrap();
    fs::write(config_dir.join("sidebar-layout"), "stacked\n").unwrap();
    let output = homes.configure_with_env(
        &["--apply"],
        &[("HERDR_PLUGIN_CONFIG_DIR", config_dir.to_str().unwrap())],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let sidebar = homes.sidebar();
    assert!(sidebar_is_stacked(&sidebar), "{sidebar}");
    assert!(
        sidebar.contains("row_gap = 0 # herdr-agent-usage"),
        "{sidebar}"
    );
}

#[test]
fn gauges_sidebar_layout_is_persisted_across_a_repair() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let output = homes.configure(&["--apply", "--sidebar-layout", "gauges"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        sidebar_is_gauges(&homes.sidebar()),
        "first apply was not gauges: {}",
        homes.sidebar()
    );

    assert!(homes.configure(&["--apply"]).status.success());
    assert!(
        sidebar_is_gauges(&homes.sidebar()),
        "repair dropped gauges: {}",
        homes.sidebar()
    );

    assert!(homes
        .configure(&["--apply", "--sidebar-layout", "packed"])
        .status
        .success());
    assert!(
        sidebar_is_packed(&homes.sidebar()),
        "explicit packed did not switch: {}",
        homes.sidebar()
    );
}

#[test]
fn an_installer_can_select_gauges_layout_through_the_environment() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let output = homes.configure_with_env(
        &["--apply"],
        &[("HERDR_AGENT_QUOTA_SIDEBAR_LAYOUT", "gauges")],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(sidebar_is_gauges(&homes.sidebar()), "{}", homes.sidebar());
}

#[test]
fn an_installer_can_select_gauges_layout_through_the_plugin_config_dir() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let config_dir = root.path().join("plugin-config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("sidebar-layout"), "gauges\n").unwrap();
    let output = homes.configure_with_env(
        &["--apply"],
        &[("HERDR_PLUGIN_CONFIG_DIR", config_dir.to_str().unwrap())],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(sidebar_is_gauges(&homes.sidebar()), "{}", homes.sidebar());
}

/// A gauges install is only reversible if uninstall recognises the rows it
/// wrote; otherwise it falls back to stripping tokens and the user never gets
/// their own file back.
#[test]
fn a_full_uninstall_of_a_gauges_install_restores_the_original_config() {
    let root = tempdir().unwrap();
    let homes = AgentHomes::new(root.path());
    let terminal_config = root.path().join(".config/ghostty/config");
    fs::create_dir_all(terminal_config.parent().unwrap()).unwrap();
    fs::write(&terminal_config, "# my terminal\n").unwrap();
    let font_dir = if cfg!(target_os = "macos") {
        root.path().join("Library/Fonts")
    } else {
        root.path().join(".local/share/fonts")
    };
    let original = concat!(
        "# hand-written\n",
        "[ui]\nagent_panel_sort = \"spaces\"\n\n",
        "[ui.sidebar.agents]\n",
        "row_gap = 2\n",
        "rows = [\n    [\"state_icon\", \"machine\"],\n    [\"agent\"],\n]\n",
    );
    fs::create_dir_all(homes.herdr_config.parent().unwrap()).unwrap();
    fs::write(&homes.herdr_config, original).unwrap();

    assert!(homes
        .configure(&["--apply", "--sidebar-layout", "gauges"])
        .status
        .success());
    assert!(sidebar_is_gauges(&homes.sidebar()), "{}", homes.sidebar());
    assert!(fs::read_to_string(&terminal_config)
        .unwrap()
        .contains("# BEGIN herdr-agent-usage font"));
    assert!(fs::read_dir(&font_dir).unwrap().next().is_some());

    assert!(homes.configure(&["--uninstall"]).status.success());
    assert_eq!(homes.sidebar(), original);
    assert_eq!(
        fs::read_to_string(&terminal_config).unwrap(),
        "# my terminal\n"
    );
    assert!(fs::read_dir(&font_dir).unwrap().next().is_none());
}

fn sidebar_is_gauges(sidebar: &str) -> bool {
    // Default fields omit cache/TTL; gauges is identified by severity-split
    // context tokens and windows that do not share a packed row.
    !quota_tokens_share_a_row(sidebar, "$quota_context", "$quota_week_inline_normal")
        && !quota_tokens_share_a_row(sidebar, "$quota_5h_normal", "$quota_week_normal")
        && !tab_shares_row_with_provider_model(sidebar)
        && sidebar_has_token(sidebar, "$quota_provider_model")
        && !sidebar_has_token(sidebar, "$quota_provider")
        && sidebar_has_token(sidebar, "$quota_model")
        && sidebar_has_token(sidebar, "$quota_nest_gap")
        && sidebar_has_token(sidebar, "$quota_share_week_normal")
        && sidebar.contains("$quota_context_normal")
        && sidebar.contains("$quota_week_normal")
}

fn sidebar_is_packed(sidebar: &str) -> bool {
    quota_tokens_share_a_row(sidebar, "$quota_5h_normal", "$quota_week_normal")
        && sidebar_has_token(sidebar, "$quota_provider_model")
        && !tab_shares_row_with_provider_model(sidebar)
        && !sidebar.contains("$quota_context_normal")
}

fn sidebar_is_stacked(sidebar: &str) -> bool {
    !quota_tokens_share_a_row(sidebar, "$quota_context", "$quota_week_inline_normal")
        && !quota_tokens_share_a_row(sidebar, "$quota_5h_normal", "$quota_week_normal")
        && !quota_tokens_share_a_row(sidebar, "$quota_provider", "$quota_model")
        && !tab_shares_row_with_provider_model(sidebar)
        && sidebar_has_token(sidebar, "$quota_provider")
        && sidebar_has_token(sidebar, "$quota_model")
        && !sidebar_has_token(sidebar, "$quota_provider_model")
        && !sidebar.contains("$quota_context_normal")
        && sidebar.contains("$quota_week_normal")
}

fn sidebar_has_token(sidebar: &str, token: &str) -> bool {
    let document = sidebar.parse::<toml_edit::DocumentMut>().unwrap();
    let Some(rows) = document["ui"]["sidebar"]["agents"]["rows"].as_array() else {
        return false;
    };
    let present = rows.iter().any(|row| row_contains_token(row, token));
    present
}

/// Pane titles stay on the shared rows. Agy is the one per-agent copy, and
/// its topic cell is the conversation summary.
fn sidebar_has_agy_session_topic(sidebar: &str) -> bool {
    let document = sidebar.parse::<toml_edit::DocumentMut>().unwrap();
    let Some(by_agent) = document["ui"]["sidebar"]["agents"]["rows_by_agent"].as_table() else {
        return false;
    };
    if by_agent.len() != 1 || !by_agent.contains_key("agy") {
        return false;
    }
    let Some(rows) = by_agent["agy"].as_array() else {
        return false;
    };
    rows.iter()
        .any(|row| row_contains_token(row, "$quota_topic"))
        && !rows
            .iter()
            .any(|row| row_contains_token(row, "terminal_title_stripped"))
}

fn tab_shares_row_with_provider_model(sidebar: &str) -> bool {
    let document = sidebar.parse::<toml_edit::DocumentMut>().unwrap();
    let Some(rows) = document["ui"]["sidebar"]["agents"]["rows"].as_array() else {
        return false;
    };
    let shares = rows.iter().any(|row| {
        let Some(items) = row.as_array() else {
            return false;
        };
        items
            .iter()
            .any(|item| configured_token(item) == Some("tab"))
            && items
                .iter()
                .any(|item| configured_token(item) == Some("$quota_provider_model"))
    });
    shares
}

fn quota_tokens_share_a_row(sidebar: &str, left: &str, right: &str) -> bool {
    let document = sidebar.parse::<toml_edit::DocumentMut>().unwrap();
    let Some(rows) = document["ui"]["sidebar"]["agents"]["rows"].as_array() else {
        return false;
    };
    let shares = rows
        .iter()
        .any(|row| row_contains_token(row, left) && row_contains_token(row, right));
    shares
}

fn pi_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pi")
        .join(name)
}

fn install_pi_store(
    state: &Path,
    auth_fixture: &str,
    session_fixture: &str,
    session_id: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    let agent = state.join("pi-agent");
    let sessions = state.join("pi-sessions");
    let project = sessions.join("project");
    fs::create_dir_all(&agent).unwrap();
    fs::create_dir_all(&project).unwrap();
    fs::copy(pi_fixture(auth_fixture), agent.join("auth.json")).unwrap();
    let session = project.join(format!("2026-08-29T00-00-00-000Z_{session_id}.jsonl"));
    fs::copy(pi_fixture(session_fixture), &session).unwrap();
    (agent, sessions, session)
}

fn write_pi_models_store(agent: &Path, provider: &str, model: &str, context_window: u64) {
    fs::write(
        agent.join("models-store.json"),
        serde_json::json!({
            provider: {
                "models": [{"id": model, "contextWindow": context_window}]
            }
        })
        .to_string(),
    )
    .unwrap();
}

fn write_codex_auth(state: &Path, account_id: &str) -> PathBuf {
    let home = state.join("codex-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("auth.json"),
        serde_json::json!({"tokens": {"account_id": account_id}}).to_string(),
    )
    .unwrap();
    home
}

fn pi_inventory(session: &Path, tokens: &str) -> String {
    serde_json::json!({
        "result": {"agents": [
            {
                "agent": "pi",
                "pane_id": "w1:p9",
                "agent_status": "working",
                "agent_session": {
                    "agent": "pi",
                    "kind": "path",
                    "source": "herdr:pi",
                    "value": session
                },
                "tokens": serde_json::from_str::<serde_json::Value>(tokens).unwrap()
            },
            {"agent": "pi", "pane_id": "w1:p10", "agent_status": "idle"}
        ]}
    })
    .to_string()
}

fn pi_working_event() -> &'static str {
    r#"{"event":"pane_agent_status_changed","data":{"pane_id":"w1:p9","agent":"pi","status":"working"}}"#
}

fn run_pi_event(
    state: &Path,
    herdr: &Path,
    codex: &Path,
    codex_home: &Path,
    pi_agent: &Path,
    pi_sessions: &Path,
) -> std::process::Output {
    pin_compact_layout(state);
    isolated_plugin_command()
        .arg("event")
        .env("HERDR_PLUGIN_STATE_DIR", state)
        .env("HERDR_BIN_PATH", herdr)
        .env("CODEX_BIN_PATH", codex)
        .env("CODEX_HOME", codex_home)
        .env_remove("CODEX_AUTH_FILE")
        .env("PI_CODING_AGENT_DIR", pi_agent)
        .env("PI_CODING_AGENT_SESSION_DIR", pi_sessions)
        .env("GROK_HOME", state.join("missing-grok-home"))
        .env_remove("GROK_AUTH_FILE")
        .env_remove("OPENCODE_API_KEY")
        .env("HERDR_PLUGIN_EVENT_JSON", pi_working_event())
        .output()
        .unwrap()
}

#[test]
fn pi_codex_event_uses_only_the_proved_canonical_cache_and_reads_no_pane() {
    let state = tempdir().unwrap();
    let (pi_agent, pi_sessions, session) = install_pi_store(
        state.path(),
        "auth-matching.json",
        "session-codex.jsonl",
        "session-codex",
    );
    let codex_home = write_codex_auth(state.path(), "account-same");
    let snapshot = ProviderSnapshot::new(
        Provider::Codex,
        vec![UsageWindow::new(WindowKind::Weekly, 20.0, None).unwrap()],
        CacheStore::now_unix(),
    )
    .with_account_id(Some("account-same".to_string()));
    CacheStore::new(state.path()).save(&snapshot).unwrap();

    let inventory = pi_inventory(&session, "{}");
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);
    let output = run_pi_event(
        state.path(),
        &herdr,
        &codex,
        &codex_home,
        &pi_agent,
        &pi_sessions,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        (1..=5).contains(&calls.matches("agent list").count()),
        "{calls}"
    );
    assert!(!calls.contains("pane read"), "{calls}");
    assert!(calls.contains("pane report-metadata w1:p9"), "{calls}");
    assert_no_sibling_quota_write(&calls, "w1:p10");
    assert!(
        calls.contains("--token quota_provider_model=Codex/model-b"),
        "{calls}"
    );
    assert!(
        codex_log.exists(),
        "proved Pi route did not invoke Codex collector"
    );
    assert!(state.path().join("codex-app-server.json").exists());
    assert!(!state
        .path()
        .join("opencode-go.opencode-store.json")
        .exists());
    assert!(!state.path().join("pi.json").exists());
}

#[test]
fn pi_codex_event_overlays_exact_session_context_and_cache_without_inventing_ttl() {
    let state = tempdir().unwrap();
    let (pi_agent, pi_sessions, session) = install_pi_store(
        state.path(),
        "auth-matching.json",
        "session-codex-usage.jsonl",
        "session-codex-usage",
    );
    write_pi_models_store(&pi_agent, "openai-codex", "model-b", 200);
    let codex_home = write_codex_auth(state.path(), "account-same");
    let snapshot = ProviderSnapshot::new(
        Provider::Codex,
        vec![UsageWindow::new(WindowKind::Weekly, 20.0, None).unwrap()],
        CacheStore::now_unix(),
    )
    .with_account_id(Some("account-same".to_string()));
    CacheStore::new(state.path()).save(&snapshot).unwrap();

    let inventory = pi_inventory(&session, "{}");
    let (herdr, herdr_log, codex, _) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);
    let output = run_pi_event(
        state.path(),
        &herdr,
        &codex,
        &codex_home,
        &pi_agent,
        &pi_sessions,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        calls.contains("--token quota_context=context 55%"),
        "{calls}"
    );
    assert!(calls.contains("--token quota_cache=cache 85.0%"), "{calls}");
    assert!(!calls.contains("quota_cache_ttl"), "{calls}");
    assert!(
        calls.contains("quota_week_normal=7d 80%")
            || calls.contains("quota_week_inline_normal=7d 80%"),
        "{calls}"
    );
}

#[test]
fn pi_anthropic_event_uses_the_recorded_one_hour_cache_bucket() {
    let state = tempdir().unwrap();
    let (pi_agent, pi_sessions, session) = install_pi_store(
        state.path(),
        "auth-unsupported-oauth.json",
        "session-anthropic-usage.jsonl",
        "session-anthropic-usage",
    );
    write_pi_models_store(&pi_agent, "anthropic", "model-a", 200);
    let now_millis = CacheStore::now_unix().saturating_mul(1_000).to_string();
    let session_jsonl = fs::read_to_string(&session)
        .unwrap()
        .replace("4070908801000", &now_millis)
        .replace("4070908861000", &now_millis);
    fs::write(&session, session_jsonl).unwrap();
    let codex_home = write_codex_auth(state.path(), "account-same");
    let inventory = pi_inventory(&session, plugin_quota_tokens());
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    assert!(run_pi_event(
        state.path(),
        &herdr,
        &codex,
        &codex_home,
        &pi_agent,
        &pi_sessions,
    )
    .status
    .success());

    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        calls.contains("--token quota_provider_model=Claude/model-a"),
        "{calls}"
    );
    assert!(
        calls.contains("--token quota_context=context 55%"),
        "{calls}"
    );
    assert!(calls.contains("--token quota_cache_ttl=ttl≈"), "{calls}");
    assert!(!codex_log.exists(), "unsupported OAuth invoked Codex");
}

#[test]
fn pi_payg_event_clears_stale_quota_without_invoking_a_collector() {
    let state = tempdir().unwrap();
    let (pi_agent, pi_sessions, session) = install_pi_store(
        state.path(),
        "auth-payg.json",
        "session-payg-usage.jsonl",
        "session-payg-usage",
    );
    write_pi_models_store(&pi_agent, "openai", "model-payg", 210);
    let codex_home = write_codex_auth(state.path(), "account-same");
    let inventory = pi_inventory(&session, plugin_quota_tokens());
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);
    assert!(run_pi_event(
        state.path(),
        &herdr,
        &codex,
        &codex_home,
        &pi_agent,
        &pi_sessions,
    )
    .status
    .success());

    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        (1..=5).contains(&calls.matches("agent list").count()),
        "{calls}"
    );
    assert!(!calls.contains("pane read"), "{calls}");
    assert!(calls.contains("pane report-metadata w1:p9"), "{calls}");
    assert!(
        calls.contains("--clear-token") && calls.contains("quota_5h"),
        "{calls}"
    );
    assert!(
        calls.contains("--token quota_context=context 50%"),
        "{calls}"
    );
    assert!(calls.contains("--token quota_cache=cache 80.0%"), "{calls}");
    assert!(!calls.contains("quota_cache_ttl"), "{calls}");
    assert!(!codex_log.exists(), "PAYG route invoked Codex");
}

#[test]
fn pi_indeterminate_event_removes_quota_but_keeps_current_session_diagnostics() {
    let state = tempdir().unwrap();
    let (pi_agent, pi_sessions, session) = install_pi_store(
        state.path(),
        "auth-unsupported-oauth.json",
        "session-xai-usage.jsonl",
        "session-xai-usage",
    );
    write_pi_models_store(&pi_agent, "xai", "model-x", 210);
    let codex_home = write_codex_auth(state.path(), "account-same");
    let stale = r#"{"quota_state":"?","quota_provider":"Claude","quota_provider_model":"Claude/old","quota_context":"context 99%","quota_cache":"cache 1.0%","quota_cache_ttl":"ttl≈1h","quota_5h":"5h 10%","quota_week":"7d 20%","quota_summary":"5h 10% · 7d 20%"}"#;
    let inventory = pi_inventory(&session, stale);
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);
    assert!(run_pi_event(
        state.path(),
        &herdr,
        &codex,
        &codex_home,
        &pi_agent,
        &pi_sessions,
    )
    .status
    .success());

    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        calls.contains("--token quota_provider_model=Grok/model-x"),
        "{calls}"
    );
    assert!(
        calls.contains("--token quota_context=context 50%"),
        "{calls}"
    );
    assert!(calls.contains("--token quota_cache=cache 80.0%"), "{calls}");
    assert!(calls.contains("--clear-token quota_cache_ttl"), "{calls}");
    assert!(calls.contains("--clear-token quota_5h"), "{calls}");
    assert!(calls.contains("--clear-token quota_week"), "{calls}");
    assert!(!codex_log.exists(), "indeterminate route invoked Codex");
}

#[test]
fn pi_different_account_clears_stale_quota_and_cannot_borrow_codex_cache() {
    let state = tempdir().unwrap();
    let (pi_agent, pi_sessions, session) = install_pi_store(
        state.path(),
        "auth-matching.json",
        "session-codex.jsonl",
        "session-codex",
    );
    let codex_home = write_codex_auth(state.path(), "different-account");
    let snapshot = ProviderSnapshot::new(
        Provider::Codex,
        vec![UsageWindow::new(WindowKind::Weekly, 20.0, None).unwrap()],
        CacheStore::now_unix(),
    )
    .with_account_id(Some("different-account".to_string()));
    CacheStore::new(state.path()).save(&snapshot).unwrap();

    let inventory = pi_inventory(&session, plugin_quota_tokens());
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);
    assert!(run_pi_event(
        state.path(),
        &herdr,
        &codex,
        &codex_home,
        &pi_agent,
        &pi_sessions,
    )
    .status
    .success());

    let calls = fs::read_to_string(&herdr_log).unwrap();
    assert!(
        (1..=5).contains(&calls.matches("agent list").count()),
        "{calls}"
    );
    assert!(!calls.contains("pane read"), "{calls}");
    assert!(calls.contains("pane report-metadata w1:p9"), "{calls}");
    assert!(
        calls.contains("--token quota_provider_model=Codex/model-b"),
        "{calls}"
    );
    assert!(!calls.contains("--token quota_5h_danger=10%"), "{calls}");
    assert!(!calls.contains("--token quota_week_warning=20%"), "{calls}");
    assert!(calls.contains("--clear-token quota_5h"), "{calls}");
    assert!(calls.contains("--clear-token quota_week"), "{calls}");
    assert!(!codex_log.exists(), "indeterminate route invoked Codex");
    assert!(
        !calls.contains("first turn"),
        "a written transcript is not waiting for a first turn: {calls}"
    );
}

#[test]
fn pi_model_switch_updates_identity_and_removes_unconfirmed_quota() {
    let state = tempdir().unwrap();
    let (pi_agent, pi_sessions, session) = install_pi_store(
        state.path(),
        "auth-unsupported-oauth.json",
        "session-switched-xai.jsonl",
        "session-switched-xai",
    );
    let codex_home = write_codex_auth(state.path(), "account-same");
    let inventory = pi_inventory(&session, plugin_quota_tokens());
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);
    assert!(run_pi_event(
        state.path(),
        &herdr,
        &codex,
        &codex_home,
        &pi_agent,
        &pi_sessions,
    )
    .status
    .success());

    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(
        (1..=5).contains(&calls.matches("agent list").count()),
        "{calls}"
    );
    assert!(!calls.contains("pane read"), "{calls}");
    assert!(calls.contains("pane report-metadata w1:p9"), "{calls}");
    assert_no_sibling_quota_write(&calls, "w1:p10");
    assert!(
        calls.contains("--token quota_provider_model=Grok/grok-4.6"),
        "{calls}"
    );
    assert!(!calls.contains("--token quota_5h_danger=10%"), "{calls}");
    assert!(!calls.contains("--token quota_week_warning=20%"), "{calls}");
    assert!(calls.contains("--clear-token quota_5h"), "{calls}");
    assert!(calls.contains("--clear-token quota_week"), "{calls}");
    assert!(!codex_log.exists(), "switched xAI route invoked Codex");
}

/// Someone with an OpenCode pane but no Go subscription must never cause a
/// request. The stub herdr logs every call, and the plugin has no key to send,
/// so a network attempt would show up as a failure or a hang rather than a
/// clean, silent no-op.
#[test]
fn an_opencode_pane_without_a_go_key_makes_no_request_but_shows_exact_identity() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-payg.json", "sessions.db");
    let inventory = two_opencode_inventory("ses_go", "{}");
    let (herdr, herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    let output = run_event_binary_with_xdg(
        state.path(),
        &herdr,
        &codex,
        &opencode_working_event("w1:p9"),
        &xdg,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    thread::sleep(Duration::from_millis(200));

    original_four_untouched(state.path(), &codex_log);
    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(!calls.contains("opencode.ai"), "{calls}");
    assert!(
        calls.contains("pane report-metadata w1:p9"),
        "exact OpenCode session stayed blank: {calls}"
    );
    assert!(
        calls.contains("kimi-k2.5"),
        "exact OpenCode identity was not published: {calls}"
    );
    assert!(
        !state
            .path()
            .join("opencode-go.opencode-store.json")
            .exists(),
        "a snapshot was cached without any credential"
    );
}

/// A Go key present but the session on a pay-as-you-go backend must also stay
/// quiet: resolution decides, not the presence of a credential on disk.
#[test]
fn a_payg_session_does_not_fetch_go_usage_even_with_a_key_on_disk() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-go.json", "sessions.db");
    let inventory = two_opencode_inventory("ses_payg", "{}");
    let (herdr, _herdr_log, codex, codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    assert!(run_event_binary_with_xdg(
        state.path(),
        &herdr,
        &codex,
        &opencode_working_event("w1:p9"),
        &xdg,
    )
    .status
    .success());
    thread::sleep(Duration::from_millis(200));

    original_four_untouched(state.path(), &codex_log);
    assert!(
        !state
            .path()
            .join("opencode-go.opencode-store.json")
            .exists(),
        "a pay-as-you-go session fetched Go usage"
    );
}

/// Reading a pane makes Herdr repaint it, which the user sees as the agent's
/// terminal scrolling. Only the `event` path may ever pay that cost, and only
/// for the one pane the event named. A manual or startup refresh must read
/// nothing at all, no matter how many panes are open.
#[test]
fn a_manual_refresh_reads_no_pane_at_all() {
    let state = tempdir().unwrap();
    let xdg = state.path().join("xdg-data");
    install_opencode_store(&xdg, "auth-go.json", "sessions.db");
    // A mixed inventory: original-four panes plus two OpenCode panes, so every
    // resolution branch runs in the same pass.
    let inventory = two_opencode_inventory("ses_go", "{}");
    let (herdr, herdr_log, codex, _codex_log) =
        install_logged_herdr_and_codex(state.path(), &inventory, None);

    let output = isolated_plugin_command()
        .args(["refresh", "--provider", "all"])
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .env("CODEX_BIN_PATH", &codex)
        .env("GROK_HOME", state.path().join("missing-grok-home"))
        .env("XDG_DATA_HOME", &xdg)
        .env_remove("GROK_AUTH_FILE")
        .env_remove("OPENCODE_API_KEY")
        .env("MUSE_AUTH_PATH", state.path().join("absent-muse-auth.json"))
        .env(
            "CURSOR_AUTH_FILE",
            state.path().join("absent-cursor-auth.json"),
        )
        .env(
            "CURSOR_STATE_DB",
            state.path().join("absent-cursor-state.vscdb"),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let calls = fs::read_to_string(&herdr_log).unwrap_or_default();
    assert!(
        !calls.contains("pane read"),
        "manual refresh read a pane: {calls}"
    );
    assert!(
        !calls.contains("recent"),
        "manual refresh used a repainting source: {calls}"
    );
}

#[test]
fn a_quota_less_pane_still_gets_its_brand_icon_on_refresh() {
    let state = tempdir().unwrap();
    let inventory = r#"{"result":{"agents":[{"agent":"claude","pane_id":"w1:p1","agent_status":"idle","tokens":{}}]}}"#;
    let (herdr, herdr_log, _, _) = install_logged_herdr_and_codex(state.path(), inventory, None);
    let output = isolated_plugin_command()
        .args(["refresh", "--provider", "claude"])
        .env("HERDR_PLUGIN_STATE_DIR", state.path())
        .env("HERDR_BIN_PATH", &herdr)
        .output()
        .unwrap();
    assert!(output.status.success());
    let calls = fs::read_to_string(herdr_log).unwrap_or_default();
    assert!(calls.contains("pane report-metadata w1:p1"), "{calls}");
    assert!(calls.contains("--token quota_icon="), "{calls}");
    assert!(!calls.contains("pane read"), "{calls}");
}
