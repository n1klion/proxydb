//! Per-connection access policy: namespace allowlist and field masking.

use std::collections::BTreeSet;

use proxydb_core::{ProxyError, glob};
use serde::Deserialize;

/// Backend-specific settings from `[connections.<alias>]`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MongoSettings {
    /// Allowed namespaces as `db.collection` patterns with `*` wildcards.
    /// Empty = everything (except `system.*` collections).
    #[serde(default)]
    pub allow: Vec<String>,
    /// Field masking rules.
    #[serde(default)]
    pub mask: Vec<MaskEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum MaskEntry {
    /// Shorthand: a field name masked in every collection.
    Field(String),
    /// Field names masked in collections matching `collections` patterns.
    Rule(MaskRule),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaskRule {
    #[serde(default = "all_collections")]
    pub collections: Vec<String>,
    pub fields: Vec<String>,
}

fn all_collections() -> Vec<String> {
    vec!["*".into()]
}

/// A namespace `db.coll`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ns {
    pub db: String,
    pub coll: String,
}

impl Ns {
    pub fn new(db: impl Into<String>, coll: impl Into<String>) -> Self {
        Self {
            db: db.into(),
            coll: coll.into(),
        }
    }
}

impl std::fmt::Display for Ns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.db, self.coll)
    }
}

/// Set of masked field names (matched as keys at any depth).
#[derive(Debug, Default, Clone)]
pub struct MaskedFields(BTreeSet<String>);

impl MaskedFields {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }
    /// True if any dot-separated segment of `path` is a masked name.
    pub fn touches_path(&self, path: &str) -> Option<String> {
        path.split('.').find(|seg| self.0.contains(*seg)).map(str::to_string)
    }
}

#[derive(Debug)]
struct CompiledMask {
    collections: Vec<String>,
    fields: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Policy {
    allow: Vec<String>,
    masks: Vec<CompiledMask>,
}

impl Policy {
    pub fn from_settings(settings: MongoSettings) -> Result<Self, String> {
        for p in &settings.allow {
            if p.is_empty() {
                return Err("empty pattern in `allow`".into());
            }
        }
        let mut masks = Vec::new();
        for entry in settings.mask {
            let rule = match entry {
                MaskEntry::Field(f) => MaskRule {
                    collections: all_collections(),
                    fields: vec![f],
                },
                MaskEntry::Rule(r) => r,
            };
            for f in &rule.fields {
                if f.is_empty() || f.contains('.') || f.starts_with('$') {
                    return Err(format!(
                        "mask field {f:?}: use a plain field name (it is masked at any nesting depth)"
                    ));
                }
            }
            masks.push(CompiledMask {
                collections: rule.collections,
                fields: rule.fields,
            });
        }
        Ok(Self {
            allow: settings.allow,
            masks,
        })
    }

    /// Check that a namespace may be read.
    pub fn check_ns(&self, ns: &Ns) -> Result<(), ProxyError> {
        if ns.db.is_empty() || ns.coll.is_empty() {
            return Err(ProxyError::bad_request(
                "database and collection names must not be empty",
            ));
        }
        let full = ns.to_string();
        if ns.coll.starts_with("system.") {
            let explicit = self
                .allow
                .iter()
                .any(|p| p.contains("system.") && glob::matches(p, &full));
            if !explicit {
                return Err(ProxyError::denied(format!(
                    "{full}: system collections are not accessible (add an explicit `allow` pattern containing \"system.\" to permit)"
                )));
            }
            return Ok(());
        }
        if self.allow.is_empty() || self.allow.iter().any(|p| glob::matches(p, &full)) {
            Ok(())
        } else {
            Err(ProxyError::denied(format!(
                "{full} is not in the allowlist for this connection (run `proxydb mongo collections <db>` to see accessible collections)"
            )))
        }
    }

    pub fn db_visible(&self, db: &str) -> bool {
        self.allow.is_empty()
            || self.allow.iter().any(|p| {
                let db_pat = p.split_once('.').map_or(p.as_str(), |(d, _)| d);
                glob::matches(db_pat, db)
            })
    }

    pub fn coll_visible(&self, db: &str, coll: &str) -> bool {
        self.check_ns(&Ns::new(db, coll)).is_ok()
    }

    /// Masked field names in effect for a request touching `namespaces`.
    pub fn masked_fields<'a>(&self, namespaces: impl IntoIterator<Item = &'a Ns>) -> MaskedFields {
        let names: Vec<String> = namespaces.into_iter().map(Ns::to_string).collect();
        let mut out = BTreeSet::new();
        for m in &self.masks {
            if m.collections.iter().any(|p| names.iter().any(|n| glob::matches(p, n))) {
                out.extend(m.fields.iter().cloned());
            }
        }
        MaskedFields(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(toml_src: &str) -> Policy {
        let s: MongoSettings = toml::from_str(toml_src).unwrap();
        Policy::from_settings(s).unwrap()
    }

    #[test]
    fn allowlist() {
        let p = policy(r#"allow = ["app.*", "analytics.events"]"#);
        assert!(p.check_ns(&Ns::new("app", "users")).is_ok());
        assert!(p.check_ns(&Ns::new("analytics", "events")).is_ok());
        assert!(p.check_ns(&Ns::new("analytics", "secrets")).is_err());
        assert!(p.check_ns(&Ns::new("admin", "x")).is_err());
        assert!(p.db_visible("app") && p.db_visible("analytics") && !p.db_visible("admin"));
    }

    #[test]
    fn system_collections_need_explicit_allow() {
        let open = policy("");
        assert!(open.check_ns(&Ns::new("app", "users")).is_ok());
        assert!(open.check_ns(&Ns::new("admin", "system.users")).is_err());
        let p = policy(r#"allow = ["app.system.profile"]"#);
        assert!(p.check_ns(&Ns::new("app", "system.profile")).is_ok());
    }

    #[test]
    fn masks_scoped_by_collection() {
        let p = policy(
            r#"
            mask = ["password", { collections = ["app.users"], fields = ["email"] }]
            "#,
        );
        let users = Ns::new("app", "users");
        let orders = Ns::new("app", "orders");
        let m = p.masked_fields([&orders]);
        assert!(m.contains("password") && !m.contains("email"));
        let m = p.masked_fields([&orders, &users]);
        assert!(m.contains("email"));
        assert_eq!(m.touches_path("user.email"), Some("email".into()));
    }

    #[test]
    fn dotted_mask_rejected() {
        let s: MongoSettings = toml::from_str(r#"mask = ["a.b"]"#).unwrap();
        assert!(Policy::from_settings(s).is_err());
    }
}
