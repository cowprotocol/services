use {
    super::{AllowList, Error, Path},
    std::collections::HashSet,
    toml::{Table, Value},
};

/// The key that identifies the entries of a list of named tables.
///
/// An override addresses an entry by its name, not by its position. The static
/// list gains, loses and reorders entries from one deployment to the next, and
/// the process that writes the override does not know their order. Neither can
/// the override replace the list: it would have to repeat every entry, and
/// whatever it repeats, such as a URL, it could also change. With the static
/// configuration
///
/// ```toml
/// [[order-quoting.price-estimation-drivers]]
/// name = "a"
/// url = "http://a"
///
/// [[order-quoting.price-estimation-drivers]]
/// name = "b"
/// url = "http://b"
/// ```
///
/// the override
///
/// ```toml
/// [[order-quoting.price-estimation-drivers]]
/// name = "b"
/// suspended = true
/// ```
///
/// suspends `b`, wherever it is in the list, and leaves `a` as it is.
const NAME: &str = "name";

/// The result of applying an override to a static configuration.
#[derive(Debug, PartialEq)]
pub struct Merged {
    /// The static configuration with the override applied.
    pub config: Table,
    /// The settings the override sets in `config`, with their new values, in
    /// the order the override has them.
    pub settings: Vec<(Path, Value)>,
    /// Entries of lists of named tables that the override addresses and the
    /// static configuration does not have. Their settings are not applied.
    pub unknown: Vec<Path>,
}

/// Applies `overrides` to the static configuration `base`:
///
/// - A table is merged key by key.
/// - A list of named tables addresses the entries of the static list by their
///   `name`. Each entry is merged into the entry with its name. It cannot add
///   an entry: an entry the static list does not have is skipped, so that an
///   override outlives the removal of an entry it mentions.
/// - Any other value replaces the static one.
///
/// # Errors
///
/// Nothing is applied if the override sets a value that `allowed` does not
/// list, also in an entry that is skipped, or names an entry twice.
pub fn merge(base: &Table, overrides: &Table, allowed: &AllowList) -> Result<Merged, Error> {
    let mut config = base.clone();
    let mut merge = Merge::new(allowed);
    merge.table(&Path::default(), &mut config, overrides)?;
    Ok(Merged {
        config,
        settings: merge.settings,
        unknown: merge.unknown,
    })
}

/// What the merge of an override has found so far. Each step is given the path
/// of the value it merges, to report the settings and errors there.
struct Merge<'a> {
    allowed: &'a AllowList,
    settings: Vec<(Path, Value)>,
    unknown: Vec<Path>,
}

impl<'a> Merge<'a> {
    fn new(allowed: &'a AllowList) -> Self {
        Self {
            allowed,
            settings: vec![],
            unknown: vec![],
        }
    }

    /// Merges the table that the override has at `path` into the static table
    /// `base`, key by key.
    fn table(&mut self, path: &Path, base: &mut Table, overrides: &Table) -> Result<(), Error> {
        for (key, value) in overrides {
            self.value(&path.join(key), base, key, value)?;
        }
        Ok(())
    }

    /// Merges the value that the override has at `path` into `key` of the
    /// static table `base`: a table key by key, a list of named tables entry by
    /// entry. Any other value replaces the static one, if `path` is allowed.
    fn value(
        &mut self,
        path: &Path,
        base: &mut Table,
        key: &str,
        value: &Value,
    ) -> Result<(), Error> {
        match value {
            Value::Table(overrides) => match base.get_mut(key) {
                Some(Value::Table(base)) => self.table(path, base, overrides),
                Some(_) => Err(Error::Mismatch(path.clone())),
                None => {
                    // Only a setting brings a table into being. An empty table
                    // sets nothing that could be checked, yet could turn on a
                    // section in which every key is optional.
                    let mut added = Table::new();
                    self.table(path, &mut added, overrides)?;
                    if !added.is_empty() {
                        base.insert(key.to_string(), Value::Table(added));
                    }
                    Ok(())
                }
            },
            Value::Array(overrides) if !overrides.is_empty() && is_named(overrides) => {
                match base.get_mut(key) {
                    Some(Value::Array(base)) if is_named(base) => self.named(path, base, overrides),
                    Some(_) => Err(Error::Mismatch(path.clone())),
                    None => self.named(path, &mut [], overrides),
                }
            }
            _ => {
                if matches!(base.get(key), Some(Value::Table(_))) {
                    return Err(Error::Mismatch(path.clone()));
                }
                if !self.allowed.allows(path) {
                    return Err(Error::NotAllowed(path.clone()));
                }
                base.insert(key.to_string(), value.clone());
                self.settings.push((path.clone(), value.clone()));
                Ok(())
            }
        }
    }

