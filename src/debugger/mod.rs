//! Debugger session management

pub mod discovery;

/// Configuration for a debug session
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Connection speed in kHz
    pub speed_khz: u32,
    /// Whether to connect under reset
    pub connect_under_reset: bool,
    /// Whether to halt after connecting
    pub halt_after_connect: bool,
}

#[cfg(test)]
mod target_registry_tests {
    /// `connect` hands `target_chip` to `Probe::attach`, which resolves it with
    /// `Registry::get_target_by_name` on the built-in families. These tests
    /// lock that lookup in for STM32U3 without opening a probe.
    fn registry() -> probe_rs::config::Registry {
        probe_rs::config::Registry::from_builtin_families()
    }

    #[test]
    fn stm32u3_package_names_resolve_like_other_stm32_families() {
        let registry = registry();

        let family = registry
            .get_targets_by_family_name("STM32U3 Series")
            .expect("STM32U3 Series must be in the probe-rs built-in registry");
        assert!(
            family.iter().any(|name| name == "STM32U375CE"),
            "expected STM32U375 variant, got {family:?}"
        );
        assert!(
            family.iter().any(|name| name == "STM32U385RG"),
            "expected STM32U385 variant, got {family:?}"
        );

        for chip in [
            "STM32U375CETx",
            "STM32U375VGTx",
            "STM32U385RGTx",
            "STM32U385VGTx",
            "STM32F407VGTx",
        ] {
            registry
                .get_target_by_name(chip)
                .unwrap_or_else(|err| panic!("{chip} should resolve via probe-rs registry: {err}"));
        }
    }

    #[test]
    fn stm32u3xx_search_lists_the_family() {
        let hits = registry().search_chips("STM32U3xx");
        assert!(
            hits.iter().any(|name| name.starts_with("STM32U375")),
            "search_chips(\"STM32U3xx\") should list U3 variants, got {hits:?}"
        );
        assert!(
            hits.iter().any(|name| name.starts_with("STM32U385")),
            "search_chips(\"STM32U3xx\") should list U385 variants, got {hits:?}"
        );
    }
}
