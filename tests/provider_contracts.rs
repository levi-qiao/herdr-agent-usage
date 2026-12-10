use herdr_agent_quota::model::{BillingTarget, ResetAt, WindowKind};
use herdr_agent_quota::presentation::MetadataTokens;
use herdr_agent_quota::providers::{agy, claude, codex, cursor, devin, grok, kilo, muse, omp};
use serde_json::Value;

fn fixture(value: &str) -> Value {
    serde_json::from_str(value).expect("fixture is valid JSON")
}

#[test]
fn codex_fixture_exposes_the_five_hour_and_weekly_contracts() {
    let value = fixture(include_str!("fixtures/codex/rate-limits-weekly.json"));
    let snapshot = codex::parse_rate_limits(&value, 1).unwrap();
    assert_eq!(snapshot.windows.len(), 2);
    assert_eq!(
        snapshot
            .window(WindowKind::FiveHour)
            .unwrap()
            .remaining_percent,
        80.0
    );
    assert_eq!(
        snapshot
            .window(WindowKind::Weekly)
            .unwrap()
            .remaining_percent,
        39.0
    );
    assert_eq!(
        snapshot.window(WindowKind::Weekly).unwrap().resets_at,
        Some(ResetAt::from_unix_seconds(1_787_400_000))
    );
}

#[test]
fn grok_fixture_requires_explicit_weekly_period() {
    let weekly = fixture(include_str!("fixtures/grok/credits-weekly.json"));
    assert_eq!(
        grok::parse_billing_response(&weekly, 1)
            .unwrap()
            .window(WindowKind::Weekly)
            .unwrap()
            .remaining_percent,
        57.5
    );
    // A monthly pool is shown as 30d. The one thing it must never do is
    // occupy the weekly window, which would understate the credits' lifetime.
    let monthly = fixture(include_str!("fixtures/grok/credits-monthly.json"));
    let monthly = grok::parse_billing_response(&monthly, 1).unwrap();
    assert!(monthly.window(WindowKind::Weekly).is_none());
    assert_eq!(
        monthly
            .window(WindowKind::Monthly)
            .unwrap()
            .remaining_percent,
        57.5
    );
    let omitted = fixture(include_str!("fixtures/grok/credits-omitted-percent.json"));
    assert_eq!(
        grok::parse_billing_response(&omitted, 1)
            .unwrap()
            .window(WindowKind::Weekly)
            .unwrap()
            .remaining_percent,
        100.0
    );
}

#[test]
fn claude_fixture_contains_both_subscription_windows() {
    let value = fixture(include_str!("fixtures/claude/statusline-both.json"));
    let snapshot = claude::parse_statusline(&value, 1).unwrap();
    assert_eq!(snapshot.windows.len(), 2);
    assert_eq!(
        snapshot
            .window(WindowKind::FiveHour)
            .unwrap()
            .remaining_percent,
        42.0
    );
    assert_eq!(
        snapshot.window(WindowKind::Weekly).unwrap().resets_at,
        Some(ResetAt::from_unix_seconds(1_913_630_400))
    );
}

#[test]
fn agy_fixture_shows_gemini_and_claude_without_a_model_name() {
    let value = fixture(include_str!("fixtures/agy/statusline-both.json"));
    let snapshot = agy::parse_statusline(&value, 1).unwrap();
    let labels: Vec<&str> = snapshot
        .windows
        .iter()
        .map(|window| window.display_label())
        .collect();
    assert_eq!(labels, ["g5h", "g7d", "c5h", "c7d"]);
    assert!(
        (snapshot
            .window(WindowKind::FiveHour)
            .unwrap()
            .remaining_percent
            - 99.69)
            .abs()
            < 1e-9
    );
}

/// Recorded from a live `omp usage --json --redact` (omp 18.0.11) against a
/// real credential pool: a SuperGrok login, a ChatGPT login, a Cursor plan,
/// and Antigravity. It is the contract the omp collector reads.
fn omp_usage() -> Value {
    fixture(include_str!("fixtures/omp/usage-redacted.json"))
}

