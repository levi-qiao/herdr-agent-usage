use crate::model::{Harness, Provider};
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "herdr-agent-usage",
    version,
    about = "Show AI agent subscription quota in Herdr"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Fetch each selected provider's quota and publish it to its Herdr panes.
    ///
    /// Never reads pane output. OpenCode Go is not selectable here: it is
    /// fetched only for a pane that resolved to that subscription.
    Refresh {
        /// Providers to refresh.
        #[arg(long, default_value = "all")]
        provider: ProviderSelection,
        /// Bypass the once-per-minute debounce and fetch now.
        #[arg(long)]
        force: bool,
        /// Print the per-provider outcome as JSON.
        #[arg(long)]
        json: bool,
        /// Approve macOS Keychain access for Muse or Cursor interactively
        /// (one-time).
        ///
        /// Without a recorded approval, background reads skip the keychain
        /// silently instead of prompting. Run once in a terminal and click
        /// Always Allow (not Allow) on the macOS prompt; afterwards all
        /// refreshes work unattended. Cursor Agent CLI stores its login in
        /// Keychain on macOS (`cursor-agent login`); Muse does the same for
        /// `storage: "keychain"` logins.
        #[arg(long)]
        keychain_approve: bool,
    },
    /// Keep selected working providers' quotas fresh with one global poller.
    /// This is started automatically by the Herdr status event hook.
    Watch {
        /// Providers to keep fresh while their agents are working.
        #[arg(long, default_value = "all")]
        provider: ProviderSelection,
        /// Override the configured poll interval for this run.
        #[arg(long)]
        interval_seconds: Option<u64>,
        /// Internal: the event already refreshed its named pane.
        #[arg(long, hide = true)]
        defer: bool,
    },
    /// Herdr startup hook: restore plugin-owned Herdr state, then refresh.
    ///
    /// Herdr's Agent view is dropped when the server exits, and startup hooks
    /// run again after a restart or a live handoff, so this is where a
    /// configured agent order is put back. Invoked by the plugin's startup
    /// hook; a manual `refresh` is still the way to just fetch quota.
    Startup {
        /// Providers to refresh once the restored state is in place.
        #[arg(long, default_value = "all")]
        provider: ProviderSelection,
    },
    /// Handle one Herdr agent event. Invoked by the plugin's event hooks.
    Event,
    /// Handle a Herdr pane-focus event. Invoked by the plugin's focus hook.
    Focus,
    Layout,
    /// Render the quota dashboard shown in the Herdr popup pane.
    Dashboard,
    /// Install, inspect, or remove this plugin's sidebar rows and collectors.
    ///
    /// With no flag this only reports what would change. Use `--agent` to work
    /// on some agents and leave the rest untouched.
    Configure {
        /// Report what would change without writing anything. This is the
        /// default when no other flag is given.
        #[arg(long, conflicts_with_all = ["apply", "uninstall"])]
        check: bool,
        /// Write the sidebar rows and install the selected agents' collectors.
        /// Safe to re-run; it repairs an existing installation in place.
        #[arg(long, conflicts_with_all = ["check", "uninstall"])]
        apply: bool,
        /// Remove what this plugin installed, restoring the previous
        /// configuration. Without `--agent` this removes everything.
        #[arg(long, conflicts_with_all = ["check", "apply"])]
        uninstall: bool,
        /// Agents to configure: all, claude, codex, grok, agy, opencode, pi,
        /// omp, devin, muse, cursor, kilo, mimo, deepseek. Repeat or comma-separate to pick several. Defaults to
        /// every supported agent (or $HERDR_AGENT_QUOTA_AGENTS when set), so
        /// `--uninstall` alone still removes everything this plugin installed.
        #[arg(long, value_delimiter = ',')]
        agent: Vec<AgentSelection>,
        /// Persist the active-turn poll interval while applying configuration.
        #[arg(long, requires = "apply")]
        watch_interval_seconds: Option<u64>,
        /// Sidebar row layout: gauges (default) adds a meter beside each
        /// quota number; packed joins related tokens on one row; stacked
        /// puts provider, model, cache, TTL, context, 5h, and 7d on their
        /// own rows. Herdr plugin actions run a fixed command line, so
        /// install.sh passes this through $HERDR_AGENT_QUOTA_SIDEBAR_LAYOUT.
        #[arg(long, value_enum)]
        sidebar_layout: Option<SidebarLayout>,
        /// Replace the topic line with the pane's scrolling terminal title.
        /// Off keeps the extracted topic. On by default.
        #[arg(long, value_enum)]
        pane_titles: Option<PaneTitles>,
        /// Whether quota percentages read as remaining (default) or used.
        /// Herdr plugin actions run a fixed command line, so install.sh
        /// passes this through $HERDR_AGENT_QUOTA_PERCENT.
        #[arg(long, value_enum)]
        quota_percent: Option<PercentStyle>,
        /// Show 5h/7d windows as a signed pace delta plus time remaining.
        /// `off` (default) keeps the configured quota percentage and gauges.
        #[arg(long, value_enum)]
        sidebar_pacing: Option<SidebarPacing>,
        /// Append Claude's quota spending pace to the user's statusLine output.
        /// On by default to preserve existing output; quota observations are still collected either way.
        #[arg(long, value_enum)]
        statusline_pace: Option<StatuslinePace>,
        /// Quota fields the sidebar shows: all (default), none, or a
        /// comma-separated list of provider, topic, model, cache, ttl,
        /// context, 5h, 7d. The error token is always shown.
        #[arg(long, value_parser = parse_field_set)]
        fields: Option<FieldSet>,
        /// Deprecated compatibility setting. Identity text now follows the
        /// sidebar theme; status colour lives on the brand icon.
        #[arg(long, value_enum)]
        brand_colors: Option<BrandColors>,
        /// Blank rows between agent panes. `1` (default) separates them;
        /// `0` packs them flush. Herdr only accepts whole rows. install.sh
        /// writes this to the plugin config directory because plugin actions
        /// run a fixed command line.
        #[arg(long, value_parser = parse_row_gap)]
        row_gap: Option<SidebarRowGap>,
        /// How Herdr's Agent panel is ordered: default (Herdr's own policy),
        /// quota (least quota left first), or tabs (tab order, tabs sharing an
        /// account kept together). `quota` and `tabs` install a Herdr agent
        /// view owned by this plugin and replace the user's panel sort until
        /// it is set back to default.
        #[arg(long, value_enum)]
        agent_order: Option<AgentOrder>,
        /// Notify once when a provider's remaining quota falls to this
        /// percentage or below. `off` (default) never notifies.
        #[arg(long, value_parser = parse_low_quota_alert)]
        low_quota_alert: Option<LowQuotaAlert>,
        /// Deduplicate identical account quota bars per Space (default) or
        /// globally across all Spaces.
        #[arg(long, value_enum)]
        quota_dedup: Option<QuotaDedup>,
    },
    /// Render the settings pane shown in the Herdr popup pane.
    Settings,
    /// Switch the Agent panel between the quota and tabs orders, then
    /// republish the rows. From `default` it switches to quota.
    ToggleOrder,
    /// Claude statusLine hook. Claude Code invokes this; not for manual use.
    ClaudeStatusline,
    /// Agy statusLine hook. Antigravity invokes this; not for manual use.
    AgyStatusline,
    /// Cursor CLI afterAgentResponse/stop/preCompact hook. Cursor invokes this;
    /// not for manual use.
    CursorHooks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ProviderSelection {
    All,
    Codex,
    Grok,
    Claude,
    Agy,
    Devin,
    Muse,
    Cursor,
}

