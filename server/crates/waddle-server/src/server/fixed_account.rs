use crate::auth::{NativeUserStore, RegisterRequest};
use crate::db::actor::DbActor;
use crate::server::{AppState, XmppConfig};
use anyhow::Result;
use kameo::actor::ActorRef;
use tracing::{info, warn};

/// A native account the server resets and provisions at startup.
#[derive(Debug, Clone)]
pub struct FixedTestAccountConfig {
    pub username: String,
    pub password: String,
    pub domain: String,
    pub email: Option<String>,
}

pub(crate) fn fixed_test_account_enabled() -> bool {
    std::env::var("WADDLE_TEST_FIXED_ACCOUNT_ENABLED")
        .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

/// Seed the configured fixed accounts into the database of the tenant whose
/// account domain they are at (ADR-0022): an account lives on its own
/// tenant's database, so it signs in there and nowhere else.
pub(crate) async fn ensure_fixed_test_account(
    state: &AppState,
    xmpp_config: &XmppConfig,
) -> Result<()> {
    let enabled = fixed_test_account_enabled();
    if !enabled {
        return Ok(());
    }

    if !xmpp_config.enabled {
        anyhow::bail!("WADDLE_TEST_FIXED_ACCOUNT_ENABLED=true requires WADDLE_XMPP_ENABLED=true");
    }
    if !xmpp_config.native_auth_enabled {
        anyhow::bail!(
            "WADDLE_TEST_FIXED_ACCOUNT_ENABLED=true requires WADDLE_NATIVE_AUTH_ENABLED=true"
        );
    }

    let username = std::env::var("WADDLE_TEST_FIXED_ACCOUNT_USERNAME")
        .unwrap_or_else(|_| "admin".to_string())
        .trim()
        .to_string();
    if username.is_empty() {
        anyhow::bail!("WADDLE_TEST_FIXED_ACCOUNT_USERNAME cannot be empty");
    }

    let password = std::env::var("WADDLE_TEST_FIXED_ACCOUNT_PASSWORD")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "WADDLE_TEST_FIXED_ACCOUNT_PASSWORD must be set when WADDLE_TEST_FIXED_ACCOUNT_ENABLED=true"
            )
        })?;

    let domain = std::env::var("WADDLE_TEST_FIXED_ACCOUNT_DOMAIN")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| xmpp_config.domain.clone());
    let email = std::env::var("WADDLE_TEST_FIXED_ACCOUNT_EMAIL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    let Some(db_pool) = state.account_db_for_domain(&domain) else {
        warn!(
            %domain,
            "no served tenant has a runtime for the fixed test account's domain; the fixed accounts are not seeded"
        );
        return Ok(());
    };
    seed_fixed_test_account(
        db_pool.global_actor(),
        &FixedTestAccountConfig {
            username,
            password,
            domain: domain.clone(),
            email,
        },
    )
    .await?;

    if let Ok(extra_accounts) = std::env::var("WADDLE_TEST_EXTRA_FIXED_ACCOUNTS") {
        for account in extra_accounts
            .split(',')
            .filter(|entry| !entry.trim().is_empty())
        {
            let Some((username, password)) = account.split_once(':') else {
                anyhow::bail!("WADDLE_TEST_EXTRA_FIXED_ACCOUNTS entries must be username:password");
            };
            seed_fixed_test_account(
                db_pool.global_actor(),
                &FixedTestAccountConfig {
                    username: username.trim().to_string(),
                    password: password.trim().to_string(),
                    domain: domain.clone(),
                    email: None,
                },
            )
            .await?;
        }
    }

    Ok(())
}

/// Reset and provision one fixed account. The account is validated against
/// the account profile before anything is deleted, so an invalid
/// configuration fails without touching existing accounts.
pub async fn seed_fixed_test_account(
    actor: &ActorRef<DbActor>,
    config: &FixedTestAccountConfig,
) -> Result<()> {
    // Validate before deleting: the reset looks the name up by its folded
    // key, so a name outside the account profile (`Admin`) would otherwise
    // delete another account (`admin`) before registration refuses it.
    NativeUserStore::validate_new_account(&config.username, &config.domain)
        .map_err(|err| anyhow::anyhow!("Invalid fixed test account: {err}"))?;
    let native_user_store = NativeUserStore::new(actor.clone());
    // Seeding runs before the startup key backfill, so this also removes a
    // row an older node wrote without its key; it would block the insert.
    native_user_store
        .delete_user(&config.username, &config.domain)
        .await
        .map_err(|err| anyhow::anyhow!("Failed resetting fixed test account: {err}"))?;

    native_user_store
        .register(RegisterRequest {
            username: config.username.clone(),
            domain: config.domain.clone(),
            password: config.password.clone(),
            email: config.email.clone(),
        })
        .await
        .map_err(|err| anyhow::anyhow!("Failed creating fixed test account: {err}"))?;

    info!(
        username = %config.username,
        domain = %config.domain,
        "Provisioned fixed native test account"
    );
    Ok(())
}