    /// Merges the list of named tables that the override has at `path` into the
    /// static list `base`: each entry into the static entry with its name.
    fn named(&mut self, path: &Path, base: &mut [Value], overrides: &[Value]) -> Result<(), Error> {
        let mut names = HashSet::new();
        for entry in overrides {
            let name = name_of(entry).expect("checked by is_named");
            let path = path.join(name);
            // Which of two entries with one name wins would depend on their
            // order. The process that writes the override got it wrong.
            if !names.insert(name) {
                return Err(Error::Duplicate(path));
            }
            let mut settings = entry.as_table().expect("checked by is_named").clone();
            settings.remove(NAME);
            self.entry(&path, base, name, &settings)?;
        }
        Ok(())
    }

    /// Merges the `settings` of the override's entry named `name`, which is at
    /// `path`, into the entry of the static list `base` with that name. If the
    /// static list has no such entry, the entry is skipped and reported as
    /// unknown.
    fn entry(
        &mut self,
        path: &Path,
        base: &mut [Value],
        name: &str,
        settings: &Table,
    ) -> Result<(), Error> {
        let mut named = base
            .iter_mut()
            .filter(|entry| name_of(entry) == Some(name))
            .filter_map(Value::as_table_mut);
        let entry = named.next();
        if named.next().is_some() {
            return Err(Error::Ambiguous(path.clone()));
        }
        if let Some(entry) = entry {
            return self.table(path, entry, settings);
        }

        // The settings are dropped, but they still have to be allowed.
        Merge::new(self.allowed).table(path, &mut Table::new(), settings)?;
        self.unknown.push(path.clone());
        Ok(())
    }
}

/// The name of an entry of a list of named tables.
fn name_of(entry: &Value) -> Option<&str> {
    entry.as_table()?.get(NAME)?.as_str()
}

