//! Private native login admission. Ticket, account and grant authorities participate
//! in the same transaction; unavailable dependencies never authorize an admission.
mod grant;
mod http;
mod protocol3;
mod recovery;
mod release;
mod store;
mod tickets;
mod wire;

pub use grant::{
    CLOCK_UNCERTAINTY_SECONDS, DEFAULT_TTL_SECONDS, GRANT_TTL_SECONDS, GRANTS_ENABLED, GrantSigner,
    Issuance, KEY_CUSTODY_FILE, KEY_PURPOSE, KEY_WRAPPING_FILE, KeyringSigner,
    RECOVERY_KEY_CUSTODY_FILE, RECOVERY_KEY_WRAPPING_FILE, WITNESS_DIRECTORY, clock_uncertainty,
    configured_recovery_signer, configured_signer, header, lock_route_publication,
    route_names_valid, route_revision,
};
pub use http::{
    AdmissionConfig, ServiceTokens, configured_router, router, router_with_release,
    start_private_listener,
};
pub use protocol3::{
    HANDLE_LIFETIME_SECONDS, Handles, MAX_HANDLE_LIFETIME_SECONDS, PROTOCOL3_ENABLED, Protocol3,
    RECOVERY_ENABLED, REQUIRE_DEVICE_BINDING, handle_hash,
};
pub use recovery::{MAX_RESPONSE as MAX_RECOVERY_RESPONSE, RecoveryError, RecoveryIssuer};
pub use release::{check_release_database, release_route_ready};
pub use store::{
    AccountState, AccountStateLookup, AdmissionAuthority, AuthorizedAccount, Future, Unavailable,
};
pub use tickets::NativeTickets;
pub(crate) use tickets::listing;
pub use wire::{AdmissionRequest, Channel, Endpoint, Error, Material, Recovery, channel_key_valid};

#[cfg(test)]
#[path = "protocol3_tests.rs"]
mod protocol3_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod audit05_tests;
