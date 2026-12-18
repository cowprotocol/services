use {
    serde::{Deserialize, Serialize},
    std::{fmt, str::FromStr},
};

/// Where a setting is in the configuration: the keys that lead to it. An entry
/// of a list of named tables is addressed by its name, so the `url` of the
/// `[[drivers]]` entry named `a` is at `drivers.a.url`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Path(Vec<String>);

impl Path {
    pub(super) fn push(&mut self, key: &str) {
        self.0.push(key.to_string());
    }

    pub(super) fn pop(&mut self) {
        self.0.pop();
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("."))
    }
}

impl<const N: usize> From<[&str; N]> for Path {
    fn from(keys: [&str; N]) -> Self {
        Self(keys.map(str::to_string).to_vec())
    }
}

/// A [`Path`] in which `*` stands for any one key.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Pattern(Vec<Segment>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Segment {
    Key(String),
    Any,
}

impl Pattern {
    fn matches(&self, path: &Path) -> bool {
        self.0.len() == path.0.len()
            && self
                .0
                .iter()
                .zip(&path.0)
                .all(|(segment, key)| match segment {
                    Segment::Key(expected) => expected == key,
                    Segment::Any => true,
                })
    }
}

impl FromStr for Pattern {
    type Err = String;

    fn from_str(pattern: &str) -> Result<Self, Self::Err> {
        pattern
            .split('.')
            .map(|segment| match segment {
                "" => Err(format!("`{pattern}` has an empty key")),
                "*" => Ok(Segment::Any),
                key => Ok(Segment::Key(key.to_string())),
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

impl TryFrom<String> for Pattern {
    type Error = String;

    fn try_from(pattern: String) -> Result<Self, Self::Error> {
        pattern.parse()
    }
}

impl From<Pattern> for String {
    fn from(pattern: Pattern) -> Self {
        let segments: Vec<_> = pattern
            .0
            .into_iter()
            .map(|segment| match segment {
                Segment::Key(key) => key,
                Segment::Any => "*".to_string(),
            })
            .collect();
        segments.join(".")
    }
}

/// The settings an override may change. A setting that no pattern matches
/// stays as the static configuration has it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct AllowList(Vec<Pattern>);

impl AllowList {
    pub fn allows(&self, path: &Path) -> bool {
        self.0.iter().any(|pattern| pattern.matches(path))
    }
}

#[cfg(any(test, feature = "test-util"))]
impl<const N: usize> From<[&str; N]> for AllowList {
    /// # Panics
    ///
    /// Panics if one of the patterns has an empty key.
    fn from(patterns: [&str; N]) -> Self {
        Self(
            patterns
                .into_iter()
                .map(|pattern| pattern.parse().unwrap())
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_matches_paths_of_its_length() {
        let pattern: Pattern = "order-quoting.price-estimation-drivers.*.suspended"
            .parse()
            .unwrap();
        let path = |name| {
            Path::from([
                "order-quoting",
                "price-estimation-drivers",
                name,
                "suspended",
            ])
        };
        assert!(pattern.matches(&path("a")));
        assert!(pattern.matches(&path("b")));

        for other in [
            Path::from(["order-quoting", "price-estimation-drivers", "a", "url"]),
            Path::from(["order-quoting", "price-estimation-drivers", "a"]),
            Path::from([
                "order-quoting",
                "price-estimation-drivers",
                "a",
                "suspended",
                "x",
            ]),
            Path::from([
                "order-quoting",
                "price-estimation-drivers",
                "a",
                "b",
                "suspended",
            ]),
        ] {
            assert!(!pattern.matches(&other), "{other}");
        }
    }

    #[test]
    fn rejects_patterns_with_an_empty_key() {
        for pattern in ["", ".", "a..b", "a.", ".a"] {
            assert!(pattern.parse::<Pattern>().is_err(), "{pattern:?}");
        }
    }

    #[test]
    fn an_empty_list_allows_nothing() {
        assert!(!AllowList::default().allows(&Path::from(["a"])));
    }

    #[test]
    fn deserializes_from_a_list_of_strings() {
        #[derive(Deserialize, Serialize)]
        struct Config {
            allowed: AllowList,
        }
        let config: Config = toml::from_str(r#"allowed = ["a.*.b", "c"]"#).unwrap();
        assert_eq!(config.allowed, AllowList::from(["a.*.b", "c"]));
        assert_eq!(
            toml::to_string(&config).unwrap().trim(),
            r#"allowed = ["a.*.b", "c"]"#
        );
        assert!(toml::from_str::<Config>(r#"allowed = ["a..b"]"#).is_err());
    }
}