impl ProviderSelection {
    pub fn providers(self) -> Vec<Provider> {
        match self {
            Self::All => Provider::ALL.to_vec(),
            Self::Codex => vec![Provider::Codex],
            Self::Grok => vec![Provider::Grok],
            Self::Claude => vec![Provider::Claude],
            Self::Agy => vec![Provider::Agy],
            Self::Devin => vec![Provider::Devin],
            Self::Muse => vec![Provider::Muse],
            Self::Cursor => vec![Provider::Cursor],
        }
    }
}

/// Agents `configure` knows how to install and remove.
///
/// Only agents this plugin actually writes something for are listed; a harness
/// with no configuration of its own would silently do nothing here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AgentSelection {
    All,
    Claude,
    Codex,
    Grok,
    Agy,
    Opencode,
    Pi,
    Omp,
    Devin,
    Muse,
    Cursor,
    Kilo,
    Mimo,
    Deepseek,
}

/// How quota tokens are arranged in Herdr's agent sidebar.
///
/// Gauges is the default: one field per row with a meter beside each quota
/// number. Packed is the historical compact layout (cache beside TTL, 5h
/// beside 7d). Stacked is the same rows as gauges without the meters, so a
/// sidebar too narrow for a bar still has a readable layout. Empty tokens
/// collapse in every layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum SidebarLayout {
    /// One field per row, with a meter beside each quota percentage.
    #[default]
    Gauges,
    /// Join related tokens on one row (`cache · ttl`, `5h · 7d`).
    Packed,
    /// One field per row (provider, model, cache, TTL, context, 5h, 7d).
    Stacked,
}

/// Whether managed sidebar rows show each pane's terminal title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum PaneTitles {
    #[default]
    On,
    Off,
}

impl PaneTitles {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_PANE_TITLES";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "on" | "true" => Some(Self::On),
            "off" | "false" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        value.or_else(|| {
            std::env::var(Self::ENV)
                .ok()
                .as_deref()
                .and_then(Self::parse)
        })
    }
}

/// Whether identical account quota bars are collapsed per Space or globally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum QuotaDedup {
    /// Show an account's quota bars once per Space (default).
    #[default]
    Space,
    /// Show an account's quota bars once across all Spaces.
    Global,
}

impl QuotaDedup {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_QUOTA_DEDUP";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Space => "space",
            Self::Global => "global",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "space" => Some(Self::Space),
            "global" => Some(Self::Global),
            _ => None,
        }
    }

    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        value.or_else(|| {
            std::env::var(Self::ENV)
                .ok()
                .as_deref()
                .and_then(Self::parse)
        })
    }
}

/// A quota field the sidebar can be told to leave out.
///
/// Provider is the identity of the row, so leaving it out costs the row its
/// name; it is a real choice (a sidebar of numbers alone is a choice someone
/// can make) and not a safe default, which is why it starts on. `$quota_error`
/// is not here: it is how the plugin reports that it could not speak for a pane
/// at all, and hiding it would hide the failure, not the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarField {
    Provider,
    Topic,
    Model,
    Cache,
    Ttl,
    Context,
    FiveHour,
    Week,
    Month,
}

impl SidebarField {
    pub const ALL: [Self; 9] = [
        Self::Provider,
        Self::Topic,
        Self::Model,
        Self::Cache,
        Self::Ttl,
        Self::Context,
        Self::FiveHour,
        Self::Week,
        Self::Month,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Topic => "topic",
            Self::Model => "model",
            Self::Cache => "cache",
            Self::Ttl => "ttl",
            Self::Context => "context",
            Self::FiveHour => "5h",
            Self::Week => "7d",
            Self::Month => "30d",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|field| field.name() == name)
            .or(match name.as_str() {
                "week" => Some(Self::Week),
                "5h_limit" | "five_hour" => Some(Self::FiveHour),
                "month" | "monthly" => Some(Self::Month),
                _ => None,
            })
    }

    fn bit(self) -> u16 {
        1 << Self::ALL
            .iter()
            .position(|field| *field == self)
            .unwrap_or(0)
    }
}

/// Which quota fields the sidebar shows.
///
/// Default is provider, topic, model, context, 5h, 7d, and 30d. Cache and TTL
/// stay off until the user turns them on — most installs care about quota and
/// context first, and those two rows add noise on a gauges layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSet(u16);

impl FieldSet {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_FIELDS";

    /// The token `as_list` puts in front of a selection that leaves the
    /// provider out while keeping every other field.
    ///
    /// That selection is otherwise written as the list a pre-`provider` build
    /// stored for "everything on", which `parse` has to go on reading as
    /// `all()`. The marker keeps the two apart without a version stamp.
    const NO_PROVIDER: &'static str = "no-provider";
    /// Marker for "everything except 30d". That selection is otherwise the
    /// list a pre-`30d` build stored for "everything on".
    const NO_MONTH: &'static str = "no-30d";

    pub fn all() -> Self {
        Self(
            SidebarField::ALL
                .iter()
                .fold(0, |bits, field| bits | field.bit()),
        )
    }

    /// The field list a build without a provider field wrote for "everything
    /// on". Those builds drew the provider name regardless of the list, so the
    /// list only ever named the other seven fields.
    fn legacy_pre_provider_full() -> Self {
        Self(
            [
                SidebarField::Topic,
                SidebarField::Model,
                SidebarField::Cache,
                SidebarField::Ttl,
                SidebarField::Context,
                SidebarField::FiveHour,
                SidebarField::Week,
            ]
            .into_iter()
            .fold(0, |bits, field| bits | field.bit()),
        )
    }

