use crate::cli::{
    AgentOrder, BrandColors, FieldSet, LowQuotaAlert, PaneTitles, PercentStyle, SidebarLayout,
    SidebarPacing, SidebarRowGap, StatuslinePace,
};
use crate::identity::PLUGIN_ID;
use crate::model::{
    merge_omitted_window_list, window_in, BillingTarget, ContextUsage, Provider, ProviderSnapshot,
    SessionQuotaObservation, UsageWindow, WindowKind,
};
use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_WATCH_INTERVAL_SECONDS: u64 = 60;
pub const MIN_WATCH_INTERVAL_SECONDS: u64 = 30;
pub const MAX_WATCH_INTERVAL_SECONDS: u64 = 60 * 60;
const WATCH_INTERVAL_ENV: &str = "HERDR_AGENT_QUOTA_WATCH_INTERVAL_SECONDS";
const WATCH_INTERVAL_FILE: &str = "watch-interval-seconds";
const SIDEBAR_LAYOUT_FILE: &str = "sidebar-layout";
const PANE_TITLES_FILE: &str = "pane-titles";
const ROW_GAP_FILE: &str = "row-gap";
const QUOTA_PERCENT_FILE: &str = "quota-percent";
const SIDEBAR_PACING_FILE: &str = "sidebar-pacing";
const STATUSLINE_PACE_FILE: &str = "statusline-pace";
const FIELDS_FILE: &str = "fields";
const BRAND_COLORS_FILE: &str = "brand-colors";
const AGENT_ORDER_FILE: &str = "agent-order";
const LOW_QUOTA_ALERT_FILE: &str = "low-quota-alert";
/// One line per provider that is currently below the alert threshold, so a
/// crossing notifies once instead of on every refresh.
const LOW_QUOTA_ALERTED_FILE: &str = "low-quota-alerted";
/// Panes that are mid-turn (`working`), finished but not yet acknowledged
/// (`unseen`), or acknowledged since their last turn (`seen`). Brand-icon colour cannot use Herdr's server `agent_status`
/// alone: same-tab completions are reported `idle` while the TUI ring is
/// still teal. This file is the plugin's own seen-state.
const ICON_ATTENTION_FILE: &str = "icon-attention.json";
const MAX_STATUSLINE_SESSIONS: usize = 128;

/// Working / unseen pane ids for `$quota_icon_*` colour.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconAttention {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub working: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unseen: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub seen: BTreeSet<String>,
    /// `state_change_seq` when the pane was acknowledged. A later working
    /// status at this same seq is the streak the user already saw.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub seen_seq: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_focused: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CacheStore {
    root: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatuslineObservation {
    pub snapshot: ProviderSnapshot,
    pub payload: Value,
}

