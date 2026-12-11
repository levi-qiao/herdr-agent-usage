use crate::herdr::{AgentPane, PaneIdentity};
use crate::kilo::{
    classify_kilo, lookup_session as lookup_kilo_session,
    model_context_window as kilo_model_context_window, read_auth as read_kilo_auth,
    AuthReadError as KiloAuthReadError, KiloPaths, SessionEvidence as KiloSessionEvidence,
    SessionLookup as KiloSessionLookup,
};
use crate::model::{BillingTarget, CodexHome, ContextUsage, Harness, Provider, Resolution};
use crate::opencode::{
    classify_opencode_with_console, console_credential, env_go_key_present, lookup_session,
    model_context_window, read_auth, AuthReadError, OpenCodePaths, SessionEvidence, SessionLookup,
};
use crate::pi::PiPaths;
use crate::providers::codex;

/// Attribute a pane to a subscription from local evidence only.
///
/// One function with internal harness-specific readers. Missing or malformed
/// OpenCode/Pi evidence is [`Resolution::Indeterminate`]; this never infers a
/// pane from the number of credentials on disk.
pub fn resolve(pane: &AgentPane) -> Resolution {
    resolve_with_identity(pane).resolution
}

pub struct ResolvedPane {
    pub resolution: Resolution,
    pub identity: Option<PaneIdentity>,
    pub context: Option<ContextUsage>,
    /// Session title when the harness's own store names one (MiMo). Muse /
    /// Cursor / Grok summaries ride on their provider cache instead.
    pub session_summary: Option<String>,
    /// Present only for omp panes. The omp-scoped billing target says which
    /// subscription is paying; this says which of omp's accounts, and where to
    /// ask omp about it.
    pub omp: Option<crate::omp::OmpEvidence>,
}

pub fn resolve_with_identity(pane: &AgentPane) -> ResolvedPane {
    let resolution = match pane.harness {
        // A home that could not be read is not the plugin's own login.
        Harness::Codex => match &pane.codex_home {
            CodexHome::Canonical => {
                Resolution::Subscription(BillingTarget::original_four(Provider::Codex))
            }
            CodexHome::Other(home) => Resolution::Subscription(BillingTarget::codex_home(home)),
            CodexHome::Unknown => Resolution::Indeterminate,
        },
        Harness::Grok
        | Harness::Claude
        | Harness::Agy
        | Harness::Devin
        | Harness::Muse
        | Harness::Cursor => pane
            .harness
            .billing()
            .map(BillingTarget::original_four)
            .map(Resolution::Subscription)
            .unwrap_or(Resolution::Indeterminate),
        Harness::OpenCode => {
            return resolve_opencode_with_identity(
                pane.session.as_ref().and_then(|session| session.id()),
                OpenCodePaths::from_env(),
            )
        }
        Harness::Kilo => {
            return resolve_kilo_with_identity(
                pane.session.as_ref().and_then(|session| session.id()),
                KiloPaths::from_env(),
            )
        }
        Harness::Pi => {
            return resolve_pi_with_identity(
                pane.session.as_ref(),
                PiPaths::from_env(),
                codex::current_account_id,
            )
        }
        Harness::Omp => {
            return resolve_omp_with_identity(
                pane.session.as_ref().and_then(|session| session.path()),
            )
        }
        Harness::DeepSeek => {
            let paths = crate::dsh::DshPaths::from_env();
            // Scanned even when Herdr names the session: the launch
            // environment can move DSH off the stored key, and only the
            // pane's processes show it.
            let process = paths
                .as_ref()
                .map(|paths| crate::dsh::pane_process(paths, &pane.pane_id))
                .unwrap_or_default();
            return resolve_deepseek_with_identity(
                pane.session.as_ref().and_then(|session| session.id()),
                &process,
                paths,
            );
        }
        Harness::Mimo => {
            return resolve_mimo_with_identity(
                pane.session.as_ref().and_then(|session| session.id()),
                &pane.cwd,
                crate::mimo::MimoPaths::from_env(),
            )
        }
    };
    let session_summary = (pane.harness == Harness::Agy)
        .then(|| pane.session.as_ref().and_then(|session| session.id()))
        .flatten()
        .and_then(crate::providers::agy::conversation_title);
    ResolvedPane {
        resolution,
        identity: None,
        context: None,
        session_summary,
        omp: None,
    }
}

fn resolve_omp_with_identity(session_path: Option<&str>) -> ResolvedPane {
    let route = crate::omp::resolve_with_session(session_path, crate::omp::context_window);
    ResolvedPane {
        resolution: route.resolution,
        // omp inherited Pi's provider ids, so one mapping serves both.
        identity: route.session.as_ref().and_then(pi_identity),
        context: route.context,
        session_summary: None,
        omp: route.evidence,
    }
}

fn resolve_pi_with_identity(
    session: Option<&crate::herdr::AgentSession>,
    paths: Option<PiPaths>,
    canonical_codex_account_id: impl FnOnce() -> Option<String>,
) -> ResolvedPane {
    let route = crate::pi::resolve_with_session(
        session.and_then(|session| session.path()),
        paths,
        canonical_codex_account_id,
    );
    ResolvedPane {
        resolution: route.resolution,
        identity: route.session.as_ref().and_then(pi_identity),
        context: route.context,
        session_summary: None,
        omp: None,
    }
}

/// Display identity for the Pi-family harnesses.
///
/// Shared with omp, which inherited Pi's provider ids and added its own
/// auth-scoped spellings (`xai-oauth` for the SuperGrok login,
/// `google-antigravity`). Names the sidebar already has a colour and a column
/// width for are used where they mean the same subscription; anything else is
/// shown as the harness spells it.
fn pi_identity(session: &crate::pi::SessionEvidence) -> Option<PaneIdentity> {
    let provider = match session.provider_id.as_str() {
        "openai-codex" => "Codex".to_string(),
        "xai" | "xai-oauth" => "Grok".to_string(),
        "anthropic" => "Claude".to_string(),
        "google-antigravity" => "Agy".to_string(),
        value => safe_identity_part(value)?,
    };
    let model = match session.model_id.as_deref() {
        Some(value) => safe_identity_part(value)?,
        None => String::new(),
    };
    Some(PaneIdentity { provider, model })
}

fn safe_identity_part(value: &str) -> Option<String> {
    (!value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control))
        .then(|| value.to_string())
}

fn resolve_opencode_with_identity(
    session_id: Option<&str>,
    paths: Option<OpenCodePaths>,
) -> ResolvedPane {
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return indeterminate_pane();
    };
    let Some(paths) = paths else {
        return indeterminate_pane();
    };
    let lookup = lookup_session(&paths, session_id);
    let session = match &lookup {
        SessionLookup::Found(session) => Some(session),
        SessionLookup::Missing | SessionLookup::Unreadable => None,
    };
    let identity = session.and_then(opencode_identity);
    let context = session.and_then(|session| opencode_context(&paths, session));
    let auth = read_auth(&paths);
    let resolution = classify_opencode_with_console(
        lookup,
        auth.as_ref().map_err(|_| AuthReadError),
        env_go_key_present(),
        || console_credential(&paths).is_some(),
    );
    ResolvedPane {
        resolution,
        identity,
        context,
        session_summary: None,
        omp: None,
    }
}

fn indeterminate_pane() -> ResolvedPane {
    ResolvedPane {
        resolution: Resolution::Indeterminate,
        identity: None,
        context: None,
        session_summary: None,
        omp: None,
    }
}