    /// The field list a build without a 30d field wrote for "everything on".
    fn legacy_full() -> Self {
        Self(Self::legacy_pre_provider_full().0 | SidebarField::Provider.bit())
    }

    pub fn contains(self, field: SidebarField) -> bool {
        self.0 & field.bit() != 0
    }

    pub fn toggled(self, field: SidebarField) -> Self {
        Self(self.0 ^ field.bit())
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// A comma-separated list of the fields that are on, in `ALL` order.
    ///
    /// The empty selection is written as `none` rather than an empty string,
    /// which every preference reader treats as "not set". A selection that
    /// hides the provider and keeps the rest is written with `no-provider` in
    /// front, because its bare list is the one `parse` reads as `all()`.
    pub fn as_list(self) -> String {
        if self.is_empty() {
            return "none".to_string();
        }
        let names = SidebarField::ALL
            .into_iter()
            .filter(|field| self.contains(*field))
            .map(SidebarField::name)
            .collect::<Vec<_>>()
            .join(",");
        let mut markers = Vec::new();
        if !self.contains(SidebarField::Provider)
            && (self == Self::all().toggled(SidebarField::Provider)
                || self
                    == Self::all()
                        .toggled(SidebarField::Provider)
                        .toggled(SidebarField::Month))
        {
            markers.push(Self::NO_PROVIDER);
        }
        if !self.contains(SidebarField::Month)
            && (self == Self::all().toggled(SidebarField::Month)
                || self
                    == Self::all()
                        .toggled(SidebarField::Provider)
                        .toggled(SidebarField::Month))
        {
            markers.push(Self::NO_MONTH);
        }
        if markers.is_empty() {
            names
        } else {
            format!("{},{names}", markers.join(","))
        }
    }

    /// `None` when nothing in the list is a field name, so an unparsable
    /// preference falls through to the next source rather than hiding
    /// everything.
    ///
    /// Lists that never name the provider predate the provider field, which a
    /// full selection meant all of, so the pre-`provider` full list is read as
    /// `all()`. Narrower lists mean exactly what they say: `fields=5h` is how
    /// the provider stays hidden. `no-provider` is `as_list`'s marker for the
    /// one selection that would otherwise be mistaken for the legacy list.
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.eq_ignore_ascii_case("all") {
            return Some(Self::all());
        }
        if raw.eq_ignore_ascii_case("none") {
            return Some(Self(0));
        }
        let mut bits = 0u16;
        let mut provider_named = false;
        let mut month_excluded = false;
        for token in raw.split(',').map(str::trim) {
            if token.eq_ignore_ascii_case(Self::NO_PROVIDER) {
                provider_named = true;
                continue;
            }
            if token.eq_ignore_ascii_case(Self::NO_MONTH) {
                month_excluded = true;
                continue;
            }
            let Some(field) = SidebarField::parse(token) else {
                continue;
            };
            provider_named |= field == SidebarField::Provider;
            bits |= field.bit();
        }
        let fields = Self(bits);
        if !provider_named && fields == Self::legacy_pre_provider_full() {
            return Some(Self::all());
        }
        if !month_excluded && fields == Self::legacy_full() {
            return Some(Self::all());
        }
        (bits != 0).then_some(fields)
    }

    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        if value.is_some() {
            return value;
        }
        std::env::var(Self::ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }
}

impl Default for FieldSet {
    fn default() -> Self {
        Self::all()
            .toggled(SidebarField::Cache)
            .toggled(SidebarField::Ttl)
    }
}

fn parse_field_set(value: &str) -> Result<FieldSet, String> {
    FieldSet::parse(value).ok_or_else(|| {
        format!(
            "fields must be all, none, or a comma-separated list of: {}",
            SidebarField::ALL
                .into_iter()
                .map(SidebarField::name)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// Legacy preference retained so older managed rows can be recognised and
/// removed during an upgrade or uninstall. It no longer changes new rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum BrandColors {
    #[default]
    On,
    Off,
}

impl BrandColors {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_BRAND_COLORS";

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "on" | "brand" | "true" => Some(Self::On),
            "off" | "plain" | "false" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        if value.is_some() {
            return value;
        }
        std::env::var(Self::ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }
}

/// Every option `configure` accepts, from any of its channels.
///
/// They travel together because they are resolved together: a flag wins, then
/// the environment, then the stored preference, then the last applied value.
/// Grouping them keeps that resolution in one place as options are added.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConfigureOptions {
    pub watch_interval_seconds: Option<u64>,
    pub sidebar_layout: Option<SidebarLayout>,
    pub pane_titles: Option<PaneTitles>,
    pub quota_percent: Option<PercentStyle>,
    pub sidebar_pacing: Option<SidebarPacing>,
    pub statusline_pace: Option<StatuslinePace>,
    pub row_gap: Option<SidebarRowGap>,
    pub fields: Option<FieldSet>,
    pub brand_colors: Option<BrandColors>,
    pub agent_order: Option<AgentOrder>,
    pub low_quota_alert: Option<LowQuotaAlert>,
    pub quota_dedup: Option<QuotaDedup>,
}

/// Whether recurring quota windows show quota or spending pace in the sidebar.
///
/// This affects only 5h/7d-style rows with enough reset information to compute
/// pace. Context and monthly rows keep their normal quota presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum SidebarPacing {
    /// Keep quota percentages and gauges.
    #[default]
    Off,
    /// Show `5h -6% 45 min` style pace text.
    On,
}

impl SidebarPacing {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_SIDEBAR_PACING";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
        }
    }

    pub fn is_on(self) -> bool {
        self == Self::On
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "quota" => Some(Self::Off),
            "on" | "true" | "pace" | "pacing" => Some(Self::On),
            _ => None,
        }
    }

    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        if value.is_some() {
            return value;
        }
        std::env::var(Self::ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }
}

/// Whether the Claude statusLine wrapper appends its quota pace segment.
///
/// Observation collection is independent of this switch: `off` changes only
/// the wrapper's stdout so custom statusLine scripts retain full layout control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum StatuslinePace {
    Off,
    #[default]
    On,
}

impl StatuslinePace {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_STATUSLINE_PACE";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
        }
    }

    pub fn is_on(self) -> bool {
        self == Self::On
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "off" | "false" => Some(Self::Off),
            "on" | "true" => Some(Self::On),
            _ => None,
        }
    }

    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        if value.is_some() {
            return value;
        }
        std::env::var(Self::ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }
}

