//! Capacity follows the admitted billing route, never a later model handshake.
use super::*;
use crate::error::DaemonError;
use rsi_common::provider_resources::{FrozenResourceRoute, SessionResourceRoute};

/// Daemon-authored facts committed with the invocation that first admits them.
pub struct SessionLaunchFacts {
    pub session: Uuid,
    pub route: SessionResourceRoute,
    pub binding: Option<crate::store::operator_settings::SessionCustomProviderBinding>,
}

impl SessionLaunchFacts {
    pub(crate) fn persist(&self, store: &Store) -> Result<()> {
        let existing = store
            .get_daemon_setting(&key(self.session))?
            .map(|raw| serde_json::from_str::<FrozenResourceRoute>(&raw))
            .transpose()?;
        if !matches!(existing, Some(FrozenResourceRoute::Route(_))) {
            let mut route = SessionResourceRoute::new(
                self.route.runtime,
                self.route.model.as_deref(),
                self.route.base_url.as_deref(),
            )
            .map_err(|code| DaemonError::InvalidParam(code.into()))?;
            route.requires_endpoint_credential |= self.route.requires_endpoint_credential;
            route.legacy_ambiguous = self.route.legacy_ambiguous;
            if self.route.endpoint_origin_only
                || self.binding.as_ref().is_some_and(|binding| {
                    binding.custom_provider_id.is_none() || !binding.uses_saved_endpoint
                })
            {
                route
                    .retain_endpoint_origin()
                    .map_err(|code| DaemonError::InvalidParam(code.into()))?;
            }
            store.set_daemon_setting(
                &key(self.session),
                &serde_json::to_string(&FrozenResourceRoute::Route(route))?,
            )?;
        }
        if let Some(binding) = &self.binding {
            store.set_session_custom_provider_binding(self.session, binding)?;
        }
        Ok(())
    }
}

fn key(session: Uuid) -> String {
    format!("session_resource_provider.{session}")
}

