//! Configuration: uniquely named string values, stored in the `config`
//! table. Names with a hard-coded default resolve to that default until a
//! value is stored for them.

use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::OptionalExtension;

use crate::Store;

/// Built-in values, used for any name that has nothing stored.
pub const DEFAULTS: &[(&str, &str)] = &[
    // Suffix for locally resolved service names.
    ("dns.domain", "ltv.internal"),
    // Base of stagehand's loopback block: addresses are handed out counting up
    // from the one after this. Must match `loopback::START`.
    ("ip.start", "127.42.0.0"),
    // Port the reverse proxy listens on, on 127.0.0.1. Not 80: binding a
    // port below 1024 on a specific address needs root.
    ("proxy.port", "8000"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEntry {
    pub name: String,
    pub value: String,
    /// True when nothing is stored for this name and `value` is the built-in
    /// default.
    pub is_default: bool,
}

/// The built-in default for `name`, if it has one.
pub fn default_value(name: &str) -> Option<&'static str> {
    DEFAULTS
        .iter()
        .find(|(default_name, _)| *default_name == name)
        .map(|(_, value)| *value)
}

/// Names must be non-empty and contain no whitespace.
pub fn validate_name(name: &str) -> Result<()> {
    crate::validate_name("config name", name)
}

impl Store {
    /// The value for `name`: the stored one if there is one, otherwise the
    /// built-in default, otherwise `None`.
    pub fn config_get(&self, name: &str) -> Result<Option<String>> {
        let stored: Option<String> = self
            .conn
            .query_row("SELECT value FROM config WHERE name = ?1", [name], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(stored.or_else(|| default_value(name).map(str::to_string)))
    }

    /// Store `value` for `name`, replacing any existing value.
    pub fn config_set(&self, name: &str, value: &str) -> Result<()> {
        validate_name(name)?;
        self.conn.execute(
            "INSERT INTO config (name, value) VALUES (?1, ?2)
             ON CONFLICT (name) DO UPDATE SET value = excluded.value",
            [name, value],
        )?;
        Ok(())
    }

    /// Delete the stored value for `name`, so it falls back to its default if
    /// it has one. Returns whether anything was stored.
    pub fn config_delete(&self, name: &str) -> Result<bool> {
        let deleted = self
            .conn
            .execute("DELETE FROM config WHERE name = ?1", [name])?;
        Ok(deleted > 0)
    }

    /// Every value, stored or default, sorted by name.
    pub fn config_list(&self) -> Result<Vec<ConfigEntry>> {
        let mut values: BTreeMap<String, (String, bool)> = DEFAULTS
            .iter()
            .map(|(name, value)| (name.to_string(), (value.to_string(), true)))
            .collect();

        let mut stmt = self.conn.prepare("SELECT name, value FROM config")?;
        let stored = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        for row in stored {
            let (name, value): (String, String) = row?;
            values.insert(name, (value, false));
        }

        Ok(values
            .into_iter()
            .map(|(name, (value, is_default))| ConfigEntry {
                name,
                value,
                is_default,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Result<(tempfile::TempDir, Store)> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("stagehand.db"))?;
        Ok((dir, store))
    }

    #[test]
    fn missing_values_fall_back_to_defaults() -> Result<()> {
        let (_dir, store) = store()?;

        assert_eq!(
            store.config_get("dns.domain")?.as_deref(),
            Some("ltv.internal")
        );
        assert_eq!(store.config_get("no.such.name")?, None);

        let entries = store.config_list()?;
        assert_eq!(entries.len(), DEFAULTS.len());
        assert!(entries.iter().all(|entry| entry.is_default));
        Ok(())
    }

    #[test]
    fn set_overrides_a_default_and_delete_restores_it() -> Result<()> {
        let (_dir, store) = store()?;

        store.config_set("dns.domain", "example.internal")?;
        assert_eq!(
            store.config_get("dns.domain")?.as_deref(),
            Some("example.internal")
        );
        let entry = store
            .config_list()?
            .into_iter()
            .find(|entry| entry.name == "dns.domain")
            .expect("listed");
        assert!(!entry.is_default);

        assert!(store.config_delete("dns.domain")?);
        assert_eq!(
            store.config_get("dns.domain")?.as_deref(),
            Some("ltv.internal")
        );
        assert!(!store.config_delete("dns.domain")?);
        Ok(())
    }

    #[test]
    fn names_are_unique_and_setting_twice_replaces() -> Result<()> {
        let (_dir, store) = store()?;

        store.config_set("custom", "one")?;
        store.config_set("custom", "two")?;

        assert_eq!(store.config_get("custom")?.as_deref(), Some("two"));
        let matching = store
            .config_list()?
            .into_iter()
            .filter(|entry| entry.name == "custom")
            .count();
        assert_eq!(matching, 1);

        assert!(store.config_delete("custom")?);
        assert_eq!(store.config_get("custom")?, None);
        Ok(())
    }

    #[test]
    fn list_is_sorted_and_mixes_stored_with_defaults() -> Result<()> {
        let (_dir, store) = store()?;
        store.config_set("zzz", "last")?;
        store.config_set("aaa", "first")?;

        let names: Vec<String> = store
            .config_list()?
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(
            names,
            ["aaa", "dns.domain", "ip.start", "proxy.port", "zzz"]
        );
        Ok(())
    }

    #[test]
    fn ip_start_default_matches_the_loopback_block() {
        let start: std::net::Ipv4Addr = default_value("ip.start")
            .expect("has a default")
            .parse()
            .expect("is an IPv4 address");
        assert_eq!(start, crate::loopback::START);
    }

    #[test]
    fn rejects_bad_names() -> Result<()> {
        let (_dir, store) = store()?;
        assert!(store.config_set("", "value").is_err());
        assert!(store.config_set("two words", "value").is_err());
        Ok(())
    }
}
