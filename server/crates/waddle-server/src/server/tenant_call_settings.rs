//! The call settings a tenant sets by policy in its manifest's `calls` block,
//! and the one place the server resolves what applies to a tenant.
//!
//! [`DeploymentCallSettings`] is the deployment's side, read from the
//! environment at startup: the value of each setting for a tenant that sets
//! none, and the bounds no tenant may cross. [`DeploymentCallSettings::resolve`]
//! turns a manifest's `calls` block into the tenant's [`TenantCallSettings`],
//! or refuses it. Features read the result through
//! [`TenantHostResolver::call_settings`](crate::server::tenant_routing::TenantHostResolver::call_settings);
//! nothing here enforces a setting. See `docs/operations/tenant-calls.md`.

use std::env::VarError;

use serde::{Deserialize, Serialize};

use crate::server::tenancy_bootstrap::TenantCallsSpec;
use crate::server::tenant_calls::{whole_number_var, InvalidTenantCalls};

/// Shortest lifetime a guest invitation may be limited to, in seconds.
pub const MIN_GUEST_INVITATION_LIFETIME_SECONDS: u32 = 60;

const RECORDING_ENABLED_ENV: &str = "WADDLE_CALLS_DEFAULT_RECORDING_ENABLED";
const RECORDING_RETENTION_DAYS_ENV: &str = "WADDLE_CALLS_DEFAULT_RECORDING_RETENTION_DAYS";
const MAX_RECORDING_RETENTION_DAYS_ENV: &str = "WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS";
const CAPTIONS_ENABLED_ENV: &str = "WADDLE_CALLS_DEFAULT_CAPTIONS_ENABLED";
const DEFAULT_LANGUAGE_ENV: &str = "WADDLE_CALLS_DEFAULT_LANGUAGE";
const GUESTS_ENABLED_ENV: &str = "WADDLE_CALLS_DEFAULT_GUESTS_ENABLED";
const VISITORS_ENABLED_ENV: &str = "WADDLE_CALLS_DEFAULT_VISITORS_ENABLED";
const AUDIT_RETENTION_DAYS_ENV: &str = "WADDLE_AUDIT_RETENTION_DEFAULT_DAYS";
const MIN_AUDIT_RETENTION_DAYS_ENV: &str = "WADDLE_AUDIT_RETENTION_MIN_DAYS";
const MAX_GUEST_INVITATION_LIFETIME_ENV: &str =
    "WADDLE_CALLS_MAX_GUEST_INVITATION_LIFETIME_SECONDS";
const MAX_CONCURRENT_RECORDINGS_ENV: &str = "WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_RECORDINGS";
const MAX_CONCURRENT_CAPTIONED_CALLS_ENV: &str =
    "WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_CAPTIONED_CALLS";

/// A language tag such as `en` or `nb-NO`: a primary subtag of two to eight
/// letters, then subtags of one to eight letters or digits, 35 characters at
/// most. The shape only; whether a feature supports the language is that
/// feature's question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LanguageTag(String);

