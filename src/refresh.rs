use crate::cache::CacheStore;
use crate::cli::{AgentSelection, LowQuotaAlert};
use crate::herdr::{
    current_focused_pane, find_agent_icon_panes, find_agent_pane, focused_pane_in_snapshot,
    list_agent_panes, list_agent_panes_for_icons, list_agent_state, plugin_quota_present,
    publish_icon_tokens, publish_pane_tokens, publish_pane_tokens_with_scrolled_icons,
    publish_status_icons, refresh_pane_topic, vendor_stack_keys, AgentPane, AgentStatus,
    PaneQuotaUpdate, PaneTokens, PanelOrder, PayerEvidence, QuotaGroups, STACK_TOKEN,
};
use crate::model::{
    BillingTarget, CodexHome, CredentialScope, Harness, Provider, ProviderSnapshot, Resolution,
};
use crate::omp::OmpEvidence;
use crate::opencode::OpenCodePaths;
use crate::presentation::{MetadataTokens, RowStyle, SidebarShape};
use crate::providers::statusline::enrich_cache_session;
use crate::providers::{codex, cursor, devin, grok, muse, omp as omp_provider, opencode_go};
use crate::route;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

const MAX_ACTIVE_TURN_WATCH: Duration = Duration::from_secs(60 * 60);
const TURN_WATCH_LOCK: &str = "turn.lock";
const WATCH_HERDR_ENV: &str = "watch-herdr.json";

/// A detached watcher outlives the server that supplied its environment.
/// Server-owned entry points record only connection fields, never credentials.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct WatchHerdrEnvironment {
    binary: Option<std::path::PathBuf>,
    socket: Option<std::path::PathBuf>,
}

impl WatchHerdrEnvironment {
    fn current() -> Self {
        Self {
            binary: std::env::var_os("HERDR_BIN_PATH").map(Into::into),
            socket: std::env::var_os("HERDR_SOCKET_PATH").map(Into::into),
        }
    }

    fn save(&self, cache: &CacheStore) -> Result<()> {
        // A direct invocation without Herdr's environment cannot describe
        // the server and must not replace its recorded connection.
        if self.binary.is_none() || self.socket.is_none() {
            return Ok(());
        }
        if Self::load(cache).as_ref() == Some(self) {
            return Ok(());
        }
        cache.ensure()?;
        let temporary = cache
            .root()
            .join(format!(".{WATCH_HERDR_ENV}.{}.tmp", std::process::id()));
        std::fs::write(&temporary, serde_json::to_vec(self)?)?;
        std::fs::rename(temporary, cache.root().join(WATCH_HERDR_ENV))?;
        Ok(())
    }

    fn load(cache: &CacheStore) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(cache.root().join(WATCH_HERDR_ENV)).ok()?).ok()
    }
}

#[derive(Debug, Serialize)]
pub struct ProviderOutcome {
    pub provider: Provider,
    pub available: bool,
    pub from_cache: bool,
    pub error: Option<String>,
}

pub fn run(providers: &[Provider], force: bool, json: bool) -> Result<()> {
    run_internal(providers, force, json, None)
}

/// Restore the Herdr state this plugin owns, then refresh once.
///
/// Forced refresh restores the Agent view: Herdr drops a plugin-owned view
/// on disable, and enable does not run startup. Event/focus/watch must not
/// spend a socket call on every turn. A `default` order owns no view, so
/// nothing is put back.
pub fn startup(providers: &[Provider]) -> Result<()> {
    // A machine can gain omp after this plugin was configured: `configure
    // --apply` skipped Herdr's omp integration once, while omp was not there
    // yet, and never ran again. Startup is the path that runs after every
    // server restart, so it is where that one-shot skip is retried.
    crate::configure::integration::repair_omp_at_startup(&AgentSelection::from_args_or_env(&[]));
    // Handoff need not emit another idle -> working event. An existing
    // watcher adopts the saved environment; otherwise this starts one.
    run(providers, true, false)?;
    spawn_watch(false)
}

/// Refresh selected providers until their agents leave the working state.
///
/// This command is normally launched detached by `event` and is deliberately
/// quota-only: it never reads a pane. Claude/Agy statusLine hooks publish
/// observations to the local mailbox, while Codex/Grok use their normal
/// providers' fetchers. One global watcher reads Herdr's agent inventory once
/// per poll and refreshes every selected provider that is working. Each
/// provider has its own non-blocking refresh lease, so slow I/O never stalls a
/// statusLine hook or another provider. The existing provider-level debounce
/// remains the lower bound for network requests, except when a cached window
/// has already expired — that reading is no longer live, so the next pass
/// fetches it even if the pane itself is idle.
pub fn watch(providers: &[Provider], interval_seconds: Option<u64>, defer: bool) -> Result<()> {
    let cache = CacheStore::from_env()?;
    let interval_seconds = interval_seconds
        .map(CacheStore::validate_watch_interval_seconds)
        .transpose()?
        .unwrap_or_else(|| cache.watch_interval_seconds());
    if !cache.root().is_dir() {
        return Ok(());
    }
    let Some(_lock) = cache.try_lock_named(TURN_WATCH_LOCK)? else {
        return Ok(());
    };

    let started = Instant::now();
    let started_at = SystemTime::now();
    let started_millis = CacheStore::now_millis();
    let interval = Duration::from_secs(interval_seconds);
    // The mailbox generation this process has already decided about. The
    // sleep publishes only a later write. Seeding from the current mtime,
    // rather than zero, keeps the first tick from publishing the same rows
    // the pass below is about to publish.
    let mut mailbox_stamp = statusline_mailbox_stamp(&cache);
    if defer {
        wait_for_watch_tick(
            &cache,
            interval,
            started_at,
            started_millis,
            &mut mailbox_stamp,
        );
    }
    let mut previous_active = event_json()
        .as_ref()
        .and_then(find_pane_id)
        .map(str::to_string)
        .into_iter()
        .collect::<Vec<_>>();
    let mut settling = BTreeMap::new();
    loop {
        if !cache.root().is_dir() || cache.turn_watchers_stopped_after(started_millis)? {
            break;
        }
        let server = WatchHerdrEnvironment::load(&cache);
        let server_changed = server
            .as_ref()
            .is_some_and(|server| *server != WatchHerdrEnvironment::current());
        if server_changed || watch_binary_is_newer(started_at, current_exe_modified()) {
            drop(_lock);
            return reexec_watch(server.as_ref(), interval_seconds);
        }
        // A transient Herdr failure should not terminate a live watcher; the
        // one-hour cap below still prevents an orphaned process. The next
        // poll retries the single inventory call.
        let Ok(mut state) = list_agent_state() else {
            if started.elapsed() >= MAX_ACTIVE_TURN_WATCH {
                break;
            }
            wait_for_watch_tick(
                &cache,
                interval,
                started_at,
                started_millis,
                &mut mailbox_stamp,
            );
            continue;
        };
        let enabled = AgentSelection::from_args_or_env(&[]);
        state.panes.retain(|pane| enabled.contains(&pane.harness));
        let active = state
            .working_pane_ids
            .iter()
            .filter(|id| {
                state
                    .panes
                    .iter()
                    .any(|pane| pane.pane_id == **id && pane_in_watch_scope(pane, providers))
            })
            .cloned()
            .collect::<Vec<_>>();
        let now = CacheStore::now_unix();
        let affected = watch_pass_ids(
            &cache,
            &state.panes,
            providers,
            &active,
            &previous_active,
            &mut settling,
            now,
        );
        // Fold plugin unseen-state into pane.status before any publish so a
        // same-tab idle inventory cannot paint white over a completion the
        // user has not focused yet.
        apply_icon_attention(&mut state.panes, &cache, None, true, false)?;
        let icon_dirty = state
            .panes
            .iter()
            .filter(|pane| pane.icon_needs_update())
            .map(|pane| pane.pane_id.clone())
            .collect::<Vec<_>>();
        let _ = refresh_working_panes(&cache, &state.panes, &affected, &icon_dirty);
        let stale_icons = state.panes.iter().any(has_stale_done_icon);
        if active.is_empty()
            && settling.is_empty()
            && !stale_icons
            && cache.icon_attention().unseen.is_empty()
        {
            break;
        }
        previous_active = active;
        if started.elapsed() >= MAX_ACTIVE_TURN_WATCH && cache.icon_attention().unseen.is_empty() {
            break;
        }
        wait_for_watch_tick(
            &cache,
            interval,
            started_at,
            started_millis,
            &mut mailbox_stamp,
        );
    }
    Ok(())
}

/// Include a settled pane in one pass after debounce expires, even while a
/// different provider keeps working. Returning the final ids before retiring
/// them is what prevents the completion reading from being dropped.
fn watch_targets(
    active: &[String],
    previous: &[String],
    settling: &mut BTreeMap<String, u64>,
    now: u64,
) -> Vec<String> {
    for id in previous {
        if !active.contains(id) {
            settling.entry(id.clone()).or_insert(now);
        }
    }
    settling.retain(|id, _| !active.contains(id));
    let mut affected = active.to_vec();
    affected.extend(settling.keys().cloned());
    settling.retain(|_, finished| now.saturating_sub(*finished) < 60);
    affected
}

fn pane_in_watch_scope(pane: &AgentPane, providers: &[Provider]) -> bool {
    covers_every_collector(providers)
        || pane
            .harness
            .billing()
            .is_some_and(|provider| providers.contains(&provider))
}

/// Working and settling panes, plus idle panes the cache has left behind.
///
/// An idle pane is only ever republished by a pass it is named in, so a pane
/// that never starts a turn shows whatever it last published. Including those
/// pane ids in an already-running watch pass rewrites the sidebar without
/// waiting for that pane to start a turn, and without starting a second
/// watcher while everything is idle.
fn watch_pass_ids(
    cache: &CacheStore,
    panes: &[AgentPane],
    providers: &[Provider],
    active: &[String],
    previous: &[String],
    settling: &mut BTreeMap<String, u64>,
    now: u64,
) -> Vec<String> {
    let mut affected = watch_targets(active, previous, settling, now);
    // Reading the row style costs the config file, so a pass with no idle
    // candidate at all must not pay for it.
    let mut style = None;
    for pane in panes {
        if !pane_in_watch_scope(pane, providers) || affected.contains(&pane.pane_id) {
            continue;
        }
        let row = *style.get_or_insert_with(|| publish_row(cache));
        if cached_quota_is_stale(cache, pane, now, row) {
            affected.push(pane.pane_id.clone());
        }
    }
    affected
}

/// True when what this pane is showing is no longer what the cache says.
///
/// Two separate readings are stale, and neither implies the other:
///
/// - the window the pane shows has reset, so the number on it is not a live
///   reading whatever the cache holds; and
/// - the cache has moved on while nothing woke this pane to republish it.
///   Claude's statusLine hook only writes the observation mailbox, so an idle
///   pane whose session gained a fresh window has no other way back in.
///
/// A pane whose expired window was already omitted is the case the second
/// reading misses: the rendered rows agree with an empty cache, and only the
/// first pulls it in for the fetch that replaces them.
///
/// This decides membership only. It loads the snapshot the next publish would
/// render and publishes nothing. Claude and Agy render the statusLine mailbox:
/// the refresh copy lags that file until a pass copies it, so comparing the
/// copy hides a session that the hook has already recorded.
fn cached_quota_is_stale(cache: &CacheStore, pane: &AgentPane, now: u64, row: RowStyle) -> bool {
    let Resolution::Subscription(target) = route::resolve(pane) else {
        return false;
    };
    let Some(snapshot) = snapshot_for_quota_staleness(cache, &target) else {
        return false;
    };
    let session_id = pane.session.as_ref().and_then(|session| session.id());
    if snapshot.displayed_quota_has_expired(session_id, now) {
        return true;
    }
    let values = MetadataTokens::from_snapshot_for_pane_with_row(&snapshot, now, session_id, row);
    crate::herdr::quota_rows_have_drifted(&pane.tokens, &values, row.shape)
}

/// The quota a pane would show on the next publish.
///
/// Claude and Agy render the newer of the statusLine mailbox and the refresh
/// copy, the same snapshot a publish uses. Every other target has one file.
fn snapshot_for_quota_staleness(
    cache: &CacheStore,
    target: &BillingTarget,
) -> Option<ProviderSnapshot> {
    if let Some(provider) = target.original_provider() {
        if matches!(provider, Provider::Claude | Provider::Agy) {
            return provider_snapshot_for_display(cache, provider)
                .ok()
                .flatten();
        }
    }
    cache.load_target(target).ok().flatten()
}

/// Snapshot a publish should render for this provider.
///
/// The statusLine hook writes the mailbox and not the refresh copy. An icon
/// or layout pass that rendered the older copy would blank a pane the hook
/// had already filled. A copy that is as new as the mailbox wins, because
/// that save is what carries the migrated and enriched fields.
fn provider_snapshot_for_display(
    cache: &CacheStore,
    provider: Provider,
) -> Result<Option<ProviderSnapshot>> {
    let saved = cache.load(provider)?;
    if !matches!(provider, Provider::Claude | Provider::Agy) {
        return Ok(saved);
    }
    let Some(mailbox) = statusline_mailbox_snapshot(cache, provider) else {
        return Ok(saved);
    };
    match saved {
        Some(saved) if mailbox.fetched_at_unix <= saved.fetched_at_unix => Ok(Some(saved)),
        _ => Ok(Some(mailbox)),
    }
}

fn statusline_mailbox_snapshot(cache: &CacheStore, provider: Provider) -> Option<ProviderSnapshot> {
    if !matches!(provider, Provider::Claude | Provider::Agy) {
        return None;
    }
    cache
        .load_statusline_observation(provider)
        .ok()
        .flatten()
        .map(|observation| observation.snapshot)
}

/// Claude and Agy mtimes, so a rewrite of either mailbox is visible even when
/// the other file is newer.
fn statusline_mailbox_stamp(cache: &CacheStore) -> (u64, u64) {
    let mtime = |provider: Provider| {
        CacheStore::file_mtime_unix(
            &cache
                .root()
                .join(format!("{}.observation.json", provider.source())),
        )
        .unwrap_or(0)
    };
    (mtime(Provider::Claude), mtime(Provider::Agy))
}

/// Publish Claude/Agy rows whose sidebar no longer matches the mailbox.
///
/// Called from the one-second sleep, and only after a mailbox file changes,
/// so an idle pane does not wait out the quota interval and a quiet minute
/// does not list agents.
fn publish_drifted_statusline_panes(cache: &CacheStore) {
    let Ok(mut panes) = list_agent_panes() else {
        return;
    };
    let enabled = AgentSelection::from_args_or_env(&[]);
    panes.retain(|pane| enabled.contains(&pane.harness));
    let row = publish_row(cache);
    let now = CacheStore::now_unix();
    let drifted = panes
        .iter()
        .filter(|pane| {
            matches!(
                pane.harness.billing(),
                Some(Provider::Claude | Provider::Agy)
            ) && cached_quota_is_stale(cache, pane, now, row)
        })
        .map(|pane| pane.pane_id.clone())
        .collect::<Vec<_>>();
    if drifted.is_empty() {
        return;
    }
    let _ = refresh_working_panes(cache, &panes, &drifted, &[]);
}