/// Which side of a quota window a percentage reports.
///
/// The severity colour is always computed from the remaining quota, so a red
/// token means "little left" in both styles; only the number flips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum PercentStyle {
    /// `5h 42%` — how much of the window is still available.
    #[default]
    Remaining,
    /// `5h 58%` — how much of the window has been consumed.
    Used,
}

impl PercentStyle {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_PERCENT";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Remaining => "remaining",
            Self::Used => "used",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "remaining" | "left" => Some(Self::Remaining),
            "used" => Some(Self::Used),
            _ => None,
        }
    }

    /// The percentage this style shows for a window that is `used` percent
    /// consumed. Every window carries both numbers, so this is a choice of
    /// field, not a second calculation that could drift.
    pub fn percent_of(self, window: &crate::model::UsageWindow) -> f64 {
        match self {
            Self::Remaining => window.remaining_percent,
            Self::Used => window.used_percent,
        }
    }

    /// The word the dashboard puts after the number. The sidebar omits it:
    /// a narrow sidebar truncates, and the style is the user's own choice.
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Remaining => "left",
            Self::Used => "used",
        }
    }

    /// Flag wins; otherwise the installer environment; otherwise unset, and
    /// `configure` falls back to the stored preference.
    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        if value.is_some() {
            return value;
        }
        std::env::var(Self::ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }
}

/// Blank terminal rows between expanded agent sidebar entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidebarRowGap(u8);

impl SidebarRowGap {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_ROW_GAP";
    pub const FLUSH: Self = Self(0);
    pub const SEPARATED: Self = Self(1);

    pub fn as_u8(self) -> u8 {
        self.0
    }

    pub fn as_i64(self) -> i64 {
        i64::from(self.0)
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim() {
            "0" => Some(Self::FLUSH),
            "1" => Some(Self::SEPARATED),
            _ => None,
        }
    }

    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        if value.is_some() {
            return value;
        }
        std::env::var(Self::ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }
}

impl Default for SidebarRowGap {
    fn default() -> Self {
        Self::SEPARATED
    }
}

impl std::fmt::Display for SidebarRowGap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

fn parse_row_gap(value: &str) -> Result<SidebarRowGap, String> {
    SidebarRowGap::parse(value).ok_or_else(|| "row-gap must be 0 or 1".to_string())
}

/// How Herdr's Agent panel is ordered.
///
/// `quota` hands Herdr a declarative Agent view that keeps workspaces
/// contiguous (`workspace_order`) and ranks by this plugin's
/// `quota_headroom` token inside each space, so the agent closest to its
/// limit sits at the top of its group. Herdr keeps exactly one such view,
/// and an active one replaces the user's own `ui.agent_panel_sort` policy
/// until it is cleared.
///
/// Default is `quota`: Space grouping is what most installs want with the
/// `$quota_group` headers, and ranking by headroom is a free extra on top.
/// `tabs` keeps Herdr's tab order but pulls the tabs that share one account
/// up to the first of them, so a shared row never splits. Choose `default`
/// to hand the panel back to Herdr's own policy (also Space-grouped unless
/// the user set `priority`); there a shared row spans only adjacent tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum AgentOrder {
    /// Leave Herdr's own ordering alone.
    Default,
    /// By space, then least quota left first.
    #[default]
    Quota,
    /// By space in tab order, tabs that share an account kept together.
    Tabs,
}

impl AgentOrder {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_AGENT_ORDER";
    /// The order the settings pane steps through.
    pub const CHOICES: [Self; 3] = [Self::Default, Self::Quota, Self::Tabs];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Quota => "quota",
            Self::Tabs => "tabs",
        }
    }

    /// Herdr's label for this plugin's view, shown where it names the active
    /// sort. `default` installs no view, so it has none.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Quota => Some("Quota by space"),
            Self::Tabs => Some("Grouped by tab"),
        }
    }

    /// Whether this order is an Agent view this plugin installs and owns.
    pub fn owns_view(self) -> bool {
        self != Self::Default
    }

    /// The other grouped order: what the toggle action switches to. From
    /// `default` it starts at the plugin's default.
    pub fn toggled(self) -> Self {
        match self {
            Self::Quota => Self::Tabs,
            Self::Default | Self::Tabs => Self::Quota,
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "default" | "herdr" | "off" => Some(Self::Default),
            "quota" | "headroom" | "grouped" | "on" => Some(Self::Quota),
            "tabs" | "tab" => Some(Self::Tabs),
            _ => None,
        }
    }

    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        if value.is_some() {
            return value;
        }
        std::env::var(Self::ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }
}

/// The remaining-quota percentage at or below which a provider gets one
/// desktop notification. `0` disables the alert entirely.
///
/// A threshold rather than a boolean because the useful warning point differs
/// per plan: 20% of a weekly window is hours of work, 5% is minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowQuotaAlert(u8);

impl LowQuotaAlert {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_LOW_ALERT";
    pub const OFF: Self = Self(0);
    /// The thresholds the settings pane cycles through, `OFF` first.
    pub const CHOICES: [Self; 4] = [Self(0), Self(20), Self(10), Self(5)];

    pub fn as_u8(self) -> u8 {
        self.0
    }

    pub fn is_off(self) -> bool {
        self.0 == 0
    }

    /// Does `remaining` percent sit at or below the alert threshold?
    pub fn triggers(self, remaining: u8) -> bool {
        !self.is_off() && remaining <= self.0
    }

    pub fn parse(name: &str) -> Option<Self> {
        let trimmed = name.trim().trim_end_matches('%');
        if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "off" | "none" | "false"
        ) {
            return Some(Self::OFF);
        }
        let value: u8 = trimmed.parse().ok()?;
        (value <= 100).then_some(Self(value))
    }

    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        if value.is_some() {
            return value;
        }
        std::env::var(Self::ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }
}

impl Default for LowQuotaAlert {
    fn default() -> Self {
        Self::OFF
    }
}

impl std::fmt::Display for LowQuotaAlert {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_off() {
            return write!(formatter, "off");
        }
        write!(formatter, "{}%", self.0)
    }
}

fn parse_low_quota_alert(value: &str) -> Result<LowQuotaAlert, String> {
    LowQuotaAlert::parse(value)
        .ok_or_else(|| "low-quota-alert must be off or a percentage from 1 to 100".to_string())
}