impl Store {
    /// Fixture for a known admitted route. Production writes its facts only in
    /// the invocation admission transaction, together with its endpoint binding.
    #[cfg(any(test, feature = "test-seam"))]
    pub fn freeze_session_resource_provider(
        &self,
        session: Uuid,
        runtime: SessionProvider,
        model: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<()> {
        if let Some(raw) = self.get_daemon_setting(&key(session))? {
            let _: FrozenResourceRoute = serde_json::from_str(&raw)?;
            return Ok(());
        }
        let route = FrozenResourceRoute::Route(
            SessionResourceRoute::new(runtime, model, base_url)
                .map_err(|code| DaemonError::InvalidParam(code.into()))?,
        );
        self.set_daemon_setting(&key(session), &serde_json::to_string(&route)?)
    }

    /// Reconstruct legacy dispatch where possible. Missing original evidence
    /// keeps every plausible capacity bucket while allowing the stored runtime
    /// to continue. Unaffected runtimes keep their continuation behavior.
    pub fn session_resource_launch_route(
        &self,
        session: Uuid,
        runtime: SessionProvider,
    ) -> Result<Option<SessionResourceRoute>> {
        let frozen = self
            .get_daemon_setting(&key(session))?
            .map(|raw| serde_json::from_str::<FrozenResourceRoute>(&raw))
            .transpose()?;
        if let Some(FrozenResourceRoute::Route(route)) = frozen {
            return Ok(Some(route));
        }
        if !matches!(runtime, SessionProvider::Claude | SessionProvider::Harness) {
            return Ok(None);
        }
        let admitted = self.first_session_resource_tuple(session, runtime)?;
        let binding = self.resolve_session_custom_provider_binding(session)?;
        SessionResourceRoute::legacy(
            runtime,
            admitted,
            binding.map(|b| b.base_url),
            frozen.map(|fact| fact.provider()),
            self.get_session(session)?
                .as_ref()
                .and_then(|row| row.model.as_deref()),
        )
        .map(Some)
        .map_err(|code| DaemonError::InvalidParam(code.into()))
    }

    /// The deciding window and billing provider, including conservative legacy
    /// holds. Notices and reset deadlines use the same identity as admission.
    pub fn session_resource_window_hold(
        &self,
        session: &Session,
        now: DateTime<Utc>,
    ) -> Result<Option<(SessionProvider, ProviderUsageWindowHold)>> {
        let account = self.session_rate_limit_account(session.provider, session.id)?;
        self.session_resource_window_hold_for(session, account, now)
    }

    pub(in crate::store) fn session_resource_window_hold_for(
        &self,
        session: &Session,
        account: Option<Uuid>,
        now: DateTime<Utc>,
    ) -> Result<Option<(SessionProvider, ProviderUsageWindowHold)>> {
        self.session_resource_providers(session.id, session.provider, session.model.as_deref())?
            .window_hold(|provider| {
                self.provider_usage_window_hold_for_model(
                    provider,
                    account,
                    session.model.as_deref(),
                    now,
                )
            })
    }

    pub(crate) fn manager_resource_gate_for_seat(
        &self,
        config: &HarnessManagerConfigV1,
        session: &Session,
    ) -> Result<()> {
        self.session_resource_providers(session.id, session.provider, session.model.as_deref())?
            .iter()
            .try_for_each(|provider| {
                self.manager_v2_resource_gate(config, None, provider, Some(session.id))
            })
    }

    pub(crate) fn manager_resource_provider(
        &self,
        session: Option<Uuid>,
        runtime: SessionProvider,
        model: Option<&str>,
    ) -> Result<SessionProvider> {
        match session {
            Some(id) => Ok(self.session_resource_providers(id, runtime, model)?.primary),
            None => Ok(resource_provider(runtime, model)),
        }
    }

    pub(super) fn session_resource_providers(
        &self,
        session: Uuid,
        runtime: SessionProvider,
        model: Option<&str>,
    ) -> Result<ResourceProviders> {
        // Only these runtimes have a model-dependent billing alias. Avoid
        // per-member route lookups for every unaffected provider in a cohort.
        if !matches!(runtime, SessionProvider::Claude | SessionProvider::Harness) {
            return Ok(ResourceProviders::exact(runtime));
        }
        if let Some(raw) = self.get_daemon_setting(&key(session))? {
            return Ok(serde_json::from_str::<FrozenResourceRoute>(&raw)?.resources());
        }
        let admitted = self.first_session_resource_tuple(session, runtime)?;
        // The first admitted lifecycle tuple fixes a legacy session's billing
        // identity across later continuations as well as model handshakes.
        let (runtime, model) = admitted
            .as_ref()
            .map_or((runtime, model), |(provider, model)| {
                (*provider, model.as_deref())
            });
        let binding = if runtime == SessionProvider::Harness {
            self.resolve_session_custom_provider_binding(session)?
        } else {
            None
        };
        Ok(ResourceProviders::legacy(
            runtime,
            model,
            binding.as_ref().map(|b| b.base_url.as_str()),
            admitted.is_some(),
        ))
    }

    fn first_session_resource_tuple(
        &self,
        session: Uuid,
        runtime: SessionProvider,
    ) -> Result<Option<(SessionProvider, Option<String>)>> {
        let helpers =
            rsi_common::model_control::ModelInvocationPurpose::background_helper_json_array();
        let admitted: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT provider,model FROM model_invocations WHERE session_id=?1
             AND admission_status='admitted' AND purpose NOT IN (SELECT value FROM json_each(?2))
             AND trigger_source!='legacy_backfill'
             ORDER BY created_at, id LIMIT 1",
                params![session.to_string(), helpers],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(admitted.map(|(provider, model)| {
            (
                provider
                    .as_deref()
                    .and_then(super::super::row_mappers::admission_gate_provider)
                    .unwrap_or(runtime),
                model,
            )
        }))
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-03")
))]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_claude_session_uses_the_window_for_its_model_family() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 11, 24, 0, 19, 32).unwrap();
        let until = now + chrono::Duration::hours(1);
        let mut snapshot = crate::provider_exhaustion::rate_limit_snapshot(
            SessionProvider::Claude,
            "rate_limit_event",
            &json!({"rate_limit_info": {
                "status": "rejected",
                "rateLimitType": "seven_day_fable",
                "resetsAt": until.timestamp()
            }}),
        )
        .unwrap();
        snapshot.observed_at = now;
        store
            .upsert_provider_rate_limit_snapshot(&snapshot, None)
            .unwrap();
        let mut session = crate::store::tests::make_test_session();
        session.provider = SessionProvider::Claude;
        session.model = Some("claude-fable-5-2".into());
        store.insert_session(&session).unwrap();
        let (provider, hold) = store
            .session_resource_window_hold(&session, now)
            .unwrap()
            .unwrap();
        assert_eq!((provider, hold.until), (SessionProvider::Claude, until));
        session.model = Some("claude-opus-5-5".into());
        assert_eq!(
            store.session_resource_window_hold(&session, now).unwrap(),
            None
        );
    }
}