fn wait_for_watch_tick(
    cache: &CacheStore,
    interval: Duration,
    started_at: SystemTime,
    started_millis: u64,
    mailbox_stamp: &mut (u64, u64),
) {
    let deadline = Instant::now() + interval;
    while Instant::now() < deadline {
        if !cache.root().is_dir()
            || cache
                .turn_watchers_stopped_after(started_millis)
                .unwrap_or(false)
            || watch_binary_is_newer(started_at, current_exe_modified())
            || WatchHerdrEnvironment::load(cache)
                .is_some_and(|server| server != WatchHerdrEnvironment::current())
        {
            break;
        }
        let stamp = statusline_mailbox_stamp(cache);
        if stamp != *mailbox_stamp {
            *mailbox_stamp = stamp;
            publish_drifted_statusline_panes(cache);
        }
        poll_focus_once(cache);
        poll_working_icons_once(cache);
        thread::sleep(
            Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

/// Herdr 0.9 can change TUI focus without delivering a focus hook. Sample the
/// metadata-only snapshot between quota polls, and repaint only on a change.
fn poll_focus_once(cache: &CacheStore) {
    let attention = cache.icon_attention();
    if attention.working.is_empty() && attention.unseen.is_empty() {
        return;
    }
    let Ok(Some(pane_id)) = focused_pane_in_snapshot(None, None) else {
        return;
    };
    if attention.last_focused.as_deref() != Some(pane_id.as_str()) {
        let _ = paint_focus_icons(cache, Some(&pane_id));
    }
}

/// Screen-detected status can advance `state_change_seq` without a status
/// event. Repaint yellow from that seq. Inventory `focused` is not a focus
/// acknowledgement; that stays on the snapshot.
fn poll_working_icons_once(cache: &CacheStore) {
    let attention = cache.icon_attention();
    if attention.working.is_empty() && attention.seen.is_empty() {
        return;
    }
    let Ok(mut panes) = list_agent_panes_for_icons() else {
        return;
    };
    let enabled = AgentSelection::from_args_or_env(&[]);
    panes.retain(|pane| enabled.contains(&pane.harness));
    if panes.is_empty() {
        return;
    }
    if apply_icon_attention(&mut panes, cache, None, false, false).is_err() {
        return;
    }
    let dirty = panes
        .into_iter()
        .filter(|pane| pane.tokens.contains_key("quota_icon") && pane.icon_needs_update())
        .collect::<Vec<_>>();
    if dirty.is_empty() {
        return;
    }
    let _ = publish_icon_tokens(&dirty, CacheStore::now_millis());
}

/// Refresh working, settling, or expired-quota targets, then publish that
/// account reading to its siblings. Local transcript routing does not read
/// terminal output or poll unrelated subscriptions.
fn refresh_working_panes(
    cache: &CacheStore,
    panes: &[AgentPane],
    affected: &[String],
    icon_dirty: &[String],
) -> Result<()> {
    let routes = panes.iter().map(route::resolve).collect::<Vec<_>>();
    let mut targets = Vec::new();
    for (pane, resolution) in panes.iter().zip(&routes) {
        if affected.contains(&pane.pane_id) {
            if let Resolution::Subscription(target) = resolution {
                if !targets.contains(target) {
                    targets.push(*target);
                }
            }
        }
    }
    let mut selected = panes.iter().zip(routes).filter(|(pane, resolution)| {
        affected.contains(&pane.pane_id)
            || icon_dirty.contains(&pane.pane_id)
            || matches!(resolution, Resolution::Subscription(target) if targets.contains(target))
    }).map(|(pane, _)| pane.clone()).collect::<Vec<_>>();
    let mut providers = Vec::new();
    for provider in targets
        .iter()
        .filter_map(|target| target.original_provider())
    {
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    refresh_selected(cache, &providers, false, &selected)?;
    publish_resolved(cache, &mut selected, None, false, true)
}

fn run_internal(
    providers: &[Provider],
    force: bool,
    json: bool,
    topic_pane: Option<&str>,
) -> Result<()> {
    let cache = CacheStore::from_env()?;
    WatchHerdrEnvironment::current().save(&cache)?;
    if force {
        restore_quota_agent_view(&cache);
    }
    // Agent inventory is metadata-only. Reusing it for both the fetch and the
    // publish pass lets local Codex/Grok diagnostics target the exact pane
    // sessions without adding another Herdr call or reading any pane output.
    let enabled = AgentSelection::from_args_or_env(&[]);
    let panes = list_agent_panes().ok().map(|panes| {
        panes
            .into_iter()
            .filter(|pane| enabled.contains(&pane.harness))
            .collect::<Vec<_>>()
    });
    let session_panes = panes.as_deref().unwrap_or_default();
    let enabled_providers = providers.iter().copied().filter(|provider| {
        enabled.iter().any(|harness| harness.billing() == Some(*provider))
            || session_panes.iter().any(|pane| matches!(route::resolve(pane), Resolution::Subscription(target) if target.original_provider() == Some(*provider)))
    }).collect::<Vec<_>>();
    let outcomes = refresh_selected(&cache, &enabled_providers, force, session_panes)?;
    // The all-provider pass (startup and the manual refresh action) is the only
    // one that speaks for every pane, including harnesses with no legacy 1:1
    // collector. A narrower `--provider` selection publishes only its own panes.
    let mut publish_panes = if covers_every_collector(providers) {
        session_panes.to_vec()
    } else {
        panes_for_providers(session_panes, providers)
    };
    publish_resolved(&cache, &mut publish_panes, topic_pane, force, false)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&outcomes)?);
    }
    Ok(())
}

/// Herdr drops this plugin's Agent view (`plugin:<id>`) on disable. Enable
/// does not run startup, so a forced refresh is the repair that also
/// respawns the watcher. Event/focus/watch ticks stay off this path.
fn restore_quota_agent_view(cache: &CacheStore) {
    let order = crate::configure::resolved_agent_order(None, Some(cache));
    if order.owns_view() {
        crate::configure::apply_agent_order(order);
    }
}

pub fn event() -> Result<()> {
    let event = event_json();
    let Some(event) = event.as_ref() else {
        return Ok(());
    };
    let result = handle_event(event);
    if event_changes_layout(event) {
        return result.and(relayout(None));
    }
    result
}

fn event_changes_layout(event: &Value) -> bool {
    find_agent(event).is_none()
        || find_field(event, &["event", "type"]).is_some_and(|kind| kind.contains("agent_detected"))
}

fn handle_event(event: &Value) -> Result<()> {
    let Some(agent) = find_agent(event) else {
        return Ok(());
    };
    let Some(harness) = Harness::from_agent_name(agent) else {
        return Ok(());
    };
    if !AgentSelection::from_args_or_env(&[]).contains(&harness) {
        return Ok(());
    }
    let Some(pane_id) = find_pane_id(event) else {
        return Ok(());
    };

    let cache = CacheStore::from_env()?;
    let Some(mut pane) = named_pane(pane_id, harness)? else {
        return Ok(());
    };

    let status = find_status(event);
    // dsh-TUI reports `idle` to Herdr a few milliseconds before DSH appends
    // the turn's final request to the session log. Read too early and the
    // completion's tokens are missed until some later pass. Wait, bounded and
    // on file metadata only, for that turn to close.
    if harness == Harness::DeepSeek && status.is_some_and(is_settled_status) {
        if let Some(paths) = crate::dsh::DshPaths::from_env() {
            crate::dsh::wait_for_turn_end(
                &paths,
                pane.session.as_ref().and_then(|session| session.id()),
                pane_id,
                DSH_LOG_SETTLE,
            );
        }
    }
    // The event names the transition that just fired. `agent list` can lag a
    // beat behind (still `working` after completion), and trusting the list
    // would republish the yellow icon and miss `done` entirely when no second
    // event follows.
    if let Some(status) = status {
        pane.status = AgentStatus::parse(status);
    }
    // Brand icon colour mirrors the TUI state_icon: working → yellow, unseen
    // completion → teal, later focus event → white. Never call `herdr pane current`
    // here: status hooks set HERDR_PANE_ID to the *event* pane, so pane
    // current returns the finisher and would skip teal for every completion.
    // `handle_named_pane` folds the working set into status before publish.
    // Pi's and omp's exact session files carry the routing evidence, and
    // Muse/Cursor/MiMo/DeepSeek transcripts record the prompt itself. Reading
    // their panes would add a visible repaint without improving attribution or
    // the topic.
    let topic_pane = (!matches!(
        harness,
        Harness::Pi
            | Harness::Omp
            | Harness::Muse
            | Harness::Cursor
            | Harness::Mimo
            | Harness::DeepSeek
    ))
    .then_some(pane_id);
    let result = handle_named_pane(
        &cache,
        pane,
        topic_pane,
        status.is_some_and(is_working_status),
    );
    if status.is_some_and(is_working_status) {
        if let Err(error) = spawn_watch(true) {
            if result.is_ok() {
                return Err(error);
            }
        }
    }
    result
}

pub fn focus() -> Result<()> {
    // Focus is icon-only. Pane events name their target directly; workspace
    // and tab events need the focused pane from that location's layout.
    // Only a direct CLI invocation falls back to `pane current`.
    let event = event_json();
    let force_idle = match event.as_ref() {
        Some(event) => {
            if let Some(pane_id) = find_pane_id(event) {
                Some(pane_id.to_owned())
            } else {
                let workspace_id = find_field(event, &["workspace_id", "workspaceId"]);
                let tab_id = find_field(event, &["tab_id", "tabId"]);
                if workspace_id.is_some() || tab_id.is_some() {
                    focused_pane_in_snapshot(workspace_id, tab_id)?
                } else {
                    None
                }
            }
        }
        None => current_focused_pane().ok().flatten().map(|(id, _)| id),
    };
    let cache = CacheStore::from_env()?;
    paint_focus_icons(&cache, force_idle.as_deref())
}

pub fn layout() -> Result<()> {
    let event = event_json();
    let seed = event
        .as_ref()
        .and_then(|event| find_field(event, &["workspace_id", "workspaceId"]))
        .map(str::to_owned);
    relayout(seed)
}

fn relayout(seed: Option<String>) -> Result<()> {
    let enabled = AgentSelection::from_args_or_env(&[]);
    // Grouping reads the whole inventory: a pane of a harness this plugin
    // does not publish is still drawn between two others and splits them.
    let mut panes = list_agent_panes()?;
    let mut stale = stale_layout_workspaces(&panes, crate::herdr::panel_order());
    stale.extend(seed);
    panes.retain(|pane| enabled.contains(&pane.harness) && stale.contains(&pane.workspace_id));
    if panes.is_empty() {
        return Ok(());
    }
    let cache = CacheStore::from_env()?;
    publish_resolved(&cache, &mut panes, None, false, false)
}

fn stale_layout_workspaces(panes: &[AgentPane], order: PanelOrder) -> BTreeSet<String> {
    let groups = QuotaGroups::new_with_dedup(
        panes,
        order,
        crate::herdr::quota_dedup(),
        &PayerEvidence::from_cache(),
    );
    // The tabs view sorts by tab position, which a close, move, or new tab
    // shifts without changing any group. Headroom-keyed stacks move only with
    // quota, so the quota view never needs this check.
    let positions = (order == PanelOrder::Tabs).then(|| vendor_stack_keys(panes, &[], order));
    let mut headers = BTreeMap::<&str, usize>::new();
    for pane in panes {
        if pane
            .tokens
            .get("quota_group")
            .is_some_and(|label| !label.trim().is_empty())
        {
            *headers.entry(pane.workspace_id.as_str()).or_default() += 1;
        }
    }
    panes
        .iter()
        .filter(|pane| {
            let misnested = pane_misnested(pane, &groups);
            let misheaded = !pane.workspace_id.is_empty()
                && plugin_quota_present(&pane.tokens)
                && headers.get(pane.workspace_id.as_str()) != Some(&1);
            let misplaced = positions.as_ref().is_some_and(|stack| {
                pane.tokens
                    .get(STACK_TOKEN)
                    .is_some_and(|published| stack.get(&pane.pane_id) != Some(published))
            });
            misnested || misheaded || misplaced
        })
        .map(|pane| pane.workspace_id.clone())
        .collect()
}

/// Fold plugin working/unseen state into each pane's status so icon colour
/// matches the TUI ring, not server `agent_status`.
///
/// Herdr's CLI list marks same-tab completions `idle` (server seen). The TUI
/// ring stays teal until that pane's surface is acknowledged. We persist the
/// same unseen set across event/watch/focus so a watch pass cannot paint
/// white over a completion the user has not focused.
fn apply_icon_attention(
    panes: &mut [AgentPane],
    cache: &CacheStore,
    force_seen: Option<&str>,
    prune_to_live: bool,
    working_event: bool,
) -> Result<()> {
    let _lock = cache.lock_icon_attention()?;
    let hydrate = !cache.icon_attention_exists();
    let mut attention = cache.icon_attention();
    let previous_focused = attention.last_focused.clone();
    if prune_to_live {
        let live: BTreeSet<String> = panes.iter().map(|pane| pane.pane_id.clone()).collect();
        attention.working.retain(|id| live.contains(id));
        attention.unseen.retain(|id| live.contains(id));
        attention.seen.retain(|id| live.contains(id));
        attention.seen_seq.retain(|id, _| live.contains(id));
    }
    if hydrate {
        for pane in panes.iter() {
            if !pane.focused && tokens_show_done_icon(&pane.tokens) {
                attention.unseen.insert(pane.pane_id.clone());
            }
        }
    }
    if force_seen.is_none() && attention.last_focused.is_none() {
        attention.last_focused = panes
            .iter()
            .find(|pane| pane.focused)
            .map(|pane| pane.pane_id.clone());
    }
    for pane in panes.iter_mut() {
        if working_event && pane.focused {
            attention.last_focused = Some(pane.pane_id.clone());
        }
        let acknowledge = force_seen.is_some_and(|target| {
            pane.pane_id == target || previous_focused.as_deref() == Some(pane.pane_id.as_str())
        });
        if acknowledge {
            let green_on_screen =
                attention.unseen.contains(&pane.pane_id) || tokens_show_done_icon(&pane.tokens);
            if force_seen == Some(pane.pane_id.as_str()) {
                pane.focused = true;
            }
            // A focus hook acknowledges the colour the user actually saw.
            // Herdr's inventory can still report `working` after the pane
            // completed; letting that stale status win would recreate an
            // unseen completion on the next idle watch pass.
            if green_on_screen {
                attention.unseen.remove(&pane.pane_id);
                note_seen(&mut attention, pane);
                attention.working.remove(&pane.pane_id);
                pane.status = AgentStatus::Idle;
                continue;
            }
            if !pane.status.is_working() {
                attention.unseen.remove(&pane.pane_id);
                note_seen(&mut attention, pane);
            }
        }
        if pane.status.is_working() {
            // The same `state_change_seq` after an acknowledgement is the
            // working streak the user already saw. A newer seq is a new turn,
            // including a Codex screen-detection change that never arrived as
            // a status event. Missing seqs stay on the old "event only" rule.
            let acknowledged = attention.seen_seq.get(&pane.pane_id).copied();
            let same_streak = match acknowledged {
                Some(seq) => pane.state_change_seq <= seq,
                None => pane.state_change_seq == 0,
            };
            let stale = !working_event && attention.seen.contains(&pane.pane_id) && same_streak;
            if stale {
                pane.status = AgentStatus::Idle;
                continue;
            }
            attention.working.insert(pane.pane_id.clone());
            attention.unseen.remove(&pane.pane_id);
            forget_seen(&mut attention, &pane.pane_id);
            continue;
        }
        if !matches!(pane.status, AgentStatus::Idle | AgentStatus::Done) {
            continue;
        }
        let was_working = attention.working.remove(&pane.pane_id)
            || (!attention.seen.contains(&pane.pane_id) && tokens_show_working_icon(&pane.tokens));
        if was_working {
            forget_seen(&mut attention, &pane.pane_id);
            attention.unseen.insert(pane.pane_id.clone());
        } else if pane.status == AgentStatus::Done && !attention.seen.contains(&pane.pane_id) {
            attention.unseen.insert(pane.pane_id.clone());
        }
        if acknowledge {
            attention.unseen.remove(&pane.pane_id);
            note_seen(&mut attention, pane);
        }
        pane.status = if attention.unseen.contains(&pane.pane_id) {
            AgentStatus::Done
        } else {
            AgentStatus::Idle
        };
    }
    if let Some(pane_id) = force_seen {
        attention.last_focused = Some(pane_id.to_owned());
    }
    attention
        .seen_seq
        .retain(|id, _| attention.seen.contains(id));
    cache.set_icon_attention(&attention)
}

fn note_seen(attention: &mut crate::cache::IconAttention, pane: &AgentPane) {
    attention.seen.insert(pane.pane_id.clone());
    attention
        .seen_seq
        .insert(pane.pane_id.clone(), pane.state_change_seq);
}

fn forget_seen(attention: &mut crate::cache::IconAttention, pane_id: &str) {
    attention.seen.remove(pane_id);
    attention.seen_seq.remove(pane_id);
}

fn paint_focus_icons(cache: &CacheStore, force_idle_id: Option<&str>) -> Result<()> {
    let Some(pane_id) = force_idle_id else {
        return Ok(());
    };
    let enabled = AgentSelection::from_args_or_env(&[]);
    let previous = cache.icon_attention().last_focused;
    let mut ids = vec![pane_id];
    if let Some(previous) = previous.as_deref() {
        ids.push(previous);
    }
    let mut panes = find_agent_icon_panes(&ids)?;
    panes.retain(|pane| enabled.contains(&pane.harness));
    apply_icon_attention(&mut panes, cache, Some(pane_id), false, false)?;
    publish_icon_tokens(&panes, CacheStore::now_millis())
}

/// Teal left on a focused pane — needs a clear pass.
fn has_stale_done_icon(pane: &AgentPane) -> bool {
    pane.focused && tokens_show_done_icon(&pane.tokens)
}

fn tokens_show_done_icon(tokens: &BTreeMap<String, String>) -> bool {
    tokens.contains_key("quota_icon_done")
        || tokens
            .get("quota_icon")
            .is_some_and(|value| value.contains(crate::icons::DONE_TAG))
}

fn tokens_show_working_icon(tokens: &BTreeMap<String, String>) -> bool {
    tokens.contains_key("quota_icon_working")
        || tokens
            .get("quota_icon")
            .is_some_and(|value| value.contains(crate::icons::WORKING_TAG))
}

/// The single pane an entry point is allowed to act on.
///
/// It must still be in the one inventory read and still be running the harness
/// that named it; a stale or mismatched pane id yields nothing, so the caller
/// fetches nothing and writes no metadata to any sibling pane.
fn named_pane(pane_id: &str, harness: Harness) -> Result<Option<AgentPane>> {
    Ok(find_agent_pane(pane_id)?.filter(|pane| pane.harness == harness))
}

fn handle_named_pane(
    cache: &CacheStore,
    pane: AgentPane,
    topic_pane: Option<&str>,
    working_event: bool,
) -> Result<()> {
    if !AgentSelection::from_args_or_env(&[]).contains(&pane.harness) {
        return Ok(());
    }
    WatchHerdrEnvironment::current().save(cache)?;
    let mut panes = vec![pane];
    apply_icon_attention(&mut panes, cache, None, false, working_event)?;
    if topic_pane == Some(panes[0].pane_id.as_str()) {
        refresh_pane_topic(&mut panes[0]);
    }
    let resolved = route::resolve_with_identity(&panes[0]);
    // A cross-harness route may reuse an original collector only after its
    // credential scope is proved. Pi's account-id match is the first such
    // route; its path-shaped session is deliberately not passed to Codex as a
    // thread id.
    if let Resolution::Subscription(target) = &resolved.resolution {
        if let Some(provider) = target.original_provider() {
            refresh_selected(cache, &[provider], false, &panes)?;
        }
    }
    let row = publish_row(cache);
    // The sibling pass below reads this same inventory. Take it first so the
    // home snapshot is written with every visible session, before the
    // debounce marker makes a later pass keep the short list.
    let inventory = panes_for_vendor_rows(&panes);
    let home_sessions = codex_home_sessions(&inventory);
    let tokens = resolved_pane_tokens(
        cache,
        &mut panes[0],
        resolved,
        CacheStore::now_unix(),
        row,
        false,
        &home_sessions,
    )?
    .unwrap_or(PaneTokens {
        pane_id: panes[0].pane_id.clone(),
        quota: PaneQuotaUpdate::Preserve,
        identity: None,
        context: None,
        show_account_quota: true,
    });
    let mut tokens = vec![tokens];
    // Event and focus see one pane, not the whole inventory, which is exactly
    // what the alert needs: the entry is keyed by provider, and a provider
    // with no pane in the pass keeps whatever state it had. Warning here is
    // what makes the alert land at the end of the turn that spent the quota
    // rather than at the next poll.
    notify_low_quota(cache, &tokens);
    let inventory = overlay_live_panes(inventory, &panes);
    sync_vendor_row_siblings(cache, row, &mut tokens, &mut panes, &inventory)?;
    // Completion colour must land even if this pane is scrolled: the scroll
    // guard exists to protect reading transcript, not to leave a stale glyph.
    publish_status_icons(&panes, &tokens, CacheStore::now_millis(), row)
}

/// True when an OpenCode pane has no session evidence yet, so its backend
/// cannot be named.
fn needs_console_fallback(pane: &AgentPane, identity: Option<&crate::herdr::PaneIdentity>) -> bool {
    pane.harness == Harness::OpenCode
        && identity.is_none()
        && pane
            .session
            .as_ref()
            .and_then(|session| session.id())
            .is_none()
}

/// The account meters for an OpenCode pane whose session has not appeared yet.
///
/// The console login is install-wide, so this is not a guess about which
/// backend the pane will use; the first resolved session replaces or clears it.
fn console_fallback_quota(
    cache: &CacheStore,
    now: u64,
    row: RowStyle,
    force: bool,
) -> Result<Option<PaneQuotaUpdate>> {
    let target = BillingTarget::opencode_go();
    refresh_scoped_target(cache, &target, force);
    let snapshot = cache.load(target.billing)?;
    let usable = load_usable_snapshot(cache, target.billing)?;
    Ok(tokens_for_loaded_snapshot(
        target.billing,
        snapshot.as_ref(),
        usable.as_ref(),
        now,
        None,
        row,
    )
    .map(|values| PaneQuotaUpdate::Replace(Box::new(values))))
}

/// Why an omp or Pi pane has no quota to publish.
///
/// Both harnesses read the provider, the account pin, and the context window
/// from the session Herdr points at, so without a readable one the pane cannot
/// be attributed at all. That is a state the user cannot see: the row renders
/// as a bare brand icon, which is the least obvious way for a correct install
/// to look broken. The reason names the missing step instead.
///
/// Both sentences lead with the step that clears them, because the sidebar
/// truncates the row: an action at the end of a sentence is an action the user
/// never reads.
///
/// Herdr reports a transcript when the session starts, before the agent writes
/// the file, so a path with nothing on disk yet is the ordinary "first turn has
/// not happened yet" case; no path at all means Herdr never learned the
/// session, which an installed integration plus a pane restart — or, on a
/// machine that installed omp later, the startup repair — fixes.
///
/// A transcript that is already written and still could not be attributed is
/// neither: a stray path, a shape this build does not parse, or a login that
/// cannot be proved to pay for the pane. No turn clears those, so the pane
/// keeps its earlier silence rather than naming a step that would not help.
fn unattributed_session_reason(pane: &AgentPane) -> Option<String> {
    let id = match pane.harness {
        Harness::Omp => "omp",
        Harness::Pi => "pi",
        _ => return None,
    };
    let Some(path) = pane
        .session
        .as_ref()
        .and_then(crate::herdr::AgentSession::path)
    else {
        return Some(format!("restart pane: no {id} session"));
    };
    if !transcript_unwritten(path) {
        return None;
    }
    // Herdr reports the transcript when the session starts, before the agent
    // writes it, so this sentence clears itself on the first turn.
    Some(format!("first turn writes the {id} session"))
}

/// Whether Herdr named a transcript the agent has not written to yet.
///
/// Absent, or created and still empty, is the honest "no turn has happened"
/// signal both harnesses produce at session start. Anything else — a file this
/// build could not attribute, or a path whose state cannot even be read — is a
/// different problem, and the pane is not told that a turn would fix it.
fn transcript_unwritten(path: &str) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.len() == 0,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// The layout the user chose, and the meter size their sidebar affords,
/// resolved once per refresh: the layout from the state-dir cache the publish
/// hooks can see, the width from Herdr's own config.
fn sidebar_shape(cache: &CacheStore) -> SidebarShape {
    SidebarShape::new(
        cache.sidebar_layout().unwrap_or_default(),
        crate::configure::herdr::sidebar_width(),
    )
}

/// The row style every pane in one pass is rendered with.
fn publish_row(cache: &CacheStore) -> RowStyle {
    RowStyle {
        fields: cache.fields().unwrap_or_default(),
        pacing: cache.sidebar_pacing().unwrap_or_default(),
        ..RowStyle::new(
            cache.percent_style().unwrap_or_default(),
            sidebar_shape(cache),
        )
    }
}

/// Muse last prompt, Cursor/Grok generated session titles, and MiMo's
/// `session.title` are the same evidence other harnesses read off the screen,
/// so they are also that pane's topic. Codex keeps a screen topic and stores
/// the thread preview separately.
fn apply_session_summary(pane: &mut AgentPane, summary: &str) {
    pane.session_summary = summary.to_string();
    if matches!(
        pane.harness,
        Harness::Muse
            | Harness::Cursor
            | Harness::Grok
            | Harness::Mimo
            | Harness::Agy
            | Harness::DeepSeek
    ) {
        pane.topic = summary.to_string();
    }
}

/// Session ids of the visible Codex panes on each non-canonical home.
///
/// One home's snapshot serves every pane on it and `thread/list` is capped,
/// so its refresh names all of them, as the canonical collector does.
type HomeSessions = BTreeMap<std::path::PathBuf, Vec<String>>;

fn codex_home_sessions(panes: &[AgentPane]) -> HomeSessions {
    let mut sessions = HomeSessions::new();
    for pane in panes.iter().filter(|pane| pane.harness == Harness::Codex) {
        let CodexHome::Other(home) = &pane.codex_home else {
            continue;
        };
        let ids = sessions.entry(home.clone()).or_default();
        if let Some(id) = pane.session.as_ref().and_then(|session| session.id()) {
            if !ids.iter().any(|known| known == id) {
                ids.push(id.to_string());
            }
        }
    }
    sessions
}

#[allow(clippy::too_many_arguments)]
fn resolved_pane_tokens(
    cache: &CacheStore,
    pane: &mut AgentPane,
    resolved: route::ResolvedPane,
    now: u64,
    row: RowStyle,
    force: bool,
    home_sessions: &HomeSessions,
) -> Result<Option<PaneTokens>> {
    let route::ResolvedPane {
        resolution,
        identity,
        context,
        session_summary,
        omp,
    } = resolved;
    if let Some(summary) = session_summary.as_deref().filter(|s| !s.trim().is_empty()) {
        apply_session_summary(pane, summary);
    }
    let mut quota = match resolution {
        Resolution::Subscription(target)
            if target.credential_scope == CredentialScope::OMP_STORE =>
        {
            omp_quota(cache, &target, omp.as_ref(), now, row, force)
        }
        Resolution::Subscription(target)
            if target.credential_scope == CredentialScope::CODEX_HOME =>
        {
            codex_home_quota(cache, &target, pane, now, row, force, home_sessions)?
        }
        Resolution::Subscription(target) => {
            if let Some(provider) = target.original_provider() {
                let snapshot = provider_snapshot_for_display(cache, provider)?;
                let (account_id, mtime) = current_account_gate(provider);
                let usable = snapshot
                    .as_ref()
                    .filter(|snapshot| snapshot.usable_for_account(account_id.as_deref(), mtime));
                if let Some(snapshot) = usable {
                    if let Some(session_id) = pane.session.as_ref().and_then(|session| session.id())
                    {
                        if let Some(summary) = snapshot.session_summaries.get(session_id) {
                            apply_session_summary(pane, summary);
                        }
                    }
                }
                tokens_for_loaded_snapshot(
                    provider,
                    snapshot.as_ref(),
                    usable,
                    now,
                    pane.session.as_ref().and_then(|session| session.id()),
                    row,
                )
                .map(|values| PaneQuotaUpdate::Replace(Box::new(values)))
            } else {
                // Not one of the original four, so it is never fetched by the
                // provider list: this pane resolved to it, so this pane pays
                // for at most one debounced request.
                refresh_scoped_target(cache, &target, force);
                let snapshot = cache.load(target.billing)?;
                let usable = load_usable_snapshot(cache, target.billing)?;
                tokens_for_loaded_snapshot(
                    target.billing,
                    snapshot.as_ref(),
                    usable.as_ref(),
                    now,
                    pane.session.as_ref().and_then(|session| session.id()),
                    row,
                )
                .map(|values| PaneQuotaUpdate::Replace(Box::new(values)))
            }
        }
        Resolution::NoSubscription if plugin_quota_present(&pane.tokens) || identity.is_some() => {
            Some(PaneQuotaUpdate::Clear)
        }
        Resolution::NoSubscription => None,
        // A pane with nothing to publish says what is missing instead of
        // rendering an icon with no rows: an omp or Pi pane whose transcript
        // is not there yet, or one whose agent was started before Herdr's
        // integration for it existed and so was never given a session.
        // The login of this Codex process could not be read. Neither its
        // own nor the plugin's quota is proved, so the pane keeps its rows.
        Resolution::Indeterminate
            if pane.harness == Harness::Codex && pane.codex_home == CodexHome::Unknown =>
        {
            None
        }
        Resolution::Indeterminate => {
            // An OpenCode pane that has not started a session cannot name its
            // backend yet. With a console login on disk the account meters are
            // unambiguous, so they stand in until the first session resolves; a
            // session on another backend then clears them through the arms above.
            if needs_console_fallback(pane, identity.as_ref())
                && crate::opencode::console_login_present()
            {
                console_fallback_quota(cache, now, row, force)?
            } else if let Some(reason) = unattributed_session_reason(pane) {
                Some(PaneQuotaUpdate::Replace(Box::new(
                    MetadataTokens::unavailable_for_harness(pane.harness, reason),
                )))
            } else if plugin_quota_present(&pane.tokens) || identity.is_some() {
                Some(PaneQuotaUpdate::Clear)
            } else {
                None
            }
        }
    };
    if quota.is_none() && (identity.is_some() || context.is_some()) {
        quota = Some(PaneQuotaUpdate::Preserve);
    }
    Ok(quota.map(|quota| PaneTokens {
        pane_id: pane.pane_id.clone(),
        quota,
        identity,
        context,
        show_account_quota: true,
    }))
}

/// Quota for a Codex pane whose process runs with another `CODEX_HOME`.
///
/// One app-server request per debounce window per home, cached apart from the
/// canonical Codex snapshot and accepted only for that home's current login.
fn codex_home_quota(
    cache: &CacheStore,
    target: &BillingTarget,
    pane: &AgentPane,
    now: u64,
    row: RowStyle,
    force: bool,
    home_sessions: &HomeSessions,
) -> Result<Option<PaneQuotaUpdate>> {
    let CodexHome::Other(home) = &pane.codex_home else {
        return Ok(None);
    };
    if BillingTarget::codex_home(home) != *target {
        return Ok(None);
    }
    let auth = home.join("auth.json");
    let account = codex::account_id_from_auth(&auth);
    let mtime = CacheStore::file_mtime_unix(&auth);
    let session_id = pane.session.as_ref().and_then(|session| session.id());
    let mut snapshot = cache.load_target(target)?;
    let debounced = cache.should_debounce_target(target, now, 60)?;
    if !debounce_reuses_snapshot(
        force,
        debounced,
        snapshot.as_ref(),
        account.as_deref(),
        mtime,
        now,
    ) {
        let mut session_ids = home_sessions.get(home).cloned().unwrap_or_default();
        if let Some(id) = session_id.filter(|id| !session_ids.iter().any(|known| known == id)) {
            session_ids.push(id.to_string());
        }
        if let Some(fresh) = refresh_codex_home(cache, target, home, &session_ids, now) {
            snapshot = Some(fresh);
        }
    }
    let usable = snapshot
        .as_ref()
        .filter(|snapshot| snapshot.usable_for_account(account.as_deref(), mtime));
    Ok(tokens_for_loaded_snapshot(
        Provider::Codex,
        snapshot.as_ref(),
        usable,
        now,
        session_id,
        row,
    )
    .map(|values| PaneQuotaUpdate::Replace(Box::new(values))))
}

/// A failed request keeps the last snapshot; the marker is written first so
/// it is not retried on every event.
fn refresh_codex_home(
    cache: &CacheStore,
    target: &BillingTarget,
    home: &std::path::Path,
    session_ids: &[String],
    now: u64,
) -> Option<ProviderSnapshot> {
    let _lease = cache.try_lock_target_refresh(target).ok()??;
    cache.mark_refresh_target(target, now).ok()?;
    let snapshot = codex::fetch_for_sessions_in_home(home, session_ids).ok()?;
    cache.save_target(target, &snapshot).ok()?;
    Some(snapshot)
}

/// Quota for an omp pane, from omp's own usage layer.
///
/// One `omp usage --json` per debounce window, for the one provider the pane
/// is actually talking to — never a fan-out over omp's whole credential pool.
/// Without an account to attribute the numbers to, the pane shows unavailable
/// quota rather than retaining numbers from an unconfirmed account.
fn omp_quota(
    cache: &CacheStore,
    target: &BillingTarget,
    evidence: Option<&OmpEvidence>,
    now: u64,
    row: RowStyle,
    force: bool,
) -> Option<PaneQuotaUpdate> {
    let evidence = evidence?;
    omp_quota_with_refresh(cache, target, evidence, now, row, force, refresh_omp_target)
}

fn omp_quota_with_refresh(
    cache: &CacheStore,
    target: &BillingTarget,
    evidence: &OmpEvidence,
    now: u64,
    row: RowStyle,
    force: bool,
    refresh: impl FnOnce(&CacheStore, &BillingTarget, &OmpEvidence, u64) -> OmpUsage,
) -> Option<PaneQuotaUpdate> {
    let pin = evidence.account_pin.as_deref();
    let report = cache.load_omp_usage(target);
    let legacy = cache.load_target(target).ok().flatten();
    let cached = report
        .as_ref()
        .and_then(|usage| omp_provider::select_account(usage, pin))
        .map(|account| omp_provider::snapshot(target, account))
        .or_else(|| {
            if report.is_some() {
                return None;
            }
            legacy
                .as_ref()
                .filter(|snapshot| snapshot.usable_for_account(pin, None))
                .cloned()
        });
    let unavailable = || {
        let reason = report
            .as_ref()
            .and_then(|usage| omp_pool_reason(usage, evidence, now))
            .unwrap_or_else(|| "quota account is not confirmed".to_string());
        Some(PaneQuotaUpdate::Replace(Box::new(
            MetadataTokens::unavailable(target.billing, reason),
        )))
    };
    let debounced = cache
        .should_debounce_target(target, now, 60)
        .unwrap_or(false);
    if debounce_reuses_snapshot(force, debounced, cached.as_ref(), pin, None, now) {
        return cached
            .as_ref()
            .and_then(|snapshot| {
                tokens_for_provider(Some(snapshot), now, None, row)
                    .map(|values| PaneQuotaUpdate::Replace(Box::new(values)))
            })
            .or_else(unavailable);
    }
    match refresh(cache, target, evidence, now) {
        OmpUsage::Account(snapshot) => tokens_for_provider(Some(&snapshot), now, None, row)
            .map(|values| PaneQuotaUpdate::Replace(Box::new(values))),
        // omp holds an API key for this provider and no subscription account
        // at all, so any subscription numbers still on the pane belong to a
        // login that is not paying for it.
        OmpUsage::PayAsYouGo => Some(PaneQuotaUpdate::Clear),
        OmpUsage::Pool(summary) => Some(PaneQuotaUpdate::Replace(Box::new(
            MetadataTokens::unavailable(target.billing, summary),
        ))),
        OmpUsage::Unavailable if cached.is_none() => Some(PaneQuotaUpdate::Replace(Box::new(
            MetadataTokens::unavailable(target.billing, "omp reported no quota data"),
        ))),
        OmpUsage::Unavailable | OmpUsage::Unknown => cached
            .as_ref()
            .and_then(|snapshot| {
                tokens_for_provider(Some(snapshot), now, None, row)
                    .map(|values| PaneQuotaUpdate::Replace(Box::new(values)))
            })
            .or_else(unavailable),
    }
}

/// The key pool's state, for a pane a stored key served when omp reports
/// several keys and nothing that says which one is this pane's.
///
/// Only a stored key is one of the pool's keys. A pinned OAuth login is not,
/// and an unstamped reply was served by a runtime, config, or environment key
/// the pool says nothing about.
fn omp_pool_reason(
    usage: &omp_provider::ProviderUsage,
    evidence: &OmpEvidence,
    now: u64,
) -> Option<String> {
    if evidence.account_pin.is_some() || evidence.credential_id.is_none() {
        return None;
    }
    omp_provider::pool_summary(usage, &evidence.provider_id, now)
}

/// What a fresh report says about a pane none of its accounts is proved to be.
fn omp_unattributed(
    usage: &omp_provider::ProviderUsage,
    evidence: &OmpEvidence,
    now: u64,
) -> OmpUsage {
    // Before the OAuth check: a key pane is not the OAuth login omp could not
    // fetch, and the debounce path must publish the same reason.
    if let Some(summary) = omp_pool_reason(usage, evidence, now) {
        return OmpUsage::Pool(summary);
    }
    if omp_provider::oauth_without_usage_matches(usage, evidence.account_pin.as_deref()) {
        return OmpUsage::Unavailable;
    }
    // Several accounts and no pin is not a coin flip either: only a provider
    // that has an API key and nothing else is proved to be pay-as-you-go.
    if usage.accounts.is_empty() && usage.oauth_without_usage_pins.is_empty() && usage.has_api_key {
        OmpUsage::PayAsYouGo
    } else {
        OmpUsage::Unknown
    }
}

/// What one `omp usage --json` call established about a pane's provider.
enum OmpUsage {
    Account(Box<ProviderSnapshot>),
    PayAsYouGo,
    /// Several credentials, none attributable to this pane: the pool's state.
    Pool(String),
    Unavailable,
    Unknown,
}

/// Ask omp for one provider's usage, and cache the account this pane pins.
///
/// Process and parse failures remain silent and preserve the last good value.
/// A successful CLI response that explicitly lists this OAuth account under
/// `accountsWithoutUsage` is different: without an older snapshot it publishes
/// `quota_error` and omits window rows so a failed upstream quota fetch is
/// not mistaken for missing support.
fn refresh_omp_target(
    cache: &CacheStore,
    target: &BillingTarget,
    evidence: &OmpEvidence,
    now: u64,
) -> OmpUsage {
    let Ok(Some(_lease)) = cache.try_lock_target_refresh(target) else {
        return OmpUsage::Unknown;
    };
    // Marked before the call so a failing binary cannot be retried on every
    // event; the window applies to attempts, not to successes.
    if cache.mark_refresh_target(target, now).is_err() {
        return OmpUsage::Unknown;
    }
    let Ok(usage) = omp_provider::fetch(&evidence.paths, &evidence.provider_id, now) else {
        return OmpUsage::Unknown;
    };
    if cache.save_omp_usage(target, &usage).is_err() {
        return OmpUsage::Unknown;
    }
    let Some(account) = omp_provider::select_account(&usage, evidence.account_pin.as_deref())
    else {
        return omp_unattributed(&usage, evidence, now);
    };
    let snapshot = omp_provider::snapshot(target, account);
    if cache.save_target(target, &snapshot).is_err() {
        return OmpUsage::Unknown;
    }
    OmpUsage::Account(Box::new(snapshot))
}

/// Refresh a billing target that has no 1:1 harness collector.
///
/// Failure is deliberately silent: the pane keeps the last good snapshot for
/// this same target rather than being cleared, and a missing credential is a
/// normal state (the user may not have that subscription) rather than an error
/// worth surfacing on every event.
fn refresh_scoped_target(cache: &CacheStore, target: &BillingTarget, force: bool) {
    let now = CacheStore::now_unix();
    if should_skip_fetch(cache, target.billing, force, now).unwrap_or(true) {
        return;
    }
    let Ok(Some(_lease)) = cache.try_lock_target_refresh(target) else {
        return;
    };
    match target.billing {
        Provider::OpenCodeGo => refresh_opencode_go(cache, target, now),
        Provider::Kilo => refresh_kilo(cache, target, now),
        Provider::DeepSeek => refresh_deepseek(cache, target, now),
        // `Provider::SCOPED` is the only list that reaches this function.
        other => debug_assert!(false, "unscoped provider {other:?} has its own path"),
    }
}

/// The OpenCode Go meter, from the login its own panes spend behind.
fn refresh_opencode_go(cache: &CacheStore, target: &BillingTarget, now: u64) {
    let Some(paths) = OpenCodePaths::from_env() else {
        return;
    };
    // The console login is the serving principal for OpenCode 2 panes; the Go
    // API key is the fallback for stores without one. The account marker has to
    // name whichever credential will be used, or a saved snapshot is rejected
    // as another login's. A console served by a connection whose meters cannot
    // be read is not one the key serves either, so nothing is fetched.
    let credential = match crate::opencode::console_connection(&paths) {
        Some(crate::opencode::ConsoleConnection::Login(credential)) => Some(credential),
        Some(crate::opencode::ConsoleConnection::Unmetered) => return,
        None => None,
    };
    let account_id = match &credential {
        Some(credential) => credential.account_id.clone(),
        None => match crate::opencode::go_key(&paths) {
            Some(key) => crate::providers::credential_id(&key),
            None => return,
        },
    };
    // Marked before the request so a failing endpoint cannot be retried on
    // every event; the debounce window applies to attempts, not successes.
    if cache
        .mark_refresh_account(target.billing, now, Some(&account_id))
        .is_err()
    {
        return;
    }
    let fetched = match &credential {
        Some(credential) => opencode_go::fetch_console(credential),
        None => match crate::opencode::go_key(&paths) {
            Some(key) => opencode_go::fetch(&key),
            None => return,
        },
    };
    if let Ok(snapshot) = fetched {
        let _ = cache.save(&snapshot);
    }
}

/// The Kilo Pass meter, from the gateway login that pays for Kilo Gateway panes.
///
/// One request per debounce window for the one account the store is signed in
/// as.
///
/// The two failure kinds are kept apart, because only one of them should clear
/// the pane. A request that fails — transport, auth, server, or an unreadable
/// body — leaves the last good snapshot in place, since Kilo never said
/// anything about the account. A request that succeeds and answers "this
/// account has no consumable Pass" saves an empty snapshot for that same
/// account, so a cancelled plan does not leave its `30d` on screen.
fn refresh_kilo(cache: &CacheStore, target: &BillingTarget, now: u64) {
    let Some(paths) = crate::kilo::KiloPaths::from_env() else {
        return;
    };
    let Some(credential) = crate::kilo::gateway_credential(&paths) else {
        return;
    };
    if cache
        .mark_refresh_account(target.billing, now, Some(&credential.account_id))
        .is_err()
    {
        return;
    }
    apply_kilo_outcome(cache, crate::providers::kilo::fetch(&credential));
}

/// Persist whatever a Kilo Pass fetch produced, and nothing at all when it
/// failed.
///
/// The asymmetry is the point. `Ok` carries a snapshot in both variants of
/// `PassOutcome`: an allowance with a window, or an empty one that clears a
/// window this account had. `Err` writes nothing, so a transport, auth or
/// server failure leaves the last good reading standing rather than blanking a
/// pane over a blip.
pub(crate) fn apply_kilo_outcome(
    cache: &CacheStore,
    outcome: Result<crate::providers::kilo::PassOutcome>,
) {
    if let Ok(outcome) = outcome {
        let _ = cache.save(&outcome.snapshot());
    }
}

/// The DeepSeek balance, from the API key DSH sends on `deepseek-official`.
///
/// One request per debounce window for the one key the store holds. A failed
/// request writes nothing, so the last good balance for that same key stays.
fn refresh_deepseek(cache: &CacheStore, target: &BillingTarget, now: u64) {
    let Some(paths) = crate::dsh::DshPaths::from_env() else {
        return;
    };
    let Some(key) = crate::dsh::api_key(&paths) else {
        return;
    };
    let account_id = crate::providers::credential_id(&key);
    if cache
        .mark_refresh_account(target.billing, now, Some(&account_id))
        .is_err()
    {
        return;
    }
    if let Ok(snapshot) = crate::providers::deepseek::fetch(&key) {
        let _ = cache.save(&snapshot);
    }
}

fn covers_every_collector(providers: &[Provider]) -> bool {
    Provider::ALL
        .iter()
        .all(|provider| providers.contains(provider))
}

fn panes_for_providers(panes: &[AgentPane], providers: &[Provider]) -> Vec<AgentPane> {
    panes
        .iter()
        .filter(|pane| {
            pane.harness
                .billing()
                .is_some_and(|billing| providers.contains(&billing))
        })
        .cloned()
        .collect()
}

#[derive(Debug)]
struct FetchedSnapshot {
    snapshot: ProviderSnapshot,
    preserve_context: bool,
    session_id: Option<String>,
}

impl FetchedSnapshot {
    fn direct(snapshot: ProviderSnapshot) -> Self {
        Self {
            snapshot,
            preserve_context: false,
            session_id: None,
        }
    }
}

fn refresh_selected(
    cache: &CacheStore,
    providers: &[Provider],
    force: bool,
    panes: &[AgentPane],
) -> Result<Vec<ProviderOutcome>> {
    providers
        .iter()
        .copied()
        .map(|provider| refresh_provider(cache, provider, force, panes))
        .collect()
}

fn refresh_provider(
    cache: &CacheStore,
    provider: Provider,
    force: bool,
    panes: &[AgentPane],
) -> Result<ProviderOutcome> {
    let now = CacheStore::now_unix();
    if should_skip_fetch(cache, provider, force, now)? {
        return Ok(ProviderOutcome {
            provider,
            available: load_usable_snapshot(cache, provider)?.is_some(),
            from_cache: true,
            error: None,
        });
    }
    let Some(_lease) = cache.try_lock_provider_refresh(provider)? else {
        return Ok(ProviderOutcome {
            provider,
            available: load_usable_snapshot(cache, provider)?.is_some(),
            from_cache: true,
            error: Some("refresh already in progress".to_string()),
        });
    };

    let session_ids = panes
        .iter()
        .filter(|pane| pane.harness.billing() == Some(provider))
        // Another home's thread is not on this login's `thread/list`.
        .filter(|pane| !matches!(pane.codex_home, CodexHome::Other(_)))
        .filter_map(|pane| {
            pane.session
                .as_ref()
                .and_then(|session| session.id())
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    let (account_id, _) = current_account_gate(provider);
    cache.mark_refresh_account(provider, now, account_id.as_deref())?;
    let fetched = match provider {
        Provider::Codex => codex::fetch_for_sessions(&session_ids).map(FetchedSnapshot::direct),
        Provider::Grok => {
            let cwds = panes
                .iter()
                .filter(|pane| pane.harness == Harness::Grok)
                .filter_map(|pane| {
                    let session_id = pane.session.as_ref()?.id()?.to_string();
                    (!pane.cwd.is_empty()).then(|| (session_id, pane.cwd.clone()))
                })
                .collect::<Vec<_>>();
            grok::fetch_for_sessions_with_cwds(&session_ids, &cwds).map(FetchedSnapshot::direct)
        }
        Provider::Devin => devin::fetch_for_sessions(&session_ids).map(FetchedSnapshot::direct),
        Provider::Muse => muse::fetch_for_sessions(&session_ids).map(FetchedSnapshot::direct),
        Provider::Cursor => cursor::fetch_for_sessions(&session_ids).map(FetchedSnapshot::direct),
        Provider::Claude | Provider::Agy => load_statusline_snapshot(cache, provider),
        // OpenCode Go and Kilo are fetched for a resolved pane, never through
        // the provider list; see `refresh_scoped_target`.
        Provider::OpenCodeGo | Provider::Kilo | Provider::DeepSeek | Provider::Omp => {
            Err(anyhow::anyhow!(
                "scoped providers are refreshed per resolved pane, not through --provider"
            ))
        }
    };
    match fetched {
        Ok(fetched) => {
            let FetchedSnapshot {
                mut snapshot,
                preserve_context,
                session_id,
            } = fetched;
            if preserve_context {
                cache.save_preserving_context_for_session(snapshot, session_id.as_deref())?;
            } else if matches!(
                provider,
                Provider::Codex
                    | Provider::Grok
                    | Provider::Devin
                    | Provider::Muse
                    | Provider::Cursor
            ) {
                let (_, mtime) = current_account_gate(provider);
                cache.save_preserving_diagnostics_for_sessions(
                    &mut snapshot,
                    &session_ids,
                    mtime,
                )?;
            } else {
                cache.save(&snapshot)?;
            }
            Ok(ProviderOutcome {
                provider,
                available: true,
                from_cache: false,
                error: None,
            })
        }
        Err(error) => Ok(ProviderOutcome {
            provider,
            available: load_usable_snapshot(cache, provider)?.is_some(),
            from_cache: true,
            error: Some(error.to_string()),
        }),
    }
}

fn should_skip_fetch(
    cache: &CacheStore,
    provider: Provider,
    force: bool,
    now_unix: u64,
) -> Result<bool> {
    // The statusLine hook writes the mailbox and not this snapshot. Debounce
    // would keep publishing the older copy for up to a minute after the
    // sidebar had already noticed the mailbox move.
    if statusline_mailbox_is_ahead(cache, provider) {
        return Ok(false);
    }
    let (account, mtime) = current_account_gate(provider);
    should_skip_fetch_for_account(cache, provider, force, now_unix, account.as_deref(), mtime)
}

fn statusline_mailbox_is_ahead(cache: &CacheStore, provider: Provider) -> bool {
    let Some(mailbox) = statusline_mailbox_snapshot(cache, provider) else {
        return false;
    };
    match cache.load(provider).ok().flatten() {
        Some(saved) => mailbox.fetched_at_unix > saved.fetched_at_unix,
        None => true,
    }
}

fn should_skip_fetch_for_account(
    cache: &CacheStore,
    provider: Provider,
    force: bool,
    now_unix: u64,
    account: Option<&str>,
    mtime: Option<u64>,
) -> Result<bool> {
    let snapshot = cache.load(provider)?;
    if !debounce_reuses_snapshot(
        force,
        cache.should_debounce(provider, now_unix, 60)?,
        snapshot.as_ref(),
        account,
        mtime,
        now_unix,
    ) {
        return Ok(false);
    }
    if let Some(attempted) = cache.last_refresh_account(provider) {
        return Ok(attempted.as_deref() == account);
    }
    if snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.usable_for_account(account, mtime))
    {
        return Ok(true);
    }
    // No snapshot at all: keep debounce so missing credentials do not hammer
    // the provider. A snapshot for another account must not debounce — fetch
    // the signed-in identity now.
    Ok(snapshot.is_none())
}

/// Debounce may reuse a cached snapshot unless that same account's windows
/// have already reset. Shared by the list collectors and omp so a lapsed 5h
/// or weekly window is one policy, not two.
fn debounce_reuses_snapshot(
    force: bool,
    debounced: bool,
    snapshot: Option<&ProviderSnapshot>,
    account: Option<&str>,
    mtime: Option<u64>,
    now_unix: u64,
) -> bool {
    !force
        && debounced
        && !snapshot.is_some_and(|snapshot| {
            snapshot.usable_for_account(account, mtime) && snapshot.has_expired_quota(now_unix)
        })
}

fn load_usable_snapshot(
    cache: &CacheStore,
    provider: Provider,
) -> Result<Option<ProviderSnapshot>> {
    let Some(snapshot) = cache.load(provider)? else {
        return Ok(None);
    };
    let (account_id, mtime) = current_account_gate(provider);
    Ok(snapshot
        .usable_for_account(account_id.as_deref(), mtime)
        .then_some(snapshot))
}

fn current_account_gate(provider: Provider) -> (Option<String>, Option<u64>) {
    match provider {
        Provider::Grok => {
            let path = grok::auth_path().ok();
            let account_id = path
                .as_ref()
                .and_then(|path| grok::read_credentials(path).ok())
                .map(|credentials| credentials.account_id());
            let mtime = path.as_ref().and_then(|path| grok::auth_mtime_unix(path));
            (account_id, mtime)
        }
        Provider::Codex => (codex::current_account_id(), codex::auth_mtime_unix()),
        Provider::Devin => (devin::current_account_id(), devin::auth_mtime_unix()),
        Provider::Muse => (muse::current_account_id(), muse::auth_mtime_unix()),
        Provider::Cursor => (cursor::current_account_id(), cursor::auth_mtime_unix()),
        Provider::OpenCodeGo => (
            OpenCodePaths::from_env().and_then(|paths| crate::opencode::go_account_id(&paths)),
            None,
        ),
        // The gateway login is the account a Kilo Pass reading belongs to, so a
        // cached snapshot for another login is rejected the same way any other
        // provider's is. The credential's own mtime is not a login generation:
        // Kilo rewrites `auth.json` in place on refresh.
        Provider::Kilo => (
            crate::kilo::KiloPaths::from_env()
                .and_then(|paths| crate::kilo::gateway_credential(&paths))
                .map(|credential| credential.account_id),
            None,
        ),
        // The API key DSH would send is the account a balance belongs to. A
        // key rotated in place changes the stamp, so another key's cached
        // balance is never shown.
        Provider::DeepSeek => (
            crate::dsh::DshPaths::from_env()
                .and_then(|paths| crate::dsh::api_key(&paths))
                .map(|key| crate::providers::credential_id(&key)),
            None,
        ),
        Provider::Claude | Provider::Agy | Provider::Omp => (None, None),
    }
}

fn load_statusline_snapshot(cache: &CacheStore, provider: Provider) -> Result<FetchedSnapshot> {
    let observation = cache
        .load_statusline_observation(provider)?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} usage is collected by the statusLine hook",
                provider.source()
            )
        })?;
    let mut snapshot = observation.snapshot;
    let value = observation.payload;
    let session_id = value
        .get("session_id")
        .or_else(|| value.get("sessionId"))
        .or_else(|| value.get("conversation_id"))
        .or_else(|| value.get("conversationId"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if !snapshot.session_quota_only {
        // Migrate from the original raw observation, not legacy windows
        // merged across a profile. No credential or session reset is needed.
        snapshot = match provider {
            Provider::Claude => {
                crate::providers::claude::parse_statusline(&value, snapshot.fetched_at_unix)?
            }
            Provider::Agy => {
                crate::providers::agy::parse_statusline(&value, snapshot.fetched_at_unix)?
            }
            _ => snapshot,
        };
    } else if provider == Provider::Agy {
        // The stored rows may be an older parser's three-slot choice. The
        // mailbox still has this session's raw pools, so every bucket is
        // restored on the next read. Another session keeps the rows its own
        // statusLine stored.
        if let Ok(parsed) =
            crate::providers::agy::parse_statusline(&value, snapshot.fetched_at_unix)
        {
            snapshot.windows = parsed.windows;
            if let Some(session_id) = session_id.as_deref() {
                snapshot
                    .session_windows
                    .insert(session_id.to_string(), snapshot.windows.clone());
            }
        }
    }
    let previous_cache = cache
        .load(provider)
        .ok()
        .flatten()
        .and_then(|snapshot| snapshot.context)
        .and_then(|context| context.cache);
    enrich_cache_session(&mut snapshot, &value, previous_cache.as_ref());
    if provider == Provider::Claude {
        crate::providers::claude::apply_prompt_cache(
            &mut snapshot.context,
            value
                .get("prompt_cache")
                .or_else(|| value.get("promptCache")),
        );
    }
    Ok(FetchedSnapshot {
        snapshot,
        preserve_context: true,
        session_id,
    })
}

fn publish_resolved(
    cache: &CacheStore,
    panes: &mut [AgentPane],
    topic_pane: Option<&str>,
    force: bool,
    allow_icon_while_scrolled: bool,
) -> Result<()> {
    apply_icon_attention(panes, cache, None, false, false)?;
    if let Some(pane) =
        topic_pane.and_then(|pane_id| panes.iter_mut().find(|pane| pane.pane_id == pane_id))
    {
        refresh_pane_topic(pane);
    }
    let mut tokens = Vec::new();
    let now = CacheStore::now_unix();
    let row = publish_row(cache);
    let mut refreshed_targets = Vec::new();
    // `panes` may be one workspace. The shared home snapshot still has to
    // name every visible session, or a sibling outside this pass falls off
    // the capped `thread/list` page for the whole debounce.
    let inventory = panes_for_vendor_rows(panes);
    let home_sessions = codex_home_sessions(&inventory);
    for pane in panes.iter_mut() {
        let resolved = route::resolve_with_identity(pane);
        let force_target = if let Resolution::Subscription(target) = &resolved.resolution {
            let first = !refreshed_targets.contains(target);
            refreshed_targets.push(*target);
            force && first
        } else {
            false
        };
        tokens.push(
            resolved_pane_tokens(
                cache,
                pane,
                resolved,
                now,
                row,
                force_target,
                &home_sessions,
            )?
            .unwrap_or(PaneTokens {
                pane_id: pane.pane_id.clone(),
                quota: PaneQuotaUpdate::Preserve,
                identity: None,
                context: None,
                show_account_quota: true,
            }),
        );
    }
    notify_low_quota(cache, &tokens);
    let mut publish_panes = panes.to_vec();
    let inventory = overlay_live_panes(inventory, &publish_panes);
    sync_vendor_row_siblings(cache, row, &mut tokens, &mut publish_panes, &inventory)?;
    if allow_icon_while_scrolled {
        publish_pane_tokens_with_scrolled_icons(
            &publish_panes,
            &tokens,
            CacheStore::now_millis(),
            row,
        )
    } else {
        publish_pane_tokens(&publish_panes, &tokens, CacheStore::now_millis(), row)
    }
}

/// Overlay this pass's fresher focus, status, and session onto an inventory
/// read. An empty inventory is a failed or vacant list: the pass itself is
/// all that is known.
fn overlay_live_panes(mut inventory: Vec<AgentPane>, live: &[AgentPane]) -> Vec<AgentPane> {
    if inventory.is_empty() {
        return live.to_vec();
    }
    for pane in live {
        if let Some(existing) = inventory
            .iter_mut()
            .find(|existing| existing.pane_id == pane.pane_id)
        {
            *existing = pane.clone();
        } else {
            inventory.push(pane.clone());
        }
    }
    inventory
}

/// Overlay this pass's fresher focus/status onto the full agent list so an
/// event that names one pane still sees same-space siblings.
fn panes_for_vendor_rows(live: &[AgentPane]) -> Vec<AgentPane> {
    match list_agent_panes() {
        Ok(inventory) => overlay_live_panes(inventory, live),
        Err(_) => live.to_vec(),
    }
}

/// Mark the current pass, then republish same-Space extras whose account
/// windows still disagree with the representative. An event that only names
/// one Grok would otherwise leave a sibling showing duplicate 5h/7d/30d.
///
/// A pane whose payer changed (an omp tab moving from its plan model to the
/// implementation provider, or back) leaves its old group in this pass. The
/// panes it left behind are resolved here too, so they lose their nested
/// styling now rather than at their own next event.
fn sync_vendor_row_siblings(
    cache: &CacheStore,
    row: RowStyle,
    tokens: &mut Vec<PaneTokens>,
    panes: &mut Vec<AgentPane>,
    inventory: &[AgentPane],
) -> Result<()> {
    let home_sessions = codex_home_sessions(inventory);
    let order = crate::herdr::panel_order();
    let enabled = AgentSelection::from_args_or_env(&[]);
    let now = CacheStore::now_unix();
    for mut pane in left_behind_panes(inventory, panes, order) {
        if !enabled.contains(&pane.harness) {
            continue;
        }
        let resolved = route::resolve_with_identity(&pane);
        let Some(pane_tokens) =
            resolved_pane_tokens(cache, &mut pane, resolved, now, row, false, &home_sessions)?
        else {
            continue;
        };
        panes.push(pane);
        tokens.push(pane_tokens);
    }
    mark_one_quota_row_per_vendor(tokens, inventory, order);
    for extra in vendor_row_sync_extras(tokens, inventory, order) {
        if let Some(pane) = inventory
            .iter()
            .find(|pane| pane.pane_id == extra.pane_id)
            .cloned()
        {
            panes.push(pane);
            tokens.push(extra);
        }
    }
    Ok(())
}

/// Panes in this pass's Spaces whose published styling no longer matches
/// their group, and which this pass would not otherwise write.
///
/// The same test a layout pass applies, scoped to the Spaces the pass already
/// touches, so a turn adds no inventory read and no write to a steady pane.
fn left_behind_panes(
    inventory: &[AgentPane],
    publishing: &[AgentPane],
    order: PanelOrder,
) -> Vec<AgentPane> {
    let groups = QuotaGroups::new_with_dedup(
        inventory,
        order,
        crate::herdr::quota_dedup(),
        &PayerEvidence::from_cache(),
    );
    let spaces = publishing
        .iter()
        .map(|pane| pane.workspace_id.as_str())
        .collect::<BTreeSet<_>>();
    let published = publishing
        .iter()
        .map(|pane| pane.pane_id.as_str())
        .collect::<BTreeSet<_>>();
    // A live group's other members are `vendor_row_sync_extras`' to restyle.
    let live_groups = publishing
        .iter()
        .filter_map(|pane| groups.sync_key(&pane.pane_id))
        .collect::<BTreeSet<_>>();
    inventory
        .iter()
        .filter(|pane| {
            !published.contains(pane.pane_id.as_str())
                && spaces.contains(pane.workspace_id.as_str())
                && groups
                    .sync_key(&pane.pane_id)
                    .is_none_or(|key| !live_groups.contains(&key))
                && pane_misnested(pane, &groups)
        })
        .cloned()
        .collect()
}

/// Whether a pane's published styling disagrees with its group role.
fn pane_misnested(pane: &AgentPane, groups: &QuotaGroups) -> bool {
    match groups.head(&pane.pane_id) {
        Some(_) => pane_needs_vendor_restyle(
            pane,
            groups,
            groups.should_show_account_quota(&pane.pane_id),
        ),
        // A pane that shares no row, such as a Claude tab whose sibling turned
        // out to be another login, must not keep a head's or a child's styling.
        None => pane_keeps_nested_styling(pane),
    }
}

fn vendor_row_sync_extras(
    tokens: &[PaneTokens],
    inventory: &[AgentPane],
    order: PanelOrder,
) -> Vec<PaneTokens> {
    let groups = QuotaGroups::new_with_dedup(
        inventory,
        order,
        crate::herdr::quota_dedup(),
        &PayerEvidence::from_cache(),
    );
    let stack = vendor_stack_keys(inventory, tokens, order);
    let published = tokens
        .iter()
        .map(|token| token.pane_id.as_str())
        .collect::<BTreeSet<_>>();
    let live_groups = tokens
        .iter()
        .filter_map(|token| groups.sync_key(&token.pane_id))
        .collect::<BTreeSet<_>>();
    inventory
        .iter()
        .filter(|pane| {
            !published.contains(pane.pane_id.as_str())
                && groups
                    .sync_key(&pane.pane_id)
                    .is_some_and(|key| live_groups.contains(&key))
        })
        .filter_map(|pane| {
            let should_show = groups.should_show_account_quota(&pane.pane_id);
            let stack_moved = stack.get(&pane.pane_id) != pane.tokens.get(STACK_TOKEN);
            (stack_moved || pane_needs_vendor_restyle(pane, &groups, should_show)).then(|| {
                PaneTokens {
                    pane_id: pane.pane_id.clone(),
                    quota: PaneQuotaUpdate::Preserve,
                    identity: None,
                    context: None,
                    show_account_quota: should_show,
                }
            })
        })
        .collect()
}

/// Keep account quota on one pane per payer in each Space, or once globally
/// when `quota-dedup` is set to `global`.
fn mark_one_quota_row_per_vendor(
    tokens: &mut [PaneTokens],
    panes: &[AgentPane],
    order: PanelOrder,
) {
    let groups = QuotaGroups::new_with_dedup(
        panes,
        order,
        crate::herdr::quota_dedup(),
        &PayerEvidence::from_cache(),
    );
    for token in tokens.iter_mut() {
        if !groups.should_show_account_quota(&token.pane_id) {
            token.show_account_quota = false;
        }
    }
}

fn pane_has_account_windows(pane: &AgentPane) -> bool {
    pane.tokens.keys().any(|name| {
        name.starts_with("quota_5h_")
            || name.starts_with("quota_week_")
            || name.starts_with("quota_month_")
            || name.starts_with("quota_share_")
    })
}

fn pane_has_share_windows(pane: &AgentPane) -> bool {
    pane.tokens
        .keys()
        .any(|name| name.starts_with("quota_share_"))
}

fn pane_has_brand_identity(pane: &AgentPane) -> bool {
    pane.tokens.keys().any(|name| {
        matches!(
            name.as_str(),
            "quota_icon"
                | "quota_icon_working"
                | "quota_icon_done"
                | "quota_provider"
                | "quota_provider_model"
        )
    })
}

/// True when this unpublished sibling's tokens would render the wrong vendor
/// role. A second Cursor in a Space must restyle the existing Flat
/// representative into a nested head even if it already has 5h/7d/30d.
fn pane_needs_vendor_restyle(pane: &AgentPane, groups: &QuotaGroups, should_show: bool) -> bool {
    let has_windows = pane_has_account_windows(pane);
    if should_show != has_windows {
        return true;
    }
    let nested = groups.is_nested(&pane.pane_id);
    if nested && should_show && !pane_has_share_windows(pane) {
        return true;
    }
    let is_space_child = nested && groups.head(&pane.pane_id) != Some(pane.pane_id.as_str());
    if is_space_child && pane_has_brand_identity(pane) {
        return true;
    }
    !nested && pane_keeps_nested_styling(pane)
}

/// A flat pane still styled as a nested head (shared windows) or child (no
/// brand line).
fn pane_keeps_nested_styling(pane: &AgentPane) -> bool {
    (pane_has_share_windows(pane) || !pane_has_brand_identity(pane))
        && plugin_quota_present(&pane.tokens)
}

/// The lowest headroom each provider is showing in this pass.
///
/// Keyed by the provider's display name because that is both what a pane
/// reports and what a notification has to say. Several panes on one provider
/// collapse to one entry, so three Claude panes are one warning.
fn lowest_headroom_by_provider(tokens: &[PaneTokens]) -> BTreeMap<String, u8> {
    let mut lowest = BTreeMap::new();
    for pane in tokens {
        let PaneQuotaUpdate::Replace(values) = &pane.quota else {
            continue;
        };
        let Some(headroom) = values.quota_headroom else {
            continue;
        };
        lowest
            .entry(values.quota_provider.clone())
            .and_modify(|current: &mut u8| *current = (*current).min(headroom))
            .or_insert(headroom);
    }
    lowest
}

/// Warn once per provider that has fallen to the alert threshold.
///
/// A provider stays quiet for as long as it stays low, and is re-armed only by
/// recovering above the threshold — a quota that resets and is spent again
/// warns again. Providers with no pane in this pass keep whatever state they
/// had, so closing and reopening a pane is not a way to be warned twice.
fn notify_low_quota(cache: &CacheStore, tokens: &[PaneTokens]) {
    let alert = cache.low_quota_alert().unwrap_or_default();
    if alert.is_off() {
        return;
    }
    let lowest = lowest_headroom_by_provider(tokens);
    let previous = cache.low_quota_alerted();
    let (warn, alerted) = low_quota_transitions(alert, &lowest, &previous);
    for provider in &warn {
        let headroom = lowest.get(provider).copied().unwrap_or_default();
        let _ = crate::herdr::notify(
            &format!("{provider} quota is low"),
            &format!("{headroom}% left in the window closest to its limit."),
        );
    }
    // Publishing happens on every event path. Rewriting an unchanged set every
    // time would be disk churn for nothing.
    if alerted != previous {
        let _ = cache.set_low_quota_alerted(&alerted);
    }
}

/// Which providers to warn about now, and the state to remember afterwards.
///
/// Split out from the notification itself so the rule can be tested without a
/// cache or a Herdr: a provider is warned about on the way down and not again
/// until it has been seen above the threshold.
fn low_quota_transitions(
    alert: LowQuotaAlert,
    lowest: &BTreeMap<String, u8>,
    previous: &[String],
) -> (Vec<String>, Vec<String>) {
    // A provider with no pane in this pass keeps the state it had. Otherwise
    // closing a pane would re-arm the warning and reopening it would repeat.
    let mut alerted: Vec<String> = previous
        .iter()
        .filter(|provider| !lowest.contains_key(*provider))
        .cloned()
        .collect();
    let mut warn = Vec::new();
    for (provider, headroom) in lowest {
        if !alert.triggers(*headroom) {
            continue;
        }
        alerted.push(provider.clone());
        if !previous.contains(provider) {
            warn.push(provider.clone());
        }
    }
    alerted.sort();
    alerted.dedup();
    (warn, alerted)
}

fn event_json() -> Option<Value> {
    let input = std::env::var("HERDR_PLUGIN_EVENT_JSON").ok()?;
    serde_json::from_str(&input).ok()
}

fn find_status(value: &Value) -> Option<&str> {
    find_field(value, &["agent_status", "agentStatus", "status", "state"])
}

fn is_working_status(status: &str) -> bool {
    status.eq_ignore_ascii_case("working")
}

/// How long a DeepSeek completion waits for DSH to finish writing the turn.
const DSH_LOG_SETTLE: std::time::Duration = std::time::Duration::from_millis(1500);

fn is_settled_status(status: &str) -> bool {
    status.eq_ignore_ascii_case("idle") || status.eq_ignore_ascii_case("done")
}

fn current_exe_modified() -> Option<SystemTime> {
    std::env::current_exe()
        .ok()
        .map(live_exe_path)
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
}

/// After a rebuild on Linux, `current_exe()` reads `/proc/self/exe` of the
/// unlinked image as `<path> (deleted)`. The upgrade check and the re-exec
/// need the file now at `<path>`.
fn live_exe_path(path: std::path::PathBuf) -> std::path::PathBuf {
    match path
        .to_str()
        .and_then(|text| text.strip_suffix(" (deleted)"))
    {
        Some(live) if !path.exists() => std::path::PathBuf::from(live),
        _ => path,
    }
}

fn watch_binary_is_newer(started: SystemTime, modified: Option<SystemTime>) -> bool {
    modified.is_some_and(|mtime| mtime > started)
}

fn reexec_watch(server: Option<&WatchHerdrEnvironment>, interval_seconds: u64) -> Result<()> {
    let executable = live_exe_path(std::env::current_exe().context("resolve plugin executable")?);
    let mut command = Command::new(executable);
    command.args([
        "watch",
        "--provider",
        "all",
        "--interval-seconds",
        &interval_seconds.to_string(),
    ]);
    if let Some(server) = server {
        for (name, value) in [
            ("HERDR_BIN_PATH", &server.binary),
            ("HERDR_SOCKET_PATH", &server.socket),
        ] {
            if let Some(value) = value {
                command.env(name, value);
            } else {
                command.env_remove(name);
            }
        }
    }
    #[cfg(unix)]
    {
        let error = command.exec();
        anyhow::bail!("re-exec active-turn quota watcher: {error}");
    }
    #[cfg(not(unix))]
    {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("restart active-turn quota watcher")?;
        Ok(())
    }
}

/// Start the quota watcher if one is not already running.
///
/// The statusLine hook calls this after it stores a mailbox. The hook itself
/// stays a short write: a running watcher notices the new mtime within a
/// second, and when every pane is idle this starts the one pass that
/// publishes it. Integration tests spawn this binary as a child. Cargo's
/// `--test-threads` does not export `RUST_TEST_THREADS` into that child, so
/// the harness sets `HERDR_AGENT_QUOTA_NO_WATCH_NUDGE`. Either variable means
/// the hook must not start a watcher: the suite's refresh is the publisher,
/// and a second one would also talk to the developer's Herdr when no stub
/// path was set.
pub(crate) fn nudge_quota_watch() {
    if std::env::var_os("HERDR_AGENT_QUOTA_NO_WATCH_NUDGE").is_some()
        || std::env::var_os("RUST_TEST_THREADS").is_some()
    {
        return;
    }
    let Ok(cache) = CacheStore::from_env() else {
        return;
    };
    let Ok(Some(lock)) = cache.try_lock_named(TURN_WATCH_LOCK) else {
        return;
    };
    drop(lock);
    let _ = spawn_watch(false);
}

fn spawn_watch(defer: bool) -> Result<()> {
    let executable = std::env::current_exe().context("resolve plugin executable")?;
    let mut command = Command::new(executable);
    command
        .args(["watch", "--provider", "all"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if defer {
        command.arg("--defer");
    }
    #[cfg(unix)]
    unsafe {
        // A Herdr event process is short-lived. Put the watcher in its own
        // process group so it survives the hook supervisor cleanly.
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().context("start active-turn quota watcher")?;
    Ok(())
}

// Event payloads are nested and their shape differs per event, so look the
// field up anywhere in the tree rather than at a fixed path.
fn find_field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a str> {
    match value {
        Value::Object(map) => names
            .iter()
            .find_map(|name| map.get(*name).and_then(Value::as_str))
            .or_else(|| map.values().find_map(|child| find_field(child, names))),
        Value::Array(values) => values.iter().find_map(|child| find_field(child, names)),
        _ => None,
    }
}

fn find_agent(value: &Value) -> Option<&str> {
    find_field(value, &["agent"])
}

fn find_pane_id(value: &Value) -> Option<&str> {
    find_field(value, &["pane_id", "paneId"])
}

fn tokens_for_provider(
    snapshot: Option<&crate::model::ProviderSnapshot>,
    now_unix: u64,
    session_id: Option<&str>,
    row: RowStyle,
) -> Option<MetadataTokens> {
    snapshot.map(|snapshot| {
        MetadataTokens::from_snapshot_for_pane_with_row(snapshot, now_unix, session_id, row)
    })
}

fn tokens_for_loaded_snapshot(
    provider: Provider,
    raw: Option<&ProviderSnapshot>,
    usable: Option<&ProviderSnapshot>,
    now_unix: u64,
    session_id: Option<&str>,
    row: RowStyle,
) -> Option<MetadataTokens> {
    let mut overlaid = None;
    let usable = match (provider, usable) {
        (Provider::Cursor, Some(snapshot)) => {
            let mut snapshot = snapshot.clone();
            cursor::overlay_live_context(&mut snapshot, session_id);
            Some(&*overlaid.insert(snapshot))
        }
        (_, usable) => usable,
    };
    match (usable, raw) {
        (Some(snapshot), _) => tokens_for_provider(Some(snapshot), now_unix, session_id, row),
        (None, Some(raw)) => Some(MetadataTokens::unavailable_for_windows(
            provider,
            "signed-in account changed",
            &raw.windows,
        )),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{PercentStyle, SidebarLayout};
    use crate::model::{
        ProviderSnapshot, ResetAt, SessionQuotaObservation, UsageWindow, WindowKind,
    };
    use tempfile::tempdir;

    fn codex_test_pane(id: &str, home: CodexHome, session: Option<&str>) -> AgentPane {
        let mut pane = test_pane(id, Harness::Codex);
        pane.codex_home = home;
        pane.session = session.map(|value| crate::herdr::AgentSession {
            kind: Some("id".to_string()),
            value: value.to_string(),
        });
        pane
    }

    #[test]
    fn an_unreadable_codex_home_keeps_the_rows_the_pane_already_shows() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path().join("state"));
        let mut pane = codex_test_pane("w1:p9", CodexHome::Unknown, None);
        pane.tokens
            .insert("quota_5h_normal".to_string(), "5h 40%".to_string());
        let resolved = route::resolve_with_identity(&pane);
        assert_eq!(resolved.resolution, Resolution::Indeterminate);
        let published = resolved_pane_tokens(
            &cache,
            &mut pane,
            resolved,
            CacheStore::now_unix(),
            RowStyle::default(),
            false,
            &HomeSessions::new(),
        )
        .unwrap();
        // Not cleared, and not replaced with the plugin's own Codex login.
        assert!(published.is_none(), "{published:?}");
    }

    #[test]
    fn a_codex_home_pane_shows_that_homes_login_and_not_the_canonical_one() {
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex-alt");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("auth.json"),
            r#"{"tokens":{"account_id":"acct-alt","access_token":"secret"}}"#,
        )
        .unwrap();
        let cache = CacheStore::new(directory.path().join("state"));
        let target = BillingTarget::codex_home(&home);
        let now = CacheStore::now_unix();
        let alt = ProviderSnapshot::new(
            Provider::Codex,
            vec![UsageWindow::new(WindowKind::FiveHour, 75.0, None).unwrap()],
            now,
        )
        .with_account_id(Some("acct-alt".to_string()));
        cache.save_target(&target, &alt).unwrap();
        let canonical = ProviderSnapshot::new(
            Provider::Codex,
            vec![UsageWindow::new(WindowKind::FiveHour, 10.0, None).unwrap()],
            now,
        );
        cache.save(&canonical).unwrap();
        // A just-attempted refresh keeps this test off the network.
        cache.mark_refresh_target(&target, now).unwrap();

        let mut pane = codex_test_pane("w1:p9", CodexHome::Other(home.clone()), None);
        let resolved = route::resolve_with_identity(&pane);
        assert_eq!(resolved.resolution, Resolution::Subscription(target));
        let published = resolved_pane_tokens(
            &cache,
            &mut pane,
            resolved,
            now,
            RowStyle::default(),
            false,
            &HomeSessions::new(),
        )
        .unwrap()
        .expect("the home's cached quota publishes");
        let PaneQuotaUpdate::Replace(values) = published.quota else {
            panic!("expected replaced quota, got {:?}", published.quota);
        };
        assert!(values.quota_5h.contains("25%"), "{}", values.quota_5h);
    }

    #[test]
    fn a_homes_refresh_names_every_visible_session_on_that_home() {
        let alt = CodexHome::Other("/u/.codex-alt".into());
        let work = CodexHome::Other("/u/.codex-work".into());
        let panes = vec![
            codex_test_pane("w1:p1", alt.clone(), Some("alt-1")),
            codex_test_pane("w1:p2", CodexHome::Canonical, Some("canonical")),
            codex_test_pane("w1:p3", alt.clone(), Some("alt-2")),
            codex_test_pane("w1:p4", work, None),
            codex_test_pane("w1:p5", CodexHome::Unknown, Some("unknown")),
            codex_test_pane("w1:p6", alt, Some("alt-1")),
        ];
        let sessions = codex_home_sessions(&panes);
        assert_eq!(
            sessions,
            HomeSessions::from([
                (
                    "/u/.codex-alt".into(),
                    vec!["alt-1".to_string(), "alt-2".to_string()]
                ),
                ("/u/.codex-work".into(), vec![]),
            ])
        );
    }

    #[test]
    fn an_event_home_refresh_names_sibling_sessions_and_keeps_the_events_own() {
        let alt = CodexHome::Other("/u/.codex-alt".into());
        let event = codex_test_pane("w1:p1", alt.clone(), Some("alt-live"));
        let inventory = vec![
            codex_test_pane("w1:p1", alt.clone(), Some("alt-stale")),
            codex_test_pane("w1:p2", CodexHome::Canonical, Some("canonical")),
            codex_test_pane("w1:p3", alt.clone(), Some("alt-2")),
            codex_test_pane("w1:p5", CodexHome::Unknown, Some("unknown")),
        ];
        // The named pane replaces its inventory copy. A sibling on the same
        // home stays. The canonical login and an unread home do not.
        assert_eq!(
            codex_home_sessions(&overlay_live_panes(inventory, std::slice::from_ref(&event))),
            HomeSessions::from([(
                "/u/.codex-alt".into(),
                vec!["alt-live".to_string(), "alt-2".to_string()]
            )])
        );
        // A failed inventory read still names the pane this event does know.
        assert_eq!(
            codex_home_sessions(&overlay_live_panes(
                Vec::new(),
                std::slice::from_ref(&event)
            )),
            HomeSessions::from([("/u/.codex-alt".into(), vec!["alt-live".to_string()])])
        );
        // A pane the list has not caught up with is still requested.
        assert_eq!(
            codex_home_sessions(&overlay_live_panes(
                vec![codex_test_pane("w1:p3", alt.clone(), Some("alt-2"))],
                &[event],
            )),
            HomeSessions::from([(
                "/u/.codex-alt".into(),
                vec!["alt-2".to_string(), "alt-live".to_string()]
            )])
        );
    }

    fn test_pane(id: &str, harness: Harness) -> AgentPane {
        AgentPane {
            pane_id: id.to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness,
            session: None,
            session_summary: String::new(),
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
            state_change_seq: 0,
            codex_home: crate::model::CodexHome::Canonical,
        }
    }

    #[test]
    fn muse_cursor_grok_and_mimo_session_summaries_replace_the_topic() {
        let mut muse = test_pane("w1:p1", Harness::Muse);
        muse.topic = "old prompt".to_string();
        apply_session_summary(&mut muse, "new prompt");
        assert_eq!(muse.topic, "new prompt");
        assert_eq!(muse.session_summary, "new prompt");

        let mut cursor = test_pane("w1:p3", Harness::Cursor);
        cursor.topic = "old prompt".to_string();
        apply_session_summary(&mut cursor, "hi");
        assert_eq!(cursor.topic, "hi");

        let mut grok = test_pane("w1:p4", Harness::Grok);
        grok.topic = "old prompt".to_string();
        apply_session_summary(&mut grok, "Chat honesty: unsupported answers");
        assert_eq!(grok.topic, "Chat honesty: unsupported answers");

        let mut mimo = test_pane("w1:p5", Harness::Mimo);
        mimo.topic = "old prompt".to_string();
        apply_session_summary(&mut mimo, "MiMo Agent Name Like Grok");
        assert_eq!(mimo.topic, "MiMo Agent Name Like Grok");

        let mut agy = test_pane("w1:p6", Harness::Agy);
        agy.topic = "raw prompt".to_string();
        apply_session_summary(&mut agy, "Conversation title");
        assert_eq!(agy.topic, "Conversation title");
        assert_eq!(agy.session_summary, "Conversation title");

        let mut codex = test_pane("w1:p2", Harness::Codex);
        codex.topic = "screen topic".to_string();
        apply_session_summary(&mut codex, "thread name");
        assert_eq!(codex.topic, "screen topic");
        assert_eq!(codex.session_summary, "thread name");
    }

    #[test]
    fn mimo_event_path_never_reads_the_pane() {
        // Same exclusion as Pi/omp/Muse/Cursor: the session DB is the evidence.
        let harness = Harness::Mimo;
        let topic_pane = (!matches!(
            harness,
            Harness::Pi | Harness::Omp | Harness::Muse | Harness::Cursor | Harness::Mimo
        ))
        .then_some("w1:p1");
        assert_eq!(topic_pane, None);
    }

    fn test_pane_with_session(id: &str, harness: Harness, session: &str) -> AgentPane {
        let mut pane = test_pane(id, harness);
        pane.session = Some(crate::herdr::AgentSession {
            kind: Some("id".to_string()),
            value: session.to_string(),
        });
        pane
    }

    fn window(kind: WindowKind, used: f64, reset: u64) -> UsageWindow {
        UsageWindow::new(kind, used, Some(ResetAt::from_unix_seconds(reset))).unwrap()
    }

    /// A fresh OpenCode pane has no session, so its backend cannot be named.
    /// With a console login on disk the account meters stand in until the
    /// first turn; a session on another backend clears them afterwards.
    #[test]
    fn an_unattributed_opencode_pane_shows_the_console_meters() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        std::fs::create_dir_all(data.join("opencode")).unwrap();
        crate::opencode::write_credential_fixture_db(
            &data.join("opencode").join("opencode.db"),
            &[(
                "cred_1",
                "opencode",
                r#"{"type":"oauth","methodID":"device","access":"st_access","metadata":{"accountID":"acc_1","orgID":"wrk_1"}}"#,
            )],
        )
        .unwrap();
        let cache = CacheStore::new(directory.path().join("state"));
        let mut snapshot = ProviderSnapshot::new(
            Provider::OpenCodeGo,
            vec![
                UsageWindow::new(WindowKind::FiveHour, 10.0, None).unwrap(),
                UsageWindow::new(WindowKind::Weekly, 60.0, None).unwrap(),
            ],
            1,
        );
        snapshot.account_id = Some("console:acc_1:wrk_1".to_string());
        cache.save(&snapshot).unwrap();
        // A just-attempted refresh keeps this test off the network.
        cache
            .mark_refresh_account(
                Provider::OpenCodeGo,
                CacheStore::now_unix(),
                Some("console:acc_1:wrk_1"),
            )
            .unwrap();

        let mut pane = test_pane("w1:p9", Harness::OpenCode);
        assert!(needs_console_fallback(&pane, None));
        let resolved = route::ResolvedPane {
            resolution: Resolution::Indeterminate,
            identity: None,
            context: None,
            session_summary: None,
            omp: None,
        };
        let mut published = None;
        crate::prefs::testing::with_env(&[("XDG_DATA_HOME", Some(data.as_os_str()))], || {
            published = resolved_pane_tokens(
                &cache,
                &mut pane,
                resolved,
                CacheStore::now_unix(),
                RowStyle::default(),
                false,
                &HomeSessions::new(),
            )
            .unwrap();
        });
        let tokens = published.expect("console fallback publishes tokens");
        let PaneQuotaUpdate::Replace(values) = tokens.quota else {
            panic!("expected replaced quota, got {:?}", tokens.quota);
        };
        assert_eq!(values.quota_headroom, Some(40));
        assert!(
            values.quota_5h.contains("90%"),
            "5h row: {}",
            values.quota_5h
        );
        assert!(
            values.quota_week.contains("40%"),
            "7d row: {}",
            values.quota_week
        );
    }

    /// A Kilo pane resolves through its own session: the Kilo Gateway one to
    /// the Kilo Pass target with the model and context its messages carry, and
    /// a session on another backend to that backend's own billing — never to
    /// Kilo's.
    #[test]
    fn a_kilo_pane_resolves_through_its_session() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cache = directory.path().join("cache");
        std::fs::create_dir_all(data.join("kilo")).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            data.join("kilo").join("auth.json"),
            br#"{"kilo":{"type":"oauth","refresh":"rt","access":"st_access"},"openrouter":{"type":"api","key":"or"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(cache.join("kilo")).unwrap();
        std::fs::write(
            cache.join("kilo").join("models.json"),
            br#"{"kilo":{"models":{"space-bunny":{"limit":{"context":1000000}}}}}"#,
        )
        .unwrap();
        crate::kilo::write_fixture_db(
            &data.join("kilo").join("kilo.db"),
            &[
                (
                    "ses_gateway",
                    r#"{"role":"assistant","providerID":"kilo","modelID":"space-bunny"}"#,
                ),
                (
                    "ses_router",
                    r#"{"role":"assistant","providerID":"openrouter","modelID":"some/model"}"#,
                ),
            ],
            // 1000 + 900 + 90 = 1990 of a 1,000,000-token window.
            &[
                (
                    "ses_gateway",
                    r#"{"type":"step-finish","tokens":{"input":1000,"output":10,"reasoning":0,"cache":{"read":900,"write":90}}}"#,
                ),
            ],
        )
        .unwrap();

        let gateway = test_pane_with_session("w1:p1", Harness::Kilo, "ses_gateway");
        let router = test_pane_with_session("w1:p2", Harness::Kilo, "ses_router");
        let mut gateway_route = None;
        let mut router_route = None;
        crate::prefs::testing::with_env(
            &[
                ("XDG_DATA_HOME", Some(data.as_os_str())),
                ("XDG_CACHE_HOME", Some(cache.as_os_str())),
            ],
            || {
                gateway_route = Some(route::resolve_with_identity(&gateway));
                router_route = Some(route::resolve_with_identity(&router));
            },
        );
        let gateway = gateway_route.expect("gateway route");
        let router = router_route.expect("router route");

        assert_eq!(
            gateway.resolution,
            Resolution::Subscription(crate::model::BillingTarget::kilo_gateway())
        );
        let identity = gateway.identity.expect("identity");
        assert_eq!(identity.provider, "Kilo");
        assert_eq!(identity.model, "space-bunny");
        let context = gateway.context.expect("context");
        assert!((context.used_percent - 0.199).abs() < 1e-6, "{context:?}");

        // A Kilo pane running on another backend owns no Kilo allowance.
        assert_eq!(router.resolution, Resolution::NoSubscription);
        assert_eq!(router.identity.unwrap().provider, "openrouter");
    }

    /// The whole scoped path for Kilo: the cached reading for *this* account
    /// publishes a monthly row and leaves 5h/7d empty, because Kilo publishes no
    /// short window. A snapshot stamped for another login is refused instead.
    #[test]
    fn a_kilo_pane_publishes_only_the_monthly_credit_window() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        std::fs::create_dir_all(data.join("kilo")).unwrap();
        std::fs::write(
            data.join("kilo").join("auth.json"),
            br#"{"kilo":{"type":"oauth","refresh":"rt","access":"st_access"}}"#,
        )
        .unwrap();
        let cache = CacheStore::new(directory.path().join("state"));
        let account = crate::providers::credential_id("st_access");

        crate::prefs::testing::with_env(&[("XDG_DATA_HOME", Some(data.as_os_str()))], || {
            for (owner, expected_error) in [
                (account.as_str(), None),
                ("someone-else", Some("signed-in account changed")),
            ] {
                // The period must still be running when the test runs: a
                // fixed reset date turns into an expired window and an empty
                // row once the calendar passes it.
                let mut snapshot = ProviderSnapshot::new(
                    Provider::Kilo,
                    vec![window(
                        WindowKind::Monthly,
                        20.6,
                        CacheStore::now_unix() + 20 * 24 * 60 * 60,
                    )],
                    1,
                );
                snapshot.account_id = Some(owner.to_string());
                cache.save(&snapshot).unwrap();
                // A just-attempted refresh keeps this test off the network.
                cache
                    .mark_refresh_account(Provider::Kilo, CacheStore::now_unix(), Some(owner))
                    .unwrap();

                let mut pane = test_pane_with_session("w1:p9", Harness::Kilo, "ses_gateway");
                let resolved = route::ResolvedPane {
                    resolution: Resolution::Subscription(
                        crate::model::BillingTarget::kilo_gateway(),
                    ),
                    identity: None,
                    context: None,
                    session_summary: None,
                    omp: None,
                };
                let published = resolved_pane_tokens(
                    &cache,
                    &mut pane,
                    resolved,
                    CacheStore::now_unix(),
                    RowStyle::default(),
                    false,
                    &HomeSessions::new(),
                )
                .unwrap()
                .expect("quota publishes tokens");
                let PaneQuotaUpdate::Replace(values) = published.quota else {
                    panic!("expected replaced quota, got {:?}", published.quota);
                };
                assert_eq!(values.quota_5h, "", "5h must stay empty");
                assert_eq!(values.quota_week, "", "7d must stay empty");
                match expected_error {
                    None => {
                        assert!(values.quota_month.starts_with("30d "), "{values:?}");
                        assert_eq!(values.quota_error, None);
                    }
                    Some(error) => {
                        // Another account's reading is refused outright: no
                        // window row, and a reason that names the cause.
                        assert_eq!(values.quota_month, "", "{values:?}");
                        assert_eq!(values.quota_error.as_deref(), Some(error));
                    }
                }
            }
        });
    }

    #[test]
    fn a_session_pane_never_takes_the_console_fallback() {
        let with_session = test_pane_with_session("w1:p9", Harness::OpenCode, "ses_1");
        assert!(!needs_console_fallback(&with_session, None));
        let named = test_pane("w1:p9", Harness::OpenCode);
        let identity = crate::herdr::PaneIdentity {
            provider: "opencode-go".to_string(),
            model: "deepseek-v4.1-flash".to_string(),
        };
        assert!(!needs_console_fallback(&named, Some(&identity)));
        assert!(!needs_console_fallback(
            &test_pane("w1:p9", Harness::Claude),
            None
        ));
    }

    /// An omp pane Herdr has no session for used to publish an icon and
    /// nothing else, which on screen is indistinguishable from a working pane
    /// with no quota. It now names the missing step.
    #[test]
    fn an_omp_pane_without_a_session_publishes_the_reason_instead_of_nothing() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path().join("state"));
        let mut pane = test_pane("w1:p9", Harness::Omp);
        let resolved = route::ResolvedPane {
            resolution: Resolution::Indeterminate,
            identity: None,
            context: None,
            session_summary: None,
            omp: None,
        };
        let published = resolved_pane_tokens(
            &cache,
            &mut pane,
            resolved,
            CacheStore::now_unix(),
            RowStyle::default(),
            false,
            &HomeSessions::new(),
        )
        .unwrap()
        .expect("an unattributed omp pane publishes a reason");
        let PaneQuotaUpdate::Replace(values) = published.quota else {
            panic!("expected replaced quota, got {:?}", published.quota);
        };
        assert_eq!(values.quota_provider, "OMP");
        let reason = values.quota_error.as_deref().unwrap_or_default();
        assert_eq!(reason, "restart pane: no omp session");
        assert!(values.quota_5h.is_empty() && values.quota_week.is_empty());
        assert_eq!(values.quota_headroom, None);
    }

    /// Herdr reports the transcript when a session starts, before the agent
    /// writes it, so a file that is not there is the ordinary first-turn case
    /// and must not be blamed on a missing integration.
    #[test]
    fn an_omp_pane_with_an_unwritten_transcript_names_the_first_turn() {
        let directory = tempdir().unwrap();
        let mut pane = test_pane("w1:p9", Harness::Omp);
        pane.session = Some(crate::herdr::AgentSession {
            kind: Some("path".to_string()),
            value: directory
                .path()
                .join("sessions/project/session.jsonl")
                .to_string_lossy()
                .into_owned(),
        });
        let reason = unattributed_session_reason(&pane).expect("a reason");
        assert_eq!(reason, "first turn writes the omp session");
    }

    /// A transcript the agent has already written to is not waiting for
    /// anything, whatever stopped the route from attributing the pane: a model
    /// switch mid-session, an account this plugin cannot prove pays for it, a
    /// shape it does not parse. Naming a first turn there is a claim no turn
    /// clears, so the pane stays quiet instead.
    #[test]
    fn a_written_transcript_never_blames_the_first_turn() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let mut pane = test_pane("w1:p9", Harness::Omp);
        pane.session = Some(crate::herdr::AgentSession {
            kind: Some("path".to_string()),
            value: path.to_string_lossy().into_owned(),
        });

        std::fs::write(&path, "{\"type\":\"session\"}\n").unwrap();
        assert_eq!(unattributed_session_reason(&pane), None);

        // A file the agent opened but has not written to yet is the ordinary
        // first-turn case still.
        std::fs::write(&path, "").unwrap();
        assert_eq!(
            unattributed_session_reason(&pane).as_deref(),
            Some("first turn writes the omp session")
        );
    }

    /// A transcript path whose state cannot be read — a component replaced by a
    /// file, a permission the plugin does not have — is not evidence that no
    /// turn has happened. The pane keeps its earlier silence rather than
    /// promising that a turn will fix what the file system refused to describe.
    #[test]
    fn an_unstattable_transcript_path_is_not_a_first_turn() {
        let directory = tempdir().unwrap();
        let blocker = directory.path().join("session.jsonl");
        std::fs::write(&blocker, "{\"type\":\"session\"}\n").unwrap();
        let mut pane = test_pane("w1:p9", Harness::Omp);
        pane.session = Some(crate::herdr::AgentSession {
            kind: Some("path".to_string()),
            value: blocker.join("child.jsonl").to_string_lossy().into_owned(),
        });
        assert_eq!(unattributed_session_reason(&pane), None);
    }

    /// The shape the Pi route reaches when the login cannot be proved to pay
    /// for the pane: the transcript is written, the model is known, and the
    /// pane must go back to clearing stale rows rather than promising that a
    /// turn will produce quota.
    #[test]
    fn an_attributed_pane_clears_instead_of_naming_a_first_turn() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        std::fs::write(&path, "{\"type\":\"session\"}\n").unwrap();
        let cache = CacheStore::new(directory.path().join("state"));
        let mut pane = test_pane("w1:p9", Harness::Pi);
        pane.session = Some(crate::herdr::AgentSession {
            kind: Some("path".to_string()),
            value: path.to_string_lossy().into_owned(),
        });
        pane.tokens.insert(
            "quota_week_normal".to_string(),
            "7d  ▰▰▰▱▱▱  42%".to_string(),
        );
        let resolved = route::ResolvedPane {
            resolution: Resolution::Indeterminate,
            identity: Some(crate::herdr::PaneIdentity {
                provider: "Codex".to_string(),
                model: "model-b".to_string(),
            }),
            context: None,
            session_summary: None,
            omp: None,
        };
        let published = resolved_pane_tokens(
            &cache,
            &mut pane,
            resolved,
            CacheStore::now_unix(),
            RowStyle::default(),
            false,
            &HomeSessions::new(),
        )
        .unwrap()
        .expect("an indeterminate pane still publishes");
        assert!(
            matches!(published.quota, PaneQuotaUpdate::Clear),
            "{:?}",
            published.quota
        );
    }

    /// Panes whose quota does not come from a transcript keep their existing
    /// behavior: the arms above them (account quota, console fallback) decide.
    #[test]
    fn only_transcript_harnesses_carry_the_missing_session_reason() {
        for harness in [
            Harness::Claude,
            Harness::Codex,
            Harness::Grok,
            Harness::Agy,
            Harness::OpenCode,
            Harness::Devin,
            Harness::Muse,
            Harness::Cursor,
        ] {
            assert_eq!(
                unattributed_session_reason(&test_pane("w1:p9", harness)),
                None,
                "{harness:?}"
            );
        }
        assert!(unattributed_session_reason(&test_pane("w1:p9", Harness::Pi)).is_some());
    }

    fn low(pairs: &[(&str, u8)]) -> BTreeMap<String, u8> {
        pairs
            .iter()
            .map(|(provider, headroom)| ((*provider).to_string(), *headroom))
            .collect()
    }

    #[test]
    fn failed_new_login_attempts_are_debounced_without_reusing_old_quota() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        for provider in [
            Provider::Codex,
            Provider::Grok,
            Provider::Devin,
            Provider::Muse,
            Provider::Cursor,
            Provider::OpenCodeGo,
        ] {
            cache
                .save(
                    &ProviderSnapshot::new(provider, vec![], 90)
                        .with_account_id(Some("old".into())),
                )
                .unwrap();
            cache
                .mark_refresh_account(provider, 100, Some("old"))
                .unwrap();
            assert!(!should_skip_fetch_for_account(
                &cache,
                provider,
                false,
                110,
                Some("new"),
                None
            )
            .unwrap());
            cache
                .mark_refresh_account(provider, 110, Some("new"))
                .unwrap();
            assert!(
                should_skip_fetch_for_account(&cache, provider, false, 120, Some("new"), None)
                    .unwrap()
            );
            assert!(!cache
                .load(provider)
                .unwrap()
                .unwrap()
                .usable_for_account(Some("new"), None));
            assert!(!should_skip_fetch_for_account(
                &cache,
                provider,
                false,
                170,
                Some("new"),
                None
            )
            .unwrap());
            assert!(
                !should_skip_fetch_for_account(&cache, provider, true, 120, Some("new"), None)
                    .unwrap()
            );
        }
    }

    #[test]
    fn a_settled_provider_gets_a_pass_after_debounce_while_another_keeps_working() {
        let a = "codex-pane".to_string();
        let b = "omp-pane".to_string();
        let mut settling = BTreeMap::new();
        assert!(watch_targets(
            std::slice::from_ref(&b),
            &[a.clone(), b.clone()],
            &mut settling,
            10
        )
        .contains(&a));
        assert!(watch_targets(
            std::slice::from_ref(&b),
            std::slice::from_ref(&b),
            &mut settling,
            40
        )
        .contains(&a));
        assert!(watch_targets(
            std::slice::from_ref(&b),
            std::slice::from_ref(&b),
            &mut settling,
            70
        )
        .contains(&a));
        assert!(settling.is_empty());
        assert!(!watch_targets(
            std::slice::from_ref(&b),
            std::slice::from_ref(&b),
            &mut settling,
            100
        )
        .contains(&a));
    }

    #[test]
    fn an_idle_pane_with_an_expired_window_joins_a_running_watch_pass() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(
                Provider::Codex,
                vec![
                    window(WindowKind::FiveHour, 96.0, 1_000),
                    window(WindowKind::Weekly, 48.0, 10_000),
                ],
                900,
            ))
            .unwrap();
        let panes = [
            test_pane("codex-idle", Harness::Codex),
            test_pane("grok-working", Harness::Grok),
        ];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(affected.contains(&"codex-idle".to_string()));
        assert!(affected.contains(&grok));
    }

    #[test]
    fn a_live_idle_pane_does_not_join_another_providers_watch_pass() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(
                Provider::Codex,
                vec![
                    window(WindowKind::FiveHour, 20.0, 2_000),
                    window(WindowKind::Weekly, 48.0, 10_000),
                ],
                900,
            ))
            .unwrap();
        let panes = [
            test_pane("codex-idle", Harness::Codex),
            test_pane("grok-working", Harness::Grok),
        ];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(!affected.contains(&"codex-idle".to_string()));
        assert_eq!(affected, vec![grok]);
    }

    #[test]
    fn an_expired_idle_pane_stays_out_of_a_narrower_watch_selection() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(
                Provider::Codex,
                vec![window(WindowKind::FiveHour, 96.0, 1_000)],
                900,
            ))
            .unwrap();
        let panes = [
            test_pane("codex-idle", Harness::Codex),
            test_pane("grok-working", Harness::Grok),
        ];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &[Provider::Grok],
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(!affected.contains(&"codex-idle".to_string()));
        assert_eq!(affected, vec![grok]);
    }

    #[test]
    fn an_expired_session_does_not_pull_a_live_sibling_into_the_watch_pass() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Claude, vec![], 900).session_local();
        snapshot.session_windows.insert(
            "live".to_string(),
            vec![window(WindowKind::FiveHour, 20.0, 2_000)],
        );
        snapshot.session_windows.insert(
            "dead".to_string(),
            vec![window(WindowKind::FiveHour, 96.0, 1_000)],
        );
        cache.save(&snapshot).unwrap();
        let panes = [
            test_pane_with_session("claude-live", Harness::Claude, "live"),
            test_pane_with_session("claude-dead", Harness::Claude, "dead"),
            test_pane("grok-working", Harness::Grok),
        ];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(affected.contains(&"claude-dead".to_string()));
        assert!(!affected.contains(&"claude-live".to_string()));
    }

    #[test]
    fn an_idle_pane_follows_its_sessions_new_windows_without_an_agent_event() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Claude, vec![], 900).session_local();
        snapshot.session_windows.insert(
            "sibling".to_string(),
            vec![window(WindowKind::FiveHour, 20.0, 9_000)],
        );
        cache.save(&snapshot).unwrap();

        // Its own session had no stored window, so the pane omitted 5h
        // but still carries identity tokens from a previous publish.
        let mut idle = test_pane_with_session("claude-idle", Harness::Claude, "s1");
        idle.tokens
            .insert("quota_provider".to_string(), "Claude".to_string());
        let panes = [idle, test_pane("grok-working", Harness::Grok)];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();

        let unchanged = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(!unchanged.contains(&"claude-idle".to_string()));

        snapshot.session_windows.insert(
            "s1".to_string(),
            vec![
                window(WindowKind::FiveHour, 40.0, 9_000),
                window(WindowKind::Weekly, 20.0, 90_000),
            ],
        );
        cache.save(&snapshot).unwrap();

        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(affected.contains(&"claude-idle".to_string()));
    }

    #[test]
    fn an_idle_pane_already_showing_the_cached_windows_stays_out_of_the_pass() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Claude, vec![], 900).session_local();
        snapshot.session_windows.insert(
            "s1".to_string(),
            vec![
                window(WindowKind::FiveHour, 40.0, 9_000),
                window(WindowKind::Weekly, 20.0, 90_000),
            ],
        );
        snapshot.session_quota_observations.insert(
            "s1".to_string(),
            vec![
                SessionQuotaObservation {
                    kind: WindowKind::FiveHour,
                    observed_at_unix: Some(1_000),
                    api_generation: Some("generation-a".to_string()),
                },
                SessionQuotaObservation {
                    kind: WindowKind::Weekly,
                    observed_at_unix: Some(1_000),
                    api_generation: Some("generation-a".to_string()),
                },
            ],
        );
        cache.save(&snapshot).unwrap();

        let row = publish_row(&cache);
        let values = MetadataTokens::from_snapshot_for_pane(
            &snapshot,
            1_001,
            Some("s1"),
            row.percent,
            row.shape,
        );
        assert_eq!(
            values.quota_5h_severity,
            Some(crate::model::Severity::Normal)
        );
        assert_eq!(
            values.quota_week_severity,
            Some(crate::model::Severity::Normal)
        );
        let mut idle = test_pane_with_session("claude-idle", Harness::Claude, "s1");
        idle.tokens
            .insert("quota_5h_normal".to_string(), values.quota_5h.clone());
        idle.tokens
            .insert("quota_week_normal".to_string(), values.quota_week.clone());
        idle.tokens.insert(
            "quota_headroom".to_string(),
            format!("{:03}", values.quota_headroom.unwrap()),
        );
        let panes = [idle, test_pane("grok-working", Harness::Grok)];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();

        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert_eq!(affected, vec![grok]);
    }

    #[test]
    fn new_windows_for_one_session_leave_another_sessions_idle_pane_alone() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut snapshot = ProviderSnapshot::new(Provider::Claude, vec![], 900).session_local();
        cache.save(&snapshot).unwrap();

        let mut first = test_pane_with_session("claude-first", Harness::Claude, "s1");
        first
            .tokens
            .insert("quota_provider".to_string(), "Claude".to_string());
        let mut second = test_pane_with_session("claude-second", Harness::Claude, "s2");
        second
            .tokens
            .insert("quota_provider".to_string(), "Claude".to_string());
        let panes = [first, second, test_pane("grok-working", Harness::Grok)];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();

        snapshot.session_windows.insert(
            "s1".to_string(),
            vec![window(WindowKind::FiveHour, 40.0, 9_000)],
        );
        cache.save(&snapshot).unwrap();

        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert!(affected.contains(&"claude-first".to_string()));
        assert!(!affected.contains(&"claude-second".to_string()));
    }

    #[test]
    fn an_idle_claude_pane_follows_the_statusline_mailbox_ahead_of_the_refresh_copy() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(Provider::Claude, vec![], 100).session_local())
            .unwrap();
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![
                        window(WindowKind::FiveHour, 4.0, 9_000),
                        window(WindowKind::Weekly, 26.0, 90_000),
                    ],
                    500,
                )
                .session_local(),
                &serde_json::json!({"session_id": "s1"}),
            )
            .unwrap();

        let mut idle = test_pane_with_session("claude-idle", Harness::Claude, "s1");
        idle.tokens
            .insert("quota_provider".to_string(), "Claude".to_string());
        let panes = [idle, test_pane("grok-working", Harness::Grok)];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            501,
        );
        assert!(affected.contains(&"claude-idle".to_string()));
    }

    #[test]
    fn a_newer_statusline_mailbox_is_what_a_publish_renders() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(Provider::Claude, vec![], 100).session_local())
            .unwrap();
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![
                        window(WindowKind::FiveHour, 4.0, 9_000),
                        window(WindowKind::Weekly, 26.0, 90_000),
                    ],
                    500,
                )
                .session_local(),
                &serde_json::json!({"session_id": "s1"}),
            )
            .unwrap();
        let displayed = provider_snapshot_for_display(&cache, Provider::Claude)
            .unwrap()
            .unwrap();
        assert!(
            !displayed.windows_for_session(Some("s1")).is_empty(),
            "publish must render the newer mailbox, not the empty refresh copy"
        );
        assert!(displayed.windows_for_session(Some("s2")).is_empty());

        // No plugin tokens yet, so this pane is not drift. Membership must
        // not wake every unpublished Claude pane; the icon publish renders
        // the mailbox above.
        let idle = test_pane_with_session("claude-idle", Harness::Claude, "s1");
        let panes = [idle, test_pane("grok-working", Harness::Grok)];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            501,
        );
        assert!(!affected.contains(&"claude-idle".to_string()));
        assert_eq!(affected, vec![grok]);
    }

    #[test]
    fn an_idle_claude_pane_showing_the_mailbox_ignores_a_stale_refresh_copy() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(Provider::Claude, vec![], 100).session_local())
            .unwrap();
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![
                        window(WindowKind::FiveHour, 4.0, 9_000),
                        window(WindowKind::Weekly, 26.0, 90_000),
                    ],
                    1_000,
                )
                .session_local(),
                &serde_json::json!({"session_id": "s1"}),
            )
            .unwrap();
        let mailbox = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        let row = publish_row(&cache);
        let values = MetadataTokens::from_snapshot_for_pane(
            &mailbox,
            1_001,
            Some("s1"),
            row.percent,
            row.shape,
        );
        let mut idle = test_pane_with_session("claude-idle", Harness::Claude, "s1");
        idle.tokens
            .insert("quota_5h_normal".to_string(), values.quota_5h.clone());
        idle.tokens
            .insert("quota_week_normal".to_string(), values.quota_week.clone());
        idle.tokens.insert(
            "quota_headroom".to_string(),
            format!("{:03}", values.quota_headroom.unwrap()),
        );
        let panes = [idle, test_pane("grok-working", Harness::Grok)];
        let grok = "grok-working".to_string();
        let mut settling = BTreeMap::new();
        let affected = watch_pass_ids(
            &cache,
            &panes,
            &Provider::ALL,
            std::slice::from_ref(&grok),
            std::slice::from_ref(&grok),
            &mut settling,
            1_001,
        );
        assert_eq!(affected, vec![grok]);
    }

    #[test]
    fn a_newer_statusline_mailbox_is_not_held_by_refresh_debounce() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(&ProviderSnapshot::new(Provider::Claude, vec![], 100).session_local())
            .unwrap();
        cache
            .mark_refresh_account(Provider::Claude, 1_000, None)
            .unwrap();
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![window(WindowKind::FiveHour, 4.0, 9_000)],
                    1_050,
                )
                .session_local(),
                &serde_json::json!({"session_id": "s1"}),
            )
            .unwrap();
        assert!(!should_skip_fetch(&cache, Provider::Claude, false, 1_040).unwrap());

        cache
            .save(&ProviderSnapshot::new(Provider::Claude, vec![], 1_050).session_local())
            .unwrap();
        assert!(should_skip_fetch(&cache, Provider::Claude, false, 1_040).unwrap());
    }

    #[test]
    fn omp_panes_keep_both_accounts_from_one_debounced_report() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let target = BillingTarget::omp(std::path::Path::new(".omp/agent"), "anthropic");
        let mut usage = omp_provider::ProviderUsage::default();
        for (pin, used) in [("a", 20.0), ("b", 80.0)] {
            usage.accounts.push(omp_provider::AccountUsage {
                pin: Some(pin.to_string()),
                windows: vec![UsageWindow::new(WindowKind::Weekly, used, None).unwrap()],
                fetched_at_unix: 100,
            });
        }
        cache.save_omp_usage(&target, &usage).unwrap();
        cache.mark_refresh_target(&target, 100).unwrap();
        for (pin, expected) in [
            ("a", "7d 80%"),
            ("b", "7d 20%"),
            ("a", "7d 80%"),
            ("unknown", ""),
        ] {
            let evidence = OmpEvidence {
                paths: crate::omp::OmpPaths {
                    agent_dir: dir.path().into(),
                    sessions: dir.path().join("sessions"),
                },
                provider_id: "anthropic".to_string(),
                account_pin: Some(pin.to_string()),
                credential_id: None,
            };
            let update = omp_quota_with_refresh(
                &cache,
                &target,
                &evidence,
                110,
                RowStyle::default(),
                false,
                |_, _, _, _| panic!("must not spawn once per account"),
            );
            assert!(
                matches!(update, Some(PaneQuotaUpdate::Replace(values)) if values.quota_week == expected)
            );
        }
    }

    /// Two omp profiles on one provider are two credential pools. A row id
    /// is only meaningful in the pool that reported it, so a profile never
    /// reads another's report and never waits out another's debounce.
    #[test]
    fn omp_profiles_on_one_provider_never_share_a_report_or_a_debounce() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let evidence = |agent_dir: &str, credential: Option<&str>| OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: dir.path().join(agent_dir),
                sessions: dir.path().join(agent_dir).join("sessions"),
            },
            provider_id: "opencode-go".to_string(),
            account_pin: None,
            credential_id: credential.map(str::to_string),
        };
        let key = |used: f64| omp_provider::AccountUsage {
            pin: None,
            windows: vec![UsageWindow::new(WindowKind::Weekly, used, None).unwrap()],
            fetched_at_unix: 100,
        };
        // The plan profile has one OpenCode Go key, the pool profile two.
        for (agent_dir, accounts) in [
            (".omp/profiles/plan/agent", vec![key(10.0)]),
            (".omp/profiles/pool/agent", vec![key(10.0), key(100.0)]),
        ] {
            let target = BillingTarget::omp(&dir.path().join(agent_dir), "opencode-go");
            let usage = omp_provider::ProviderUsage {
                accounts,
                ..Default::default()
            };
            cache.save_omp_usage(&target, &usage).unwrap();
            cache.mark_refresh_target(&target, 100).unwrap();
        }
        let quota = |evidence: &OmpEvidence, refresh: &dyn Fn() -> OmpUsage| {
            let target = BillingTarget::omp(&evidence.paths.agent_dir, "opencode-go");
            match omp_quota_with_refresh(
                &cache,
                &target,
                evidence,
                110,
                RowStyle::default(),
                false,
                |_, _, _, _| refresh(),
            ) {
                Some(PaneQuotaUpdate::Replace(values)) => values,
                _ => panic!("expected replacement"),
            }
        };

        // Within the debounce, a profile with one key reads that key.
        let debounced = || panic!("debounced refresh must not run");
        let plan = evidence(".omp/profiles/plan/agent", Some("3"));
        assert_eq!(quota(&plan, &debounced).quota_week, "7d 90%");
        // Several keys and nothing naming this pane's: the pool, never a
        // guess, and never a window that could rank the pane.
        let pooled = quota(&evidence(".omp/profiles/pool/agent", Some("3")), &debounced);
        assert_eq!(pooled.quota_week, "");
        assert_eq!(pooled.quota_headroom, None);
        assert_eq!(pooled.quota_error.as_deref(), Some("1/2 keys usable"));
        // An unstamped reply came from a key outside the pool, and a pinned
        // OAuth login is not one of its keys.
        let unstamped = quota(&evidence(".omp/profiles/pool/agent", None), &debounced);
        let mut pinned = evidence(".omp/profiles/pool/agent", Some("3"));
        pinned.account_pin = Some("oauth-pin".to_string());
        for values in [unstamped, quota(&pinned, &debounced)] {
            assert_eq!(values.quota_week, "");
            assert_eq!(
                values.quota_error.as_deref(),
                Some("quota account is not confirmed")
            );
        }

        // Another profile's credential 3 is another key: it refreshes for
        // itself and does not borrow the plan profile's only key.
        let ran = std::cell::Cell::new(false);
        let impl_pane = evidence(".omp/profiles/impl/agent", Some("3"));
        let values = quota(&impl_pane, &|| {
            ran.set(true);
            OmpUsage::Unknown
        });
        assert!(ran.get(), "another profile's debounce must not apply");
        assert_eq!(values.quota_week, "");
    }

    /// A fresh report and the debounced one must say the same thing about a
    /// key pane, or every refresh rewrites its row. An OAuth login omp could
    /// not fetch is not this pane, so it does not turn the pool into
    /// "no quota data".
    #[test]
    fn a_key_pane_reads_the_pool_before_an_unrelated_oauth_failure() {
        let key = |used: f64| omp_provider::AccountUsage {
            pin: None,
            windows: vec![UsageWindow::new(WindowKind::Weekly, used, None).unwrap()],
            fetched_at_unix: 100,
        };
        let usage = omp_provider::ProviderUsage {
            accounts: vec![key(10.0), key(100.0)],
            has_api_key: false,
            oauth_without_usage_pins: vec![Some("oauth-pin".to_string())],
        };
        let mut evidence = OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: ".omp/agent".into(),
                sessions: ".omp/agent/sessions".into(),
            },
            provider_id: "opencode-go".to_string(),
            account_pin: None,
            credential_id: Some("3".to_string()),
        };
        assert!(matches!(
            omp_unattributed(&usage, &evidence, 110),
            OmpUsage::Pool(summary) if summary == "1/2 keys usable"
        ));
        // The OAuth login itself still reads as omp's explicit failure.
        evidence.account_pin = Some("oauth-pin".to_string());
        assert!(matches!(
            omp_unattributed(&usage, &evidence, 110),
            OmpUsage::Unavailable
        ));
    }

    #[test]
    fn legacy_statusline_mailbox_is_migrated_from_raw_session_evidence() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let legacy = serde_json::json!({
            "snapshot": { "provider":"claude", "source":"claude-statusline", "fetched_at_unix":100,
                "windows": [{"kind":"weekly","used_percent":99.0,"remaining_percent":1.0}],
                "session_windows": {"other":[{"kind":"weekly","used_percent":99.0,"remaining_percent":1.0}]}
            },
            "payload": {"session_id":"current", "rate_limits":{"seven_day":{"used_percentage":20.0}}}
        });
        std::fs::write(
            dir.path().join("claude-statusline.observation.json"),
            legacy.to_string(),
        )
        .unwrap();
        let fetched = load_statusline_snapshot(&cache, Provider::Claude).unwrap();
        assert!(fetched.snapshot.session_quota_only);
        assert_eq!(
            fetched
                .snapshot
                .window(WindowKind::Weekly)
                .unwrap()
                .used_percent,
            20.0
        );
        assert!(fetched.snapshot.session_windows.is_empty());
        assert_eq!(fetched.session_id.as_deref(), Some("current"));
    }

    #[test]
    fn an_agy_mailbox_reapplies_pool_rows_without_touching_another_session() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let observation = serde_json::json!({
            "snapshot": {
                "provider": "agy",
                "source": "agy-statusline",
                "fetched_at_unix": 10,
                "session_quota_only": true,
                "windows": [
                    {"kind":"five_hour","used_percent":14.0,"remaining_percent":86.0,"source_label":"g7d"},
                    {"kind":"weekly","used_percent":30.0,"remaining_percent":70.0,"source_label":"cla"},
                    {"kind":"monthly","used_percent":4.0,"remaining_percent":96.0,"source_label":"g5h"}
                ],
                "session_windows": {
                    "w1:p1": [
                        {"kind":"five_hour","used_percent":14.0,"remaining_percent":86.0,"source_label":"g7d"},
                        {"kind":"weekly","used_percent":30.0,"remaining_percent":70.0,"source_label":"cla"},
                        {"kind":"monthly","used_percent":4.0,"remaining_percent":96.0,"source_label":"g5h"}
                    ],
                    "w1:p2": [
                        {"kind":"five_hour","used_percent":10.0,"remaining_percent":90.0,"source_label":"gem"}
                    ]
                }
            },
            "payload": {
                "session_id": "w1:p1",
                "quota": {
                    "gemini-5h": {"remaining_fraction": 0.96},
                    "gemini-weekly": {"remaining_fraction": 0.86},
                    "3p-5h": {"remaining_fraction": 0.70},
                    "3p-weekly": {"remaining_fraction": 0.88}
                }
            }
        });
        std::fs::write(
            dir.path().join("agy-statusline.observation.json"),
            observation.to_string(),
        )
        .unwrap();
        let fetched = load_statusline_snapshot(&cache, Provider::Agy).unwrap();
        let labels: Vec<_> = fetched
            .snapshot
            .windows
            .iter()
            .map(UsageWindow::display_label)
            .collect();
        assert_eq!(labels, ["g5h", "g7d", "c5h", "c7d"]);
        let own = fetched.snapshot.session_windows.get("w1:p1").unwrap();
        assert_eq!(
            own.iter()
                .map(UsageWindow::display_label)
                .collect::<Vec<_>>(),
            ["g5h", "g7d", "c5h", "c7d"]
        );
        assert_eq!(
            fetched.snapshot.session_windows.get("w1:p2").unwrap()[0].display_label(),
            "gem"
        );
    }

    #[test]
    fn a_provider_below_the_threshold_is_warned_about_once_until_it_recovers() {
        let alert = LowQuotaAlert::parse("10").unwrap();
        let (warn, state) = low_quota_transitions(alert, &low(&[("Claude", 8)]), &[]);
        assert_eq!(warn, vec!["Claude".to_string()]);
        assert_eq!(state, vec!["Claude".to_string()]);

        // Still low: remembered, and silent.
        let (warn, state) = low_quota_transitions(alert, &low(&[("Claude", 3)]), &state);
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(state, vec!["Claude".to_string()]);

        // Recovered above the threshold: re-armed.
        let (warn, state) = low_quota_transitions(alert, &low(&[("Claude", 40)]), &state);
        assert!(warn.is_empty(), "{warn:?}");
        assert!(state.is_empty(), "{state:?}");

        let (warn, _) = low_quota_transitions(alert, &low(&[("Claude", 9)]), &state);
        assert_eq!(warn, vec!["Claude".to_string()]);
    }

    /// Closing the last pane of a provider must not re-arm its warning: the
    /// quota did not recover, the window into it just went away.
    #[test]
    fn a_provider_with_no_pane_in_this_pass_keeps_its_state() {
        let alert = LowQuotaAlert::parse("20").unwrap();
        let previous = vec!["Codex".to_string()];
        let (warn, state) = low_quota_transitions(alert, &low(&[("Claude", 90)]), &previous);
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(state, previous);
    }

    #[test]
    fn the_threshold_is_inclusive_and_off_never_warns() {
        let alert = LowQuotaAlert::parse("10").unwrap();
        let (warn, _) = low_quota_transitions(alert, &low(&[("Grok", 10)]), &[]);
        assert_eq!(warn, vec!["Grok".to_string()]);
        let (warn, _) = low_quota_transitions(alert, &low(&[("Grok", 11)]), &[]);
        assert!(warn.is_empty(), "{warn:?}");
        let (warn, _) = low_quota_transitions(LowQuotaAlert::OFF, &low(&[("Grok", 0)]), &[]);
        assert!(warn.is_empty(), "{warn:?}");
    }

    /// Several panes on one provider are one quota, so they are one warning,
    /// reported at the lowest headroom any of them saw.
    #[test]
    fn panes_sharing_a_provider_collapse_to_one_entry() {
        let tokens = |provider: &str, headroom: Option<u8>| {
            let mut values = MetadataTokens::unavailable(Provider::Claude, "test");
            values.quota_provider = provider.to_string();
            values.quota_headroom = headroom;
            PaneTokens {
                pane_id: format!("w1:{provider}{headroom:?}"),
                quota: PaneQuotaUpdate::Replace(Box::new(values)),
                identity: None,
                context: None,
                show_account_quota: true,
            }
        };
        let lowest = lowest_headroom_by_provider(&[
            tokens("Claude", Some(40)),
            tokens("Claude", Some(12)),
            tokens("Codex", None),
        ]);
        assert_eq!(lowest, low(&[("Claude", 12)]));
    }

    fn quota_tokens(pane_id: &str, provider: &str, headroom: Option<u8>) -> PaneTokens {
        let mut values = MetadataTokens::unavailable(Provider::Claude, "test");
        values.quota_provider = provider.to_string();
        values.quota_headroom = headroom;
        if headroom.is_some() {
            values.quota_week = "7d 12%".to_string();
        }
        PaneTokens {
            pane_id: pane_id.to_string(),
            quota: PaneQuotaUpdate::Replace(Box::new(values)),
            identity: None,
            context: None,
            show_account_quota: true,
        }
    }

    #[test]
    fn one_vendor_quota_row_stays_on_the_stable_pane() {
        let mut tokens = vec![
            quota_tokens("w1:p1", "Grok", Some(87)),
            quota_tokens("w1:p2", "Grok", Some(87)),
            quota_tokens("w1:p3", "Claude", Some(40)),
        ];
        let mut panes = vec![
            test_pane("w1:p1", Harness::Grok),
            test_pane("w1:p2", Harness::Grok),
            test_pane("w1:p3", Harness::Claude),
        ];
        panes[1].focused = true;
        mark_one_quota_row_per_vendor(&mut tokens, &panes, PanelOrder::Quota);
        assert!(tokens[0].show_account_quota);
        assert!(!tokens[1].show_account_quota);
        assert!(tokens[2].show_account_quota);
    }

    #[test]
    fn focusing_another_tab_does_not_move_the_vendor_quota_row() {
        let mut tokens = vec![
            quota_tokens("w1:p1", "Grok", Some(87)),
            quota_tokens("w1:p2", "Grok", Some(87)),
        ];
        let mut panes = vec![
            test_pane("w1:p1", Harness::Grok),
            test_pane("w1:p2", Harness::Grok),
        ];
        panes[1].status = AgentStatus::Working;
        panes[1].focused = true;
        mark_one_quota_row_per_vendor(&mut tokens, &panes, PanelOrder::Quota);
        assert!(tokens[0].show_account_quota);
        assert!(!tokens[1].show_account_quota);
    }

    #[test]
    fn a_lone_vendor_pane_keeps_its_quota_row() {
        let mut tokens = vec![quota_tokens("w1:p1", "Grok", Some(87))];
        let panes = vec![test_pane("w1:p1", Harness::Grok)];
        mark_one_quota_row_per_vendor(&mut tokens, &panes, PanelOrder::Quota);
        assert!(tokens[0].show_account_quota);
    }

    #[test]
    fn claude_panes_without_a_recorded_account_keep_their_own_quota_rows() {
        let mut tokens = vec![
            quota_tokens("w1:p1", "Claude", Some(40)),
            quota_tokens("w1:p2", "Claude", Some(12)),
        ];
        let panes = vec![
            test_pane("w1:p1", Harness::Claude),
            test_pane("w1:p2", Harness::Claude),
        ];
        mark_one_quota_row_per_vendor(&mut tokens, &panes, PanelOrder::Quota);
        assert!(tokens[0].show_account_quota);
        assert!(tokens[1].show_account_quota);
    }

    /// Under Herdr's own order a pane drawn between two Grok tabs splits
    /// them, so each keeps its quota rather than pointing at a row that is
    /// drawn somewhere else.
    #[test]
    fn panes_split_by_herdrs_own_order_each_keep_their_quota_row() {
        let mut tokens = vec![
            quota_tokens("w1:p1", "Grok", Some(87)),
            quota_tokens("w1:p3", "Grok", Some(87)),
        ];
        let panes = vec![
            test_pane("w1:p1", Harness::Grok),
            test_pane("w1:p2", Harness::Muse),
            test_pane("w1:p3", Harness::Grok),
        ];
        mark_one_quota_row_per_vendor(&mut tokens, &panes, PanelOrder::Layout);
        assert!(tokens[0].show_account_quota);
        assert!(tokens[1].show_account_quota);
        mark_one_quota_row_per_vendor(&mut tokens, &panes, PanelOrder::Quota);
        assert!(tokens[0].show_account_quota);
        assert!(!tokens[1].show_account_quota);
    }

    #[test]
    fn opencode_panes_without_a_resolved_payer_keep_their_own_rows() {
        let mut go = quota_tokens("w1:p1", "OpenCode Go", Some(40));
        go.identity = Some(crate::herdr::PaneIdentity {
            provider: "OpenCode Go".to_string(),
            model: "kimi-k2.5".to_string(),
        });
        let mut tokens = vec![go, quota_tokens("w1:p2", "OpenCode", Some(40))];
        let mut panes = vec![
            test_pane("w1:p1", Harness::OpenCode),
            test_pane("w1:p2", Harness::OpenCode),
        ];
        panes[1].focused = true;
        mark_one_quota_row_per_vendor(&mut tokens, &panes, PanelOrder::Quota);
        assert!(tokens[0].show_account_quota);
        assert!(tokens[1].show_account_quota);
    }

    #[test]
    fn each_space_keeps_its_own_vendor_row() {
        let mut other = test_pane("w9:p1", Harness::Grok);
        other.workspace_id = "w9".to_string();
        let mut tokens = vec![
            quota_tokens("w1:p1", "Grok", Some(87)),
            quota_tokens("w9:p1", "Grok", Some(87)),
        ];
        let mut panes = vec![test_pane("w1:p1", Harness::Grok), other];
        panes[0].focused = true;
        mark_one_quota_row_per_vendor(&mut tokens, &panes, PanelOrder::Quota);
        assert!(tokens[0].show_account_quota);
        assert!(tokens[1].show_account_quota);
    }

    #[test]
    fn a_stale_same_space_sibling_is_queued_to_drop_windows() {
        let mut focused = test_pane("w5:pA", Harness::Grok);
        focused.focused = true;
        focused.workspace_id = "w5".to_string();
        let mut extra = test_pane("w5:pD", Harness::Grok);
        extra.workspace_id = "w5".to_string();
        extra
            .tokens
            .insert("quota_week_inline_normal".to_string(), "7d 54%".to_string());
        let tokens = vec![quota_tokens("w5:pA", "Grok", Some(54))];
        let extras = vendor_row_sync_extras(&tokens, &[focused, extra], PanelOrder::Quota);
        assert_eq!(extras.len(), 1, "{extras:?}");
        assert_eq!(extras[0].pane_id, "w5:pD");
        assert!(!extras[0].show_account_quota);
    }

    #[test]
    fn a_flat_representative_is_queued_when_a_sibling_joins() {
        let mut head = test_pane("w9:p1", Harness::Cursor);
        head.workspace_id = "w9".to_string();
        head.tokens
            .insert("quota_icon".to_string(), "x".to_string());
        head.tokens.insert(
            "quota_provider_model".to_string(),
            "Cursor/default".to_string(),
        );
        head.tokens
            .insert("quota_week_danger".to_string(), "7d 0%".to_string());
        let mut child = test_pane("w9:p7", Harness::Cursor);
        child.workspace_id = "w9".to_string();
        let tokens = vec![quota_tokens("w9:p7", "Cursor", Some(0))];
        let extras = vendor_row_sync_extras(&tokens, &[head, child], PanelOrder::Quota);
        assert_eq!(extras.len(), 1, "{extras:?}");
        assert_eq!(extras[0].pane_id, "w9:p1");
        assert!(extras[0].show_account_quota);
    }

    #[test]
    fn a_nested_head_with_share_windows_is_not_queued_from_a_child_event() {
        let mut head = test_pane("w5:pA", Harness::Grok);
        head.workspace_id = "w5".to_string();
        head.tokens.insert(
            "quota_share_week_inline_normal".to_string(),
            "7d 54%".to_string(),
        );
        let mut child = test_pane("w5:pD", Harness::Grok);
        child.workspace_id = "w5".to_string();
        child.focused = true;
        let tokens = vec![quota_tokens("w5:pD", "Grok", Some(54))];
        let stack = vendor_stack_keys(&[head.clone(), child.clone()], &tokens, PanelOrder::Quota);
        head.tokens
            .insert(STACK_TOKEN.to_string(), stack["w5:pA"].clone());
        let extras = vendor_row_sync_extras(&tokens, &[head, child], PanelOrder::Quota);
        assert!(
            extras.iter().all(|extra| extra.pane_id != "w5:pA"),
            "share tokens already count as account windows: {extras:?}"
        );
    }

    #[test]
    fn a_nested_head_is_queued_when_a_child_event_moves_its_stack() {
        let mut head = test_pane("w5:pA", Harness::Grok);
        head.workspace_id = "w5".to_string();
        head.tokens.insert(
            "quota_share_week_inline_normal".to_string(),
            "7d 54%".to_string(),
        );
        head.tokens
            .insert("quota_headroom".to_string(), "054".to_string());
        let mut child = test_pane("w5:pD", Harness::Grok);
        child.workspace_id = "w5".to_string();
        child.focused = true;
        let before = vec![quota_tokens("w5:pD", "Grok", Some(54))];
        let settled = vendor_stack_keys(&[head.clone(), child.clone()], &before, PanelOrder::Quota);
        head.tokens
            .insert(STACK_TOKEN.to_string(), settled["w5:pA"].clone());
        assert!(
            vendor_row_sync_extras(&before, &[head.clone(), child.clone()], PanelOrder::Quota)
                .is_empty()
        );

        let after = vec![quota_tokens("w5:pD", "Grok", Some(34))];
        let moved = vendor_stack_keys(&[head.clone(), child.clone()], &after, PanelOrder::Quota);
        assert!(moved["w5:pD"] < settled["w5:pA"], "{moved:?} {settled:?}");
        let extras = vendor_row_sync_extras(&after, &[head, child], PanelOrder::Quota);
        assert_eq!(extras.len(), 1, "{extras:?}");
        assert_eq!(extras[0].pane_id, "w5:pA");
        assert!(matches!(extras[0].quota, PaneQuotaUpdate::Preserve));
        assert!(extras[0].show_account_quota);
    }

    fn published_pane(
        id: &str,
        workspace: &str,
        harness: Harness,
        tokens: &[(&str, &str)],
    ) -> AgentPane {
        let mut pane = test_pane(id, harness);
        pane.workspace_id = workspace.to_string();
        pane.tokens = tokens
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        pane
    }

    const FLAT_CLAUDE: [(&str, &str); 4] = [
        ("quota_group", "~"),
        ("quota_icon", "x"),
        ("quota_provider_model", "Claude/Opus 5.5"),
        ("quota_5h_normal", "5h 77%"),
    ];

    const NESTED_HEAD: [(&str, &str); 4] = [
        ("quota_group", "~"),
        ("quota_icon", "x"),
        ("quota_provider", "Grok"),
        ("quota_share_5h_normal", "5h 77%"),
    ];

    #[test]
    fn a_nested_head_left_alone_marks_its_space_for_layout() {
        let survivor = published_pane("w1:p1", "w1", Harness::Grok, &NESTED_HEAD);
        let elsewhere = published_pane("w2:p1", "w2", Harness::Claude, &FLAT_CLAUDE);
        assert_eq!(
            stale_layout_workspaces(&[survivor, elsewhere], PanelOrder::Quota),
            BTreeSet::from(["w1".to_string()])
        );
    }

    /// Two Claude tabs nested before their accounts were told apart: neither
    /// shares a row now, so the old head styling must be repaired.
    #[test]
    fn a_nested_head_whose_payer_is_unknown_marks_its_space_for_layout() {
        let head = published_pane(
            "w1:p1",
            "w1",
            Harness::Claude,
            &[
                ("quota_group", "~"),
                ("quota_icon", "x"),
                ("quota_provider", "Claude"),
                ("quota_share_5h_normal", "5h 77%"),
            ],
        );
        let child = published_pane(
            "w1:p2",
            "w1",
            Harness::Claude,
            &[("quota_model", "Opus 5.5"), ("quota_5h_normal", "5h 40%")],
        );
        assert_eq!(
            stale_layout_workspaces(&[head, child], PanelOrder::Quota),
            BTreeSet::from(["w1".to_string()])
        );
    }

    #[test]
    fn a_steady_flat_pane_needs_no_layout_pass() {
        let pane = published_pane("w1:p1", "w1", Harness::Claude, &FLAT_CLAUDE);
        assert!(stale_layout_workspaces(&[pane], PanelOrder::Quota).is_empty());
    }

    #[test]
    fn a_steady_nested_pair_needs_no_layout_pass() {
        let head = published_pane("w1:p1", "w1", Harness::Grok, &NESTED_HEAD);
        let child = published_pane("w1:p2", "w1", Harness::Grok, &[("quota_model", "grok-4")]);
        assert!(stale_layout_workspaces(&[head, child], PanelOrder::Quota).is_empty());
    }

    /// Herdr's own order drew a third pane between the pair, so it is no
    /// longer one group.
    #[test]
    fn a_nested_pair_split_by_herdrs_own_order_needs_a_layout_pass() {
        let head = published_pane("w1:p1", "w1", Harness::Grok, &NESTED_HEAD);
        let between = published_pane("w1:p2", "w1", Harness::Claude, &FLAT_CLAUDE[1..]);
        let child = published_pane("w1:p3", "w1", Harness::Grok, &[("quota_model", "grok-4")]);
        let panes = [head, between, child];
        assert!(stale_layout_workspaces(&panes, PanelOrder::Quota).is_empty());
        assert_eq!(
            stale_layout_workspaces(&panes, PanelOrder::Layout),
            BTreeSet::from(["w1".to_string()])
        );
    }

    /// A tab whose payer changed this turn (here: no longer a Grok) leaves its
    /// old group in the same pass. The head it left behind is now alone and
    /// must drop its shared rows now, not at its own next event; a steady pane
    /// and a pane in another Space are not written.
    #[test]
    fn a_head_left_alone_by_a_payer_change_is_restyled_in_the_same_pass() {
        let head = published_pane("w1:p1", "w1", Harness::Grok, &NESTED_HEAD);
        let leaver = published_pane("w1:p2", "w1", Harness::Claude, &FLAT_CLAUDE[1..]);
        let steady = published_pane("w1:p3", "w1", Harness::Claude, &FLAT_CLAUDE[1..]);
        let elsewhere = published_pane("w2:p1", "w2", Harness::Grok, &NESTED_HEAD);
        let inventory = [head, leaver.clone(), steady, elsewhere];
        let left = left_behind_panes(&inventory, &[leaver], PanelOrder::Quota);
        assert_eq!(
            left.iter()
                .map(|pane| pane.pane_id.as_str())
                .collect::<Vec<_>>(),
            ["w1:p1"]
        );
    }

    /// The tabs view sorts by tab position. A tab that moves shifts the keys
    /// of the panes around it without changing any group, and that alone has
    /// to be republished.
    #[test]
    fn a_tab_move_under_the_tabs_order_needs_a_layout_pass() {
        let with_stack = |tokens: &[(&'static str, &'static str)], stack: &'static str| {
            let mut tokens = tokens.to_vec();
            tokens.push((STACK_TOKEN, stack));
            tokens
        };
        let flat = published_pane(
            "w1:p0",
            "w1",
            Harness::Claude,
            &with_stack(&FLAT_CLAUDE[1..], "0000000"),
        );
        let head = published_pane(
            "w1:p1",
            "w1",
            Harness::Grok,
            &with_stack(&NESTED_HEAD, "0010001"),
        );
        let child = published_pane(
            "w1:p2",
            "w1",
            Harness::Grok,
            &with_stack(&[("quota_model", "grok-4")], "0011002"),
        );
        let steady = [flat.clone(), head.clone(), child.clone()];
        assert!(stale_layout_workspaces(&steady, PanelOrder::Tabs).is_empty());

        let moved = [head, child, flat];
        assert_eq!(
            stale_layout_workspaces(&moved, PanelOrder::Tabs),
            BTreeSet::from(["w1".to_string()])
        );
        // The quota view keys on headroom, so a move alone is not stale there.
        assert!(stale_layout_workspaces(&moved, PanelOrder::Quota).is_empty());
    }

    #[test]
    fn a_space_whose_header_pane_left_needs_a_layout_pass() {
        let survivor = published_pane(
            "w3:p2",
            "w3",
            Harness::Pi,
            &[("quota_icon", "x"), ("quota_provider_model", "Codex/gpt-5")],
        );
        assert_eq!(
            stale_layout_workspaces(&[survivor], PanelOrder::Quota),
            BTreeSet::from(["w3".to_string()])
        );
    }

    #[test]
    fn a_header_pane_moved_into_a_headed_space_needs_a_layout_pass() {
        let resident = published_pane("w1:p1", "w1", Harness::Claude, &FLAT_CLAUDE);
        let moved = published_pane(
            "w1:p9",
            "w1",
            Harness::Pi,
            &[
                ("quota_group", "other"),
                ("quota_icon", "x"),
                ("quota_provider_model", "Codex/gpt-5"),
            ],
        );
        assert_eq!(
            stale_layout_workspaces(&[resident, moved], PanelOrder::Quota),
            BTreeSet::from(["w1".to_string()])
        );
    }

    #[test]
    fn a_released_agent_changes_the_layout() {
        let event = serde_json::json!({
            "event": "pane_agent_detected",
            "data": {
                "type": "pane_agent_detected",
                "pane_id": "w1:p2",
                "workspace_id": "w1",
                "agent": null,
                "released": true
            }
        });
        assert!(event_changes_layout(&event));
    }

    #[test]
    fn another_agent_in_the_same_pane_changes_the_layout() {
        let event = serde_json::json!({
            "data": {
                "type": "pane_agent_detected",
                "pane_id": "w1:p2",
                "workspace_id": "w1",
                "agent": "omp"
            }
        });
        assert!(event_changes_layout(&event));
    }

    #[test]
    fn a_status_change_leaves_the_layout_alone() {
        let event = serde_json::json!({
            "event": "pane_agent_status_changed",
            "data": {
                "type": "pane_agent_status_changed",
                "pane_id": "w1:p2",
                "workspace_id": "w1",
                "agent": "claude",
                "agent_status": "working"
            }
        });
        assert!(!event_changes_layout(&event));
    }

    #[test]
    fn a_pane_the_plugin_never_published_needs_no_layout_pass() {
        let pane = published_pane("w4:p1", "w4", Harness::Pi, &[]);
        assert!(stale_layout_workspaces(&[pane], PanelOrder::Quota).is_empty());
    }

    #[test]
    fn vendor_sync_does_not_queue_a_different_vendor() {
        let mut grok = test_pane("w5:pA", Harness::Grok);
        grok.workspace_id = "w5".to_string();
        let mut extra_grok = test_pane("w5:pD", Harness::Grok);
        extra_grok.workspace_id = "w5".to_string();
        extra_grok
            .tokens
            .insert("quota_week_inline_normal".to_string(), "7d 54%".to_string());
        let mut codex = test_pane("w5:pB", Harness::Codex);
        codex.workspace_id = "w5".to_string();
        let tokens = vec![quota_tokens("w5:pA", "Grok", Some(54))];
        let extras = vendor_row_sync_extras(&tokens, &[grok, extra_grok, codex], PanelOrder::Quota);
        assert_eq!(extras.len(), 1, "{extras:?}");
        assert_eq!(extras[0].pane_id, "w5:pD");
    }

    #[test]
    fn replaced_watch_binary_is_detected() {
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        assert!(watch_binary_is_newer(
            started,
            Some(started + Duration::from_secs(1))
        ));
        assert!(!watch_binary_is_newer(
            started,
            Some(started - Duration::from_secs(1))
        ));
        assert!(!watch_binary_is_newer(started, None));
    }

    #[test]
    fn a_rebuilt_watch_binary_is_read_at_its_live_path() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("herdr-agent-usage");
        std::fs::write(&live, b"").unwrap();
        let unlinked = std::path::PathBuf::from(format!("{} (deleted)", live.display()));
        assert_eq!(live_exe_path(unlinked), live);
        assert_eq!(live_exe_path(live.clone()), live);
    }

    #[test]
    fn successful_snapshot_is_kept_when_provider_refresh_fails() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let snapshot = ProviderSnapshot::new(
            Provider::Grok,
            vec![UsageWindow::new(WindowKind::Weekly, 42.5, None).unwrap()],
            1,
        );
        cache.save(&snapshot).unwrap();
        assert_eq!(cache.load(Provider::Grok).unwrap(), Some(snapshot));
    }

    /// Both legs of the shape have to be live: the layout comes from the
    /// state-dir cache the publish hooks can see, the meter size from the
    /// width Herdr is actually rendering.
    #[test]
    fn the_sidebar_shape_carries_both_the_chosen_layout_and_the_rendered_width() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path().join("cache"));
        cache.set_sidebar_layout(SidebarLayout::Gauges).unwrap();
        let state = directory.path().join("state");
        let shell = state.join("herdr/client-shell");
        std::fs::create_dir_all(&shell).unwrap();
        let absent_config = directory.path().join("absent.toml");
        for (width, cells) in [(26, 6), (35, 12)] {
            std::fs::write(
                shell.join("local-82d9e482d8820ee2.json"),
                format!("{{\"sidebar_width\": {width}}}"),
            )
            .unwrap();
            crate::prefs::testing::with_env(
                &[
                    ("HERDR_CONFIG_FILE", Some(absent_config.as_os_str())),
                    ("XDG_STATE_HOME", Some(state.as_os_str())),
                    (
                        "HERDR_SOCKET_PATH",
                        Some(std::ffi::OsStr::new("/test/herdr.sock")),
                    ),
                ],
                || {
                    let shape = sidebar_shape(&cache);
                    assert_eq!(shape.layout, SidebarLayout::Gauges);
                    assert_eq!(shape.meter_cells, Some(cells), "width {width}");
                },
            );
        }
    }

    #[test]
    fn missing_snapshot_does_not_overwrite_sidebar_with_unavailable() {
        let values = tokens_for_provider(None, 1, None, RowStyle::default());
        assert!(values.is_none());
    }

    /// The publish path reads the layout from the state dir. A layout on its
    /// own carries no meter, so a cache that has one recorded still publishes
    /// exactly what an empty cache publishes.
    #[test]
    fn a_recorded_sidebar_layout_does_not_change_a_published_token() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let snapshot = crate::model::ProviderSnapshot::new(
            Provider::Claude,
            vec![crate::model::UsageWindow::new(
                WindowKind::FiveHour,
                58.0,
                Some(crate::model::ResetAt::from_unix_seconds(14_820)),
            )
            .unwrap()],
            0,
        );
        let unset = tokens_for_provider(
            Some(&snapshot),
            0,
            None,
            RowStyle::new(
                PercentStyle::default(),
                cache.sidebar_layout().unwrap_or_default().into(),
            ),
        );
        cache.set_sidebar_layout(SidebarLayout::Stacked).unwrap();
        let stacked = tokens_for_provider(
            Some(&snapshot),
            0,
            None,
            RowStyle::new(
                PercentStyle::default(),
                cache.sidebar_layout().unwrap_or_default().into(),
            ),
        );
        assert_eq!(cache.sidebar_layout(), Some(SidebarLayout::Stacked));
        assert_eq!(unset, stacked);
        assert_eq!(stacked.unwrap().quota_5h, "5h 42% 4h07m");
    }

    #[test]
    fn publish_row_reads_the_persisted_sidebar_pacing_choice() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .set_sidebar_pacing(crate::cli::SidebarPacing::On)
            .unwrap();
        assert_eq!(publish_row(&cache).pacing, crate::cli::SidebarPacing::On);
    }

    #[test]
    fn an_omp_oauth_account_without_usage_is_explicit_on_the_first_fetch() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::omp(std::path::Path::new(".omp/agent"), "anthropic");
        let evidence = crate::omp::OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: directory.path().join(".omp/agent"),
                sessions: directory.path().join(".omp/agent/sessions"),
            },
            provider_id: "anthropic".to_string(),
            account_pin: Some("account-pin".to_string()),
            credential_id: None,
        };
        let update = omp_quota_with_refresh(
            &cache,
            &target,
            &evidence,
            100,
            RowStyle::default(),
            false,
            |_, _, _, _| OmpUsage::Unavailable,
        )
        .expect("explicit unavailable update");
        let PaneQuotaUpdate::Replace(values) = update else {
            panic!("expected replacement");
        };
        assert_eq!(values.quota_week, "");
        assert_eq!(
            values.quota_error.as_deref(),
            Some("omp reported no quota data")
        );
    }

    #[test]
    fn an_omp_failed_first_fetch_is_debounced_without_a_snapshot() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::omp(std::path::Path::new(".omp/agent"), "anthropic");
        cache.mark_refresh_target(&target, 100).unwrap();
        let evidence = crate::omp::OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: directory.path().join(".omp/agent"),
                sessions: directory.path().join(".omp/agent/sessions"),
            },
            provider_id: "anthropic".to_string(),
            account_pin: Some("account-pin".to_string()),
            credential_id: None,
        };
        let update = omp_quota_with_refresh(
            &cache,
            &target,
            &evidence,
            120,
            RowStyle::default(),
            false,
            |_, _, _, _| panic!("debounced refresh must not run"),
        );
        assert!(
            matches!(update, Some(PaneQuotaUpdate::Replace(values)) if values.quota_error.is_some())
        );
    }

    #[test]
    fn an_expired_omp_window_bypasses_the_fetch_debounce() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::omp(std::path::Path::new(".omp/agent"), "anthropic");
        cache
            .save_target(
                &target,
                &ProviderSnapshot::new(
                    Provider::Claude,
                    vec![window(WindowKind::FiveHour, 96.0, 1_000)],
                    900,
                )
                .with_account_id(Some("account-pin".to_string())),
            )
            .unwrap();
        cache.mark_refresh_target(&target, 980).unwrap();
        let evidence = crate::omp::OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: directory.path().join(".omp/agent"),
                sessions: directory.path().join(".omp/agent/sessions"),
            },
            provider_id: "anthropic".to_string(),
            account_pin: Some("account-pin".to_string()),
            credential_id: None,
        };
        let update = omp_quota_with_refresh(
            &cache,
            &target,
            &evidence,
            1_001,
            RowStyle::default(),
            false,
            |_, _, _, _| {
                OmpUsage::Account(Box::new(
                    ProviderSnapshot::new(
                        Provider::Claude,
                        vec![window(WindowKind::FiveHour, 0.0, 2_000)],
                        1_001,
                    )
                    .with_account_id(Some("account-pin".to_string())),
                ))
            },
        )
        .expect("refreshed update");
        let PaneQuotaUpdate::Replace(values) = update else {
            panic!("expected replacement");
        };
        assert!(
            values.quota_5h.starts_with("5h 100%"),
            "{}",
            values.quota_5h
        );
    }

    #[test]
    fn an_omp_usage_failure_keeps_the_same_accounts_last_good_snapshot() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::omp(std::path::Path::new(".omp/agent"), "anthropic");
        let snapshot = ProviderSnapshot::new(
            Provider::Claude,
            vec![UsageWindow::new(WindowKind::Weekly, 42.0, None).unwrap()],
            90,
        )
        .with_account_id(Some("account-pin".to_string()));
        cache.save_target(&target, &snapshot).unwrap();
        let evidence = crate::omp::OmpEvidence {
            paths: crate::omp::OmpPaths {
                agent_dir: directory.path().join(".omp/agent"),
                sessions: directory.path().join(".omp/agent/sessions"),
            },
            provider_id: "anthropic".to_string(),
            account_pin: Some("account-pin".to_string()),
            credential_id: None,
        };
        let update = omp_quota_with_refresh(
            &cache,
            &target,
            &evidence,
            200,
            RowStyle::default(),
            false,
            |_, _, _, _| OmpUsage::Unavailable,
        )
        .expect("last good update");
        let PaneQuotaUpdate::Replace(values) = update else {
            panic!("expected replacement");
        };
        assert_eq!(values.quota_week, "7d 58%");
        assert_eq!(values.quota_error, None);
    }

    #[test]
    fn other_account_snapshot_is_not_shown_as_the_current_quota() {
        let snapshot = ProviderSnapshot::new(
            Provider::Grok,
            vec![UsageWindow::new(WindowKind::Weekly, 100.0, None).unwrap()],
            1,
        )
        .with_account_id(Some("old-account".to_string()));
        let values = tokens_for_loaded_snapshot(
            Provider::Grok,
            Some(&snapshot),
            None,
            1,
            None,
            RowStyle::default(),
        )
        .unwrap();
        assert_eq!(values.quota_week, "");
        assert_eq!(values.quota_week_severity, None);
        assert_eq!(values.quota_month, "");
        assert_eq!(
            values.quota_error.as_deref(),
            Some("signed-in account changed")
        );
        // A failure must not masquerade as a lapsed prompt cache.
        assert_eq!(values.quota_cache_state, "");
    }

    #[test]
    fn a_monthly_snapshot_for_the_wrong_account_omits_window_rows() {
        let snapshot = ProviderSnapshot::new(
            Provider::Cursor,
            vec![UsageWindow::new(WindowKind::Monthly, 7.0, None).unwrap()],
            1,
        )
        .with_account_id(Some("old-account".to_string()));
        let values = tokens_for_loaded_snapshot(
            Provider::Cursor,
            Some(&snapshot),
            None,
            1,
            None,
            RowStyle::default(),
        )
        .unwrap();
        assert_eq!(values.quota_month, "");
        assert_eq!(values.quota_month_severity, None);
        assert_eq!(values.quota_week, "");
        assert_eq!(
            values.quota_error.as_deref(),
            Some("signed-in account changed")
        );
    }

    #[test]
    fn an_expired_cached_window_bypasses_the_fetch_debounce() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        for provider in Provider::ALL
            .into_iter()
            .chain(std::iter::once(Provider::OpenCodeGo))
        {
            cache
                .save(
                    &ProviderSnapshot::new(
                        provider,
                        vec![
                            window(WindowKind::FiveHour, 96.0, 1_000),
                            window(WindowKind::Weekly, 48.0, 10_000),
                        ],
                        900,
                    )
                    .with_account_id(Some("acc".into())),
                )
                .unwrap();
            cache
                .mark_refresh_account(provider, 980, Some("acc"))
                .unwrap();
            assert!(
                !should_skip_fetch_for_account(&cache, provider, false, 1_001, Some("acc"), None)
                    .unwrap(),
                "{}: a window that has already reset must be fetched inside debounce",
                provider.source()
            );
            cache
                .save(
                    &ProviderSnapshot::new(
                        provider,
                        vec![
                            window(WindowKind::FiveHour, 4.0, 2_000),
                            window(WindowKind::Weekly, 48.0, 10_000),
                        ],
                        1_001,
                    )
                    .with_account_id(Some("acc".into())),
                )
                .unwrap();
            cache
                .mark_refresh_account(provider, 1_001, Some("acc"))
                .unwrap();
            assert!(
                should_skip_fetch_for_account(&cache, provider, false, 1_030, Some("acc"), None)
                    .unwrap(),
                "{}: a still-current window must keep the debounce",
                provider.source()
            );
            cache
                .save(
                    &ProviderSnapshot::new(
                        provider,
                        vec![UsageWindow::new(WindowKind::Weekly, 48.0, None).unwrap()],
                        1_001,
                    )
                    .with_account_id(Some("acc".into())),
                )
                .unwrap();
            assert!(
                should_skip_fetch_for_account(&cache, provider, false, 1_030, Some("acc"), None)
                    .unwrap(),
                "{}: a window without a reset time cannot be proved expired",
                provider.source()
            );
        }
    }

    #[test]
    fn debounce_does_not_keep_another_accounts_grok_snapshot() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let snapshot = ProviderSnapshot::new(
            Provider::Grok,
            vec![UsageWindow::new(WindowKind::Weekly, 100.0, None).unwrap()],
            1,
        )
        .with_account_id(Some("old-account".to_string()));
        cache.save(&snapshot).unwrap();
        cache.mark_refresh(Provider::Grok, 100).unwrap();
        assert!(
            !should_skip_fetch(&cache, Provider::Grok, false, 120).unwrap(),
            "a snapshot for another Grok login must be fetched even inside the debounce window"
        );
    }

    // Reading a pane repaints it, which visibly scrolls the agent's terminal.
    // An event must name exactly one pane to read, so the other panes of the
    // same provider are left alone.
    #[test]
    fn unknown_and_opencode_events_select_no_collectors() {
        // `event` reads the agent name straight off the payload, so this is
        // the exact chain that decides whether a watch may start.
        fn collector(payload: &str) -> Option<Provider> {
            let value: Value = serde_json::from_str(payload).unwrap();
            let agent = find_agent(&value)?;
            Harness::from_agent_name(agent)?.billing()
        }

        assert_eq!(
            collector(
                r#"{"event":"pane_agent_status_changed",
                    "data":{"pane_id":"w1:p9","agent":"opencode","status":"working"}}"#
            ),
            None
        );
        assert_eq!(
            collector(r#"{"data":{"agent":"OpenCode","status":"working"}}"#),
            None
        );
        assert_eq!(
            collector(r#"{"data":{"agent":"cursor","status":"working"}}"#),
            Some(Provider::Cursor)
        );
        assert_eq!(
            collector(r#"{"data":{"agent":"amp","status":"working"}}"#),
            None
        );
        assert_eq!(
            collector(r#"{"data":{"agent":"claude-code","pane_id":"w1:p1"}}"#),
            Some(Provider::Claude)
        );
    }

    #[test]
    fn event_payload_names_the_single_pane_whose_topic_may_be_read() {
        let value: Value = serde_json::from_str(
            r#"{"event":"pane_agent_status_changed",
                "data":{"pane_id":"w1:p2","agent":"grok","status":"working"}}"#,
        )
        .unwrap();
        assert_eq!(find_pane_id(&value), Some("w1:p2"));
        assert_eq!(find_agent(&value), Some("grok"));
    }

    #[test]
    fn an_event_without_a_pane_reads_no_pane_at_all() {
        let value: Value =
            serde_json::from_str(r#"{"event":"x","data":{"agent":"claude"}}"#).unwrap();
        assert_eq!(find_pane_id(&value), None);
    }

    #[test]
    fn status_events_start_pulses_only_for_working_turns() {
        let working: Value =
            serde_json::from_str(r#"{"data":{"agent":"codex","agent_status":"working"}}"#).unwrap();
        let idle: Value =
            serde_json::from_str(r#"{"data":{"agent":"codex","status":"idle"}}"#).unwrap();
        assert!(find_status(&working).is_some_and(is_working_status));
        assert_eq!(find_status(&idle), Some("idle"));
    }

    #[test]
    fn workspace_focus_events_name_the_space_without_a_pane() {
        let value: Value = serde_json::from_str(
            r#"{"event":"workspace_focused","data":{"type":"workspace_focused","workspace_id":"w9"}}"#,
        )
        .unwrap();
        assert_eq!(find_pane_id(&value), None);
    }

    #[test]
    fn unfocused_idle_after_working_becomes_unseen_teal() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p2", Harness::Cursor);
        pane.status = AgentStatus::Idle;
        pane.focused = false;
        pane.tokens
            .insert("quota_icon_working".into(), "yellow".into());

        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Done);
        assert_eq!(pane.icon_status(), AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p2"));
        assert!(!cache.icon_attention().working.contains("w1:p2"));
    }

    #[test]
    fn working_set_survives_lost_working_icon() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut working = test_pane("w1:p2", Harness::Cursor);
        working.status = AgentStatus::Working;
        apply_icon_attention(
            std::slice::from_mut(&mut working),
            &cache,
            None,
            false,
            false,
        )
        .unwrap();
        assert!(cache.icon_attention().working.contains("w1:p2"));

        // Production trap: watch painted idle white and cleared the yellow
        // twin before the completion event ran. The working set must still
        // force teal.
        let mut idle = test_pane("w1:p2", Harness::Cursor);
        idle.status = AgentStatus::Idle;
        idle.focused = false;
        idle.tokens.insert("quota_icon".into(), "white".into());
        apply_icon_attention(std::slice::from_mut(&mut idle), &cache, None, false, false).unwrap();
        assert_eq!(idle.status, AgentStatus::Done);
        assert_eq!(idle.icon_status(), AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p2"));
    }

    #[test]
    fn focused_completion_waits_for_focus_event() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Idle;
        pane.focused = true;
        pane.tokens
            .insert("quota_icon_working".into(), "yellow".into());

        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Done);
        assert_eq!(pane.icon_status(), AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p1"));
    }

    #[test]
    fn completion_stays_teal_until_a_later_focus_event() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Working;
        pane.focused = true;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Working);

        // A turn can finish in the pane that is already focused. Completion
        // is still unseen until a subsequent pane.focused acknowledgement.
        pane.status = AgentStatus::Idle;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Done);

        // Inventory refreshes must preserve that green state.
        pane.status = AgentStatus::Idle;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, true, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Done);

        apply_icon_attention(
            std::slice::from_mut(&mut pane),
            &cache,
            Some("w1:p1"),
            false,
            false,
        )
        .unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);

        // Herdr may briefly return its old done status after the focus hook.
        pane.status = AgentStatus::Done;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);

        pane.status = AgentStatus::Idle;
        pane.tokens
            .insert("quota_icon_working".into(), "stale yellow".into());
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);

        // A later, explicit working event is a new turn and restores yellow.
        pane.status = AgentStatus::Working;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);
        pane.status = AgentStatus::Working;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, true).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Working);
    }

    #[test]
    fn a_newer_working_seq_paints_yellow_without_a_status_event() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("wC:pH", Harness::Codex);
        pane.focused = true;
        pane.status = AgentStatus::Idle;
        pane.state_change_seq = 4;
        apply_icon_attention(
            std::slice::from_mut(&mut pane),
            &cache,
            Some("wC:pH"),
            false,
            false,
        )
        .unwrap();
        assert_eq!(cache.icon_attention().seen_seq.get("wC:pH"), Some(&4));

        // Codex screen detection advances the seq when the turn starts. The
        // status hook may not reach this process; the icon still goes yellow.
        pane.status = AgentStatus::Working;
        pane.state_change_seq = 5;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Working);
        assert!(cache.icon_attention().working.contains("wC:pH"));
        assert!(!cache.icon_attention().seen.contains("wC:pH"));
    }

    #[test]
    fn the_acknowledged_working_seq_stays_white() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("wC:pH", Harness::Codex);
        pane.focused = true;
        pane.status = AgentStatus::Working;
        pane.state_change_seq = 7;
        let mut attention = cache.icon_attention();
        attention.unseen.insert("wC:pH".into());
        cache.set_icon_attention(&attention).unwrap();

        apply_icon_attention(
            std::slice::from_mut(&mut pane),
            &cache,
            Some("wC:pH"),
            false,
            false,
        )
        .unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);
        assert_eq!(cache.icon_attention().seen_seq.get("wC:pH"), Some(&7));

        pane.status = AgentStatus::Working;
        pane.state_change_seq = 7;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Idle);

        pane.status = AgentStatus::Working;
        pane.state_change_seq = 8;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.icon_status(), AgentStatus::Working);
    }

    #[test]
    fn plain_unfocused_idle_does_not_become_teal() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p3", Harness::Grok);
        pane.status = AgentStatus::Idle;
        pane.focused = false;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Idle);
        assert_eq!(pane.icon_status(), AgentStatus::Idle);
        assert!(cache.icon_attention().unseen.is_empty());
    }

    #[test]
    fn single_pane_update_does_not_drop_sibling_unseen() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut other = test_pane("w1:p9", Harness::Grok);
        other.status = AgentStatus::Idle;
        other.focused = false;
        other
            .tokens
            .insert("quota_icon_working".into(), "yellow".into());
        apply_icon_attention(std::slice::from_mut(&mut other), &cache, None, false, false).unwrap();
        assert!(cache.icon_attention().unseen.contains("w1:p9"));

        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Working;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert!(
            cache.icon_attention().unseen.contains("w1:p9"),
            "event for another pane must not drop sibling unseen"
        );
        assert!(cache.icon_attention().working.contains("w1:p1"));
    }

    #[test]
    fn force_seen_clears_unseen_even_when_inventory_is_unfocused() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Idle;
        pane.focused = false;
        pane.tokens.insert("quota_icon_done".into(), "teal".into());
        let mut attention = cache.icon_attention();
        attention.unseen.insert("w1:p1".into());
        cache.set_icon_attention(&attention).unwrap();

        apply_icon_attention(
            std::slice::from_mut(&mut pane),
            &cache,
            Some("w1:p1"),
            false,
            false,
        )
        .unwrap();
        assert!(pane.focused);
        assert_eq!(pane.status, AgentStatus::Idle);
        assert_eq!(pane.icon_status(), AgentStatus::Idle);
        assert!(!cache.icon_attention().unseen.contains("w1:p1"));
    }

    #[test]
    fn focus_change_uses_last_focused_and_keeps_other_green_panes() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut previous = test_pane("w1:p1", Harness::Cursor);
        previous.focused = true;
        previous.status = AgentStatus::Working;
        apply_icon_attention(
            std::slice::from_mut(&mut previous),
            &cache,
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            cache.icon_attention().last_focused.as_deref(),
            Some("w1:p1")
        );
        previous.status = AgentStatus::Idle;
        previous
            .tokens
            .insert("quota_icon_working".into(), "yellow".into());
        apply_icon_attention(
            std::slice::from_mut(&mut previous),
            &cache,
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(previous.status, AgentStatus::Done);

        previous.focused = false;
        previous.tokens.remove("quota_icon_working");
        previous
            .tokens
            .insert("quota_icon_done".into(), "green".into());
        let mut next = test_pane("w2:p2", Harness::Grok);
        next.focused = true;
        let mut unrelated = test_pane("w1:p3", Harness::Codex);
        unrelated.status = AgentStatus::Done;
        unrelated
            .tokens
            .insert("quota_icon_done".into(), "green".into());
        let mut panes = [previous, next, unrelated];
        apply_icon_attention(&mut panes, &cache, Some("w2:p2"), false, false).unwrap();
        assert_eq!(panes[0].status, AgentStatus::Idle);
        assert_eq!(panes[2].status, AgentStatus::Done);
        assert_eq!(
            cache.icon_attention().last_focused.as_deref(),
            Some("w2:p2")
        );
    }

    #[test]
    fn focused_working_event_records_the_pane_before_its_completion() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut attention = cache.icon_attention();
        attention.last_focused = Some("w1:p1".into());
        cache.set_icon_attention(&attention).unwrap();

        let mut pane = test_pane("w1:p2", Harness::Cursor);
        pane.focused = true;
        pane.status = AgentStatus::Working;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, true).unwrap();
        assert_eq!(
            cache.icon_attention().last_focused.as_deref(),
            Some("w1:p2")
        );

        pane.status = AgentStatus::Idle;
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p2"));
        assert_eq!(
            cache.icon_attention().last_focused.as_deref(),
            Some("w1:p2")
        );
    }

    #[test]
    fn unfocused_done_keeps_teal_icon_status() {
        let mut pane = test_pane("w1:p2", Harness::Grok);
        pane.status = AgentStatus::Done;
        pane.focused = false;
        assert_eq!(
            pane.icon_status(),
            AgentStatus::Done,
            "unfocused completion must stay teal until focused"
        );

        pane.focused = true;
        assert_eq!(
            pane.icon_status(),
            AgentStatus::Done,
            "inventory focus alone does not acknowledge a completion"
        );

        pane.focused = false;
        pane.status = AgentStatus::Idle;
        pane.tokens.insert("quota_icon_done".into(), "teal".into());
        assert_eq!(
            pane.icon_status(),
            AgentStatus::Idle,
            "a leftover done token must not restore teal"
        );
    }

    #[test]
    fn hydrate_done_tokens_only_when_attention_file_is_missing() {
        let dir = tempdir().unwrap();
        let cache = CacheStore::new(dir.path());
        let mut pane = test_pane("w1:p2", Harness::Cursor);
        pane.status = AgentStatus::Idle;
        pane.focused = false;
        pane.tokens.insert("quota_icon_done".into(), "teal".into());
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(pane.status, AgentStatus::Done);
        assert!(cache.icon_attention().unseen.contains("w1:p2"));

        pane.status = AgentStatus::Idle;
        apply_icon_attention(
            std::slice::from_mut(&mut pane),
            &cache,
            Some("w1:p2"),
            false,
            false,
        )
        .unwrap();
        assert_eq!(pane.status, AgentStatus::Idle);
        assert!(!cache.icon_attention().unseen.contains("w1:p2"));

        pane.focused = false;
        pane.status = AgentStatus::Idle;
        pane.tokens.insert("quota_icon_done".into(), "stale".into());
        apply_icon_attention(std::slice::from_mut(&mut pane), &cache, None, false, false).unwrap();
        assert_eq!(
            pane.status,
            AgentStatus::Idle,
            "after mark-seen, stale done token must not come back"
        );
        assert!(!cache.icon_attention().unseen.contains("w1:p2"));
    }

    #[test]
    fn stale_done_icon_keeps_the_watcher_alive_until_cleared() {
        let mut pane = test_pane("w1:p1", Harness::Cursor);
        pane.status = AgentStatus::Done;
        pane.focused = false;
        pane.tokens.insert("quota_icon_done".into(), "teal".into());
        assert!(
            !has_stale_done_icon(&pane),
            "unfocused done is intentional teal, not stale"
        );

        pane.focused = true;
        assert!(has_stale_done_icon(&pane), "focused done must be cleared");

        pane.focused = false;
        pane.status = AgentStatus::Idle;
        assert!(
            !has_stale_done_icon(&pane),
            "unfocused idle+done_token stays until focus"
        );
    }
}