/// Whether every entry of `list` is a table with a name.
fn is_named(list: &[Value]) -> bool {
    list.iter().all(|entry| name_of(entry).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
        bind-address = "0.0.0.0:8080"
        unsupported-tokens = ["0x01"]

        [database]
        max-connections = 10

        [order-quoting]
        fast-path-quote-validity = "30s"

        [[order-quoting.price-estimation-drivers]]
        name = "a"
        url = "http://a"

        [[order-quoting.price-estimation-drivers]]
        name = "b"
        url = "http://b"
        suspended = false
    "#;

    const DRIVER_SUSPENDED: &str = "order-quoting.price-estimation-drivers.*.suspended";

    fn table(toml: &str) -> Table {
        toml::from_str(toml).unwrap()
    }

    fn merged<const N: usize>(overrides: &str, allowed: [&str; N]) -> Result<Merged, Error> {
        merge(&table(BASE), &table(overrides), &AllowList::from(allowed))
    }

    #[test]
    fn an_empty_override_changes_nothing() {
        let merged = merged("", []).unwrap();
        assert_eq!(merged.config, table(BASE));
        assert!(merged.settings.is_empty());
        assert!(merged.unknown.is_empty());
    }

    #[test]
    fn sets_keys_of_named_entries() {
        let merged = merged(
            r#"
            [[order-quoting.price-estimation-drivers]]
            name = "b"
            suspended = true

            [[order-quoting.price-estimation-drivers]]
            name = "a"
            suspended = true
            "#,
            [DRIVER_SUSPENDED],
        )
        .unwrap();
        assert_eq!(
            merged.config,
            table(
                r#"
                bind-address = "0.0.0.0:8080"
                unsupported-tokens = ["0x01"]

                [database]
                max-connections = 10

                [order-quoting]
                fast-path-quote-validity = "30s"

                [[order-quoting.price-estimation-drivers]]
                name = "a"
                url = "http://a"
                suspended = true

                [[order-quoting.price-estimation-drivers]]
                name = "b"
                url = "http://b"
                suspended = true
                "#
            )
        );
        assert_eq!(
            merged.settings,
            [
                (
                    Path::new(&[
                        "order-quoting",
                        "price-estimation-drivers",
                        "b",
                        "suspended"
                    ]),
                    Value::Boolean(true)
                ),
                (
                    Path::new(&[
                        "order-quoting",
                        "price-estimation-drivers",
                        "a",
                        "suspended"
                    ]),
                    Value::Boolean(true)
                ),
            ]
        );
        assert!(merged.unknown.is_empty());
    }

    #[test]
    fn merges_tables_and_replaces_other_values() {
        let merged = merged(
            r#"
            unsupported-tokens = ["0x02", "0x03"]

            [database]
            max-connections = 20
            min-connections = 2

            [ipfs]
            gateway = "http://ipfs"
            "#,
            ["unsupported-tokens", "database.*", "ipfs.gateway"],
        )
        .unwrap();
        let config = merged.config;
        assert_eq!(
            config["unsupported-tokens"],
            table(r#"v = ["0x02", "0x03"]"#)["v"]
        );
        assert_eq!(
            config["database"],
            Value::Table(table("max-connections = 20\nmin-connections = 2"))
        );
        assert_eq!(
            config["ipfs"],
            Value::Table(table(r#"gateway = "http://ipfs""#))
        );
        assert_eq!(config["bind-address"].as_str(), Some("0.0.0.0:8080"));
        assert_eq!(merged.settings.len(), 4);
    }

    #[test]
    fn rejects_settings_that_are_not_allowed() {
        let cases = [
            (
                r#"bind-address = "0.0.0.0:1""#,
                Path::new(&["bind-address"]),
            ),
            (
                "[database]\nmax-connections = 20",
                Path::new(&["database", "max-connections"]),
            ),
            (
                r#"
                [[order-quoting.price-estimation-drivers]]
                name = "a"
                suspended = true
                url = "http://elsewhere"
                "#,
                Path::new(&["order-quoting", "price-estimation-drivers", "a", "url"]),
            ),
            // a table that is new still needs each of its keys allowed
            (
                r#"ipfs = { gateway = "http://ipfs" }"#,
                Path::new(&["ipfs", "gateway"]),
            ),
            // lists without names are replaced as a whole
            (
                "order-quoting.price-estimation-drivers = []",
                Path::new(&["order-quoting", "price-estimation-drivers"]),
            ),
            (
                r#"order-quoting.price-estimation-drivers = [{ url = "http://c" }]"#,
                Path::new(&["order-quoting", "price-estimation-drivers"]),
            ),
        ];
        for (overrides, path) in cases {
            assert_eq!(
                merged(overrides, [DRIVER_SUSPENDED]),
                Err(Error::NotAllowed(path)),
                "{overrides}"
            );
        }
    }

    #[test]
    fn skips_entries_the_static_configuration_does_not_have() {
        let merged = merged(
            r#"
            [[order-quoting.price-estimation-drivers]]
            name = "removed"
            suspended = true

            [[order-quoting.price-estimation-drivers]]
            name = "a"
            suspended = true

            [[native-price-estimation.estimators]]
            name = "never-existed"
            suspended = true
            "#,
            [
                DRIVER_SUSPENDED,
                "native-price-estimation.estimators.*.suspended",
            ],
        )
        .unwrap();
        assert_eq!(
            merged.unknown,
            [
                Path::new(&["native-price-estimation", "estimators", "never-existed"]),
                Path::new(&["order-quoting", "price-estimation-drivers", "removed"]),
            ]
        );
        assert_eq!(
            merged.settings,
            [(
                Path::new(&[
                    "order-quoting",
                    "price-estimation-drivers",
                    "a",
                    "suspended"
                ]),
                Value::Boolean(true)
            )]
        );
        let drivers = merged.config["order-quoting"]["price-estimation-drivers"]
            .as_array()
            .unwrap();
        assert_eq!(drivers.len(), 2);
        assert!(!merged.config.contains_key("native-price-estimation"));
    }

    #[test]
    fn a_skipped_entry_is_still_checked() {
        assert_eq!(
            merged(
                r#"
                [[order-quoting.price-estimation-drivers]]
                name = "c"
                url = "http://c"
                "#,
                [DRIVER_SUSPENDED],
            ),
            Err(Error::NotAllowed(Path::new(&[
                "order-quoting",
                "price-estimation-drivers",
                "c",
                "url"
            ])))
        );
    }

    #[test]
    fn an_empty_table_does_not_add_a_section() {
        let merged = merged("[ipfs]\n[order-quoting.limits]", ["ipfs.*"]).unwrap();
        assert_eq!(merged.config, table(BASE));
    }

    #[test]
    fn rejects_values_of_another_kind() {
        let cases = [
            ("database = 5", Path::new(&["database"])),
            ("bind-address = { port = 1 }", Path::new(&["bind-address"])),
            (
                r#"unsupported-tokens = [{ name = "a" }]"#,
                Path::new(&["unsupported-tokens"]),
            ),
            (r#"database = [{ name = "a" }]"#, Path::new(&["database"])),
        ];
        for (overrides, path) in cases {
            assert_eq!(
                merged(
                    overrides,
                    ["database", "bind-address.port", "unsupported-tokens"]
                ),
                Err(Error::Mismatch(path)),
                "{overrides}"
            );
        }
    }

    #[test]
    fn rejects_an_entry_the_override_names_twice() {
        for name in ["a", "removed"] {
            let overrides = format!(
                r#"
                [[order-quoting.price-estimation-drivers]]
                name = "{name}"
                suspended = true

                [[order-quoting.price-estimation-drivers]]
                name = "{name}"
                suspended = false
                "#
            );
            assert_eq!(
                merged(&overrides, [DRIVER_SUSPENDED]),
                Err(Error::Duplicate(Path::new(&[
                    "order-quoting",
                    "price-estimation-drivers",
                    name
                ]))),
                "{name}"
            );
        }
    }

    #[test]
    fn rejects_a_name_the_static_configuration_has_twice() {
        let base = table(
            r#"
            [[drivers]]
            name = "a"

            [[drivers]]
            name = "a"
            "#,
        );
        let overrides = table("drivers = [{ name = \"a\", suspended = true }]");
        assert_eq!(
            merge(&base, &overrides, &AllowList::from(["drivers.*.suspended"])),
            Err(Error::Ambiguous(Path::new(&["drivers", "a"])))
        );
    }
}
