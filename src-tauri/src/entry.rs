#[cfg(all(feature = "legacy", feature = "native-only"))]
compile_error!("native-only requires --no-default-features");
#[cfg(not(any(feature = "legacy", feature = "native-only")))]
compile_error!("select legacy or native-only");

#[cfg(feature = "legacy")]
include!("lib.rs");

#[cfg(not(feature = "legacy"))]
const DEFAULT_PROFILE: &str = "default";

mod downloads;
mod native_attach;
mod release_version;
mod webkit_env;

pub use native_attach::run_native_attach;
pub use webkit_env::apply as apply_webkit_env_workarounds;

fn updates_disabled_via_env() -> bool {
    std::env::var("AW_DISABLE_AUTO_UPDATE")
        .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}
