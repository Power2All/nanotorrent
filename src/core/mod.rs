pub mod autostart;
pub mod benchmark;
pub mod bencode;
pub mod configuration;
pub mod database;
pub mod dbcli;
pub mod dbexport;
pub mod dbkey;
pub mod environment;
pub mod file_assoc;
pub mod geoip;
pub mod http;
pub mod migrate;
pub mod portable;
pub mod netguard;
pub mod pico_import;
pub mod toast;
pub mod utils;
pub mod writeguard;

#[cfg(test)]
mod vm_tests;

/// Set by [`vm_tests`] only: do for real what a test otherwise only records
/// (a notification). Never set by an ordinary test run.
#[cfg(test)]
pub(crate) static REAL_DESKTOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