impl CacheStore {
    pub fn from_env() -> Result<Self> {
        let root = std::env::var_os("HERDR_PLUGIN_STATE_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                ProjectDirs::from("dev", "herdr", PLUGIN_ID)
                    .map(|dirs| dirs.data_local_dir().to_path_buf())
            })
            .context("cannot determine plugin state directory")?;
        Ok(Self { root })
    }

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure(&self) -> Result<()> {
        fs::create_dir_all(&self.root)
            .with_context(|| format!("create cache directory {}", self.root.display()))
    }

    pub fn load(&self, provider: Provider) -> Result<Option<ProviderSnapshot>> {
        let path = self.snapshot_path(provider);
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let snapshot = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse cached {} snapshot", provider.source()))?;
        Ok(Some(snapshot))
    }

    /// Load the snapshot of a target that is not a canonical collector.
    ///
    /// Scoped targets share a [`Provider`] with the canonical store they are
    /// distinct from, so they are addressed by [`BillingTarget::cache_identity`]
    /// rather than by provider alone.
    pub fn load_target(&self, target: &BillingTarget) -> Result<Option<ProviderSnapshot>> {
        let path = self.target_snapshot_path(target);
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let snapshot = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse cached {} snapshot", target.cache_identity()))?;
        Ok(Some(snapshot))
    }

    pub fn save_target(&self, target: &BillingTarget, snapshot: &ProviderSnapshot) -> Result<()> {
        self.ensure()?;
        let identity = target.cache_identity();
        let destination = self.target_snapshot_path(target);
        let temporary = self
            .root
            .join(format!(".{identity}.{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec_pretty(snapshot).context("serialize quota snapshot")?;
        Self::atomic_replace(&destination, &temporary, bytes)
    }

    /// One sanitized report per OMP provider retains all reported account
    /// pins without spawning the CLI once for each pane/account.
    pub fn load_omp_usage(
        &self,
        target: &BillingTarget,
    ) -> Option<crate::providers::omp::ProviderUsage> {
        let bytes = fs::read(
            self.root
                .join(format!("{}.usage.json", target.cache_identity())),
        )
        .ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn save_omp_usage(
        &self,
        target: &BillingTarget,
        usage: &crate::providers::omp::ProviderUsage,
    ) -> Result<()> {
        self.ensure()?;
        let mut usage = usage.clone();
        let previous_accounts = self
            .load_omp_usage(target)
            .map(|report| report.accounts)
            .unwrap_or_else(|| {
                self.load_target(target)
                    .ok()
                    .flatten()
                    .map(|snapshot| {
                        vec![crate::providers::omp::AccountUsage {
                            pin: snapshot.account_id,
                            windows: snapshot.windows,
                            fetched_at_unix: snapshot.fetched_at_unix,
                        }]
                    })
                    .unwrap_or_default()
            });
        for account in previous_accounts {
            if account.pin.is_some()
                && usage.oauth_without_usage_pins.contains(&account.pin)
                && !usage
                    .accounts
                    .iter()
                    .any(|current| current.pin == account.pin)
            {
                usage.accounts.push(account);
            }
        }
        let name = format!("{}.usage.json", target.cache_identity());
        Self::atomic_replace(
            &self.root.join(&name),
            &self
                .root
                .join(format!(".{name}.{}.tmp", std::process::id())),
            serde_json::to_vec(&usage)?,
        )
    }

    pub fn should_debounce_target(
        &self,
        target: &BillingTarget,
        now_unix: u64,
        interval_seconds: u64,
    ) -> Result<bool> {
        let Ok(contents) = fs::read_to_string(self.target_refresh_marker_path(target)) else {
            return Ok(false);
        };
        let Ok(last) = contents.trim().parse::<u64>() else {
            return Ok(false);
        };
        Ok(now_unix.saturating_sub(last) < interval_seconds)
    }

    pub fn mark_refresh_target(&self, target: &BillingTarget, now_unix: u64) -> Result<()> {
        self.ensure()?;
        fs::write(
            self.target_refresh_marker_path(target),
            now_unix.to_string(),
        )
        .context("write refresh marker")
    }

    pub fn save(&self, snapshot: &ProviderSnapshot) -> Result<()> {
        self.ensure()?;
        let destination = self.snapshot_path(snapshot.provider);
        let temporary = self.root.join(format!(
            ".{}.{}.tmp",
            snapshot.provider.source(),
            std::process::id()
        ));
        let bytes = serde_json::to_vec_pretty(snapshot).context("serialize quota snapshot")?;
        Self::atomic_replace(&destination, &temporary, bytes)
    }

    /// Keep provider-local diagnostics when a successful quota refresh cannot
    /// read one of the session files for a moment. Quota windows from the
    /// latest fetch replace the cache; an omitted 5h/weekly window is restored
    /// from the previous snapshot only when that window is still current and
    /// the signed-in account has not changed. A newer credential file drops
    /// the previous login's windows even when neither snapshot has an
    /// `account_id`.
    pub fn save_preserving_diagnostics(&self, mut snapshot: ProviderSnapshot) -> Result<()> {
        self.save_preserving_diagnostics_for_sessions(&mut snapshot, &[], None)
    }

    /// Variant used by the refresh path, which knows the session ids currently
    /// visible in Herdr. It preserves only those ids, keeping a bounded local
    /// snapshot instead of growing it forever as old sessions age out.
    pub fn save_preserving_diagnostics_for_sessions(
        &self,
        snapshot: &mut ProviderSnapshot,
        session_ids: &[String],
        credentials_mtime_unix: Option<u64>,
    ) -> Result<()> {
        if let Some(previous) = self.load(snapshot.provider).ok().flatten() {
            let same_account =
                previous.usable_for_account(snapshot.account_id.as_deref(), credentials_mtime_unix);
            if same_account {
                // Direct quota responses are authoritative. In particular,
                // an older Codex cache may contain a window borrowed from an
                // unattributed rollout; never carry it into a fresh reading.
                // A refresh scoped to one pane's session still must not delete
                // what it never looked at. An agent event names a single pane,
                // so the fetch only enriches that session; every other pane's
                // diagnostics are carried forward rather than dropped and then
                // re-published as a cleared token on the next focus.
                // `prune_session_diagnostics` below keeps the map bounded.
                for (session_id, context) in previous.session_contexts {
                    snapshot
                        .session_contexts
                        .entry(session_id)
                        .or_insert(context);
                }
                for (session_id, model) in previous.session_models {
                    snapshot.session_models.entry(session_id).or_insert(model);
                }
                // Provider-level values speak for a pane whose session Herdr
                // could not identify, so they are only inherited by a refresh
                // that spoke for every session too.
                if session_ids.is_empty() {
                    if snapshot.context.is_none() {
                        snapshot.context = previous.context.clone();
                    }
                    if snapshot.model.is_none() {
                        snapshot.model = previous.model.clone();
                    }
                }
            }
        }
        prune_session_diagnostics(snapshot, session_ids);
        self.save(snapshot)
    }

    /// Store the latest statusLine observation without coordinating with a
    /// refresh. The statusLine hook is a latency-sensitive producer; its only
    /// shared-state operation is an atomic last-observation replacement.
    pub fn save_statusline_observation(
        &self,
        provider: Provider,
        snapshot: ProviderSnapshot,
        observation: &Value,
    ) -> Result<()> {
        self.save_statusline_observation_inner(provider, snapshot, observation, None, None)
    }

    /// Store API-generation evidence with a Claude statusLine observation.
    ///
    /// The generation is an opaque fingerprint of documented API-derived
    /// statusLine fields. It says only that another provider response
    /// completed; it is never used as account identity.
    pub fn save_statusline_observation_with_api_generation(
        &self,
        provider: Provider,
        snapshot: ProviderSnapshot,
        observation: &Value,
        api_generation: Option<&str>,
    ) -> Result<()> {
        self.save_statusline_observation_inner(
            provider,
            snapshot,
            observation,
            None,
            api_generation,
        )
    }

    /// Test-only writer for exercising legacy profile-scope cache migration.
    ///
    /// Production Claude observations are session-local; keeping this helper
    /// out of normal builds prevents new code from depending on the retired
    /// profile-scope quota path.
    #[cfg(test)]
    fn save_statusline_observation_with_quota_scope(
        &self,
        provider: Provider,
        snapshot: ProviderSnapshot,
        observation: &Value,
        quota_scope: Option<&str>,
    ) -> Result<()> {
        self.save_statusline_observation_inner(provider, snapshot, observation, quota_scope, None)
    }

    fn save_statusline_observation_inner(
        &self,
        provider: Provider,
        mut snapshot: ProviderSnapshot,
        observation: &Value,
        quota_scope: Option<&str>,
        api_generation: Option<&str>,
    ) -> Result<()> {
        self.ensure()?;
        let session_id = statusline_session_id(observation);
        if let Some(session_id) = session_id {
            if let Some(cache) = snapshot
                .context
                .as_mut()
                .and_then(|context| context.cache.as_mut())
            {
                cache.session_id = Some(session_id.to_string());
            }
        }
        let previous = self.load_statusline_observation(provider).ok().flatten();
        let previous_snapshot = previous.as_ref().map(|observation| &observation.snapshot);
        let previous_session_id = previous
            .as_ref()
            .and_then(|observation| statusline_session_id(&observation.payload));
        merge_preserved_context(
            &mut snapshot,
            previous_snapshot.and_then(|snapshot| snapshot.context.clone()),
            previous_session_id,
            session_id,
        );
        merge_session_models(
            &mut snapshot,
            previous_snapshot,
            previous_session_id,
            session_id,
        );
        if let Some(previous_snapshot) = previous_snapshot {
            for (session_id, context) in &previous_snapshot.session_contexts {
                snapshot
                    .session_contexts
                    .entry(session_id.clone())
                    .or_insert_with(|| context.clone());
            }
        }
        if let Some(session_id) = session_id {
            if let Some(context) = snapshot.context.clone() {
                snapshot
                    .session_contexts
                    .insert(session_id.to_string(), context);
            }
        }
        merge_session_quota_observations(
            &mut snapshot,
            previous_snapshot,
            session_id,
            api_generation,
        );
        merge_session_windows(&mut snapshot, previous_snapshot, session_id, quota_scope);
        merge_session_accounts(&mut snapshot, previous_snapshot);
        preserve_and_fanout_agy_account(&mut snapshot, session_id);
        let current_session_ids = session_id
            .map(|session_id| vec![session_id.to_string()])
            .unwrap_or_default();
        prune_session_diagnostics(&mut snapshot, &current_session_ids);
        let saved = StatuslineObservation {
            snapshot,
            payload: observation.clone(),
        };
        let destination = self.statusline_observation_path(provider);
        let temporary = self.root.join(format!(
            ".{}.observation.{}.tmp",
            provider.source(),
            std::process::id()
        ));
        let bytes = serde_json::to_vec(&saved).context("serialize statusLine observation")?;
        Self::atomic_replace(&destination, &temporary, bytes)
    }

    pub fn load_statusline_observation(
        &self,
        provider: Provider,
    ) -> Result<Option<StatuslineObservation>> {
        let path = self.statusline_observation_path(provider);
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let observation = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse {} observation", provider.source()))?;
        Ok(Some(observation))
    }

    /// StatusLine payloads may temporarily omit context (before the first
    /// response and immediately after compaction). Keep the last known value.
    /// Session-local quota windows come from the newest observation; omitted
    /// windows are not restored from legacy profile-shared data.
    pub fn save_preserving_context(&self, snapshot: ProviderSnapshot) -> Result<()> {
        self.save_preserving_context_for_session(snapshot, None)
    }

    /// Save a statusLine snapshot while matching preserved diagnostics to the
    /// session id from the same stdin payload. This keeps a compacted Claude
    /// session's aggregate offset without carrying it into a new session.
    pub fn save_preserving_context_for_session(
        &self,
        mut snapshot: ProviderSnapshot,
        session_id: Option<&str>,
    ) -> Result<()> {
        if let Some(session_id) = session_id {
            if let Some(cache) = snapshot
                .context
                .as_mut()
                .and_then(|context| context.cache.as_mut())
            {
                cache.session_id = Some(session_id.to_string());
            }
        }
        // A malformed/temporarily unreadable old snapshot must not prevent a
        // fresh statusLine value from replacing it.
        let previous = self.load(snapshot.provider).ok().flatten();
        let previous_session_id = previous
            .as_ref()
            .and_then(|snapshot| snapshot.context.as_ref())
            .and_then(|context| context.cache.as_ref())
            .and_then(|cache| cache.session_id.as_deref());
        merge_preserved_context(
            &mut snapshot,
            previous
                .as_ref()
                .and_then(|snapshot| snapshot.context.clone()),
            previous_session_id,
            session_id,
        );
        merge_session_models(
            &mut snapshot,
            previous.as_ref(),
            previous_session_id,
            session_id,
        );
        if let Some(previous) = previous.as_ref() {
            for (session_id, context) in &previous.session_contexts {
                snapshot
                    .session_contexts
                    .entry(session_id.clone())
                    .or_insert_with(|| context.clone());
            }
        }
        if let Some(session_id) = session_id {
            if let Some(context) = snapshot.context.clone() {
                snapshot
                    .session_contexts
                    .insert(session_id.to_string(), context);
            }
        }
        merge_session_windows(&mut snapshot, previous.as_ref(), session_id, None);
        merge_session_accounts(&mut snapshot, previous.as_ref());
        preserve_and_fanout_agy_account(&mut snapshot, session_id);
        let current_session_ids = session_id
            .map(|session_id| vec![session_id.to_string()])
            .unwrap_or_default();
        prune_session_diagnostics(&mut snapshot, &current_session_ids);
        self.save(&snapshot)
    }

    /// Try to claim a named long-running coordination lock.
    ///
    /// Active-turn refreshers are started by two Herdr events at the same
    /// boundary (and there may be several working providers). A non-blocking
    /// OS lock lets the first global watcher own the poll loop while later
    /// starts exit immediately instead of creating duplicate pollers.
    pub fn try_lock_named(&self, name: &str) -> Result<Option<File>> {
        self.ensure()?;
        let path = self.root.join(name);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(error) => Err(error).with_context(|| format!("lock {}", path.display())),
        }
    }

    /// Claim a provider refresh lease without making a statusLine or event
    /// caller wait behind another provider's slow I/O.
    pub fn try_lock_provider_refresh(&self, provider: Provider) -> Result<Option<File>> {
        self.try_lock_target_refresh(&BillingTarget::original_four(provider))
    }

    /// Refresh lease for a billing target. Original-four names stay the 0.2
    /// `*.refresh.lock` files; OpenCode Go is scoped to the OpenCode store.
    pub fn try_lock_target_refresh(&self, target: &BillingTarget) -> Result<Option<File>> {
        self.try_lock_named(&format!("{}.refresh.lock", target.cache_identity()))
    }

    pub fn stop_turn_watchers(&self) -> Result<()> {
        self.ensure()?;
        fs::write(
            self.root.join("turn-watch.stop"),
            Self::now_millis().to_string(),
        )
        .context("stop active-turn quota watchers")
    }

    pub fn clear_turn_watcher_stop(&self) -> Result<()> {
        let path = self.root.join("turn-watch.stop");
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("clear active-turn watcher stop marker"),
        }
    }

    pub fn turn_watchers_stopped_after(&self, started_millis: u64) -> Result<bool> {
        let path = self.root.join("turn-watch.stop");
        let Ok(value) = fs::read_to_string(path) else {
            return Ok(false);
        };
        Ok(value
            .trim()
            .parse::<u64>()
            .is_ok_and(|stopped| stopped >= started_millis))
    }

    /// Return the configured active-turn polling interval.
    ///
    /// An environment override is useful for one-off runs and installation
    /// scripts; the state file is the persistent user setting. Invalid or
    /// out-of-range values deliberately fall back to the safe default.
    pub fn watch_interval_seconds(&self) -> u64 {
        std::env::var(WATCH_INTERVAL_ENV)
            .ok()
            .and_then(|value| value.parse().ok())
            .and_then(Self::valid_watch_interval)
            .or_else(|| {
                fs::read_to_string(self.watch_interval_path())
                    .ok()
                    .and_then(|value| value.trim().parse().ok())
                    .and_then(Self::valid_watch_interval)
            })
            .unwrap_or(DEFAULT_WATCH_INTERVAL_SECONDS)
    }

    pub fn set_watch_interval_seconds(&self, seconds: u64) -> Result<()> {
        Self::valid_watch_interval(seconds).with_context(|| {
            format!(
                "watch interval must be between {MIN_WATCH_INTERVAL_SECONDS} and {MAX_WATCH_INTERVAL_SECONDS} seconds"
            )
        })?;
        self.ensure()?;
        fs::write(self.watch_interval_path(), seconds.to_string())
            .context("write active-turn watch interval")
    }

    pub fn clear_watch_interval(&self) -> Result<()> {
        match fs::remove_file(self.watch_interval_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove active-turn watch interval"),
        }
    }

    /// Last sidebar layout written by `configure --apply`.
    ///
    /// Invalid files are ignored so a repair never refuses to write rows.
    /// The installer environment and config-dir prefs are resolved by
    /// `configure`, not here.
    pub fn sidebar_layout(&self) -> Option<SidebarLayout> {
        fs::read_to_string(self.sidebar_layout_path())
            .ok()
            .as_deref()
            .and_then(SidebarLayout::parse)
    }

    pub fn set_sidebar_layout(&self, layout: SidebarLayout) -> Result<()> {
        self.ensure()?;
        fs::write(self.sidebar_layout_path(), layout.as_str()).context("write sidebar layout")
    }

    pub fn clear_sidebar_layout(&self) -> Result<()> {
        match fs::remove_file(self.sidebar_layout_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove sidebar layout"),
        }
    }

    pub fn pane_titles(&self) -> Option<PaneTitles> {
        fs::read_to_string(self.pane_titles_path())
            .ok()
            .as_deref()
            .and_then(PaneTitles::parse)
    }

    pub fn set_pane_titles(&self, value: PaneTitles) -> Result<()> {
        self.ensure()?;
        fs::write(self.pane_titles_path(), value.as_str()).context("write pane title preference")
    }

    pub fn clear_pane_titles(&self) -> Result<()> {
        match fs::remove_file(self.pane_titles_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove pane title preference"),
        }
    }

    pub fn row_gap(&self) -> Option<SidebarRowGap> {
        fs::read_to_string(self.row_gap_path())
            .ok()
            .as_deref()
            .and_then(SidebarRowGap::parse)
    }

    pub fn set_row_gap(&self, gap: SidebarRowGap) -> Result<()> {
        self.ensure()?;
        fs::write(self.row_gap_path(), gap.to_string()).context("write sidebar row gap")
    }

    pub fn clear_row_gap(&self) -> Result<()> {
        match fs::remove_file(self.row_gap_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove sidebar row gap"),
        }
    }

    /// The percentage style every renderer reads.
    ///
    /// This one lives in the state directory rather than only in the plugin
    /// config directory because the Claude/Agy statusLine hooks are launched
    /// by their harness with just `HERDR_PLUGIN_STATE_DIR` set — the config
    /// directory is not injected there, so a preference kept only in it would
    /// be invisible to half the renderers.
    pub fn percent_style(&self) -> Option<PercentStyle> {
        fs::read_to_string(self.quota_percent_path())
            .ok()
            .as_deref()
            .and_then(PercentStyle::parse)
    }

    pub fn set_percent_style(&self, style: PercentStyle) -> Result<()> {
        self.ensure()?;
        fs::write(self.quota_percent_path(), style.as_str()).context("write quota percent style")
    }

    pub fn clear_percent_style(&self) -> Result<()> {
        match fs::remove_file(self.quota_percent_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove quota percent style"),
        }
    }

    /// Whether 5h/7d sidebar rows render pacing instead of quota.
    pub fn sidebar_pacing(&self) -> Option<SidebarPacing> {
        fs::read_to_string(self.sidebar_pacing_path())
            .ok()
            .as_deref()
            .and_then(SidebarPacing::parse)
    }

    pub fn set_sidebar_pacing(&self, pacing: SidebarPacing) -> Result<()> {
        self.ensure()?;
        fs::write(self.sidebar_pacing_path(), pacing.as_str()).context("write sidebar pacing")
    }

    pub fn clear_sidebar_pacing(&self) -> Result<()> {
        match fs::remove_file(self.sidebar_pacing_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove sidebar pacing"),
        }
    }

    /// Whether the Claude statusLine wrapper appends its quota pace segment.
    ///
    /// Claude Code launches the wrapper itself, outside Herdr's plugin runtime,
    /// so only the state directory embedded in the wrapper command is guaranteed
    /// to be available there. Configure mirrors the user preference here.
    pub fn statusline_pace(&self) -> Option<StatuslinePace> {
        fs::read_to_string(self.statusline_pace_path())
            .ok()
            .as_deref()
            .and_then(StatuslinePace::parse)
    }

    pub fn set_statusline_pace(&self, pacing: StatuslinePace) -> Result<()> {
        self.ensure()?;
        fs::write(self.statusline_pace_path(), pacing.as_str())
            .context("write Claude statusLine pace")
    }

    pub fn clear_statusline_pace(&self) -> Result<()> {
        match fs::remove_file(self.statusline_pace_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove Claude statusLine pace"),
        }
    }

    /// The sidebar settings that shaped the rows currently on disk.
    ///
    /// Uninstall needs them to recognise its own work, and the settings pane
    /// needs them to open on what is actually installed.
    pub fn fields(&self) -> Option<FieldSet> {
        fs::read_to_string(self.fields_path())
            .ok()
            .as_deref()
            .and_then(FieldSet::parse)
    }

    pub fn set_fields(&self, fields: FieldSet) -> Result<()> {
        self.ensure()?;
        fs::write(self.fields_path(), fields.as_list()).context("write sidebar fields")
    }

    pub fn clear_fields(&self) -> Result<()> {
        match fs::remove_file(self.fields_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove sidebar fields"),
        }
    }

    pub fn brand_colors(&self) -> Option<BrandColors> {
        fs::read_to_string(self.brand_colors_path())
            .ok()
            .as_deref()
            .and_then(BrandColors::parse)
    }

    pub fn clear_brand_colors(&self) -> Result<()> {
        match fs::remove_file(self.brand_colors_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove brand colors"),
        }
    }

    pub fn agent_order(&self) -> Option<AgentOrder> {
        fs::read_to_string(self.agent_order_path())
            .ok()
            .as_deref()
            .and_then(AgentOrder::parse)
    }

    pub fn set_agent_order(&self, order: AgentOrder) -> Result<()> {
        self.ensure()?;
        fs::write(self.agent_order_path(), order.as_str()).context("write agent order")
    }

    pub fn clear_agent_order(&self) -> Result<()> {
        match fs::remove_file(self.agent_order_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove agent order"),
        }
    }

    pub fn low_quota_alert(&self) -> Option<LowQuotaAlert> {
        fs::read_to_string(self.low_quota_alert_path())
            .ok()
            .as_deref()
            .and_then(LowQuotaAlert::parse)
    }

    pub fn set_low_quota_alert(&self, alert: LowQuotaAlert) -> Result<()> {
        self.ensure()?;
        fs::write(self.low_quota_alert_path(), alert.to_string()).context("write low quota alert")
    }

    pub fn clear_low_quota_alert(&self) -> Result<()> {
        for path in [self.low_quota_alert_path(), self.low_quota_alerted_path()] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("remove low quota alert"),
            }
        }
        Ok(())
    }

    /// Providers that have already been notified and have not recovered above
    /// the threshold since.
    ///
    /// Kept as a set rather than a timestamp so a quota that stays low stays
    /// quiet for as long as it stays low, however many refreshes pass, and
    /// notifies again the moment it drops back after recovering.
    pub fn low_quota_alerted(&self) -> Vec<String> {
        fs::read_to_string(self.low_quota_alerted_path())
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }

    pub fn set_low_quota_alerted(&self, sources: &[String]) -> Result<()> {
        if sources.is_empty() {
            return match fs::remove_file(self.low_quota_alerted_path()) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).context("clear low quota alert state"),
            };
        }
        self.ensure()?;
        fs::write(self.low_quota_alerted_path(), sources.join("\n"))
            .context("write low quota alert state")
    }

    pub fn icon_attention(&self) -> IconAttention {
        fs::read(self.icon_attention_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn icon_attention_exists(&self) -> bool {
        self.icon_attention_path().exists()
    }

    /// Serialize focus, event, and watcher updates to the same pane state.
    pub fn lock_icon_attention(&self) -> Result<File> {
        self.ensure()?;
        let path = self.root.join("icon-attention.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        file.lock()
            .with_context(|| format!("lock {}", path.display()))?;
        Ok(file)
    }

    pub fn set_icon_attention(&self, attention: &IconAttention) -> Result<()> {
        // Always persist, even when both sets are empty. A missing file means
        // "never tracked" and hydrates leftover `$quota_icon_done` tokens; an
        // empty file means "everything has been seen".
        self.ensure()?;
        let destination = self.icon_attention_path();
        let unchanged = fs::read(&destination)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<IconAttention>(&bytes).ok())
            .as_ref()
            == Some(attention);
        if unchanged {
            return Ok(());
        }
        let temporary = self
            .root
            .join(format!(".{ICON_ATTENTION_FILE}.{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec(attention).context("serialize icon attention")?;
        Self::atomic_replace(&destination, &temporary, bytes)
    }

    pub fn clear_icon_attention(&self) -> Result<()> {
        match fs::remove_file(self.icon_attention_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove icon attention state"),
        }
    }

    pub fn validate_watch_interval_seconds(seconds: u64) -> Result<u64> {
        Self::valid_watch_interval(seconds).with_context(|| {
            format!(
                "watch interval must be between {MIN_WATCH_INTERVAL_SECONDS} and {MAX_WATCH_INTERVAL_SECONDS} seconds"
            )
        })
    }

    pub fn should_debounce(
        &self,
        provider: Provider,
        now_unix: u64,
        interval_seconds: u64,
    ) -> Result<bool> {
        let Ok(contents) = fs::read_to_string(self.refresh_marker_path(provider)) else {
            return Ok(false);
        };
        let Ok(last) = contents.trim().parse::<u64>() else {
            return Ok(false);
        };
        Ok(now_unix.saturating_sub(last) < interval_seconds)
    }

    pub fn mark_refresh(&self, provider: Provider, now_unix: u64) -> Result<()> {
        self.ensure()?;
        fs::write(self.refresh_marker_path(provider), now_unix.to_string())
            .context("write refresh marker")
    }

    pub fn mark_refresh_account(
        &self,
        provider: Provider,
        now_unix: u64,
        account: Option<&str>,
    ) -> Result<()> {
        self.mark_refresh(provider, now_unix)?;
        fs::write(
            self.root
                .join(format!("{}.refresh-account", provider.source())),
            serde_json::to_vec(&account)?,
        )?;
        Ok(())
    }

    pub fn last_refresh_account(&self, provider: Provider) -> Option<Option<String>> {
        serde_json::from_slice(
            &fs::read(
                self.root
                    .join(format!("{}.refresh-account", provider.source())),
            )
            .ok()?,
        )
        .ok()
    }

    pub fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default()
    }

    pub fn file_mtime_unix(path: &Path) -> Option<u64> {
        fs::metadata(path)
            .ok()?
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs())
    }

    pub fn now_millis() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or_default()
    }

    fn snapshot_path(&self, provider: Provider) -> PathBuf {
        self.root.join(format!("{}.json", provider.source()))
    }

    fn target_snapshot_path(&self, target: &BillingTarget) -> PathBuf {
        self.root.join(format!("{}.json", target.cache_identity()))
    }

    fn target_refresh_marker_path(&self, target: &BillingTarget) -> PathBuf {
        self.root
            .join(format!("{}.refresh", target.cache_identity()))
    }

    fn statusline_observation_path(&self, provider: Provider) -> PathBuf {
        self.root
            .join(format!("{}.observation.json", provider.source()))
    }

    fn atomic_replace(destination: &Path, temporary: &Path, bytes: Vec<u8>) -> Result<()> {
        fs::write(temporary, bytes).with_context(|| format!("write {}", temporary.display()))?;
        if let Err(error) = fs::rename(temporary, destination) {
            // Otherwise a failed rename leaves the scratch file behind, and
            // every later refresh adds another one.
            let _ = fs::remove_file(temporary);
            return Err(error).with_context(|| {
                format!(
                    "atomically replace {} with {}",
                    destination.display(),
                    temporary.display()
                )
            });
        }
        Ok(())
    }

    fn refresh_marker_path(&self, provider: Provider) -> PathBuf {
        self.root.join(format!("{}.refresh", provider.source()))
    }

    fn watch_interval_path(&self) -> PathBuf {
        self.root.join(WATCH_INTERVAL_FILE)
    }

    fn sidebar_layout_path(&self) -> PathBuf {
        self.root.join(SIDEBAR_LAYOUT_FILE)
    }

    fn pane_titles_path(&self) -> PathBuf {
        self.root.join(PANE_TITLES_FILE)
    }

    fn row_gap_path(&self) -> PathBuf {
        self.root.join(ROW_GAP_FILE)
    }

    fn quota_percent_path(&self) -> PathBuf {
        self.root.join(QUOTA_PERCENT_FILE)
    }

    fn sidebar_pacing_path(&self) -> PathBuf {
        self.root.join(SIDEBAR_PACING_FILE)
    }

    fn statusline_pace_path(&self) -> PathBuf {
        self.root.join(STATUSLINE_PACE_FILE)
    }

    fn fields_path(&self) -> PathBuf {
        self.root.join(FIELDS_FILE)
    }

    fn brand_colors_path(&self) -> PathBuf {
        self.root.join(BRAND_COLORS_FILE)
    }

    fn agent_order_path(&self) -> PathBuf {
        self.root.join(AGENT_ORDER_FILE)
    }

    fn low_quota_alert_path(&self) -> PathBuf {
        self.root.join(LOW_QUOTA_ALERT_FILE)
    }

    fn low_quota_alerted_path(&self) -> PathBuf {
        self.root.join(LOW_QUOTA_ALERTED_FILE)
    }

    fn icon_attention_path(&self) -> PathBuf {
        self.root.join(ICON_ATTENTION_FILE)
    }

    fn valid_watch_interval(seconds: u64) -> Option<u64> {
        (MIN_WATCH_INTERVAL_SECONDS..=MAX_WATCH_INTERVAL_SECONDS)
            .contains(&seconds)
            .then_some(seconds)
    }
}

