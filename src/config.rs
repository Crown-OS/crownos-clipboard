//! Daemon settings, resolved from the `clipboard` section of crownos-config.

use crownos_config::schema::Clipboard;

const MIB: usize = 1024 * 1024;

/// Runtime clipboard limits; `max_entry_bytes` and `max_history_bytes` bound
/// retained payload bytes rather than total process RSS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub history_size: usize,
    pub max_entry_bytes: usize,
    pub max_history_bytes: usize,
    pub persist_primary: bool,
}

impl Config {
    pub fn load() -> Self {
        Self::from(&crownos_config::load::<Clipboard>(Clipboard::SECTION))
    }
}

impl From<&Clipboard> for Config {
    fn from(section: &Clipboard) -> Self {
        Self {
            history_size: section.history_size as usize,
            max_entry_bytes: (section.max_entry_mib as usize).saturating_mul(MIB),
            max_history_bytes: (section.max_history_mib as usize).saturating_mul(MIB),
            persist_primary: section.persist_primary,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::from(&Clipboard::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_follow_the_config_section() {
        let config = Config::default();
        assert_eq!(config.history_size, 50);
        assert_eq!(config.max_entry_bytes, 16 * MIB);
        assert_eq!(config.max_history_bytes, 64 * MIB);
        assert!(!config.persist_primary);
    }

    #[test]
    fn conversion_maps_custom_and_zero_history_budget() {
        let section = Clipboard {
            history_size: 12,
            max_entry_mib: 8,
            max_history_mib: 0,
            persist_primary: true,
        };
        let config = Config::from(&section);
        assert_eq!(config.history_size, 12);
        assert_eq!(config.max_entry_bytes, 8 * MIB);
        assert_eq!(config.max_history_bytes, 0);
        assert!(config.persist_primary);
    }
}