#[test]
fn omp_reports_the_supergrok_weekly_pool_and_not_its_per_product_twin() {
    let usage = omp::parse_usage(&omp_usage(), "xai-oauth", 1);
    let account = &usage.accounts[0];
    assert_eq!(account.windows.len(), 1);
    let weekly = &account.windows[0];
    assert_eq!(weekly.kind, WindowKind::Weekly);
    assert_eq!(weekly.remaining_percent, 41.0);
    assert_eq!(
        weekly.resets_at,
        Some(ResetAt::from_unix_seconds(1_788_701_555))
    );
    // Both the pool and `grokbuild` report the same duration; the unqualified
    // id is the one a sidebar row can be explained by.
    assert!(account.pin.is_some());
}

#[test]
fn omp_reports_both_codex_windows() {
    let usage = omp::parse_usage(&omp_usage(), "openai-codex", 1);
    let windows = &usage.accounts[0].windows;
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].kind, WindowKind::FiveHour);
    assert_eq!(windows[0].remaining_percent, 100.0);
    assert_eq!(windows[1].kind, WindowKind::Weekly);
    assert_eq!(windows[1].remaining_percent, 86.0);
}

/// omp owns its normalization contract. The plugin keeps the labels from its
/// capacity report instead of maintaining provider-specific period guesses.
#[test]
fn omp_windows_keep_omps_normalized_labels() {
    let antigravity = omp::parse_usage(&omp_usage(), "google-antigravity", 1);
    let daily = &antigravity.accounts[0].windows[0];
    assert_eq!(daily.kind, WindowKind::FiveHour);
    assert_eq!(daily.display_label(), "1d");
    assert_eq!(daily.duration_seconds, Some(86_400));

    let cursor = omp::parse_usage(&omp_usage(), "cursor", 1);
    let monthly = &cursor.accounts[0].windows[0];
    assert_eq!(monthly.kind, WindowKind::Monthly);
    assert_eq!(monthly.display_label(), "Monthly");
    assert_eq!(monthly.remaining_percent, 0.0);
}

#[test]
fn omp_daily_is_rendered_as_1d_instead_of_being_dropped_or_renamed() {
    let usage = omp::parse_usage(&omp_usage(), "google-antigravity", 1);
    let snapshot = omp::snapshot(
        &BillingTarget::omp(std::path::Path::new(".omp/agent"), "google-antigravity"),
        &usage.accounts[0],
    );
    let tokens = MetadataTokens::from_snapshot(&snapshot, 1_788_220_000);
    assert!(tokens.quota_5h.starts_with("1d 100%"), "{tokens:?}");
    assert_eq!(tokens.quota_week, "");
}

/// A provider nobody is signed in to reads as unknown, never as empty quota.
#[test]
fn omp_reports_nothing_for_an_absent_provider() {
    let usage = omp::parse_usage(&omp_usage(), "anthropic", 1);
    assert!(usage.accounts.is_empty());
    assert!(!usage.has_api_key);
}

/// Recorded from a live Devin CLI Connect RPC `GetUserStatus` call. The
/// response carries remaining percentages; the collector flips them to used.
#[test]
fn devin_fixture_flips_remaining_to_used_for_daily_and_weekly() {
    let value = fixture(include_str!("fixtures/devin/getuserstatus-pro.json"));
    let snapshot = devin::parse_user_status(&value, 1).expect("snapshot");
    assert_eq!(snapshot.windows.len(), 2);
    assert_eq!(snapshot.model, None);

    let daily = snapshot.window(WindowKind::FiveHour).expect("daily window");
    // 99 remaining → 1 used
    assert_eq!(daily.used_percent, 1.0);
    assert_eq!(daily.remaining_percent, 99.0);
    assert_eq!(daily.display_label(), "1d");
    assert_eq!(
        daily.resets_at.map(|reset| reset.unix_seconds()),
        Some(1_788_508_800)
    );

    let weekly = snapshot.window(WindowKind::Weekly).expect("weekly window");
    // 34 remaining → 66 used
    assert_eq!(weekly.used_percent, 66.0);
    assert_eq!(weekly.remaining_percent, 34.0);
    assert_eq!(
        weekly.resets_at.map(|reset| reset.unix_seconds()),
        Some(1_788_681_600)
    );
}