fn merge_session_models(
    snapshot: &mut ProviderSnapshot,
    previous: Option<&ProviderSnapshot>,
    previous_session_id: Option<&str>,
    session_id: Option<&str>,
) {
    if let Some(previous) = previous {
        for (session_id, model) in &previous.session_models {
            snapshot
                .session_models
                .entry(session_id.clone())
                .or_insert_with(|| model.clone());
        }
    }
    let Some(session_id) = session_id else {
        return;
    };
    if let Some(model) = snapshot.model.as_ref() {
        snapshot
            .session_models
            .insert(session_id.to_string(), model.clone());
    } else if previous_session_id == Some(session_id) {
        if let Some(model) = previous.and_then(|previous| previous.model.as_ref()) {
            snapshot
                .session_models
                .entry(session_id.to_string())
                .or_insert_with(|| model.clone());
        }
    }
}

fn merge_session_quota_observations(
    snapshot: &mut ProviderSnapshot,
    previous: Option<&ProviderSnapshot>,
    session_id: Option<&str>,
    api_generation: Option<&str>,
) {
    if snapshot.provider != Provider::Claude || !snapshot.session_quota_only {
        return;
    }

    let previous = previous.filter(|previous| previous.session_quota_only);
    if let Some(previous) = previous {
        snapshot.session_quota_observations = previous.session_quota_observations.clone();
    }

    let Some(session_id) = session_id else {
        return;
    };
    let previous_windows = previous
        .and_then(|previous| previous.session_windows.get(session_id))
        .map(Vec::as_slice)
        .unwrap_or_default();
    let previous_observations = previous
        .and_then(|previous| previous.session_quota_observations.get(session_id))
        .map(Vec::as_slice)
        .unwrap_or_default();

    let mut observations = snapshot
        .session_quota_observations
        .remove(session_id)
        .unwrap_or_default();

    for window in &snapshot.windows {
        let previous_window = window_in(previous_windows, window.kind);
        let previous_observation = previous_observations
            .iter()
            .find(|observation| observation.kind == window.kind);

        // This loop only sees windows the current payload named. Claude
        // repeating the same limits on its statusLine timer is still the
        // current report: the percentage does not expire while that report
        // keeps arriving. A payload that omits `rate_limits` never enters
        // this loop, so a carried-forward window keeps its old age.
        // A legacy file has the window but no observation record. The first
        // identical report only records a generation baseline; a changed
        // percentage is new evidence and gets an age.
        let observed_at_unix = match (previous_window, previous_observation) {
            (Some(previous_window), None) if previous_window == window => None,
            _ => Some(snapshot.fetched_at_unix),
        };

        let stored_generation = api_generation.map(str::to_string).or_else(|| {
            previous_observation.and_then(|observation| observation.api_generation.clone())
        });

        if let Some(existing) = observations
            .iter_mut()
            .find(|observation| observation.kind == window.kind)
        {
            existing.observed_at_unix = observed_at_unix;
            existing.api_generation = stored_generation;
        } else {
            observations.push(SessionQuotaObservation {
                kind: window.kind,
                observed_at_unix,
                api_generation: stored_generation,
            });
        }
    }

    if !observations.is_empty() {
        snapshot
            .session_quota_observations
            .insert(session_id.to_string(), observations);
    }
}

