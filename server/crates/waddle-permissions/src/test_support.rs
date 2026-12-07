//! Test-only permission fixtures and SpiceDB wire inspection helpers.

#[cfg(feature = "test-support")]
pub mod spicedb_wire;

/// Activate the operation `marker` names as a verified projection would,
/// without a projection behind it. Activation otherwise accepts only the
/// witness that verification of a SpiceDB projection produces; suites that
/// exercise the canonical store and SQL admission without SpiceDB, and
/// cases that replay a delayed activation, use this instead.
///
/// # Errors
/// Returns the store's refusal or failure, as `HostGrantStore::activate`.
#[cfg(feature = "test-support")]
pub async fn activate_host_grant_marker(
    store: &crate::host_grant::HostGrantStore,
    marker: &crate::host_grant::ProjectionMarker,
) -> Result<crate::host_grant::Activation, crate::host_grant::HostGrantError> {
    store
        .activate(
            &crate::host_grant::VerifiedProjection::without_projection_for_test(marker.clone()),
        )
        .await
}