impl SidebarLayout {
    pub const ENV: &'static str = "HERDR_AGENT_QUOTA_SIDEBAR_LAYOUT";
    /// The layouts the settings pane cycles through, the default first.
    pub const CHOICES: [Self; 3] = [Self::Gauges, Self::Packed, Self::Stacked];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Packed => "packed",
            Self::Stacked => "stacked",
            Self::Gauges => "gauges",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "packed" => Some(Self::Packed),
            "stacked" => Some(Self::Stacked),
            "gauges" => Some(Self::Gauges),
            _ => None,
        }
    }

    /// Flag wins; otherwise the installer environment; otherwise gauges.
    ///
    /// Persistence is applied by `configure` after this, so a later repair
    /// with no flag still keeps the layout the user installed.
    pub fn from_arg_or_env(value: Option<Self>) -> Option<Self> {
        if value.is_some() {
            return value;
        }
        std::env::var(Self::ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }
}

impl AgentSelection {
    /// Every agent `configure` supports, in the order they are reported.
    ///
    /// New agents are appended, never inserted, so a saved complete list from
    /// an earlier build is a proper prefix of this array and can still mean
    /// "everything on" after a provider is added.
    pub const SUPPORTED: [Harness; 13] = [
        Harness::Claude,
        Harness::Codex,
        Harness::Grok,
        Harness::Agy,
        Harness::OpenCode,
        Harness::Pi,
        Harness::Omp,
        Harness::Devin,
        Harness::Muse,
        Harness::Cursor,
        Harness::Kilo,
        Harness::Mimo,
        Harness::DeepSeek,
    ];

    /// Length of the first complete list the settings pane persisted.
    ///
    /// Shorter enumerations were always subsets. Prefixes of this length or
    /// more were "everything on" at write time.
    pub(crate) const FIRST_PERSISTED_FULL: usize = 6;

    /// Token `as_stored_list` puts in front of a subset so it is not mistaken
    /// for a legacy complete list. `--agent` never carries it: clap has no
    /// such value, and an explicit flag is already exact.
    const EXPLICIT: &'static str = "only";

    fn harness(self) -> Option<Harness> {
        match self {
            Self::All => None,
            Self::Claude => Some(Harness::Claude),
            Self::Codex => Some(Harness::Codex),
            Self::Grok => Some(Harness::Grok),
            Self::Agy => Some(Harness::Agy),
            Self::Opencode => Some(Harness::OpenCode),
            Self::Pi => Some(Harness::Pi),
            Self::Omp => Some(Harness::Omp),
            Self::Devin => Some(Harness::Devin),
            Self::Muse => Some(Harness::Muse),
            Self::Cursor => Some(Harness::Cursor),
            Self::Kilo => Some(Harness::Kilo),
            Self::Mimo => Some(Harness::Mimo),
            Self::Deepseek => Some(Harness::DeepSeek),
        }
    }