fn merge_session_windows(
    snapshot: &mut ProviderSnapshot,
    previous: Option<&ProviderSnapshot>,
    session_id: Option<&str>,
    quota_scope: Option<&str>,
) {
    if snapshot.session_quota_only {
        let previous = previous.filter(|previous| previous.session_quota_only);
        if let Some(previous) = previous {
            snapshot.session_windows = previous.session_windows.clone();
            for (session_id, observations) in &previous.session_quota_observations {
                snapshot
                    .session_quota_observations
                    .entry(session_id.clone())
                    .or_insert_with(|| observations.clone());
            }
        }
        if let Some(id) = session_id {
            // A statusLine tick that omits `five_hour` is not a report that the
            // window is gone, so restore this session's own last reading before
            // it becomes the session's stored quota. Without this the 5h row
            // disappears until Claude Code emits the window again.
            if let Some(previous_windows) =
                previous.and_then(|previous| previous_windows_for_merge(previous, id, None))
            {
                let previous_windows = previous_windows.to_vec();
                if snapshot.provider == Provider::Claude && snapshot.windows.is_empty() {
                    // A Claude statusLine redraw can temporarily carry no
                    // rate_limits at all. That is "no new quota sample", not
                    // proof that this session's allowance disappeared. Keep
                    // only still-current last-known windows; their freshness
                    // metadata is deliberately left untouched, so they render
                    // stale rather than current once their evidence ages out.
                    snapshot.windows = previous_windows
                        .into_iter()
                        .filter(|window| window.is_current(snapshot.fetched_at_unix))
                        .collect();
                } else {
                    merge_omitted_window_list(
                        &mut snapshot.windows,
                        &previous_windows,
                        snapshot.fetched_at_unix,
                    );
                }
            }
            snapshot
                .session_windows
                .insert(id.to_string(), snapshot.windows.clone());
        }
        snapshot.session_quota_scopes.clear();
        snapshot.quota_scope_windows.clear();
        return;
    }
    if let Some(previous) = previous {
        for (session_id, windows) in &previous.session_windows {
            snapshot
                .session_windows
                .entry(session_id.clone())
                .or_insert_with(|| windows.clone());
        }
        for (session_id, scope) in &previous.session_quota_scopes {
            snapshot
                .session_quota_scopes
                .entry(session_id.clone())
                .or_insert_with(|| scope.clone());
        }
        for (scope, windows) in &previous.quota_scope_windows {
            snapshot
                .quota_scope_windows
                .entry(scope.clone())
                .or_insert_with(|| windows.clone());
        }
    }
    let resolved_scope = session_id.and_then(|session_id| {
        quota_scope.map(str::to_string).or_else(|| {
            snapshot
                .session_quota_scopes
                .get(session_id)
                .cloned()
                .or_else(|| {
                    previous
                        .and_then(|previous| previous.session_quota_scopes.get(session_id).cloned())
                })
        })
    });
    if let (Some(session_id), Some(scope)) = (session_id, resolved_scope.as_deref()) {
        snapshot
            .session_quota_scopes
            .insert(session_id.to_string(), scope.to_string());
    }
    if let Some(previous) = previous {
        match (session_id, resolved_scope.as_deref()) {
            (Some(session_id), scope) => {
                let previous_windows = previous_windows_for_merge(previous, session_id, scope)
                    .map(|windows| windows.to_vec());
                if let Some(previous_windows) = previous_windows.as_deref() {
                    merge_omitted_window_list(
                        &mut snapshot.windows,
                        previous_windows,
                        snapshot.fetched_at_unix,
                    );
                }
            }
            (None, _) => snapshot.merge_omitted_windows(previous),
        }
    }
    if let Some(session_id) = session_id {
        snapshot
            .session_windows
            .insert(session_id.to_string(), snapshot.windows.clone());
    }
    if let Some(scope) = resolved_scope.as_deref() {
        if !snapshot.windows.is_empty() {
            let stored = snapshot
                .quota_scope_windows
                .get(scope)
                .cloned()
                .unwrap_or_default();
            let merged = merge_profile_quota_windows(&stored, &snapshot.windows);
            snapshot
                .quota_scope_windows
                .insert(scope.to_string(), merged);
        }
    }
}

/// Merge one Claude profile's canonical windows.
///
/// StatusLine arrival order is not freshness: an idle pane can keep emitting
/// an old `used_percent` for the current reset. Same-reset percentages are
/// therefore monotonic; only a newer `resets_at` may lower the figure. When
/// neither side has a reset, used percent is still monotonic so an undated
/// idle tick cannot roll the canonical value back.
fn merge_profile_quota_windows(
    stored: &[UsageWindow],
    current: &[UsageWindow],
) -> Vec<UsageWindow> {
    [
        WindowKind::FiveHour,
        WindowKind::Weekly,
        WindowKind::Monthly,
    ]
    .into_iter()
    .filter_map(|kind| {
        merge_profile_quota_window(window_in(stored, kind), window_in(current, kind))
    })
    .collect()
}

fn merge_profile_quota_window(
    stored: Option<&UsageWindow>,
    current: Option<&UsageWindow>,
) -> Option<UsageWindow> {
    match (stored, current) {
        (None, None) => None,
        (Some(stored), None) => Some(stored.clone()),
        (None, Some(current)) => Some(current.clone()),
        (Some(stored), Some(current)) => Some(prefer_fresher_profile_window(stored, current)),
    }
}

fn prefer_fresher_profile_window(stored: &UsageWindow, current: &UsageWindow) -> UsageWindow {
    match (stored.resets_at, current.resets_at) {
        (Some(stored_reset), Some(current_reset)) => {
            if current_reset.unix_seconds() > stored_reset.unix_seconds() {
                current.clone()
            } else if current_reset.unix_seconds() < stored_reset.unix_seconds() {
                stored.clone()
            } else if current.used_percent > stored.used_percent {
                current.clone()
            } else {
                stored.clone()
            }
        }
        (Some(_), None) => stored.clone(),
        (None, Some(_)) => current.clone(),
        (None, None) => {
            if current.used_percent > stored.used_percent {
                current.clone()
            } else {
                stored.clone()
            }
        }
    }
}

fn previous_windows_for_merge<'a>(
    previous: &'a ProviderSnapshot,
    session_id: &str,
    quota_scope: Option<&str>,
) -> Option<&'a [UsageWindow]> {
    if let Some(scope) = quota_scope {
        if let Some(windows) = previous.quota_scope_windows.get(scope) {
            return Some(windows.as_slice());
        }
        return previous.session_windows.get(session_id).map(Vec::as_slice);
    }
    previous
        .session_windows
        .get(session_id)
        .map(Vec::as_slice)
        .or_else(|| {
            previous
                .session_windows
                .is_empty()
                .then_some(previous.windows.as_slice())
        })
}

/// Copy the newest Agy reading onto every session stamped with the same
/// digest as the session that just wrote it. A different digest keeps the
/// windows its own statusLine stored.
///
/// The digest lives only in `session_accounts`. Copying it onto `account_id`
/// makes the snapshot look like a switched credential login, and the sidebar
/// then publishes "signed-in account changed" with no windows.
fn preserve_and_fanout_agy_account(snapshot: &mut ProviderSnapshot, session_id: Option<&str>) {
    if snapshot.provider != Provider::Agy || !snapshot.session_quota_only {
        return;
    }
    snapshot.account_id = None;
    if snapshot.windows.is_empty() {
        return;
    }
    let account = session_id
        .and_then(|session_id| snapshot.session_accounts.get(session_id))
        .cloned()
        .or_else(|| {
            let mut digests = snapshot.session_accounts.values();
            let first = digests.next()?.clone();
            digests.all(|digest| digest == &first).then_some(first)
        });
    let Some(account) = account else {
        return;
    };
    let same_account: Vec<String> = snapshot
        .session_accounts
        .iter()
        .filter(|(_, digest)| *digest == &account)
        .map(|(session_id, _)| session_id.clone())
        .collect();
    for session_id in same_account {
        snapshot
            .session_windows
            .insert(session_id, snapshot.windows.clone());
    }
}

/// Keep the account every retained session recorded. This observation's own
/// entry wins; a tick that could not read the account keeps the session's
/// earlier one rather than dropping it out of its row.
fn merge_session_accounts(snapshot: &mut ProviderSnapshot, previous: Option<&ProviderSnapshot>) {
    if !snapshot.session_quota_only {
        return;
    }
    let Some(previous) = previous.filter(|previous| previous.session_quota_only) else {
        return;
    };
    for (session_id, account) in &previous.session_accounts {
        snapshot
            .session_accounts
            .entry(session_id.clone())
            .or_insert_with(|| account.clone());
    }
}

fn prune_session_diagnostics(snapshot: &mut ProviderSnapshot, current_session_ids: &[String]) {
    prune_session_map(&mut snapshot.session_models, current_session_ids);
    prune_session_map(&mut snapshot.session_accounts, current_session_ids);
    prune_session_map(&mut snapshot.session_contexts, current_session_ids);
    prune_session_map(&mut snapshot.session_windows, current_session_ids);
    prune_session_map(
        &mut snapshot.session_quota_observations,
        current_session_ids,
    );
    prune_session_map(&mut snapshot.session_quota_scopes, current_session_ids);
    snapshot.quota_scope_windows.retain(|scope, _| {
        snapshot
            .session_quota_scopes
            .values()
            .any(|mapped| mapped == scope)
    });
}

