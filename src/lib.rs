//! Configured Risco zones shared by the protocol frontends.
#[cfg(feature = "matter")]
pub mod appliance;
pub mod catalogue;
pub mod homekit;
pub mod relay;
pub mod zones;

mod diagnostics;