/// Kilo panes resolve through their own session, exactly as OpenCode panes do.
///
/// Kilo runs several backends, so the provider the session names is what
/// decides: `kilo` is the Kilo Gateway and resolves to the Kilo Pass reading,
/// anything else is either another subscription or unproven. A missing session
/// is [`Resolution::Indeterminate`] — the pane keeps its prior metadata rather
/// than inheriting the signed-in account's numbers.
fn resolve_kilo_with_identity(session_id: Option<&str>, paths: Option<KiloPaths>) -> ResolvedPane {
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return indeterminate_pane();
    };
    let Some(paths) = paths else {
        return indeterminate_pane();
    };
    let lookup = lookup_kilo_session(&paths, session_id);
    let session = match &lookup {
        KiloSessionLookup::Found(session) => Some(session),
        KiloSessionLookup::Missing | KiloSessionLookup::Unreadable => None,
    };
    let identity = session.and_then(kilo_identity);
    let context = session.and_then(|session| kilo_context(&paths, session));
    let auth = read_kilo_auth(&paths);
    let resolution = classify_kilo(lookup, auth.as_ref().map_err(|_| KiloAuthReadError));
    ResolvedPane {
        resolution,
        identity,
        context,
        session_summary: None,
        omp: None,
    }
}

fn kilo_identity(session: &KiloSessionEvidence) -> Option<PaneIdentity> {
    let provider = match session.provider_id.as_deref()? {
        crate::kilo::GATEWAY_PROVIDER_ID => "Kilo".to_string(),
        value => safe_identity_part(value)?,
    };
    let model = match session.model_id.as_deref() {
        Some(value) => safe_identity_part(value)?,
        None => String::new(),
    };
    Some(PaneIdentity { provider, model })
}

fn kilo_context(paths: &KiloPaths, session: &KiloSessionEvidence) -> Option<ContextUsage> {
    let provider_id = session.provider_id.as_deref()?;
    let model_id = session.model_id.as_deref()?;
    let context_tokens = session.context_tokens?;
    let context_window = kilo_model_context_window(paths, provider_id, model_id)?;
    let used_percent = (context_tokens as f64 / context_window as f64 * 100.0).clamp(0.0, 100.0);
    ContextUsage::new(used_percent).ok()
}

/// MiMo panes resolve from their own session store. There is no quota API, so
/// a proven session is [`Resolution::NoSubscription`] and the row publishes
/// identity, topic, and context only.
fn resolve_mimo_with_identity(
    session_id: Option<&str>,
    cwd: &str,
    paths: Option<crate::mimo::MimoPaths>,
) -> ResolvedPane {
    // The harness is always true; the model is only true when a session proves it.
    let base = PaneIdentity {
        provider: "MiMo".to_string(),
        model: String::new(),
    };
    let Some(paths) = paths else {
        return ResolvedPane {
            resolution: Resolution::Indeterminate,
            identity: Some(base),
            context: None,
            session_summary: None,
            omp: None,
        };
    };
    match crate::mimo::resolve_session(&paths, session_id, cwd) {
        crate::mimo::SessionLookup::Found(session) => {
            let model = session
                .model_id
                .as_deref()
                .and_then(safe_identity_part)
                .unwrap_or_default();
            let context = mimo_context(&paths, &session);
            let session_summary = session
                .title
                .as_deref()
                .map(sanitize_topic)
                .filter(|title| !title.is_empty() && title.len() <= 128);
            ResolvedPane {
                resolution: Resolution::NoSubscription,
                identity: Some(PaneIdentity {
                    provider: "MiMo".to_string(),
                    model,
                }),
                context,
                session_summary,
                omp: None,
            }
        }
        crate::mimo::SessionLookup::Missing | crate::mimo::SessionLookup::Ambiguous => {
            ResolvedPane {
                resolution: Resolution::Indeterminate,
                identity: Some(base),
                context: None,
                session_summary: None,
                omp: None,
            }
        }
        // Locked or mid-write store: keep the previous model and cx.
        crate::mimo::SessionLookup::Unreadable => ResolvedPane {
            resolution: Resolution::Indeterminate,
            identity: None,
            context: None,
            session_summary: None,
            omp: None,
        },
    }
}

/// DeepSeek Harness panes resolve from their own session log.
///
/// Herdr gets no session id from dsh-TUI, so the pane's own TUI processes name
/// the attached session (see [`crate::dsh`]). The balance applies only to a
/// session on `deepseek-official` whose key is provably the stored one; any
/// other route (the browser account, a pi-ai backend, a moved endpoint)
/// publishes identity, topic, context, and tokens without a balance.
fn resolve_deepseek_with_identity(
    herdr_session: Option<&str>,
    process: &crate::dsh::PaneProcess,
    paths: Option<crate::dsh::DshPaths>,
) -> ResolvedPane {
    use crate::dsh::{SessionLookup, ACCOUNT_PROVIDER_ID, OFFICIAL_PROVIDER_ID};

    let harness_only = || ResolvedPane {
        identity: Some(PaneIdentity {
            provider: Harness::DeepSeek.display_name().to_string(),
            model: String::new(),
        }),
        ..indeterminate_pane()
    };
    let Some(paths) = paths else {
        return harness_only();
    };
    let session = match crate::dsh::resolve_session(&paths, herdr_session, process) {
        SessionLookup::Found(session) => session,
        // A fresh TUI with no prompt yet has no session on disk: the harness
        // is still true, the model is not known.
        SessionLookup::Missing => return harness_only(),
        // An unknown generation or a log being rewritten: keep what the pane
        // already shows rather than blanking it.
        SessionLookup::Unreadable => return indeterminate_pane(),
    };
    let provider = match session.provider_id.as_deref() {
        None | Some(OFFICIAL_PROVIDER_ID | ACCOUNT_PROVIDER_ID) => None,
        Some(value) => safe_identity_part(value),
    }
    .unwrap_or_else(|| Harness::DeepSeek.display_name().to_string());
    let model = session
        .model_id
        .as_deref()
        .and_then(safe_identity_part)
        .unwrap_or_default();
    // `crate::dsh` already strips control characters and caps the length.
    let session_summary = session
        .title
        .as_ref()
        .or(session.last_prompt.as_ref())
        .cloned();
    let resolution = if session.provider_id.as_deref() == Some(OFFICIAL_PROVIDER_ID)
        && crate::dsh::official_key_in_use(
            &paths,
            session.cwd.as_deref(),
            process.launch_env_overrides,
        ) {
        Resolution::Subscription(BillingTarget::deepseek_api())
    } else {
        Resolution::NoSubscription
    };
    ResolvedPane {
        resolution,
        identity: Some(PaneIdentity { provider, model }),
        context: deepseek_context(&session),
        session_summary,
        omp: None,
    }
}

/// Context from the newest request against the current model's window, with
/// the session's cache hit rate and token sum riding along. No window, no
/// reading: a sum without a context gauge has nowhere to render.
fn deepseek_context(session: &crate::dsh::SessionEvidence) -> Option<ContextUsage> {
    let used = session.context_tokens?;
    let window = session.context_window.filter(|window| *window > 0)?;
    let percent = (used as f64 / window as f64 * 100.0).clamp(0.0, 100.0);
    let totals = session.totals;
    let cache = session
        .last_request
        .and_then(|last| {
            crate::model::CacheUsage::from_token_counts(
                last.input,
                last.cache_read,
                last.cache_write,
            )
        })
        .map(|cache| {
            let session_totals = crate::model::CacheTotals::from_token_counts(
                totals.input,
                totals.cache_read,
                totals.cache_write,
            );
            let id = session.session_id.clone().unwrap_or_default();
            cache.with_session_totals(session_totals, id, 0)
        });
    ContextUsage::new(percent).ok().map(|context| {
        context
            .with_cache(cache)
            .with_session_tokens(Some(totals.all()))
    })
}