/// Recorded from a live Cursor `GetCurrentPeriodUsage` call. The CLI usage
/// panel uses `totalPercentUsed` for Included when present, and
/// `apiPercentUsed` for the named-model bar. Cycle end is Unix milliseconds.
#[test]
fn cursor_fixture_maps_included_and_api_the_way_the_cli_panel_does() {
    let value = fixture(include_str!("fixtures/cursor/current-period-usage.json"));
    let snapshot = cursor::parse_current_period_usage(&value, 1).expect("snapshot");
    assert_eq!(snapshot.windows.len(), 3);
    let auto = snapshot.window(WindowKind::FiveHour).expect("Auto window");
    assert_eq!(auto.used_percent, 10.5);
    assert_eq!(auto.display_label(), "at");
    let api = snapshot.window(WindowKind::Weekly).expect("API window");
    assert_eq!(api.used_percent, 40.0);
    assert_eq!(api.display_label(), "api");
    let monthly = snapshot.window(WindowKind::Monthly).expect("30d window");
    assert!((monthly.used_percent - 7.165656565656565).abs() < 1e-9);
    assert_eq!(monthly.display_label(), "30d");
    assert_eq!(
        monthly.resets_at.map(|reset| reset.unix_seconds()),
        Some(1_790_950_387)
    );
}

/// Recorded from a live Muse Code `POST /muse-code/key` call, with the API key
/// and account identity removed. Only `subs_usage` is read.
#[test]
fn muse_fixture_maps_the_session_window_to_5h_and_weekly_to_7d() {
    let value = fixture(include_str!("fixtures/muse/subscription-power.json"));
    let snapshot = muse::parse_subscription(&value, 1).expect("snapshot");
    assert_eq!(snapshot.windows.len(), 2);

    let session = snapshot.window(WindowKind::FiveHour).expect("5h window");
    assert_eq!(session.used_percent, 4.0);
    assert_eq!(session.display_label(), "5h");
    assert_eq!(
        session.resets_at.map(|reset| reset.unix_seconds()),
        Some(1_789_068_250)
    );

    let weekly = snapshot.window(WindowKind::Weekly).expect("weekly window");
    assert_eq!(weekly.remaining_percent, 72.0);
    assert_eq!(
        weekly.resets_at.map(|reset| reset.unix_seconds()),
        Some(1_789_344_000)
    );
}

/// Recorded from a live `GET https://api.kilo.ai/api/trpc/kiloPass.getState`
/// for a signed-in account with no Kilo Pass: HTTP 200, and a null
/// subscription. This is the case that must degrade rather than read as a full
/// allowance.
#[test]
fn kilo_reports_nothing_for_an_account_without_a_plan() {
    let value = fixture(include_str!("fixtures/kilo/pass-state-no-plan.json"));
    // Not an error: Kilo answered that this account has nothing to meter, so the
    // outcome is an empty snapshot that clears whatever the account had.
    let snapshot = kilo::parse_pass_state(&value, 1)
        .expect("no Pass is an answer")
        .snapshot();
    assert_eq!(snapshot.windows.len(), 0);
}

/// The Kilo Pass shape: `currentPeriodUsageUsd` of the period's credits, with
/// the bonus credits granted into the same period added to the allowance. Kilo
/// publishes no 5h or 7d bucket for the Kilo Gateway, so a monthly window is
/// the whole contract — the sidebar tokens for 5h and 7d must stay empty
/// rather than borrow the monthly number.
#[test]
fn kilo_fixture_reports_one_monthly_credit_window() {
    let value = fixture(include_str!("fixtures/kilo/pass-state-subscribed.json"));
    let snapshot = kilo::parse_pass_state(&value, 1)
        .expect("an allowance")
        .snapshot();
    assert_eq!(snapshot.windows.len(), 1);

    let monthly = snapshot.window(WindowKind::Monthly).expect("30d window");
    // 6.18 of 30.00 — 20 base credits plus the 10 bonus credits.
    assert!((monthly.used_percent - 20.6).abs() < 1e-9);
    assert!((monthly.remaining_percent - 79.4).abs() < 1e-9);
    assert_eq!(monthly.display_label(), "30d");
    assert_eq!(
        monthly.resets_at,
        ResetAt::parse("2026-10-11T10:09:35.000Z")
    );

    assert!(snapshot.window(WindowKind::FiveHour).is_none());
    assert!(snapshot.window(WindowKind::Weekly).is_none());

    let tokens = MetadataTokens::from_snapshot(&snapshot, 1_788_720_000);
    assert_eq!(tokens.quota_5h, "");
    assert_eq!(tokens.quota_week, "");
    assert!(tokens.quota_month.starts_with("30d "), "{tokens:?}");
}