impl LanguageTag {
    /// `tag` as a language tag, or `None` when it does not have the shape.
    pub fn parse(tag: &str) -> Option<Self> {
        let mut subtags = tag.split('-');
        let primary = subtags.next()?;
        let well_formed = tag.len() <= 35
            && (2..=8).contains(&primary.len())
            && primary.bytes().all(|byte| byte.is_ascii_alphabetic())
            && subtags.all(|subtag| {
                (1..=8).contains(&subtag.len())
                    && subtag.bytes().all(|byte| byte.is_ascii_alphanumeric())
            });
        well_formed.then(|| Self(tag.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for LanguageTag {
    type Error = InvalidTenantCalls;

    fn try_from(tag: String) -> Result<Self, Self::Error> {
        Self::parse(&tag).ok_or(InvalidTenantCalls::DefaultLanguage)
    }
}

impl From<LanguageTag> for String {
    fn from(tag: LanguageTag) -> Self {
        tag.0
    }
}

/// The call settings in force for one tenant: its own value for each, else
/// the deployment's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantCallSettings {
    /// Calls of the tenant may be recorded.
    pub recording_enabled: bool,
    /// Days a recording is kept.
    pub recording_retention_days: u32,
    /// Calls of the tenant may be captioned.
    pub captions_enabled: bool,
    /// The language of readable notice text and the caption language a call
    /// starts with.
    pub default_language: LanguageTag,
    /// Guests may join the tenant's calls.
    pub guests_enabled: bool,
    /// Accounts of other tenants may be invited into the tenant's meeting
    /// rooms and may join its calls.
    pub visitors_enabled: bool,
    /// Days the tenant's audit trail is kept.
    pub audit_retention_days: u32,
    /// Longest lifetime of an ad hoc guest invitation, in seconds.
    pub max_guest_invitation_lifetime_seconds: u32,
    /// Most recordings of the tenant running at once; `None` is no limit.
    pub max_concurrent_recordings: Option<u32>,
    /// Most captioned calls of the tenant at once; `None` is no limit.
    pub max_concurrent_captioned_calls: Option<u32>,
}

/// One setting whose value in force changed, with the value before and
/// after. This is the payload of a policy change in the tenant's audit trail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "setting")]
pub enum CallSettingChange {
    RecordingEnabled { old: bool, new: bool },
    RecordingRetentionDays { old: u32, new: u32 },
    CaptionsEnabled { old: bool, new: bool },
    DefaultLanguage { old: LanguageTag, new: LanguageTag },
    GuestsEnabled { old: bool, new: bool },
    VisitorsEnabled { old: bool, new: bool },
    AuditRetentionDays { old: u32, new: u32 },
    MaxGuestInvitationLifetimeSeconds { old: u32, new: u32 },
    MaxConcurrentRecordings { old: Option<u32>, new: Option<u32> },
    MaxConcurrentCaptionedCalls { old: Option<u32>, new: Option<u32> },
}

impl TenantCallSettings {
    /// Every setting that differs from `previous`, in the order of the
    /// fields.
    pub fn changes_since(&self, previous: &Self) -> Vec<CallSettingChange> {
        use CallSettingChange as Change;
        // Naming every field makes a new setting fail to compile here until
        // it is compared below.
        let Self {
            recording_enabled: _,
            recording_retention_days: _,
            captions_enabled: _,
            default_language: _,
            guests_enabled: _,
            visitors_enabled: _,
            audit_retention_days: _,
            max_guest_invitation_lifetime_seconds: _,
            max_concurrent_recordings: _,
            max_concurrent_captioned_calls: _,
        } = self;
        let mut changes = Vec::new();
        macro_rules! compare {
            ($field:ident, $variant:ident) => {
                if self.$field != previous.$field {
                    changes.push(Change::$variant {
                        old: previous.$field.clone(),
                        new: self.$field.clone(),
                    });
                }
            };
        }
        compare!(recording_enabled, RecordingEnabled);
        compare!(recording_retention_days, RecordingRetentionDays);
        compare!(captions_enabled, CaptionsEnabled);
        compare!(default_language, DefaultLanguage);
        compare!(guests_enabled, GuestsEnabled);
        compare!(visitors_enabled, VisitorsEnabled);
        compare!(audit_retention_days, AuditRetentionDays);
        compare!(
            max_guest_invitation_lifetime_seconds,
            MaxGuestInvitationLifetimeSeconds
        );
        compare!(max_concurrent_recordings, MaxConcurrentRecordings);
        compare!(max_concurrent_captioned_calls, MaxConcurrentCaptionedCalls);
        changes
    }
}

/// The deployment's call settings: what a tenant that sets none gets, and
/// the bounds a tenant's own value must stay within.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentCallSettings {
    /// What a tenant on the shared SFU gets when its manifest sets nothing.
    defaults: TenantCallSettings,
    /// The longest any tenant keeps a recording; `None` is no maximum.
    max_recording_retention_days: Option<u32>,
    /// The least any tenant keeps its audit trail.
    min_audit_retention_days: u32,
}

impl Default for DeploymentCallSettings {
    fn default() -> Self {
        Self {
            defaults: TenantCallSettings {
                recording_enabled: true,
                recording_retention_days: 90,
                captions_enabled: true,
                default_language: LanguageTag("en".to_owned()),
                guests_enabled: true,
                visitors_enabled: true,
                audit_retention_days: 365,
                max_guest_invitation_lifetime_seconds: 7 * 24 * 60 * 60,
                max_concurrent_recordings: Some(1),
                max_concurrent_captioned_calls: None,
            },
            max_recording_retention_days: None,
            min_audit_retention_days: 30,
        }
    }
}

impl DeploymentCallSettings {
    /// The deployment's settings from the environment. An unset variable
    /// keeps its built-in value; a value out of range, or a default outside
    /// the deployment's own bound, fails startup.
    pub(crate) fn from_env() -> anyhow::Result<Self> {
        Self::from_vars(|name| std::env::var(name))
    }

    /// [`Self::from_env`] reading the variables through `var`.
    pub fn from_vars(var: impl Fn(&str) -> Result<String, VarError>) -> anyhow::Result<Self> {
        let built_in = Self::default();
        let number = |name, least| whole_number_var(&var, name, least);
        let switch = |name, unset| switch_var(&var, name).map(|set| set.unwrap_or(unset));
        let default_language = match var(DEFAULT_LANGUAGE_ENV) {
            Err(VarError::NotPresent) => built_in.defaults.default_language,
            Ok(tag) => LanguageTag::parse(&tag).ok_or_else(|| {
                anyhow::anyhow!("{DEFAULT_LANGUAGE_ENV} must be a language tag such as en or nb-NO")
            })?,
            Err(_) => anyhow::bail!("{DEFAULT_LANGUAGE_ENV} must be a language tag"),
        };
        let settings = Self {
            defaults: TenantCallSettings {
                recording_enabled: switch(
                    RECORDING_ENABLED_ENV,
                    built_in.defaults.recording_enabled,
                )?,
                recording_retention_days: number(RECORDING_RETENTION_DAYS_ENV, 1)?
                    .unwrap_or(built_in.defaults.recording_retention_days),
                captions_enabled: switch(CAPTIONS_ENABLED_ENV, built_in.defaults.captions_enabled)?,
                default_language,
                guests_enabled: switch(GUESTS_ENABLED_ENV, built_in.defaults.guests_enabled)?,
                visitors_enabled: switch(VISITORS_ENABLED_ENV, built_in.defaults.visitors_enabled)?,
                audit_retention_days: number(AUDIT_RETENTION_DAYS_ENV, 1)?
                    .unwrap_or(built_in.defaults.audit_retention_days),
                max_guest_invitation_lifetime_seconds: number(
                    MAX_GUEST_INVITATION_LIFETIME_ENV,
                    MIN_GUEST_INVITATION_LIFETIME_SECONDS,
                )?
                .unwrap_or(built_in.defaults.max_guest_invitation_lifetime_seconds),
                max_concurrent_recordings: limit_var(&var, MAX_CONCURRENT_RECORDINGS_ENV)?
                    .unwrap_or(built_in.defaults.max_concurrent_recordings),
                max_concurrent_captioned_calls: limit_var(
                    &var,
                    MAX_CONCURRENT_CAPTIONED_CALLS_ENV,
                )?
                .unwrap_or(built_in.defaults.max_concurrent_captioned_calls),
            },
            max_recording_retention_days: number(MAX_RECORDING_RETENTION_DAYS_ENV, 1)?
                .or(built_in.max_recording_retention_days),
            min_audit_retention_days: number(MIN_AUDIT_RETENTION_DAYS_ENV, 1)?
                .unwrap_or(built_in.min_audit_retention_days),
        };
        anyhow::ensure!(
            settings.defaults.audit_retention_days >= settings.min_audit_retention_days,
            "{AUDIT_RETENTION_DAYS_ENV} ({}) must not be below {MIN_AUDIT_RETENTION_DAYS_ENV} ({})",
            settings.defaults.audit_retention_days,
            settings.min_audit_retention_days,
        );
        if let Some(maximum) = settings.max_recording_retention_days {
            anyhow::ensure!(
                settings.defaults.recording_retention_days <= maximum,
                "{RECORDING_RETENTION_DAYS_ENV} ({}) must not be above {MAX_RECORDING_RETENTION_DAYS_ENV} ({maximum})",
                settings.defaults.recording_retention_days,
            );
        }
        Ok(settings)
    }

    /// What a tenant on the shared SFU gets when it sets nothing.
    pub fn defaults(&self) -> &TenantCallSettings {
        &self.defaults
    }

    /// The settings in force for a tenant whose manifest has the `calls`
    /// block `spec`, or why the block is refused.
    ///
    /// A value the block leaves out is the deployment's. The deployment's two
    /// limits are for its shared SFU: a tenant with its own (`calls.sfu`) has
    /// no limit unless it sets one.
    pub fn resolve(
        &self,
        spec: Option<&TenantCallsSpec>,
    ) -> Result<TenantCallSettings, InvalidTenantCalls> {
        let defaults = &self.defaults;
        let Some(spec) = spec else {
            return Ok(defaults.clone());
        };
        let recording_retention_days = match spec.recording_retention_days {
            None => defaults.recording_retention_days,
            Some(0) => return Err(InvalidTenantCalls::RecordingRetentionDays),
            Some(days) => match self.max_recording_retention_days {
                Some(maximum) if days > maximum => {
                    return Err(InvalidTenantCalls::RecordingRetentionAboveMaximum { maximum })
                }
                _ => days,
            },
        };
        let audit_retention_days = match spec.audit_retention_days {
            None => defaults.audit_retention_days,
            Some(0) => return Err(InvalidTenantCalls::AuditRetentionDays),
            Some(days) if days < self.min_audit_retention_days => {
                return Err(InvalidTenantCalls::AuditRetentionBelowMinimum {
                    minimum: self.min_audit_retention_days,
                })
            }
            Some(days) => days,
        };
        let maximum = defaults.max_guest_invitation_lifetime_seconds;
        let max_guest_invitation_lifetime_seconds = match spec.max_guest_invitation_lifetime_seconds
        {
            None => maximum,
            Some(seconds) if seconds < MIN_GUEST_INVITATION_LIFETIME_SECONDS => {
                return Err(InvalidTenantCalls::GuestInvitationLifetime)
            }
            Some(seconds) if seconds > maximum => {
                return Err(InvalidTenantCalls::GuestInvitationLifetimeAboveMaximum { maximum })
            }
            Some(seconds) => seconds,
        };
        let default_language = match spec.default_language.as_deref() {
            None => defaults.default_language.clone(),
            Some(tag) => LanguageTag::parse(tag).ok_or(InvalidTenantCalls::DefaultLanguage)?,
        };
        let shared_sfu = spec.sfu.is_none();
        let limit =
            |own: Option<i64>, deployment: Option<u32>, refusal: InvalidTenantCalls| match own
                .map(u32::try_from)
            {
                None => Ok(deployment.filter(|_| shared_sfu)),
                Some(Ok(own)) => Ok(Some(own)),
                Some(Err(_)) => Err(refusal),
            };
        let max_concurrent_recordings = limit(
            spec.max_concurrent_recordings,
            defaults.max_concurrent_recordings,
            InvalidTenantCalls::MaxConcurrentRecordings,
        )?;
        let max_concurrent_captioned_calls = limit(
            spec.max_concurrent_captioned_calls,
            defaults.max_concurrent_captioned_calls,
            InvalidTenantCalls::MaxConcurrentCaptionedCalls,
        )?;
        Ok(TenantCallSettings {
            recording_enabled: spec.recording_enabled.unwrap_or(defaults.recording_enabled),
            recording_retention_days,
            captions_enabled: spec.captions_enabled.unwrap_or(defaults.captions_enabled),
            default_language,
            guests_enabled: spec.guests_enabled.unwrap_or(defaults.guests_enabled),
            visitors_enabled: spec.visitors_enabled.unwrap_or(defaults.visitors_enabled),
            audit_retention_days,
            max_guest_invitation_lifetime_seconds,
            max_concurrent_recordings,
            max_concurrent_captioned_calls,
        })
    }
}

/// `true` or `false` from the variable `name`, or `None` when it is unset.
fn switch_var(
    var: &impl Fn(&str) -> Result<String, VarError>,
    name: &str,
) -> anyhow::Result<Option<bool>> {
    match var(name).as_deref() {
        Err(VarError::NotPresent) => Ok(None),
        Ok("true") => Ok(Some(true)),
        Ok("false") => Ok(Some(false)),
        _ => anyhow::bail!("{name} must be true or false"),
    }
}

/// The limit the variable `name` holds: a whole number, or `none` for no
/// limit. `None` when it is unset.
fn limit_var(
    var: &impl Fn(&str) -> Result<String, VarError>,
    name: &str,
) -> anyhow::Result<Option<Option<u32>>> {
    match var(name).as_deref() {
        Ok("none") => Ok(Some(None)),
        _ => Ok(whole_number_var(var, name, 0)
            .map_err(|_| anyhow::anyhow!("{name} must be a whole number of at least 0, or none"))?
            .map(Some)),
    }
}