/// Topic text: control characters become spaces so a title cannot smuggle
/// terminal escapes into the sidebar row. Length is left to `truncate_topic`.
fn sanitize_topic(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn mimo_context(
    paths: &crate::mimo::MimoPaths,
    session: &crate::mimo::SessionEvidence,
) -> Option<ContextUsage> {
    let used = session.context_tokens?;
    // Display window matches MiMoCode's TUI (compact-at ≈ 90% of limit.context).
    let window = crate::mimo::display_context_window(
        paths,
        session.provider_id.as_deref()?,
        session.model_id.as_deref()?,
    )?;
    let used_percent = (used as f64 / window as f64 * 100.0).clamp(0.0, 100.0);
    ContextUsage::new(used_percent).ok()
}

fn opencode_identity(session: &SessionEvidence) -> Option<PaneIdentity> {
    let provider = match session.provider_id.as_deref()? {
        "opencode" => "OpenCode".to_string(),
        "opencode-go" => "OpenCode Go".to_string(),
        value => safe_identity_part(value)?,
    };
    let model = match session.model_id.as_deref() {
        Some(value) => safe_identity_part(value)?,
        None => String::new(),
    };
    Some(PaneIdentity { provider, model })
}

fn opencode_context(paths: &OpenCodePaths, session: &SessionEvidence) -> Option<ContextUsage> {
    let provider_id = session.provider_id.as_deref()?;
    let model_id = session.model_id.as_deref()?;
    let context_tokens = session.context_tokens?;
    let context_window = model_context_window(paths, provider_id, model_id)?;
    let used_percent = (context_tokens as f64 / context_window as f64 * 100.0).clamp(0.0, 100.0);
    ContextUsage::new(used_percent).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::herdr::{AgentPane, AgentStatus};
    use crate::model::{CredentialScope, Provider};
    use crate::opencode::{
        classify_opencode, parse_auth_json, AuthReadError, SessionEvidence, SessionLookup,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn pane(harness: Harness, session_id: Option<&str>) -> AgentPane {
        AgentPane {
            pane_id: "w1:p9".to_string(),
            workspace_id: "w1".to_string(),
            cwd: String::new(),
            title: String::new(),
            harness,
            session: session_id.map(|value| crate::herdr::AgentSession {
                kind: Some("id".to_string()),
                value: value.to_string(),
            }),
            session_summary: String::new(),
            topic: String::new(),
            tokens: BTreeMap::new(),
            status: AgentStatus::Idle,
            focused: false,
            state_change_seq: 0,
            codex_home: crate::model::CodexHome::Canonical,
        }
    }

    fn pi_fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/pi")
            .join(name)
    }

    fn write_opencode(dir: &std::path::Path, auth: &str, rows: &[(&str, &str)]) -> OpenCodePaths {
        let data = dir.join("opencode");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("auth.json"), auth).unwrap();
        crate::opencode::write_fixture_db(&data.join("opencode.db"), rows).unwrap();
        OpenCodePaths::from_dir(data)
    }

    /// OpenCode 2's layout: the session id and the role live in separate
    /// columns, so a row is `(session id, type, data)`.
    fn write_opencode_v2(
        dir: &std::path::Path,
        auth: &str,
        rows: &[(&str, &str, &str)],
    ) -> OpenCodePaths {
        let data = dir.join("opencode");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("auth.json"), auth).unwrap();
        crate::opencode::write_v2_fixture_db(&data.join("opencode.db"), rows).unwrap();
        OpenCodePaths::from_dir(data)
    }

    /// An omp transcript is copied into a real `<agent dir>/sessions` tree so
    /// the containment check and the agent-directory walk are both exercised.
    fn omp_session(dir: &std::path::Path, fixture: &str) -> String {
        let sessions = dir.join(".omp/agent/sessions/-workspace");
        fs::create_dir_all(&sessions).unwrap();
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/omp")
            .join(fixture);
        // omp names a transcript `<timestamp>_<session id>.jsonl`, and the
        // reader checks the id against the header before trusting the file.
        let id = std::fs::read_to_string(&source)
            .unwrap()
            .lines()
            .find_map(|line| {
                let entry: serde_json::Value = serde_json::from_str(line).ok()?;
                (entry.get("type")?.as_str()? == "session")
                    .then(|| entry.get("id")?.as_str().map(str::to_string))
                    .flatten()
            })
            .expect("the fixture has a session header");
        let destination = sessions.join(format!("2099-01-01_{id}.jsonl"));
        fs::copy(source, &destination).unwrap();
        destination.to_string_lossy().into_owned()
    }

    fn omp_pane(session_path: &str) -> AgentPane {
        let mut pane = pane(Harness::Omp, Some(session_path));
        pane.session.as_mut().unwrap().kind = Some("path".to_string());
        pane
    }

    /// The omp route is scoped to omp's own credential store: it names the
    /// subscription that pays, and the account the transcript pinned, without
    /// ever borrowing the canonical Claude snapshot.
    #[test]
    fn an_omp_pane_resolves_to_its_own_credential_scope() {
        let dir = tempdir().unwrap();
        let path = omp_session(dir.path(), "session-anthropic.jsonl");
        // Through the harness dispatch, so an omp pane's path-kind session is
        // what actually reaches the reader.
        let resolved = resolve_with_identity(&omp_pane(&path));
        assert_eq!(
            resolved.resolution,
            Resolution::Subscription(BillingTarget::omp(
                &dir.path().join(".omp/agent"),
                "anthropic"
            ))
        );
        let identity = resolved.identity.expect("identity");
        assert_eq!(identity.provider, "Claude");
        assert_eq!(identity.model, "model-a");
        let evidence = resolved.omp.expect("evidence");
        assert_eq!(evidence.provider_id, "anthropic");
        assert_eq!(evidence.account_pin.as_deref(), Some("pin-account-one"));
        assert_eq!(evidence.paths.agent_dir, dir.path().join(".omp/agent"));
        // No models.db in the fixture tree yet, so there is no window to divide
        // by and no context percentage is invented.
        assert_eq!(resolved.context, None);

        // With the catalog in place the same transcript reports its context:
        // omp's authoritative 500 context tokens against a 200k window.
        write_omp_catalog(&dir.path().join(".omp/agent/models.db"));
        let context = resolve_omp_with_identity(Some(&path))
            .context
            .expect("context");
        assert!((context.used_percent - 0.25).abs() < 1e-9);
        let cache = context.cache.expect("cache");
        assert_eq!(cache.ttl_seconds, Some(60 * 60));
    }

    fn write_omp_catalog(path: &std::path::Path) {
        let connection = rusqlite::Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE model_cache (provider_id TEXT PRIMARY KEY, models TEXT NOT NULL);",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO model_cache (provider_id, models) VALUES (?1, ?2)",
                rusqlite::params!["anthropic", r#"[{"id":"model-a","contextWindow":200000}]"#],
            )
            .unwrap();
    }

    /// The shape of this fixture is copied from a live omp v18 transcript
    /// (content stripped): the padded `title` header with no id, the
    /// `provider/modelId` selector on `model_change`, `xai-oauth` as the
    /// provider, and two `credential_pin` entries. Every one of those is a
    /// difference from Pi that would otherwise read as "unreadable session".
    #[test]
    fn a_live_shaped_omp_transcript_resolves_to_grok() {
        let dir = tempdir().unwrap();
        let path = omp_session(dir.path(), "session-xai-oauth.jsonl");
        let resolved = resolve_with_identity(&omp_pane(&path));
        assert_eq!(
            resolved.resolution,
            Resolution::Subscription(BillingTarget::omp(
                &dir.path().join(".omp/agent"),
                "xai-oauth"
            ))
        );
        let identity = resolved.identity.expect("identity");
        assert_eq!(identity.provider, "Grok");
        assert_eq!(identity.model, "grok-4.6");
        let evidence = resolved.omp.expect("evidence");
        assert_eq!(evidence.provider_id, "xai-oauth");
        // The later of the two pins, and the one recorded for this provider.
        assert_eq!(
            evidence.account_pin.as_deref(),
            Some("bd751891daabc13cfac0194c5ee2078650a9ff08ba1292460627f4d7a0f86e15")
        );
    }

    #[test]
    fn omp_panes_group_by_the_provider_and_account_they_bill() {
        let evidence = crate::herdr::PayerEvidence::from_cache();
        let key = |pane: &AgentPane| crate::herdr::nest_group_key(pane, &evidence);
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        let claude_a = omp_pane(&omp_session(first.path(), "session-anthropic.jsonl"));
        let claude_b = omp_pane(&omp_session(second.path(), "session-anthropic.jsonl"));
        let grok = omp_pane(&omp_session(first.path(), "session-xai-oauth.jsonl"));
        assert!(key(&claude_a).is_some());
        assert!(key(&grok).is_some());
        assert_eq!(key(&claude_a), key(&claude_b));
        assert_ne!(key(&claude_a), key(&grok));
    }

    /// A transcript without a `credential_pin` names no account: two such
    /// sessions on one provider can be two logins or two omp profiles.
    #[test]
    fn omp_panes_without_an_account_pin_stay_standalone() {
        let dir = tempdir().unwrap();
        let path = omp_session(dir.path(), "session-anthropic.jsonl");
        let unpinned = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|line| !line.contains(r#""type":"credential_pin""#))
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        fs::write(&path, unpinned).unwrap();
        let pane = omp_pane(&path);
        let evidence = resolve_with_identity(&pane).omp.expect("evidence");
        assert_eq!(evidence.provider_id, "anthropic");
        assert_eq!(evidence.account_pin, None);
        assert_eq!(
            crate::herdr::nest_group_key(&pane, &crate::herdr::PayerEvidence::from_cache()),
            None
        );
    }

    /// An unpinned omp session whose first reply was served by stored
    /// credential 1 and whose newest reply by `newest` (`None`: a runtime or
    /// config key, which omp leaves unstamped).
    fn omp_unpinned_session(
        dir: &std::path::Path,
        session_id: &str,
        newest: Option<u64>,
    ) -> String {
        use crate::pi::test_support::*;

        let mut lines = header(session_id);
        lines.push(model_change("m0", None, "opencode-go/model-a"));
        lines.push(stamped(
            assistant("a0", "m0", "opencode-go", "model-a", 900),
            1,
        ));
        let reply = assistant("a1", "a0", "opencode-go", "model-a", 950);
        lines.push(match newest {
            Some(credential) => stamped(reply, credential),
            None => reply,
        });
        let sessions = dir.join(".omp/agent/sessions/-workspace");
        fs::create_dir_all(&sessions).unwrap();
        let path = sessions.join(format!("2099-01-01_{session_id}.jsonl"));
        fs::write(&path, jsonl(&lines)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn unpinned_omp_panes_group_by_the_credential_that_served_them() {
        let evidence = crate::herdr::PayerEvidence::from_cache();
        let key = |path: &str| crate::herdr::nest_group_key(&omp_pane(path), &evidence);
        let profile = tempdir().unwrap();
        let other_profile = tempdir().unwrap();
        let credential = |path: &str| {
            resolve_with_identity(&omp_pane(path))
                .omp
                .expect("evidence")
                .credential_id
        };
        let first = omp_unpinned_session(profile.path(), "session-one", Some(1));
        let second = omp_unpinned_session(profile.path(), "session-two", Some(1));
        let rotated = omp_unpinned_session(profile.path(), "session-three", Some(2));
        let elsewhere = omp_unpinned_session(other_profile.path(), "session-four", Some(1));
        let runtime_key = omp_unpinned_session(profile.path(), "session-five", None);
        assert_eq!(credential(&first).as_deref(), Some("1"));
        assert_eq!(credential(&rotated).as_deref(), Some("2"));
        assert!(key(&first).is_some());
        assert_eq!(key(&first), key(&second));
        assert_ne!(key(&first), key(&rotated));
        assert_ne!(key(&first), key(&elsewhere));
        // Credential 1 served this session before an unstamped key took over,
        // so nothing proves it shares a payer with `first`.
        assert_eq!(credential(&runtime_key), None);
        assert_eq!(key(&runtime_key), None);
        // Esc before the first token reached no provider: the tab stays in
        // `first`'s row instead of leaving and rejoining it.
        let escaped = omp_unpinned_session(profile.path(), "session-six", Some(1));
        let mut transcript = fs::read_to_string(&escaped).unwrap();
        transcript.push_str(&crate::pi::test_support::interrupted(
            "a2",
            "a1",
            "opencode-go",
            "model-a",
        ));
        transcript.push('\n');
        fs::write(&escaped, transcript).unwrap();
        assert_eq!(credential(&escaped).as_deref(), Some("1"));
        assert_eq!(key(&escaped), key(&first));
    }

    /// Two omp panes on one provider share its quota target but not a model:
    /// each identity comes from that pane's own transcript, including one long
    /// enough to be read as a window.
    #[test]
    fn omp_panes_on_one_provider_keep_their_own_models() {
        use crate::pi::test_support::*;

        let dir = tempdir().unwrap();
        let short = omp_session(dir.path(), "session-anthropic.jsonl");
        let mut lines = header("session-long");
        lines.push(model_change("m0", None, "anthropic/model-a"));
        lines.push(assistant("a0", "m0", "anthropic", "model-a", 900));
        let (filler, last) = filler_run("f", "a0", crate::pi::MAX_SESSION_BYTES);
        lines.extend(filler);
        lines.push(model_change("m1", Some(&last), "anthropic/model-b"));
        lines.push(assistant("a1", "m1", "anthropic", "model-b", 500));
        lines.push(pin_entry("p1", "a1", "anthropic", "pin-account-two"));
        let long = dir
            .path()
            .join(".omp/agent/sessions/-workspace/2099-01-02_session-long.jsonl");
        fs::write(&long, jsonl(&lines)).unwrap();
        let long = long.to_string_lossy().into_owned();

        let first = resolve_with_identity(&omp_pane(&short));
        let second = resolve_with_identity(&omp_pane(&long));
        for resolved in [&first, &second] {
            assert_eq!(
                resolved.resolution,
                Resolution::Subscription(BillingTarget::omp(
                    &dir.path().join(".omp/agent"),
                    "anthropic"
                ))
            );
        }
        assert_eq!(first.identity.expect("identity").model, "model-a");
        assert_eq!(second.identity.expect("identity").model, "model-b");
        assert_eq!(
            first.omp.expect("evidence").account_pin.as_deref(),
            Some("pin-account-one")
        );
        assert_eq!(
            second.omp.expect("evidence").account_pin.as_deref(),
            Some("pin-account-two")
        );
    }

    /// Every provider omp can name is collected through omp's own usage layer;
    /// the plugin does not need a provider-specific compatibility entry.
    #[test]
    fn an_omp_provider_needs_no_plugin_specific_quota_mapping() {
        let dir = tempdir().unwrap();
        let path = omp_session(dir.path(), "session-openrouter.jsonl");
        let resolved = resolve_omp_with_identity(Some(&path));
        assert_eq!(
            resolved.resolution,
            Resolution::Subscription(BillingTarget::omp(
                &dir.path().join(".omp/agent"),
                "openrouter"
            ))
        );
        assert_eq!(
            resolved.identity.map(|identity| identity.provider),
            Some("openrouter".to_string())
        );
    }

    /// A path outside the agent directory that named it is not evidence.
    #[test]
    fn an_omp_session_outside_its_sessions_tree_resolves_to_nothing() {
        let dir = tempdir().unwrap();
        let stray = dir.path().join("session.jsonl");
        fs::write(&stray, "{}\n").unwrap();
        let resolved = resolve_omp_with_identity(Some(&stray.to_string_lossy()));
        assert_eq!(resolved.resolution, Resolution::Indeterminate);
        assert!(resolved.omp.is_none());
    }

    /// An omp pane routed to Claude must never read the canonical Claude
    /// snapshot, or a Pro seat in omp would display the Max seat's quota.
    #[test]
    fn an_omp_target_caches_apart_from_the_canonical_collector() {
        let agent_dir = std::path::Path::new("/home/u/.omp/agent");
        let omp = BillingTarget::omp(agent_dir, "anthropic");
        let antigravity = BillingTarget::omp(agent_dir, "google-antigravity");
        let canonical = BillingTarget::original_four(Provider::Claude);
        assert_ne!(omp.cache_identity(), canonical.cache_identity());
        assert_ne!(omp.cache_identity(), antigravity.cache_identity());
        // Each omp profile is its own credential pool.
        let profile = BillingTarget::omp(
            std::path::Path::new("/home/u/.omp/profiles/work/agent"),
            "anthropic",
        );
        assert_ne!(omp.cache_identity(), profile.cache_identity());
        assert!(!antigravity.cache_identity().contains("google-antigravity"));
        assert_eq!(omp.credential_scope, CredentialScope::OMP_STORE);
        assert_eq!(omp.original_provider(), None);
    }

    #[test]
    fn a_codex_home_target_caches_apart_from_the_canonical_collector() {
        let alt = BillingTarget::codex_home(std::path::Path::new("/home/u/.codex-alt"));
        let work = BillingTarget::codex_home(std::path::Path::new("/home/u/.codex-work"));
        let canonical = BillingTarget::original_four(Provider::Codex);
        assert_ne!(alt.cache_identity(), canonical.cache_identity());
        assert_ne!(alt.cache_identity(), work.cache_identity());
        assert!(!alt.cache_identity().contains("codex-alt"));
        assert_eq!(alt.billing, Provider::Codex);
        // Not refreshed through the provider list, which reads the canonical login.
        assert_eq!(alt.original_provider(), None);
        assert_eq!(canonical.original_provider(), Some(Provider::Codex));
    }

    #[test]
    fn a_codex_pane_routes_by_the_home_its_process_runs_with() {
        let home = std::path::Path::new("/home/u/.codex-alt");
        let route = |codex_home| {
            let mut pane = pane(Harness::Codex, None);
            pane.codex_home = codex_home;
            resolve_with_identity(&pane).resolution
        };
        assert_eq!(
            route(CodexHome::Other(home.to_path_buf())),
            Resolution::Subscription(BillingTarget::codex_home(home))
        );
        assert_eq!(
            route(CodexHome::Canonical),
            Resolution::Subscription(BillingTarget::original_four(Provider::Codex))
        );
        // A home that could not be read is never billed as the plugin's login.
        assert_eq!(route(CodexHome::Unknown), Resolution::Indeterminate);
    }

    #[test]
    fn original_four_panes_resolve_to_canonical_targets() {
        for (harness, provider) in [
            (Harness::Claude, Provider::Claude),
            (Harness::Codex, Provider::Codex),
            (Harness::Grok, Provider::Grok),
            (Harness::Agy, Provider::Agy),
        ] {
            assert_eq!(
                resolve(&pane(harness, Some("thread-1"))),
                Resolution::Subscription(BillingTarget::original_four(provider))
            );
        }
    }

    #[test]
    fn pi_path_route_reuses_only_a_proved_canonical_codex_scope() {
        let directory = tempdir().unwrap();
        let agent = directory.path().join("agent");
        let sessions = directory.path().join("sessions/project");
        fs::create_dir_all(&agent).unwrap();
        fs::create_dir_all(&sessions).unwrap();
        fs::copy(pi_fixture("auth-matching.json"), agent.join("auth.json")).unwrap();
        let session_path = sessions.join("2026-08-29T00-00-00-000Z_session-codex.jsonl");
        fs::copy(pi_fixture("session-codex.jsonl"), &session_path).unwrap();
        let paths = PiPaths::from_dirs(agent, directory.path().join("sessions"));
        let session = crate::herdr::AgentSession {
            kind: Some("path".to_string()),
            value: session_path.to_string_lossy().into_owned(),
        };

        let resolved = resolve_pi_with_identity(Some(&session), Some(paths.clone()), || {
            Some("account-same".to_string())
        });
        assert_eq!(
            resolved
                .identity
                .as_ref()
                .map(|identity| (identity.provider.as_str(), identity.model.as_str())),
            Some(("Codex", "model-b"))
        );
        let resolution = resolved.resolution;
        assert_eq!(
            resolution,
            Resolution::Subscription(BillingTarget::original_four(Provider::Codex))
        );
        let Resolution::Subscription(target) = resolution else {
            panic!("expected canonical Codex route")
        };
        assert_eq!(target.credential_scope, CredentialScope::CANONICAL);
        assert_eq!(target.cache_identity(), Provider::Codex.source());

        assert_eq!(
            resolve_pi_with_identity(Some(&session), Some(paths), || {
                Some("different-account".to_string())
            })
            .resolution,
            Resolution::Indeterminate
        );
    }

    #[test]
    fn pi_rejects_an_id_shaped_session_reference() {
        let session = crate::herdr::AgentSession {
            kind: Some("id".to_string()),
            value: "session-codex".to_string(),
        };
        assert_eq!(
            resolve_pi_with_identity(Some(&session), None, || {
                Some("account-same".to_string())
            })
            .resolution,
            Resolution::Indeterminate
        );
    }

    #[test]
    fn exact_go_session_is_subscription_in_opencode_store_scope() {
        let auth = parse_auth_json(
            br#"{"opencode-go":{"type":"api","key":"placeholder"},"anthropic":{"type":"api","key":"placeholder"}}"#,
        )
        .unwrap();
        let lookup = SessionLookup::Found(SessionEvidence {
            session_id: "ses_go".to_string(),
            provider_id: Some("opencode-go".to_string()),
            model_id: Some("kimi-k2.5".to_string()),
            context_tokens: None,
        });
        let resolution = classify_opencode(lookup, Ok(&auth), false);
        assert_eq!(
            resolution,
            Resolution::Subscription(BillingTarget::opencode_go())
        );
        let Resolution::Subscription(target) = resolution else {
            panic!("expected subscription");
        };
        assert_eq!(target.billing, Provider::OpenCodeGo);
        assert_eq!(target.credential_scope, CredentialScope::OPENCODE_STORE);
        assert_eq!(target.cache_identity(), "opencode-go.opencode-store");
    }

    #[test]
    fn exact_opencode_session_exposes_identity_and_context_without_a_subscription() {
        let directory = tempdir().unwrap();
        let paths = write_opencode(
            directory.path(),
            r#"{}"#,
            &[(
                "ses_free",
                r#"{"role":"assistant","providerID":"opencode","modelID":"big-pickle","tokens":{"input":11424,"output":10,"reasoning":0,"cache":{"read":0,"write":0}}}"#,
            )],
        );
        fs::write(
            &paths.models,
            br#"{"opencode":{"models":{"big-pickle":{"limit":{"context":200000}}}}}"#,
        )
        .unwrap();

        let resolved = resolve_opencode_with_identity(Some("ses_free"), Some(paths));
        assert_eq!(resolved.resolution, Resolution::Indeterminate);
        assert_eq!(
            resolved
                .identity
                .as_ref()
                .map(|identity| (identity.provider.as_str(), identity.model.as_str())),
            Some(("OpenCode", "big-pickle"))
        );
        assert_eq!(
            resolved
                .context
                .as_ref()
                .map(|context| context.used_percent),
            Some(5.717)
        );
    }

    #[test]
    fn known_payg_backend_with_api_key_is_no_subscription() {
        let auth = parse_auth_json(br#"{"anthropic":{"type":"api","key":"placeholder"}}"#).unwrap();
        let lookup = SessionLookup::Found(SessionEvidence {
            session_id: "ses_payg".to_string(),
            provider_id: Some("anthropic".to_string()),
            model_id: Some("claude-sonnet-4".to_string()),
            context_tokens: None,
        });
        assert_eq!(
            classify_opencode(lookup, Ok(&auth), false),
            Resolution::NoSubscription
        );
    }

    #[test]
    fn any_keyed_backend_is_no_subscription_without_a_provider_name_list() {
        // models.dev carries 200+ OpenCode backends and adds more over time.
        // Classification comes from the session's own credential, so a backend
        // nobody enumerated still resolves correctly.
        for provider_id in [
            "togetherai",
            "fireworks-ai",
            "moonshotai",
            "a-backend-added-tomorrow",
        ] {
            let auth = parse_auth_json(
                format!(r#"{{"{provider_id}":{{"type":"api","key":"placeholder"}}}}"#).as_bytes(),
            )
            .unwrap();
            let lookup = SessionLookup::Found(SessionEvidence {
                session_id: "ses_payg".to_string(),
                provider_id: Some(provider_id.to_string()),
                model_id: None,
                context_tokens: None,
            });
            assert_eq!(
                classify_opencode(lookup, Ok(&auth), false),
                Resolution::NoSubscription,
                "{provider_id}"
            );
        }
    }

    #[test]
    fn an_oauth_backend_is_preserved_rather_than_cleared() {
        // A subscription login this plugin cannot read yet must not have its
        // pane metadata cleared as if it were confirmed pay-as-you-go.
        let auth = parse_auth_json(br#"{"github-copilot":{"type":"oauth"}}"#).unwrap();
        let lookup = SessionLookup::Found(SessionEvidence {
            session_id: "ses_oauth".to_string(),
            provider_id: Some("github-copilot".to_string()),
            model_id: None,
            context_tokens: None,
        });
        assert_eq!(
            classify_opencode(lookup, Ok(&auth), false),
            Resolution::Indeterminate
        );
    }

    #[test]
    fn missing_session_is_indeterminate_even_with_exactly_one_credential() {
        let auth =
            parse_auth_json(br#"{"opencode-go":{"type":"api","key":"placeholder"}}"#).unwrap();
        assert!(auth.get("opencode-go").is_some());
        assert!(auth.get("anthropic").is_none());
        assert_eq!(
            classify_opencode(SessionLookup::Missing, Ok(&auth), false),
            Resolution::Indeterminate
        );
        assert_eq!(
            classify_opencode(SessionLookup::Unreadable, Ok(&auth), false),
            Resolution::Indeterminate
        );
    }

    #[test]
    fn malformed_auth_or_db_is_indeterminate() {
        let lookup = SessionLookup::Found(SessionEvidence {
            session_id: "ses_go".to_string(),
            provider_id: Some("opencode-go".to_string()),
            model_id: None,
            context_tokens: None,
        });
        assert_eq!(
            classify_opencode(lookup.clone(), Err(AuthReadError), false),
            Resolution::Indeterminate
        );
        assert_eq!(
            classify_opencode(SessionLookup::Unreadable, Err(AuthReadError), true),
            Resolution::Indeterminate
        );
    }

    #[test]
    fn env_go_key_is_only_evidence_for_an_approved_go_route() {
        let empty = parse_auth_json(br#"{}"#).unwrap();
        let go = SessionLookup::Found(SessionEvidence {
            session_id: "ses_go".to_string(),
            provider_id: Some("opencode-go".to_string()),
            model_id: None,
            context_tokens: None,
        });
        assert_eq!(
            classify_opencode(go, Ok(&empty), true),
            Resolution::Subscription(BillingTarget::opencode_go())
        );
        let payg = SessionLookup::Found(SessionEvidence {
            session_id: "ses_payg".to_string(),
            provider_id: Some("anthropic".to_string()),
            model_id: None,
            context_tokens: None,
        });
        assert_eq!(
            classify_opencode(payg, Ok(&empty), true),
            Resolution::Indeterminate
        );
    }

    #[test]
    fn a_console_login_is_evidence_only_for_a_go_session() {
        let empty = parse_auth_json(br#"{}"#).unwrap();
        let session = |provider: &str| {
            SessionLookup::Found(SessionEvidence {
                session_id: "ses".to_string(),
                provider_id: Some(provider.to_string()),
                model_id: None,
                context_tokens: None,
            })
        };
        let go = Resolution::Subscription(BillingTarget::opencode_go());
        assert_eq!(
            classify_opencode_with_console(session("opencode-go"), Ok(&empty), false, || false),
            Resolution::Indeterminate
        );
        assert_eq!(
            classify_opencode_with_console(session("opencode-go"), Ok(&empty), false, || true),
            go
        );
        assert_eq!(
            classify_opencode_with_console(
                session("opencode-go"),
                Err(AuthReadError),
                false,
                || true
            ),
            go
        );
        let oauth =
            parse_auth_json(br#"{"opencode-go":{"type":"oauth","access":"a","refresh":"r"}}"#)
                .unwrap();
        assert_eq!(
            classify_opencode_with_console(session("opencode-go"), Ok(&oauth), false, || true),
            go
        );
        assert_eq!(
            classify_opencode_with_console(session("anthropic"), Ok(&empty), false, || {
                unreachable!()
            }),
            Resolution::Indeterminate
        );
    }

    #[test]
    fn an_opencode_2_go_session_resolves_through_the_console_login() {
        let dir = tempdir().unwrap();
        let paths = write_opencode_v2(
            dir.path(),
            "{}",
            &[(
                "ses_go",
                "assistant",
                r#"{"model":{"id":"model-a","providerID":"opencode-go"}}"#,
            )],
        );
        crate::opencode::write_credential_fixture_db(
            &paths.db,
            &[(
                "cred_1",
                "opencode",
                r#"{"type":"oauth","methodID":"device","access":"st_access","metadata":{"accountID":"acc_1","orgID":"wrk_1"}}"#,
            )],
        )
        .unwrap();
        let go = Resolution::Subscription(BillingTarget::opencode_go());
        assert_eq!(
            resolve_opencode_with_identity(Some("ses_go"), Some(paths.clone())).resolution,
            go
        );
        fs::remove_file(&paths.auth).unwrap();
        assert_eq!(
            resolve_opencode_with_identity(Some("ses_go"), Some(paths)).resolution,
            go
        );
    }

    /// A device login that is no longer the console connection OpenCode serves
    /// with is not evidence that it pays for a Go session.
    #[test]
    fn an_inactive_console_login_does_not_prove_a_go_session() {
        let dir = tempdir().unwrap();
        let paths = write_opencode_v2(
            dir.path(),
            "{}",
            &[(
                "ses_go",
                "assistant",
                r#"{"model":{"id":"model-a","providerID":"opencode-go"}}"#,
            )],
        );
        crate::opencode::write_credential_fixture_db(
            &paths.db,
            &[
                (
                    "cred_device",
                    "opencode",
                    r#"{"type":"oauth","methodID":"device","access":"st_access","metadata":{"accountID":"acc_1","orgID":"wrk_1"}}"#,
                ),
                (
                    "cred_key",
                    "opencode",
                    r#"{"type":"key","key":"sk-service"}"#,
                ),
            ],
        )
        .unwrap();
        rusqlite::Connection::open(&paths.db)
            .unwrap()
            .execute("UPDATE credential SET active = (id = 'cred_key')", [])
            .unwrap();
        assert_eq!(
            resolve_opencode_with_identity(Some("ses_go"), Some(paths)).resolution,
            Resolution::Indeterminate
        );
    }

    #[test]
    fn one_disk_credential_does_not_attribute_a_different_backend() {
        let auth =
            parse_auth_json(br#"{"opencode-go":{"type":"api","key":"placeholder"}}"#).unwrap();
        let lookup = SessionLookup::Found(SessionEvidence {
            session_id: "ses_payg".to_string(),
            provider_id: Some("anthropic".to_string()),
            model_id: None,
            context_tokens: None,
        });
        assert_eq!(
            classify_opencode(lookup, Ok(&auth), false),
            Resolution::Indeterminate
        );
    }

    #[test]
    fn opencode_paths_resolve_go_and_payg_from_local_files() {
        let directory = tempdir().unwrap();
        let paths = write_opencode(
            directory.path(),
            r#"{"opencode-go":{"type":"api","key":"placeholder"},"anthropic":{"type":"api","key":"placeholder"}}"#,
            &[
                (
                    "ses_go",
                    r#"{"role":"assistant","providerID":"opencode-go","modelID":"kimi-k2.5"}"#,
                ),
                (
                    "ses_payg",
                    r#"{"role":"assistant","providerID":"anthropic","modelID":"sonnet"}"#,
                ),
            ],
        );
        assert_eq!(
            resolve_opencode_with_identity(Some("ses_go"), Some(paths.clone())).resolution,
            Resolution::Subscription(BillingTarget::opencode_go())
        );
        assert_eq!(
            resolve_opencode_with_identity(Some("ses_payg"), Some(paths.clone())).resolution,
            Resolution::NoSubscription
        );
        assert_eq!(
            resolve_opencode_with_identity(Some("ses_absent"), Some(paths)).resolution,
            Resolution::Indeterminate
        );
    }

    /// A session created after the OpenCode 2 upgrade lives only in
    /// `session_v2`/`session_message`, so the billing decision has to read that
    /// layout instead of the migrated v1 tables.
    #[test]
    fn opencode_v2_sessions_resolve_go_and_payg_from_the_new_tables() {
        let directory = tempdir().unwrap();
        let paths = write_opencode_v2(
            directory.path(),
            r#"{"opencode-go":{"type":"api","key":"placeholder"},"anthropic":{"type":"api","key":"placeholder"}}"#,
            &[
                (
                    "ses_go_v2",
                    "assistant",
                    r#"{"model":{"id":"kimi-k2.5","providerID":"opencode-go"}}"#,
                ),
                (
                    "ses_payg_v2",
                    "assistant",
                    r#"{"model":{"id":"sonnet","providerID":"anthropic"}}"#,
                ),
            ],
        );

        let go = resolve_opencode_with_identity(Some("ses_go_v2"), Some(paths.clone()));
        assert_eq!(
            go.resolution,
            Resolution::Subscription(BillingTarget::opencode_go())
        );
        let identity = go.identity.expect("identity");
        assert_eq!(identity.provider, "OpenCode Go");
        assert_eq!(identity.model, "kimi-k2.5");

        assert_eq!(
            resolve_opencode_with_identity(Some("ses_payg_v2"), Some(paths)).resolution,
            Resolution::NoSubscription
        );
    }

    #[test]
    fn pane_without_session_id_is_never_guessed_from_credentials() {
        let directory = tempdir().unwrap();
        let _paths = write_opencode(
            directory.path(),
            r#"{"opencode-go":{"type":"api","key":"placeholder"}}"#,
            &[(
                "ses_go",
                r#"{"role":"assistant","providerID":"opencode-go","modelID":"kimi-k2.5"}"#,
            )],
        );
        assert_eq!(
            resolve_opencode_with_identity(
                None,
                Some(OpenCodePaths::from_dir(directory.path().join("opencode")))
            )
            .resolution,
            Resolution::Indeterminate
        );
    }

    fn write_mimo_fixture(
        directory: &std::path::Path,
        sessions: &[(&str, &str, Option<&str>, i64)],
        messages: &[(&str, &str)],
        parts: &[(&str, &str)],
    ) -> crate::mimo::MimoPaths {
        let paths = crate::mimo::MimoPaths::from_dir(directory);
        let connection = rusqlite::Connection::open(&paths.db).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE session (
                    id TEXT PRIMARY KEY,
                    parent_id TEXT,
                    directory TEXT NOT NULL DEFAULT '',
                    title TEXT NOT NULL DEFAULT '',
                    time_updated INTEGER NOT NULL DEFAULT 1
                );
                CREATE TABLE message (
                    id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    agent_id TEXT NOT NULL DEFAULT 'main',
                    time_created INTEGER NOT NULL,
                    data TEXT NOT NULL
                );
                CREATE TABLE part (
                    id TEXT PRIMARY KEY,
                    message_id TEXT NOT NULL,
                    session_id TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    data TEXT NOT NULL
                );",
            )
            .unwrap();
        for (id, directory_path, parent, time_updated) in sessions {
            connection
                .execute(
                    "INSERT INTO session (id, directory, parent_id, title, time_updated)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![
                        *id,
                        *directory_path,
                        parent,
                        format!("Topic for {id}"),
                        *time_updated
                    ],
                )
                .unwrap();
        }
        for (index, (session_id, data)) in messages.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO message (id, session_id, time_created, data)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![format!("msg_{index}"), *session_id, index as i64 + 1, *data],
                )
                .unwrap();
        }
        for (index, (session_id, data)) in parts.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO part (id, message_id, session_id, time_created, data)
                     VALUES (?1, 'msg_0', ?2, ?3, ?4)",
                    rusqlite::params![format!("prt_{index}"), *session_id, index as i64 + 1, *data],
                )
                .unwrap();
        }
        std::fs::write(
            &paths.models,
            r#"{"xiaomi":{"models":{"mimo-v2.6-pro":{"limit":{"context":1048576}}}}}"#,
        )
        .unwrap();
        paths
    }

    #[test]
    fn a_mimo_session_exposes_identity_context_and_topic_without_a_subscription() {
        let directory = tempdir().unwrap();
        let paths = write_mimo_fixture(
            directory.path(),
            &[("ses_1", "/proj", None, 100)],
            &[(
                "ses_1",
                r#"{"role":"assistant","providerID":"xiaomi","modelID":"mimo-v2.6-pro"}"#,
            )],
            &[(
                "ses_1",
                r#"{"type":"step-finish","tokens":{"input":5299,"output":10,"reasoning":0,"cache":{"read":71424,"write":0}}}"#,
            )],
        );
        // Occupancy 76733 / usable floor(1048576*0.9)=943718 ≈ 8.13%
        let resolved = resolve_mimo_with_identity(None, "/proj", Some(paths));
        assert_eq!(resolved.resolution, Resolution::NoSubscription);
        let identity = resolved.identity.expect("identity");
        assert_eq!(identity.provider, "MiMo");
        assert_eq!(identity.model, "mimo-v2.6-pro");
        let context = resolved.context.expect("context");
        let compact = (1_048_576.0_f64 * 0.9).floor() as u64;
        assert!((context.used_percent - 76_733.0 / compact as f64 * 100.0).abs() < 0.01);
        assert!(context.cache.is_none());
        assert_eq!(resolved.session_summary.as_deref(), Some("Topic for ses_1"));
    }

    #[test]
    fn an_ambiguous_mimo_cwd_publishes_no_model_context_or_topic() {
        let directory = tempdir().unwrap();
        let paths = write_mimo_fixture(
            directory.path(),
            &[
                ("ses_a", "/proj", None, 1000),
                ("ses_b", "/proj", None, 1000),
            ],
            &[],
            &[],
        );
        let resolved = resolve_mimo_with_identity(None, "/proj", Some(paths));
        assert_eq!(resolved.resolution, Resolution::Indeterminate);
        let identity = resolved.identity.expect("harness still named");
        assert_eq!(identity.provider, "MiMo");
        assert_eq!(identity.model, "");
        assert!(resolved.context.is_none());
        assert!(resolved.session_summary.is_none());
    }

    use crate::dsh::PaneProcess;

    fn deepseek_store(provider: &str) -> (tempfile::TempDir, crate::dsh::DshPaths, String) {
        let dir = tempdir().unwrap();
        let home = dir.path().join("dsh");
        let id = "271e52ae-85b6-4965-a081-357c945d9ac4".to_string();
        let session = home.join("sessions/--work--").join(&id);
        fs::create_dir_all(&session).unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let rows = [
            format!(
                r#"{{"type":"session","version":4,"id":"{id}","createdAt":1,"cwd":"{}","isSeeded":false,"delegationDepth":0}}"#,
                project.display()
            ),
            format!(
                r#"{{"type":"request/context","seq":1,"time":1,"data":{{"provider":"{provider}","model":"deepseek-flash","contextWindow":1000000}}}}"#
            ),
            format!(
                r#"{{"type":"assistant/message","seq":2,"time":2,"data":{{"message":{{"source":{{"provider":"{provider}","model":"deepseek-flash"}}}},"usage":{{"inputTokens":1000,"outputTokens":500,"cacheReadTokens":98500,"cacheWriteTokens":0,"totalTokens":100000}}}}}}"#
            ),
            r#"{"type":"session/title","seq":3,"time":3,"data":{"title":"Ship it"}}"#.to_string(),
        ];
        fs::write(session.join("session.v4.jsonl"), rows.join("\n") + "\n").unwrap();
        fs::write(home.join(".env"), "DEEPSEEK_API_KEY=sk-test\n").unwrap();
        let paths = crate::dsh::DshPaths::at(home, dir.path().join("tui"));
        (dir, paths, id)
    }

    #[test]
    fn deepseek_official_session_bills_the_stored_key() {
        let (_dir, paths, id) = deepseek_store("deepseek-official");
        let resolved =
            resolve_deepseek_with_identity(Some(&id), &PaneProcess::default(), Some(paths));
        assert_eq!(
            resolved.resolution,
            Resolution::Subscription(BillingTarget::deepseek_api())
        );
        let identity = resolved.identity.unwrap();
        assert_eq!(
            (identity.provider.as_str(), identity.model.as_str()),
            ("DeepSeek", "deepseek-flash")
        );
        assert_eq!(resolved.session_summary.as_deref(), Some("Ship it"));
        let context = resolved.context.unwrap();
        assert!((context.used_percent - 10.0).abs() < 1e-9);
        assert_eq!(context.session_tokens, Some(100_000));
        let cache = context.cache.unwrap();
        assert!(
            (cache.session_totals.unwrap().hit_percent - 98_500.0 / 99_500.0 * 100.0).abs() < 1e-9
        );
    }

    #[test]
    fn deepseek_launch_env_override_withholds_the_balance_even_with_a_herdr_session() {
        let (_dir, paths, id) = deepseek_store("deepseek-official");
        let process = PaneProcess {
            launch_env_overrides: true,
            ..PaneProcess::default()
        };
        let resolved = resolve_deepseek_with_identity(Some(&id), &process, Some(paths));
        assert_eq!(resolved.resolution, Resolution::NoSubscription);
        assert!(resolved.context.is_some(), "session fields still publish");
    }

    #[test]
    fn deepseek_session_proven_by_the_pane_process_resolves() {
        let (_dir, paths, id) = deepseek_store("deepseek-official");
        let process = PaneProcess {
            session_id: Some(id),
            ..PaneProcess::default()
        };
        let resolved = resolve_deepseek_with_identity(None, &process, Some(paths));
        assert_eq!(
            resolved.resolution,
            Resolution::Subscription(BillingTarget::deepseek_api())
        );
        assert_eq!(resolved.session_summary.as_deref(), Some("Ship it"));
    }

    #[test]
    fn deepseek_account_route_shows_no_balance() {
        let (_dir, paths, id) = deepseek_store("deepseek-account");
        let resolved =
            resolve_deepseek_with_identity(Some(&id), &PaneProcess::default(), Some(paths));
        assert_eq!(resolved.resolution, Resolution::NoSubscription);
        assert_eq!(resolved.identity.unwrap().provider, "DeepSeek");
        assert!(resolved.context.is_some());
    }

    #[test]
    fn deepseek_on_another_backend_names_that_backend() {
        let (_dir, paths, id) = deepseek_store("openai-codex");
        let resolved =
            resolve_deepseek_with_identity(Some(&id), &PaneProcess::default(), Some(paths));
        assert_eq!(resolved.resolution, Resolution::NoSubscription);
        assert_eq!(resolved.identity.unwrap().provider, "openai-codex");
    }

    #[test]
    fn deepseek_without_a_session_keeps_the_harness_name_only() {
        let (_dir, paths, _id) = deepseek_store("deepseek-official");
        let resolved = resolve_deepseek_with_identity(
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
            &PaneProcess::default(),
            Some(paths),
        );
        assert_eq!(resolved.resolution, Resolution::Indeterminate);
        let identity = resolved.identity.unwrap();
        assert_eq!(
            (identity.provider.as_str(), identity.model.as_str()),
            ("DeepSeek", "")
        );
        assert!(resolved.context.is_none());
    }
}
