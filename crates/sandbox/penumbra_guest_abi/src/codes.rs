//! Error codes of the guest ABI. They are the same on every tier.

pub const HOST_RC_OK: i32 = 0;
pub const HOST_RC_AWAITING_APPROVAL: i32 = 1;
pub const HOST_RC_MEMORY_OOB: i32 = -1;
pub const HOST_RC_PARSE_ERROR: i32 = -2;
pub const HOST_RC_CAPABILITY_DENIED: i32 = -3;
pub const HOST_RC_GUARD_FAILED: i32 = -4;
pub const HOST_RC_INTERNAL_ERROR: i32 = -5;
/// The request named a method the gateway does not have (wire transports only).
pub const HOST_RC_UNKNOWN_METHOD: i32 = -6;
/// The request carried a wire format version this host does not support.
pub const HOST_RC_UNSUPPORTED_VERSION: i32 = -7;

/// Maps a store error to the code returned to the guest.
#[cfg(feature = "host")]
#[must_use]
pub fn store_error_code(err: &penumbra_core::runtime_model::StoreError) -> i32 {
    use penumbra_core::runtime_model::StoreError;
    match err {
        StoreError::CapabilityDenied(_) => HOST_RC_CAPABILITY_DENIED,
        StoreError::GuardFailed(_) => HOST_RC_GUARD_FAILED,
        _ => HOST_RC_INTERNAL_ERROR,
    }
}