fn prune_session_map<T>(map: &mut BTreeMap<String, T>, current_session_ids: &[String]) {
    while map.len() > MAX_STATUSLINE_SESSIONS {
        let Some(session_id) = map
            .keys()
            .find(|session_id| {
                !current_session_ids
                    .iter()
                    .any(|current| current == *session_id)
            })
            .cloned()
            .or_else(|| map.keys().next().cloned())
        else {
            break;
        };
        map.remove(&session_id);
    }
}

pub(crate) fn statusline_session_id(observation: &Value) -> Option<&str> {
    observation
        .get("session_id")
        .or_else(|| observation.get("sessionId"))
        .or_else(|| observation.get("conversation_id"))
        .or_else(|| observation.get("conversationId"))
        .and_then(Value::as_str)
}

fn merge_preserved_context(
    snapshot: &mut ProviderSnapshot,
    previous: Option<ContextUsage>,
    previous_session_id: Option<&str>,
    session_id: Option<&str>,
) {
    let Some(previous_context) = previous else {
        return;
    };
    let same_session = sessions_match(previous_session_id, session_id);
    match (&mut snapshot.context, previous_context) {
        (None, previous_context) if same_session => {
            snapshot.context = Some(previous_context);
        }
        (None, _) => {}
        (Some(current), previous_context) if current.cache.is_none() && same_session => {
            current.cache = previous_context.cache;
        }
        (Some(current), previous_context) => {
            let Some(current_cache) = current.cache.as_mut() else {
                return;
            };
            let Some(previous_cache) = previous_context.cache.as_ref() else {
                return;
            };
            if same_session {
                if current_cache.session_totals.is_none() {
                    current_cache.session_totals = previous_cache.session_totals.clone();
                }
                if current_cache.transcript_offset == 0 {
                    current_cache.transcript_offset = previous_cache.transcript_offset;
                }
                if current_cache.ttl_seconds.is_none() {
                    current_cache.ttl_seconds = previous_cache.ttl_seconds;
                }
                if current_cache.last_activity_unix.is_none() {
                    current_cache.last_activity_unix = previous_cache.last_activity_unix;
                }
                if current_cache.expires_at_unix.is_none() {
                    current_cache.expires_at_unix = previous_cache.expires_at_unix;
                }
            }
        }
    }
}