    pub fn harness_name(harness: Harness) -> &'static str {
        match harness {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Grok => "grok",
            Harness::Agy => "agy",
            Harness::OpenCode => "opencode",
            Harness::Pi => "pi",
            Harness::Omp => "omp",
            Harness::Devin => "devin",
            Harness::Muse => "muse",
            Harness::Cursor => "cursor",
            Harness::Kilo => "kilo",
            Harness::Mimo => "mimo",
            Harness::DeepSeek => "deepseek",
        }
    }

    /// Selection for a `configure` run.
    ///
    /// A Herdr plugin action runs a fixed command line in the *server's*
    /// environment, so a variable exported around `herdr plugin action invoke`
    /// never reaches it. The plugin config directory is the channel that does
    /// work, and it is what `install.sh` writes. A direct-CLI environment
    /// override is still honoured first, but it is explicit and therefore
    /// parsed exactly; only persisted preferences get the legacy-full upgrade.
    ///
    /// Anything unparsable falls through to the next source and finally to
    /// every supported agent, so `--uninstall` alone still removes everything.
    pub fn from_args_or_env(values: &[Self]) -> Vec<Harness> {
        if !values.is_empty() {
            return Self::resolve(values);
        }
        if let Ok(raw) = std::env::var("HERDR_AGENT_QUOTA_AGENTS") {
            if let Some(agents) = Self::parse_list(&raw, false) {
                return agents;
            }
        }
        crate::prefs::read(crate::prefs::AGENTS)
            .and_then(|raw| Self::parse_list(&raw, true))
            .unwrap_or_else(|| Self::SUPPORTED.to_vec())
    }

    /// A comma-separated selection, or `None` when it names nothing valid.
    ///
    /// When `upgrade_legacy_full` is true, an unmarked list that is a proper
    /// prefix of `SUPPORTED` of length [`Self::FIRST_PERSISTED_FULL`] or more
    /// was complete when written, so it is read as every agent. That upgrade
    /// is for persisted preferences only; direct environment overrides are
    /// explicit selections and stay exact. `only` keeps a newly-stored subset
    /// from colliding with the legacy persisted form.
    fn parse_list(raw: &str, upgrade_legacy_full: bool) -> Option<Vec<Harness>> {
        let mut explicit = false;
        let mut parsed = Vec::new();
        for name in raw
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if name.eq_ignore_ascii_case(Self::EXPLICIT) {
                explicit = true;
                continue;
            }
            if let Some(value) = Self::parse(name) {
                parsed.push(value);
            }
        }
        if parsed.is_empty() {
            return None;
        }
        let resolved = Self::resolve(&parsed);
        if upgrade_legacy_full && !explicit && Self::is_legacy_full(&resolved) {
            Some(Self::SUPPORTED.to_vec())
        } else {
            Some(resolved)
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "grok" => Some(Self::Grok),
            "agy" => Some(Self::Agy),
            "opencode" => Some(Self::Opencode),
            "pi" => Some(Self::Pi),
            "omp" => Some(Self::Omp),
            "devin" => Some(Self::Devin),
            "muse" => Some(Self::Muse),
            "cursor" => Some(Self::Cursor),
            "kilo" => Some(Self::Kilo),
            "mimo" => Some(Self::Mimo),
            "deepseek" | "dsh" | "dsh-tui" | "dst" => Some(Self::Deepseek),
            _ => None,
        }
    }

    fn is_complete(agents: &[Harness]) -> bool {
        agents == Self::SUPPORTED
    }

    fn is_legacy_full(agents: &[Harness]) -> bool {
        let n = agents.len();
        n >= Self::FIRST_PERSISTED_FULL
            && n < Self::SUPPORTED.len()
            && agents == &Self::SUPPORTED[..n]
    }

    /// Preference form: `all` when complete, `only,<names>` when a subset.
    ///
    /// `only` is what stops a subset that matches a legacy complete list —
    /// turning Muse off today writes the pre-Muse full list — from being
    /// read as every agent the next time a provider is added.
    pub(crate) fn as_stored_list(agents: &[Harness]) -> String {
        if Self::is_complete(agents) {
            return "all".to_string();
        }
        format!("{},{}", Self::EXPLICIT, Self::names(agents))
    }

    /// `--agent` form: `all` when complete, otherwise the names. Never `only`;
    /// clap has no such value, and a flag is already an exact selection.
    pub(crate) fn as_cli_list(agents: &[Harness]) -> String {
        if Self::is_complete(agents) {
            "all".to_string()
        } else {
            Self::names(agents)
        }
    }

    pub(crate) fn names(agents: &[Harness]) -> String {
        agents
            .iter()
            .copied()
            .map(Self::harness_name)
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Flatten a `--agent` selection into a deduplicated harness list that
    /// keeps `SUPPORTED` order, so output and file writes stay deterministic.
    pub fn resolve(values: &[Self]) -> Vec<Harness> {
        if values.is_empty() || values.contains(&Self::All) {
            return Self::SUPPORTED.to_vec();
        }
        let chosen: Vec<Harness> = values.iter().filter_map(|value| value.harness()).collect();
        Self::SUPPORTED
            .into_iter()
            .filter(|harness| chosen.contains(harness))
            .collect()
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn an_agent_order_round_trips_through_its_stored_form() {
        for order in AgentOrder::CHOICES {
            assert_eq!(AgentOrder::parse(order.as_str()), Some(order));
        }
        assert_eq!(AgentOrder::parse(" QUOTA "), Some(AgentOrder::Quota));
        // An env value written before `tabs` existed keeps its meaning.
        assert_eq!(AgentOrder::parse("grouped"), Some(AgentOrder::Quota));
        assert_eq!(AgentOrder::Quota.toggled(), AgentOrder::Tabs);
        assert_eq!(AgentOrder::Tabs.toggled(), AgentOrder::Quota);
        assert_eq!(AgentOrder::Default.toggled(), AgentOrder::Quota);
        assert_eq!(AgentOrder::parse("sideways"), None);
        assert_eq!(AgentOrder::default(), AgentOrder::Quota);
    }

    #[test]
    fn a_low_quota_alert_round_trips_through_its_stored_form() {
        for alert in LowQuotaAlert::CHOICES {
            assert_eq!(LowQuotaAlert::parse(&alert.to_string()), Some(alert));
        }
        assert_eq!(LowQuotaAlert::parse("off"), Some(LowQuotaAlert::OFF));
        assert_eq!(LowQuotaAlert::parse("10%"), LowQuotaAlert::parse("10"));
        assert_eq!(LowQuotaAlert::parse("101"), None);
        assert_eq!(LowQuotaAlert::parse("later"), None);
        assert!(LowQuotaAlert::default().is_off());
    }

    /// Off is a threshold like any other in the type, and has to stay silent
    /// even at zero remaining.
    #[test]
    fn an_alert_that_is_off_never_triggers() {
        assert!(!LowQuotaAlert::OFF.triggers(0));
        let ten = LowQuotaAlert::parse("10").unwrap();
        assert!(ten.triggers(0));
        assert!(ten.triggers(10));
        assert!(!ten.triggers(11));
    }
    use super::*;

    #[test]
    fn a_selection_keeps_supported_order_and_drops_duplicates() {
        assert_eq!(
            AgentSelection::resolve(&[AgentSelection::Grok, AgentSelection::Claude]),
            vec![Harness::Claude, Harness::Grok]
        );
        assert_eq!(
            AgentSelection::resolve(&[AgentSelection::Grok, AgentSelection::Grok]),
            vec![Harness::Grok]
        );
    }

    #[test]
    fn an_unusable_environment_selection_falls_back_to_everything() {
        assert_eq!(AgentSelection::parse("Grok"), Some(AgentSelection::Grok));
        assert_eq!(AgentSelection::parse("Pi"), Some(AgentSelection::Pi));
        assert_eq!(AgentSelection::parse("nonsense"), None);
        // An explicit flag must win over the environment, which is checked in
        // `from_args_or_env` before the variable is read at all.
        assert_eq!(
            AgentSelection::from_args_or_env(&[AgentSelection::Grok]),
            vec![Harness::Grok]
        );
    }

    #[test]
    fn an_explicit_list_matching_a_legacy_full_prefix_stays_exact() {
        let raw = "claude,codex,grok,agy,opencode,pi";
        assert_eq!(
            AgentSelection::parse_list(raw, false),
            Some(AgentSelection::SUPPORTED[..AgentSelection::FIRST_PERSISTED_FULL].to_vec())
        );
        assert_eq!(
            AgentSelection::parse_list(raw, true),
            Some(AgentSelection::SUPPORTED.to_vec())
        );
    }

    /// The environment cannot reach a Herdr plugin action, so the config-dir
    /// preference is the channel `install.sh` / `uninstall.sh` actually use.
    /// A selection that fails to arrive means `--uninstall --agent grok`
    /// removes every agent, so this path is load-bearing.
    #[test]
    fn a_config_directory_preference_narrows_the_selection() {
        let directory = tempfile::tempdir().unwrap();
        crate::prefs::testing::with_config_dir(directory.path(), || {
            crate::prefs::write(crate::prefs::AGENTS, "grok,claude").unwrap();
            assert_eq!(
                AgentSelection::from_args_or_env(&[]),
                vec![Harness::Claude, Harness::Grok]
            );

            // An explicit flag still wins over the stored preference.
            assert_eq!(
                AgentSelection::from_args_or_env(&[AgentSelection::Agy]),
                vec![Harness::Agy]
            );

            // Junk falls through to every agent rather than to none, so a
            // corrupt file can never silently skip an uninstall.
            crate::prefs::write(crate::prefs::AGENTS, "nonsense").unwrap();
            assert_eq!(
                AgentSelection::from_args_or_env(&[]),
                AgentSelection::SUPPORTED.to_vec()
            );
        });
    }

    /// A build before Muse wrote "everything on" as the eight names that then
    /// existed. That list has to keep meaning every agent after Muse is added,
    /// or `configure` judges it partial and a missing omp install becomes
    /// fatal.
    #[test]
    fn a_saved_complete_list_from_before_a_new_agent_still_selects_everything() {
        let directory = tempfile::tempdir().unwrap();
        crate::prefs::testing::with_config_dir(directory.path(), || {
            crate::prefs::write(
                crate::prefs::AGENTS,
                "claude,codex,grok,agy,opencode,pi,omp,devin",
            )
            .unwrap();
            assert_eq!(
                AgentSelection::from_args_or_env(&[]),
                AgentSelection::SUPPORTED.to_vec()
            );

            crate::prefs::write(
                crate::prefs::AGENTS,
                " claude, codex, grok, agy, opencode, pi, omp, devin ",
            )
            .unwrap();
            assert_eq!(
                AgentSelection::from_args_or_env(&[]),
                AgentSelection::SUPPORTED.to_vec()
            );

            // The six- and seven-agent complete lists the settings pane wrote
            // before Devin and omp are the same shape.
            crate::prefs::write(
                crate::prefs::AGENTS,
                "claude,codex,grok,agy,opencode,pi,omp",
            )
            .unwrap();
            assert_eq!(
                AgentSelection::from_args_or_env(&[]),
                AgentSelection::SUPPORTED.to_vec()
            );
            crate::prefs::write(crate::prefs::AGENTS, "claude,codex,grok,agy,opencode,pi").unwrap();
            assert_eq!(
                AgentSelection::from_args_or_env(&[]),
                AgentSelection::SUPPORTED.to_vec()
            );
        });
    }

    /// Turning Muse off produces the pre-Muse full list. Without a marker that
    /// selection would be upgraded back to everything on the next repair.
    #[test]
    fn an_explicit_subset_matching_a_legacy_full_list_is_not_upgraded() {
        let directory = tempfile::tempdir().unwrap();
        crate::prefs::testing::with_config_dir(directory.path(), || {
            crate::prefs::write(
                crate::prefs::AGENTS,
                "only,claude,codex,grok,agy,opencode,pi,omp,devin",
            )
            .unwrap();
            let selected = AgentSelection::from_args_or_env(&[]);
            assert_eq!(
                selected,
                vec![
                    Harness::Claude,
                    Harness::Codex,
                    Harness::Grok,
                    Harness::Agy,
                    Harness::OpenCode,
                    Harness::Pi,
                    Harness::Omp,
                    Harness::Devin,
                ]
            );
            assert!(!selected.contains(&Harness::Muse));
            assert!(!selected.contains(&Harness::Cursor));

            crate::prefs::write(crate::prefs::AGENTS, "only,grok").unwrap();
            assert_eq!(AgentSelection::from_args_or_env(&[]), vec![Harness::Grok]);
        });
    }

    #[test]
    fn a_complete_selection_is_stored_as_all_and_a_subset_as_only() {
        assert_eq!(
            AgentSelection::as_stored_list(&AgentSelection::SUPPORTED),
            "all"
        );
        assert_eq!(
            AgentSelection::as_cli_list(&AgentSelection::SUPPORTED),
            "all"
        );
        assert_eq!(
            AgentSelection::as_stored_list(&[Harness::Grok, Harness::Claude]),
            "only,grok,claude"
        );
        assert_eq!(
            AgentSelection::as_cli_list(&[Harness::Grok, Harness::Claude]),
            "grok,claude"
        );
        let pre_muse = &[
            Harness::Claude,
            Harness::Codex,
            Harness::Grok,
            Harness::Agy,
            Harness::OpenCode,
            Harness::Pi,
            Harness::Omp,
            Harness::Devin,
        ];
        assert_eq!(
            AgentSelection::as_stored_list(pre_muse),
            "only,claude,codex,grok,agy,opencode,pi,omp,devin"
        );
        assert_eq!(
            AgentSelection::as_cli_list(pre_muse),
            "claude,codex,grok,agy,opencode,pi,omp,devin"
        );
        let pre_cursor = &AgentSelection::SUPPORTED[..AgentSelection::SUPPORTED.len() - 1];
        // Walked, not copied: the point of the case is that whatever list was
        // saved before the newest agent existed is still read as itself.
        let pre_cursor_list = pre_cursor
            .iter()
            .map(|harness| AgentSelection::harness_name(*harness))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            AgentSelection::as_stored_list(pre_cursor),
            format!("only,{pre_cursor_list}")
        );
        assert_eq!(AgentSelection::as_cli_list(pre_cursor), pre_cursor_list);
    }

    #[test]
    fn every_supported_agent_round_trips_through_its_stored_name() {
        for harness in AgentSelection::SUPPORTED {
            let name = AgentSelection::harness_name(harness);
            assert_eq!(
                AgentSelection::parse(name).and_then(AgentSelection::harness),
                Some(harness)
            );
        }
    }

    /// Inserting a harness in the middle would make a saved complete list
    /// either fail to upgrade or upgrade the wrong subset.
    #[test]
    fn supported_agents_are_appended_so_legacy_full_lists_stay_prefixes() {
        assert_eq!(
            &AgentSelection::SUPPORTED[..AgentSelection::FIRST_PERSISTED_FULL],
            &[
                Harness::Claude,
                Harness::Codex,
                Harness::Grok,
                Harness::Agy,
                Harness::OpenCode,
                Harness::Pi,
            ]
        );
    }

    #[test]
    fn quota_dedup_defaults_to_space_and_parses_values() {
        assert_eq!(QuotaDedup::default(), QuotaDedup::Space);
        assert_eq!(QuotaDedup::parse(" space "), Some(QuotaDedup::Space));
        assert_eq!(QuotaDedup::parse("GLOBAL"), Some(QuotaDedup::Global));
        assert_eq!(QuotaDedup::parse("junk"), None);
        assert_eq!(
            QuotaDedup::from_arg_or_env(Some(QuotaDedup::Global)),
            Some(QuotaDedup::Global)
        );
    }

    #[test]
    fn all_wins_and_is_the_default_so_uninstall_alone_removes_everything() {
        assert_eq!(
            AgentSelection::resolve(&[AgentSelection::All]),
            AgentSelection::SUPPORTED.to_vec()
        );
        assert_eq!(
            AgentSelection::resolve(&[AgentSelection::Grok, AgentSelection::All]),
            AgentSelection::SUPPORTED.to_vec()
        );
        assert_eq!(
            AgentSelection::resolve(&[]),
            AgentSelection::SUPPORTED.to_vec()
        );
    }

    #[test]
    fn sidebar_layout_defaults_to_gauges() {
        assert_eq!(SidebarLayout::default(), SidebarLayout::Gauges);
        assert_eq!(SidebarLayout::CHOICES[0], SidebarLayout::Gauges);
    }

    #[test]
    fn sidebar_layout_parses_every_choice_and_ignores_junk() {
        for layout in SidebarLayout::CHOICES {
            assert_eq!(SidebarLayout::parse(layout.as_str()), Some(layout));
        }
        assert_eq!(
            SidebarLayout::parse("Stacked"),
            Some(SidebarLayout::Stacked)
        );
        assert_eq!(SidebarLayout::parse("Gauges"), Some(SidebarLayout::Gauges));
        assert_eq!(
            SidebarLayout::parse(" gauges "),
            Some(SidebarLayout::Gauges)
        );
        assert_eq!(SidebarLayout::parse("nonsense"), None);
        assert_eq!(
            SidebarLayout::from_arg_or_env(Some(SidebarLayout::Stacked)),
            Some(SidebarLayout::Stacked)
        );
    }

    #[test]
    fn pane_titles_default_on_and_parse_values() {
        assert_eq!(PaneTitles::default(), PaneTitles::On);
        assert_eq!(PaneTitles::parse(" on "), Some(PaneTitles::On));
        assert_eq!(PaneTitles::parse("OFF"), Some(PaneTitles::Off));
        assert_eq!(PaneTitles::parse("junk"), None);
        assert_eq!(
            PaneTitles::from_arg_or_env(Some(PaneTitles::Off)),
            Some(PaneTitles::Off)
        );
    }

    #[test]
    fn percent_style_parses_both_names_and_defaults_to_remaining() {
        assert_eq!(PercentStyle::parse("used"), Some(PercentStyle::Used));
        assert_eq!(
            PercentStyle::parse("Remaining"),
            Some(PercentStyle::Remaining)
        );
        // `left` is the word the dashboard prints, so accept it as an alias.
        assert_eq!(PercentStyle::parse("left"), Some(PercentStyle::Remaining));
        assert_eq!(PercentStyle::parse("nonsense"), None);
        assert_eq!(PercentStyle::default(), PercentStyle::Remaining);
        assert_eq!(
            PercentStyle::from_arg_or_env(Some(PercentStyle::Used)),
            Some(PercentStyle::Used)
        );
    }

    #[test]
    fn sidebar_pacing_is_opt_in_and_accepts_human_spellings() {
        assert_eq!(SidebarPacing::default(), SidebarPacing::Off);
        assert_eq!(SidebarPacing::parse("on"), Some(SidebarPacing::On));
        assert_eq!(SidebarPacing::parse("pace"), Some(SidebarPacing::On));
        assert_eq!(SidebarPacing::parse("quota"), Some(SidebarPacing::Off));
        assert_eq!(SidebarPacing::parse("nonsense"), None);
    }

    #[test]
    fn statusline_pace_preserves_existing_default() {
        assert_eq!(StatuslinePace::default(), StatuslinePace::On);
        assert_eq!(StatuslinePace::parse("on"), Some(StatuslinePace::On));
        assert_eq!(StatuslinePace::parse("true"), Some(StatuslinePace::On));
        assert_eq!(StatuslinePace::parse("off"), Some(StatuslinePace::Off));
        assert_eq!(StatuslinePace::parse("nonsense"), None);
    }

    #[test]
    fn row_gap_accepts_zero_and_one() {
        assert_eq!(SidebarRowGap::parse("0"), Some(SidebarRowGap::FLUSH));
        assert_eq!(SidebarRowGap::parse("1"), Some(SidebarRowGap::SEPARATED));
        assert_eq!(SidebarRowGap::parse("2"), None);
        assert_eq!(SidebarRowGap::parse("0.5"), None);
        assert_eq!(SidebarRowGap::default().as_u8(), 1);
    }

    /// Default omits cache and TTL: quota + context are the usual install, and
    /// those two rows are optional in settings.
    #[test]
    fn the_default_field_set_omits_cache_and_ttl() {
        let fields = FieldSet::default();
        assert!(fields.contains(SidebarField::Provider));
        assert!(fields.contains(SidebarField::Topic));
        assert!(fields.contains(SidebarField::Model));
        assert!(fields.contains(SidebarField::Context));
        assert!(fields.contains(SidebarField::FiveHour));
        assert!(fields.contains(SidebarField::Week));
        assert!(fields.contains(SidebarField::Month));
        assert!(!fields.contains(SidebarField::Cache));
        assert!(!fields.contains(SidebarField::Ttl));
        assert_eq!(
            FieldSet::parse(&fields.as_list()),
            Some(fields),
            "default selection must round-trip without becoming all()"
        );
    }

    /// A build without a provider field wrote "everything on" as the other
    /// seven fields and drew the provider name anyway, so that exact list has
    /// to keep meaning every field after an upgrade.
    #[test]
    fn the_pre_provider_full_list_still_selects_every_field() {
        assert_eq!(
            FieldSet::parse("topic,model,cache,ttl,context,5h,7d"),
            Some(FieldSet::all())
        );
        assert_eq!(
            FieldSet::parse(" topic , model, cache, ttl, context, 5h, 7d "),
            Some(FieldSet::all())
        );
        // A narrower list is how the provider stays off, and a stale name in
        // front of it must not change that.
        assert_eq!(FieldSet::parse("junk,5h"), FieldSet::parse("5h"));
    }

    /// Hiding only the provider is one click in the settings pane, so its
    /// stored form has to read back as itself rather than as the pre-provider
    /// full list.
    #[test]
    fn hiding_only_the_provider_round_trips_through_its_stored_form() {
        let providerless = FieldSet::all().toggled(SidebarField::Provider);
        assert_eq!(FieldSet::parse(&providerless.as_list()), Some(providerless));

        let five_hour = FieldSet::parse("5h").unwrap();
        assert!(!five_hour.contains(SidebarField::Provider));
        assert_eq!(FieldSet::parse(&five_hour.as_list()), Some(five_hour));
        assert!(FieldSet::parse("none").unwrap().is_empty());
    }

    #[test]
    fn the_pre_month_full_list_still_selects_every_field() {
        assert_eq!(
            FieldSet::parse("provider,topic,model,cache,ttl,context,5h,7d"),
            Some(FieldSet::all())
        );
        let without_month = FieldSet::all().toggled(SidebarField::Month);
        assert_eq!(
            FieldSet::parse(&without_month.as_list()),
            Some(without_month)
        );
        assert!(without_month.as_list().starts_with("no-30d,"));
    }
}