fn sessions_match(previous_session_id: Option<&str>, session_id: Option<&str>) -> bool {
    match (previous_session_id, session_id) {
        (Some(previous), Some(current)) => previous == current,
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{merge_profile_quota_windows, *};
    use crate::model::{
        window_in, BillingTarget, CacheUsage, ContextUsage, Provider, ResetAt, UsageWindow,
        WindowKind,
    };
    use serde_json::json;
    use tempfile::tempdir;

    fn snapshot() -> ProviderSnapshot {
        ProviderSnapshot::new(
            Provider::Grok,
            vec![UsageWindow::new(WindowKind::Weekly, 42.5, None).unwrap()],
            123,
        )
    }

    #[test]
    fn icon_attention_round_trips_and_clears_when_empty() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        assert_eq!(cache.icon_attention(), IconAttention::default());
        let mut attention = IconAttention::default();
        attention.working.insert("w1:p1".into());
        attention.unseen.insert("w1:p2".into());
        cache.set_icon_attention(&attention).unwrap();
        assert_eq!(cache.icon_attention(), attention);
        cache.set_icon_attention(&IconAttention::default()).unwrap();
        assert_eq!(cache.icon_attention(), IconAttention::default());
        assert!(
            directory.path().join("icon-attention.json").exists(),
            "empty attention must stay on disk so hydrate does not re-run"
        );
    }

    #[test]
    fn successful_snapshot_round_trips_through_atomic_cache() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache.save(&snapshot()).unwrap();
        assert_eq!(cache.load(Provider::Grok).unwrap(), Some(snapshot()));
    }

    #[test]
    fn omp_upgrade_preserves_only_an_explicitly_confirmed_failed_account() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::omp(std::path::Path::new(".omp/agent"), "anthropic");
        let mut previous = snapshot();
        previous.account_id = Some("old-pin".into());
        cache.save_target(&target, &previous).unwrap();
        let usage = crate::providers::omp::ProviderUsage {
            oauth_without_usage_pins: vec![Some("old-pin".into())],
            ..Default::default()
        };
        cache.save_omp_usage(&target, &usage).unwrap();
        let migrated = cache.load_omp_usage(&target).unwrap();
        assert_eq!(migrated.accounts.len(), 1);
        assert_eq!(migrated.accounts[0].windows, previous.windows);
        cache.save_omp_usage(&target, &usage).unwrap();
        assert_eq!(cache.load_omp_usage(&target).unwrap(), migrated);
        cache
            .save_omp_usage(
                &target,
                &crate::providers::omp::ProviderUsage {
                    oauth_without_usage_pins: vec![Some("new-pin".into())],
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(cache.load_omp_usage(&target).unwrap().accounts.is_empty());
    }

    #[test]
    fn opencode_go_lease_does_not_touch_original_four_cache_files() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let target = BillingTarget::opencode_go();
        let lease = cache.try_lock_target_refresh(&target).unwrap();
        assert!(lease.is_some());
        assert!(directory
            .path()
            .join("opencode-go.opencode-store.refresh.lock")
            .exists());
        for filename in [
            "codex-app-server.json",
            "grok-cli-billing.json",
            "claude-statusline.json",
            "agy-statusline.json",
            "codex-app-server.refresh.lock",
            "grok-cli-billing.refresh.lock",
            "claude-statusline.refresh.lock",
            "agy-statusline.refresh.lock",
            "codex-app-server.refresh",
            "grok-cli-billing.refresh",
            "claude-statusline.refresh",
            "agy-statusline.refresh",
        ] {
            assert!(
                !directory.path().join(filename).exists(),
                "OpenCode lease created {filename}"
            );
        }
    }

    #[test]
    fn original_four_snapshots_use_canonical_0_2_cache_filenames() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        for (provider, filename) in [
            (Provider::Codex, "codex-app-server.json"),
            (Provider::Grok, "grok-cli-billing.json"),
            (Provider::Claude, "claude-statusline.json"),
            (Provider::Agy, "agy-statusline.json"),
        ] {
            cache
                .save(&ProviderSnapshot::new(provider, vec![], 1))
                .unwrap();
            let path = directory.path().join(filename);
            assert!(path.exists(), "missing {filename}");
            let loaded: ProviderSnapshot =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(loaded.provider, provider);
            assert_eq!(loaded.source, provider.source());
            assert_eq!(cache.load(provider).unwrap().unwrap().provider, provider);
        }
    }

    #[test]
    fn statusline_observation_preserves_context_when_the_next_payload_omits_it() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let previous = ProviderSnapshot::new(
            Provider::Claude,
            vec![UsageWindow::new(WindowKind::Weekly, 27.0, None).unwrap()],
            1,
        )
        .with_context(Some(ContextUsage::new(23.5).unwrap()));
        cache
            .save_statusline_observation(
                Provider::Claude,
                previous,
                &json!({"session_id": "session-1"}),
            )
            .unwrap();

        let latest = ProviderSnapshot::new(Provider::Claude, vec![], 2);
        cache
            .save_statusline_observation(
                Provider::Claude,
                latest,
                &json!({"session_id": "session-1"}),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap();
        assert_eq!(saved.snapshot.windows.len(), 0);
        assert_eq!(saved.snapshot.context.as_ref().unwrap().used_percent, 23.5);
    }

    #[test]
    fn statusline_observations_keep_models_for_multiple_sessions() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![], 1)
                    .with_model(Some("Sonnet".to_string())),
                &json!({"session_id": "session-1"}),
            )
            .unwrap();
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![], 2)
                    .with_model(Some("Opus".to_string())),
                &json!({"conversation_id": "session-2"}),
            )
            .unwrap();
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![], 3),
                &json!({"session_id": "session-2"}),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(saved.session_models["session-1"], "Sonnet");
        assert_eq!(saved.session_models["session-2"], "Opus");
    }

    #[test]
    fn statusline_observations_keep_quota_windows_for_multiple_sessions() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(WindowKind::Weekly, 10.0, None).unwrap()],
                    1,
                ),
                &json!({"session_id": "work"}),
            )
            .unwrap();
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(WindowKind::Weekly, 90.0, None).unwrap()],
                    2,
                ),
                &json!({"session_id": "personal"}),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            saved.windows_for_session(Some("work"))[0].used_percent,
            10.0
        );
        assert_eq!(
            saved.windows_for_session(Some("personal"))[0].used_percent,
            90.0
        );
        assert!(saved.windows_for_session(Some("unknown")).is_empty());
    }

    #[test]
    fn statusline_observations_share_quota_windows_for_the_same_profile_scope() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::FiveHour,
                        5.0,
                        Some(ResetAt::from_unix_seconds(16_000)),
                    )
                    .unwrap()],
                    1,
                ),
                &json!({"session_id": "session-c"}),
                Some("scope-w"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::FiveHour,
                        92.0,
                        Some(ResetAt::from_unix_seconds(16_000)),
                    )
                    .unwrap()],
                    2,
                ),
                &json!({"session_id": "session-a"}),
                Some("scope-w"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            saved.windows_for_session(Some("session-c"))[0].used_percent,
            92.0
        );
        assert_eq!(
            saved.windows_for_session(Some("session-a"))[0].used_percent,
            92.0
        );
        assert_eq!(saved.session_quota_scopes["session-c"], "scope-w");
        assert_eq!(saved.session_quota_scopes["session-a"], "scope-w");
    }

    fn five_hour(used: f64, reset: u64) -> UsageWindow {
        UsageWindow::new(
            WindowKind::FiveHour,
            used,
            Some(ResetAt::from_unix_seconds(reset)),
        )
        .unwrap()
    }

    fn weekly(used: f64, reset: u64) -> UsageWindow {
        UsageWindow::new(
            WindowKind::Weekly,
            used,
            Some(ResetAt::from_unix_seconds(reset)),
        )
        .unwrap()
    }

    fn used_percent(windows: &[UsageWindow], kind: WindowKind) -> f64 {
        windows
            .iter()
            .find(|window| window.kind == kind)
            .unwrap()
            .used_percent
    }

    #[test]
    fn idle_statusline_tick_does_not_regress_profile_quota() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 16_000)], 1),
                &json!({"session_id": "session-c"}),
                Some("scope-w"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(92.0, 16_000)], 2),
                &json!({"session_id": "session-a"}),
                Some("scope-w"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 16_000)], 3),
                &json!({"session_id": "session-c"}),
                Some("scope-w"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            used_percent(
                &saved.windows_for_session(Some("session-c")),
                WindowKind::FiveHour
            ),
            92.0
        );
        assert_eq!(
            used_percent(
                &saved.windows_for_session(Some("session-a")),
                WindowKind::FiveHour
            ),
            92.0
        );
        assert_eq!(
            used_percent(&saved.quota_scope_windows["scope-w"], WindowKind::FiveHour),
            92.0
        );
        assert_eq!(
            saved.quota_scope_windows["scope-w"][0].remaining_percent,
            8.0
        );
    }

    #[test]
    fn a_newer_reset_window_replaces_profile_quota_even_when_used_percent_drops() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(92.0, 16_000)], 1),
                &json!({"session_id": "session-a"}),
                Some("scope-w"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 34_000)], 2),
                &json!({"session_id": "session-a"}),
                Some("scope-w"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        let window = saved.windows_for_session(Some("session-a"))[0].clone();
        assert_eq!(window.used_percent, 5.0);
        assert_eq!(window.resets_at, Some(ResetAt::from_unix_seconds(34_000)));
    }

    #[test]
    fn an_older_reset_window_does_not_replace_profile_quota() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(20.0, 34_000)], 1),
                &json!({"session_id": "session-a"}),
                Some("scope-w"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(95.0, 16_000)], 2),
                &json!({"session_id": "session-c"}),
                Some("scope-w"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        let window = saved.quota_scope_windows["scope-w"][0].clone();
        assert_eq!(window.used_percent, 20.0);
        assert_eq!(window.resets_at, Some(ResetAt::from_unix_seconds(34_000)));
    }

    #[test]
    fn merge_profile_quota_windows_is_per_kind_and_preserves_metadata() {
        let stored = vec![
            five_hour(92.0, 16_000).with_source_window("5h", Some(18_000)),
            weekly(40.0, 80_000),
        ];
        let current = vec![
            five_hour(5.0, 16_000),
            weekly(55.0, 80_000).with_source_window("7d", Some(604_800)),
        ];
        let merged = merge_profile_quota_windows(&stored, &current);
        assert_eq!(used_percent(&merged, WindowKind::FiveHour), 92.0);
        assert_eq!(
            window_in(&merged, WindowKind::FiveHour)
                .unwrap()
                .source_label
                .as_deref(),
            Some("5h")
        );
        assert_eq!(used_percent(&merged, WindowKind::Weekly), 55.0);
        assert_eq!(
            window_in(&merged, WindowKind::Weekly)
                .unwrap()
                .duration_seconds,
            Some(604_800)
        );
    }

    #[test]
    fn merge_profile_quota_windows_accepts_a_newer_reset_and_rejects_an_older_one() {
        let newer =
            merge_profile_quota_windows(&[five_hour(92.0, 16_000)], &[five_hour(5.0, 34_000)]);
        assert_eq!(newer[0].used_percent, 5.0);
        assert_eq!(newer[0].resets_at, Some(ResetAt::from_unix_seconds(34_000)));

        let older =
            merge_profile_quota_windows(&[five_hour(20.0, 34_000)], &[five_hour(95.0, 16_000)]);
        assert_eq!(older[0].used_percent, 20.0);
        assert_eq!(older[0].resets_at, Some(ResetAt::from_unix_seconds(34_000)));
    }

    #[test]
    fn merge_profile_quota_windows_keeps_a_dated_canonical_when_reset_is_missing() {
        let stored = five_hour(92.0, 16_000);
        let undated = UsageWindow::new(WindowKind::FiveHour, 5.0, None).unwrap();
        let merged = merge_profile_quota_windows(&[stored], &[undated]);
        assert_eq!(merged[0].used_percent, 92.0);
        assert_eq!(
            merged[0].resets_at,
            Some(ResetAt::from_unix_seconds(16_000))
        );
    }

    #[test]
    fn merge_profile_quota_windows_does_not_regress_when_both_resets_are_missing() {
        let first = UsageWindow::new(WindowKind::Weekly, 27.0, None).unwrap();
        let higher = UsageWindow::new(WindowKind::Weekly, 28.0, None).unwrap();
        let stale = UsageWindow::new(WindowKind::Weekly, 5.0, None).unwrap();
        assert_eq!(
            merge_profile_quota_windows(std::slice::from_ref(&first), &[higher])[0].used_percent,
            28.0
        );
        assert_eq!(
            merge_profile_quota_windows(&[first], &[stale])[0].used_percent,
            27.0
        );
    }

    #[test]
    fn statusline_observations_keep_quota_isolated_across_profile_scopes() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::FiveHour,
                        18.0,
                        Some(ResetAt::from_unix_seconds(16_000)),
                    )
                    .unwrap()],
                    1,
                ),
                &json!({"session_id": "work"}),
                Some("scope-w"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::FiveHour,
                        82.0,
                        Some(ResetAt::from_unix_seconds(16_000)),
                    )
                    .unwrap()],
                    2,
                ),
                &json!({"session_id": "personal"}),
                Some("scope-p"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            saved.windows_for_session(Some("work"))[0].used_percent,
            18.0
        );
        assert_eq!(
            saved.windows_for_session(Some("personal"))[0].used_percent,
            82.0
        );
    }

    #[test]
    fn empty_rate_limits_on_a_new_session_do_not_clear_profile_quota() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::FiveHour,
                        18.0,
                        Some(ResetAt::from_unix_seconds(16_000)),
                    )
                    .unwrap()],
                    1,
                ),
                &json!({"session_id": "session-a"}),
                Some("scope-w"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![], 2),
                &json!({"session_id": "session-b"}),
                Some("scope-w"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            saved.windows_for_session(Some("session-a"))[0].used_percent,
            18.0
        );
        assert_eq!(
            saved.windows_for_session(Some("session-b"))[0].used_percent,
            18.0
        );
    }

    #[test]
    fn omitted_five_hour_window_is_restored_from_the_same_profile_scope() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![
                        UsageWindow::new(
                            WindowKind::FiveHour,
                            22.0,
                            Some(ResetAt::from_unix_seconds(2_000)),
                        )
                        .unwrap(),
                        UsageWindow::new(
                            WindowKind::Weekly,
                            65.0,
                            Some(ResetAt::from_unix_seconds(10_000)),
                        )
                        .unwrap(),
                    ],
                    1_000,
                ),
                &json!({"session_id": "session-a"}),
                Some("scope-w"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_quota_scope(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::Weekly,
                        66.0,
                        Some(ResetAt::from_unix_seconds(10_000)),
                    )
                    .unwrap()],
                    1_200,
                ),
                &json!({"session_id": "session-b"}),
                Some("scope-w"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            saved
                .windows_for_session(Some("session-a"))
                .iter()
                .find(|window| window.kind == WindowKind::FiveHour)
                .unwrap()
                .used_percent,
            22.0
        );
        assert_eq!(
            saved
                .windows_for_session(Some("session-b"))
                .iter()
                .find(|window| window.kind == WindowKind::FiveHour)
                .unwrap()
                .used_percent,
            22.0
        );
    }

    #[test]
    fn statusline_omitted_five_hour_window_stays_on_the_same_session() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![
                        UsageWindow::new(
                            WindowKind::FiveHour,
                            22.0,
                            Some(ResetAt::from_unix_seconds(2_000)),
                        )
                        .unwrap(),
                        UsageWindow::new(
                            WindowKind::Weekly,
                            65.0,
                            Some(ResetAt::from_unix_seconds(10_000)),
                        )
                        .unwrap(),
                    ],
                    1_000,
                ),
                &json!({"session_id": "work"}),
            )
            .unwrap();
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::Weekly,
                        90.0,
                        Some(ResetAt::from_unix_seconds(10_000)),
                    )
                    .unwrap()],
                    1_100,
                ),
                &json!({"session_id": "personal"}),
            )
            .unwrap();
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::Weekly,
                        66.0,
                        Some(ResetAt::from_unix_seconds(10_000)),
                    )
                    .unwrap()],
                    1_200,
                ),
                &json!({"session_id": "work"}),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            saved
                .windows_for_session(Some("work"))
                .iter()
                .find(|window| window.kind == WindowKind::FiveHour)
                .unwrap()
                .used_percent,
            22.0
        );
        assert!(saved
            .windows_for_session(Some("personal"))
            .iter()
            .all(|window| window.kind != WindowKind::FiveHour));
    }

    /// Each session keeps the account its own hook recorded, through later
    /// ticks of other sessions, a tick that could not read the account, and
    /// the copy refresh saves from the mailbox.
    #[test]
    fn claude_sessions_keep_the_account_their_hook_recorded() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let observe = |session: &str, account: Option<&str>, at: u64| {
            let mut snapshot =
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 16_000)], at)
                    .session_local();
            if let Some(account) = account {
                snapshot
                    .session_accounts
                    .insert(session.to_string(), account.to_string());
            }
            cache
                .save_statusline_observation_with_api_generation(
                    Provider::Claude,
                    snapshot,
                    &json!({ "session_id": session }),
                    None,
                )
                .unwrap();
        };
        observe("session-a", Some("claude:a"), 100);
        observe("session-b", Some("claude:b"), 110);
        observe("session-a", None, 120);

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(saved.account_for_session("session-a"), Some("claude:a"));
        assert_eq!(saved.account_for_session("session-b"), Some("claude:b"));

        cache
            .save_preserving_context_for_session(saved, Some("session-a"))
            .unwrap();
        let refreshed = cache.load(Provider::Claude).unwrap().unwrap();
        assert_eq!(refreshed.account_for_session("session-a"), Some("claude:a"));
        assert_eq!(refreshed.account_for_session("session-b"), Some("claude:b"));
    }

    #[test]
    fn repeated_claude_rate_limits_keep_the_observation_current() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let payload = json!({"session_id":"session-a"});

        cache
            .save_statusline_observation_with_api_generation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 16_000)], 100)
                    .session_local(),
                &payload,
                Some("generation-a"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_api_generation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 16_000)], 300)
                    .session_local(),
                &payload,
                Some("generation-a"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        let observation = saved
            .quota_observation_for_session(Some("session-a"), WindowKind::FiveHour)
            .unwrap();
        assert_eq!(observation.observed_at_unix, Some(300));
        assert_eq!(observation.api_generation.as_deref(), Some("generation-a"));
    }

    #[test]
    fn a_new_api_generation_refreshes_an_unchanged_claude_quota() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let payload = json!({"session_id":"session-a"});

        for (at, generation) in [(100, "generation-a"), (300, "generation-b")] {
            cache
                .save_statusline_observation_with_api_generation(
                    Provider::Claude,
                    ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 16_000)], at)
                        .session_local(),
                    &payload,
                    Some(generation),
                )
                .unwrap();
        }

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        let observation = saved
            .quota_observation_for_session(Some("session-a"), WindowKind::FiveHour)
            .unwrap();
        assert_eq!(observation.observed_at_unix, Some(300));
        assert_eq!(observation.api_generation.as_deref(), Some("generation-b"));
    }

    #[test]
    fn omitted_claude_window_keeps_its_own_observation_age() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let payload = json!({"session_id":"session-a"});
        cache
            .save_statusline_observation_with_api_generation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![five_hour(22.0, 2_000), weekly(65.0, 10_000)],
                    100,
                )
                .session_local(),
                &payload,
                Some("generation-a"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_api_generation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![weekly(66.0, 10_000)], 300)
                    .session_local(),
                &payload,
                Some("generation-b"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert!(window_in(
            &saved.windows_for_session(Some("session-a")),
            WindowKind::FiveHour
        )
        .is_some());
        assert_eq!(
            saved
                .quota_observation_for_session(Some("session-a"), WindowKind::FiveHour)
                .unwrap()
                .observed_at_unix,
            Some(100)
        );
        assert_eq!(
            saved
                .quota_observation_for_session(Some("session-a"), WindowKind::Weekly)
                .unwrap()
                .observed_at_unix,
            Some(300)
        );
    }

    #[test]
    fn legacy_claude_quota_stays_unknown_until_new_evidence_arrives() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache.ensure().unwrap();

        let mut legacy = ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 16_000)], 100)
            .session_local();
        legacy
            .session_windows
            .insert("session-a".to_string(), legacy.windows.clone());
        let payload = json!({"session_id":"session-a"});
        let stored = StatuslineObservation {
            snapshot: legacy,
            payload: payload.clone(),
        };
        fs::write(
            cache.statusline_observation_path(Provider::Claude),
            serde_json::to_vec(&stored).unwrap(),
        )
        .unwrap();

        cache
            .save_statusline_observation_with_api_generation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 16_000)], 200)
                    .session_local(),
                &payload,
                Some("generation-a"),
            )
            .unwrap();
        let baseline = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        let observation = baseline
            .quota_observation_for_session(Some("session-a"), WindowKind::FiveHour)
            .unwrap();
        assert_eq!(observation.observed_at_unix, None);
        assert_eq!(observation.api_generation.as_deref(), Some("generation-a"));

        cache
            .save_statusline_observation_with_api_generation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(5.0, 16_000)], 300)
                    .session_local(),
                &payload,
                Some("generation-b"),
            )
            .unwrap();
        let refreshed = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            refreshed
                .quota_observation_for_session(Some("session-a"), WindowKind::FiveHour)
                .unwrap()
                .observed_at_unix,
            Some(300)
        );
    }

    #[test]
    fn claude_payload_without_rate_limits_keeps_last_quota_at_its_old_age() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let payload = json!({"session_id":"session-a"});

        cache
            .save_statusline_observation_with_api_generation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![five_hour(22.0, 2_000)], 100)
                    .session_local(),
                &payload,
                Some("generation-a"),
            )
            .unwrap();
        cache
            .save_statusline_observation_with_api_generation(
                Provider::Claude,
                ProviderSnapshot::new(Provider::Claude, vec![], 300).session_local(),
                &payload,
                Some("generation-b"),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            window_in(
                &saved.windows_for_session(Some("session-a")),
                WindowKind::FiveHour
            )
            .unwrap()
            .used_percent,
            22.0
        );
        assert_eq!(
            saved
                .quota_observation_for_session(Some("session-a"), WindowKind::FiveHour)
                .unwrap()
                .observed_at_unix,
            Some(100),
            "a payload with no quota must not make the old percentage fresh"
        );
    }

    #[test]
    fn statusline_refresh_preserves_previous_cache_diagnostics_when_current_usage_is_missing() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let context = ContextUsage::new(23.5).unwrap().with_cache(Some(
            CacheUsage::from_token_counts(10, 90, 0)
                .unwrap()
                .with_ttl_estimate(300, 1_000),
        ));
        cache
            .save(&snapshot().with_context(Some(context.clone())))
            .unwrap();

        let latest = snapshot().with_context(Some(ContextUsage::new(24.0).unwrap()));
        cache.save_preserving_context(latest).unwrap();
        let saved_context = cache
            .load(Provider::Grok)
            .unwrap()
            .unwrap()
            .context
            .unwrap();
        assert_eq!(saved_context.used_percent, 24.0);
        assert_eq!(saved_context.cache, context.cache);
    }

    #[test]
    fn statusline_refresh_records_context_for_the_current_session() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let current = snapshot().with_context(Some(ContextUsage::new(12.0).unwrap()));
        cache
            .save_preserving_context_for_session(current, Some("session-1"))
            .unwrap();
        let saved = cache.load(Provider::Grok).unwrap().unwrap();
        assert_eq!(
            saved
                .context_for_session(Some("session-1"))
                .map(|context| context.used_percent),
            Some(12.0)
        );
        assert!(saved.session_contexts.contains_key("session-1"));
    }

    #[test]
    fn statusline_refresh_preserves_model_for_the_same_session() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let previous = snapshot()
            .with_model(Some("Sonnet".to_string()))
            .with_context(Some(
                ContextUsage::new(10.0).unwrap().with_cache(Some(
                    CacheUsage::from_token_counts(1, 1, 0)
                        .unwrap()
                        .with_session_totals(None, "session-1", 0),
                )),
            ));
        cache.save(&previous).unwrap();

        let current = snapshot().with_context(Some(ContextUsage::new(12.0).unwrap()));
        cache
            .save_preserving_context_for_session(current, Some("session-1"))
            .unwrap();
        let saved = cache.load(Provider::Grok).unwrap().unwrap();
        assert_eq!(saved.session_models["session-1"], "Sonnet");
    }

    #[test]
    fn direct_provider_refresh_preserves_missing_local_session_diagnostics() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut previous = snapshot().with_account_id(Some("account-1".to_string()));
        previous.model = Some("grok-4.6".to_string());
        previous
            .session_models
            .insert("session-1".to_string(), "grok-4.6".to_string());
        previous
            .session_contexts
            .insert("session-1".to_string(), ContextUsage::new(24.0).unwrap());
        cache.save(&previous).unwrap();

        let latest = snapshot().with_account_id(Some("account-1".to_string()));
        cache.save_preserving_diagnostics(latest).unwrap();
        let saved = cache.load(Provider::Grok).unwrap().unwrap();
        assert_eq!(saved.model.as_deref(), Some("grok-4.6"));
        assert_eq!(saved.session_models["session-1"], "grok-4.6");
        assert!(saved.session_contexts.contains_key("session-1"));
    }

    #[test]
    fn direct_provider_refresh_does_not_leak_global_context_to_a_new_session() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let previous = snapshot().with_context(Some(
            ContextUsage::new(24.0).unwrap().with_cache(Some(
                CacheUsage::from_token_counts(10, 90, 0)
                    .unwrap()
                    .with_session_totals(None, "old-session", 0),
            )),
        ));
        cache.save(&previous).unwrap();

        let mut latest = snapshot();
        cache
            .save_preserving_diagnostics_for_sessions(
                &mut latest,
                &["new-session".to_string()],
                None,
            )
            .unwrap();
        let saved = cache.load(Provider::Grok).unwrap().unwrap();
        assert!(saved.context_for_session(Some("new-session")).is_none());
    }

    /// A Herdr agent event names one pane, so Grok's fetch enriches only that
    /// session. The panes it did not look at must keep their context instead
    /// of losing it and being republished as a cleared token — every such
    /// write risks a visible repaint.
    #[test]
    fn a_single_pane_refresh_keeps_the_other_panes_diagnostics() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut previous = snapshot();
        for session_id in ["pane-a", "pane-b"] {
            previous
                .session_contexts
                .insert(session_id.to_string(), ContextUsage::new(42.0).unwrap());
            previous
                .session_models
                .insert(session_id.to_string(), "grok-4.6".to_string());
        }
        cache.save(&previous).unwrap();

        let mut latest = snapshot();
        latest
            .session_contexts
            .insert("pane-a".to_string(), ContextUsage::new(51.0).unwrap());
        cache
            .save_preserving_diagnostics_for_sessions(&mut latest, &["pane-a".to_string()], None)
            .unwrap();

        let saved = cache.load(Provider::Grok).unwrap().unwrap();
        assert_eq!(
            saved
                .context_for_session(Some("pane-a"))
                .map(|context| context.used_percent),
            Some(51.0),
            "the refreshed session must take the new value"
        );
        assert_eq!(
            saved
                .context_for_session(Some("pane-b"))
                .map(|context| context.used_percent),
            Some(42.0),
            "an untouched session must keep its last known context"
        );
        assert_eq!(saved.session_models["pane-b"], "grok-4.6");
    }

    #[test]
    fn direct_provider_diagnostics_remain_bounded() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let mut previous = snapshot();
        for index in 0..(MAX_STATUSLINE_SESSIONS + 8) {
            let session_id = format!("session-{index}");
            previous
                .session_models
                .insert(session_id.clone(), format!("model-{index}"));
            previous
                .session_contexts
                .insert(session_id, ContextUsage::new((index % 100) as f64).unwrap());
        }
        cache.save(&previous).unwrap();

        cache.save_preserving_diagnostics(snapshot()).unwrap();
        let saved = cache.load(Provider::Grok).unwrap().unwrap();
        assert_eq!(saved.session_models.len(), MAX_STATUSLINE_SESSIONS);
        assert_eq!(saved.session_contexts.len(), MAX_STATUSLINE_SESSIONS);
    }

    fn codex_windows(five_hour: Option<f64>, weekly: f64, fetched_at: u64) -> ProviderSnapshot {
        let mut windows = Vec::new();
        if let Some(used) = five_hour {
            windows.push(
                UsageWindow::new(
                    WindowKind::FiveHour,
                    used,
                    Some(ResetAt::from_unix_seconds(2_000)),
                )
                .unwrap(),
            );
        }
        windows.push(
            UsageWindow::new(
                WindowKind::Weekly,
                weekly,
                Some(ResetAt::from_unix_seconds(10_000)),
            )
            .unwrap(),
        );
        ProviderSnapshot::new(Provider::Codex, windows, fetched_at)
    }

    #[test]
    fn direct_provider_refresh_does_not_restore_five_hour_window_after_account_switch() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(
                &codex_windows(Some(80.0), 31.0, 1_000)
                    .with_account_id(Some("account-a".to_string())),
            )
            .unwrap();

        let mut latest =
            codex_windows(None, 12.0, 1_100).with_account_id(Some("account-b".to_string()));
        cache
            .save_preserving_diagnostics_for_sessions(&mut latest, &[], None)
            .unwrap();
        let saved = cache.load(Provider::Codex).unwrap().unwrap();
        assert!(saved.window(WindowKind::FiveHour).is_none());
        assert_eq!(saved.window(WindowKind::Weekly).unwrap().used_percent, 12.0);
    }

    #[test]
    fn unstamped_refresh_does_not_restore_five_hour_window_after_newer_credentials() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache.save(&codex_windows(Some(80.0), 31.0, 1_000)).unwrap();

        let mut latest = codex_windows(None, 12.0, 1_100);
        cache
            .save_preserving_diagnostics_for_sessions(&mut latest, &[], Some(1_050))
            .unwrap();
        let saved = cache.load(Provider::Codex).unwrap().unwrap();
        assert!(saved.window(WindowKind::FiveHour).is_none());
        assert_eq!(saved.window(WindowKind::Weekly).unwrap().used_percent, 12.0);
    }

    #[test]
    fn a_fresh_api_read_removes_legacy_unattributed_windows() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache
            .save(
                &codex_windows(Some(22.0), 65.0, 1_000)
                    .with_account_id(Some("account-a".to_string())),
            )
            .unwrap();

        let mut latest =
            codex_windows(None, 66.0, 1_100).with_account_id(Some("account-a".to_string()));
        cache
            .save_preserving_diagnostics_for_sessions(&mut latest, &[], Some(900))
            .unwrap();
        let saved = cache.load(Provider::Codex).unwrap().unwrap();
        assert!(saved.window(WindowKind::FiveHour).is_none());
        assert_eq!(saved.window(WindowKind::Weekly).unwrap().used_percent, 66.0);
    }

    #[test]
    fn statusline_refresh_preserves_session_totals_only_for_the_same_session() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let previous_cache = CacheUsage::from_token_counts(10, 90, 0)
            .unwrap()
            .with_ttl_estimate(300, 1_000)
            .with_session_totals(
                crate::model::CacheTotals::from_token_counts(10, 90, 0),
                "session-1",
                512,
            );
        cache
            .save(
                &snapshot().with_context(Some(
                    ContextUsage::new(23.5)
                        .unwrap()
                        .with_cache(Some(previous_cache.clone())),
                )),
            )
            .unwrap();

        let same_session = snapshot().with_context(Some(
            ContextUsage::new(24.0).unwrap().with_cache(Some(
                CacheUsage::from_token_counts(1, 2, 3)
                    .unwrap()
                    .with_session_totals(None, "session-1", 0),
            )),
        ));
        cache
            .save_preserving_context_for_session(same_session, Some("session-1"))
            .unwrap();
        let saved = cache.load(Provider::Grok).unwrap().unwrap();
        let saved_cache = saved.context.unwrap().cache.unwrap();
        assert_eq!(saved_cache.session_totals, previous_cache.session_totals);
        assert_eq!(saved_cache.transcript_offset, 512);
        assert_eq!(saved_cache.ttl_seconds, Some(300));

        let new_session = snapshot().with_context(Some(
            ContextUsage::new(25.0).unwrap().with_cache(Some(
                CacheUsage::from_token_counts(1, 2, 3)
                    .unwrap()
                    .with_session_totals(None, "session-2", 0),
            )),
        ));
        cache
            .save_preserving_context_for_session(new_session, Some("session-2"))
            .unwrap();
        let saved_cache = cache
            .load(Provider::Grok)
            .unwrap()
            .unwrap()
            .context
            .unwrap()
            .cache
            .unwrap();
        assert!(saved_cache.session_totals.is_none());
        assert!(saved_cache.ttl_seconds.is_none());
    }

    #[test]
    fn statusline_new_session_does_not_inherit_previous_cache_diagnostics() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let previous = ProviderSnapshot::new(Provider::Claude, vec![], 1).with_context(Some(
            ContextUsage::new(23.5).unwrap().with_cache(Some(
                CacheUsage::from_token_counts(10, 90, 0)
                    .unwrap()
                    .with_session_totals(
                        crate::model::CacheTotals::from_token_counts(10, 90, 0),
                        "session-1",
                        512,
                    ),
            )),
        ));
        cache
            .save_statusline_observation(
                Provider::Claude,
                previous,
                &json!({"session_id": "session-1"}),
            )
            .unwrap();

        let latest = ProviderSnapshot::new(Provider::Claude, vec![], 2)
            .with_context(Some(ContextUsage::new(0.0).unwrap()));
        cache
            .save_statusline_observation(
                Provider::Claude,
                latest,
                &json!({"session_id": "session-2"}),
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert!(saved
            .context_for_session(Some("session-2"))
            .unwrap()
            .cache
            .is_none());
        assert!(saved.session_contexts.contains_key("session-2"));
    }

    #[test]
    fn statusline_session_diagnostics_remain_bounded() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        for index in 0..(MAX_STATUSLINE_SESSIONS + 8) {
            let session_id = format!("session-{index}");
            cache
                .save_statusline_observation(
                    Provider::Claude,
                    ProviderSnapshot::new(Provider::Claude, vec![], index as u64)
                        .with_model(Some(format!("model-{index}")))
                        .with_context(Some(ContextUsage::new(0.0).unwrap())),
                    &json!({"session_id": session_id}),
                )
                .unwrap();
        }

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(saved.session_models.len(), MAX_STATUSLINE_SESSIONS);
        assert_eq!(saved.session_contexts.len(), MAX_STATUSLINE_SESSIONS);
        assert_eq!(saved.session_windows.len(), MAX_STATUSLINE_SESSIONS);
        assert!(saved
            .session_models
            .contains_key(&format!("session-{}", MAX_STATUSLINE_SESSIONS + 7)));
    }

    #[test]
    fn unreferenced_quota_scope_windows_are_pruned_with_sessions() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        for index in 0..(MAX_STATUSLINE_SESSIONS + 8) {
            let session_id = format!("session-{index}");
            let scope = format!("scope-{index}");
            cache
                .save_statusline_observation_with_quota_scope(
                    Provider::Claude,
                    ProviderSnapshot::new(
                        Provider::Claude,
                        vec![UsageWindow::new(WindowKind::Weekly, 1.0, None).unwrap()],
                        index as u64,
                    )
                    .with_model(Some(format!("model-{index}")))
                    .with_context(Some(ContextUsage::new(0.0).unwrap())),
                    &json!({"session_id": session_id}),
                    Some(&scope),
                )
                .unwrap();
        }

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(saved.session_quota_scopes.len(), MAX_STATUSLINE_SESSIONS);
        assert_eq!(saved.quota_scope_windows.len(), MAX_STATUSLINE_SESSIONS);
        assert!(saved
            .session_quota_scopes
            .values()
            .all(|scope| saved.quota_scope_windows.contains_key(scope)));
    }

    #[test]
    fn missing_cache_is_not_an_error() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        assert_eq!(cache.load(Provider::Claude).unwrap(), None);
    }

    #[test]
    fn statusline_refresh_preserves_an_omitted_five_hour_window() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let previous = ProviderSnapshot::new(
            Provider::Claude,
            vec![
                UsageWindow::new(
                    WindowKind::FiveHour,
                    22.0,
                    Some(ResetAt::from_unix_seconds(2_000)),
                )
                .unwrap(),
                UsageWindow::new(
                    WindowKind::Weekly,
                    65.0,
                    Some(ResetAt::from_unix_seconds(10_000)),
                )
                .unwrap(),
            ],
            1_000,
        );
        cache.save(&previous).unwrap();

        let current = ProviderSnapshot::new(
            Provider::Claude,
            vec![UsageWindow::new(
                WindowKind::Weekly,
                66.0,
                Some(ResetAt::from_unix_seconds(10_000)),
            )
            .unwrap()],
            1_100,
        );
        cache
            .save_preserving_context_for_session(current, Some("session-1"))
            .unwrap();
        let saved = cache.load(Provider::Claude).unwrap().unwrap();
        assert_eq!(
            saved.window(WindowKind::FiveHour).unwrap().used_percent,
            22.0
        );
        assert_eq!(saved.window(WindowKind::Weekly).unwrap().used_percent, 66.0);
        assert_eq!(
            saved
                .windows_for_session(Some("session-1"))
                .iter()
                .find(|window| window.kind == WindowKind::FiveHour)
                .unwrap()
                .used_percent,
            22.0
        );
    }

    /// A session-local (`session_quota_only`) statusLine observation is the
    /// Claude path: a tick without `five_hour` must not strip the window from
    /// the session's stored quota, or the 5h row disappears.
    #[test]
    fn session_local_statusline_observation_preserves_an_omitted_five_hour_window() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let payload = json!({"session_id": "session-1"});
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![
                        UsageWindow::new(
                            WindowKind::FiveHour,
                            13.0,
                            Some(ResetAt::from_unix_seconds(2_000)),
                        )
                        .unwrap(),
                        UsageWindow::new(
                            WindowKind::Weekly,
                            20.0,
                            Some(ResetAt::from_unix_seconds(10_000)),
                        )
                        .unwrap(),
                    ],
                    1_000,
                )
                .session_local(),
                &payload,
            )
            .unwrap();

        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::Weekly,
                        20.0,
                        Some(ResetAt::from_unix_seconds(10_000)),
                    )
                    .unwrap()],
                    1_100,
                )
                .session_local(),
                &payload,
            )
            .unwrap();

        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert_eq!(
            window_in(&saved.windows, WindowKind::FiveHour)
                .unwrap()
                .used_percent,
            13.0
        );
        assert_eq!(
            window_in(
                &saved.windows_for_session(Some("session-1")),
                WindowKind::FiveHour
            )
            .unwrap()
            .used_percent,
            13.0
        );

        // The restore is bounded by the window's own reset: once the 5h period
        // has elapsed the stale reading is dropped rather than carried forward.
        cache
            .save_statusline_observation(
                Provider::Claude,
                ProviderSnapshot::new(
                    Provider::Claude,
                    vec![UsageWindow::new(
                        WindowKind::Weekly,
                        20.0,
                        Some(ResetAt::from_unix_seconds(10_000)),
                    )
                    .unwrap()],
                    2_500,
                )
                .session_local(),
                &payload,
            )
            .unwrap();
        let saved = cache
            .load_statusline_observation(Provider::Claude)
            .unwrap()
            .unwrap()
            .snapshot;
        assert!(window_in(&saved.windows, WindowKind::FiveHour).is_none());
    }

    #[test]
    fn refresh_marker_debounces_only_within_interval() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        cache.mark_refresh(Provider::Codex, 100).unwrap();
        assert!(cache.should_debounce(Provider::Codex, 120, 60).unwrap());
        assert!(!cache.should_debounce(Provider::Codex, 161, 60).unwrap());
    }

    #[test]
    fn named_turn_lock_is_non_blocking_and_exclusive() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let first = cache.try_lock_named("codex.turn.lock").unwrap();
        assert!(first.is_some());
        let second = cache.try_lock_named("codex.turn.lock").unwrap();
        assert!(second.is_none());
        drop(first);
        assert!(cache.try_lock_named("codex.turn.lock").unwrap().is_some());
    }

    #[test]
    fn provider_refresh_lease_is_non_blocking_and_scoped_to_one_provider() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let first = cache.try_lock_provider_refresh(Provider::Claude).unwrap();
        assert!(first.is_some());
        assert!(cache
            .try_lock_provider_refresh(Provider::Claude)
            .unwrap()
            .is_none());
        assert!(cache
            .try_lock_provider_refresh(Provider::Agy)
            .unwrap()
            .is_some());
    }

    #[test]
    fn watcher_stop_marker_is_reversible_for_reinstall() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        let started_millis = CacheStore::now_millis();
        cache.stop_turn_watchers().unwrap();
        assert!(cache.turn_watchers_stopped_after(started_millis).unwrap());
        cache.clear_turn_watcher_stop().unwrap();
        assert!(!cache.turn_watchers_stopped_after(started_millis).unwrap());
    }

    #[test]
    fn watch_interval_defaults_and_persists_a_safe_custom_value() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        assert_eq!(
            cache.watch_interval_seconds(),
            DEFAULT_WATCH_INTERVAL_SECONDS
        );
        cache.set_watch_interval_seconds(300).unwrap();
        assert_eq!(cache.watch_interval_seconds(), 300);
        cache.clear_watch_interval().unwrap();
        assert_eq!(
            cache.watch_interval_seconds(),
            DEFAULT_WATCH_INTERVAL_SECONDS
        );
    }

    #[test]
    fn watch_interval_rejects_values_that_are_too_short_or_long() {
        assert!(
            CacheStore::validate_watch_interval_seconds(MIN_WATCH_INTERVAL_SECONDS - 1).is_err()
        );
        assert!(
            CacheStore::validate_watch_interval_seconds(MAX_WATCH_INTERVAL_SECONDS + 1).is_err()
        );
        assert!(CacheStore::validate_watch_interval_seconds(MIN_WATCH_INTERVAL_SECONDS).is_ok());
        assert!(CacheStore::validate_watch_interval_seconds(MAX_WATCH_INTERVAL_SECONDS).is_ok());
    }

    #[test]
    fn an_unset_sidebar_layout_file_round_trips_through_stacked() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        assert_eq!(cache.sidebar_layout(), None);
        cache
            .set_sidebar_layout(crate::cli::SidebarLayout::Stacked)
            .unwrap();
        assert_eq!(
            cache.sidebar_layout(),
            Some(crate::cli::SidebarLayout::Stacked)
        );
        cache.clear_sidebar_layout().unwrap();
        assert_eq!(cache.sidebar_layout(), None);
    }

    #[test]
    fn sidebar_pacing_round_trips_and_defaults_when_absent() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        assert_eq!(cache.sidebar_pacing(), None);
        cache.set_sidebar_pacing(SidebarPacing::On).unwrap();
        assert_eq!(cache.sidebar_pacing(), Some(SidebarPacing::On));
        cache.clear_sidebar_pacing().unwrap();
        assert_eq!(cache.sidebar_pacing(), None);
    }

    #[test]
    fn row_gap_persists_flush_and_separated() {
        let directory = tempdir().unwrap();
        let cache = CacheStore::new(directory.path());
        assert_eq!(cache.row_gap(), None);
        cache.set_row_gap(SidebarRowGap::FLUSH).unwrap();
        assert_eq!(cache.row_gap(), Some(SidebarRowGap::FLUSH));
        cache.clear_row_gap().unwrap();
        assert_eq!(cache.row_gap(), None);
    }
}
