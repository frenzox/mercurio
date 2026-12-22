//! Topic access control.
//!
//! [`AclFile`] reads the access control list format of mosquitto's
//! `acl_file`, so existing files can be reused:
//!
//! ```text
//! # Rules before any `user` line apply to anonymous clients
//! topic read public/#
//!
//! user alice
//! topic readwrite alice/#
//! topic deny alice/secret
//!
//! # Patterns apply to every client; %u is the user name, %c the client id
//! pattern write devices/%c/status
//! ```
//!
//! Anything not granted is denied, and `deny` overrides any grant.
//!
//! Publishing to `$CONTROL/...`, which administers the broker, needs a
//! rule granting write access to that topic by name: a first-level
//! wildcard, as in `topic #`, never matches topics starting with `$`.

use std::collections::HashMap;

use mercurio_core::topic::{filter_covers, topic_matches_filter, validate_subscribe_filter};

use crate::plugin::{ready, BoxFuture, ClientInfo, Decision, Plugin, PluginKind, PluginStatus};

/// What a client wants to do with a topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Access {
    /// Receive a message published to it
    Read,
    /// Publish to it
    Write,
    /// Subscribe to it, `topic` being a topic filter
    Subscribe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grant {
    Read,
    Write,
    ReadWrite,
    Deny,
}

impl Grant {
    fn allows(self, access: Access) -> bool {
        matches!(
            (self, access),
            (Grant::ReadWrite, _)
                | (Grant::Read, Access::Read | Access::Subscribe)
                | (Grant::Write, Access::Write)
        )
    }
}

#[derive(Debug, Clone)]
struct Rule {
    grant: Grant,
    filter: String,
}

/// Access control list in mosquitto's `acl_file` format.
#[derive(Debug, Clone, Default)]
pub struct AclFile {
    anonymous: Vec<Rule>,
    users: HashMap<String, Vec<Rule>>,
    /// Rules for every client, with `%u` and `%c` still to substitute
    patterns: Vec<Rule>,
}

/// Why an ACL file could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclParseError {
    line: usize,
    message: String,
}

impl AclParseError {
    /// 1-based line number where parsing failed.
    pub fn line(&self) -> usize {
        self.line
    }
}

impl std::fmt::Display for AclParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for AclParseError {}

impl AclFile {
    /// Reads rules in mosquitto's ACL file format: `user`, `topic` and
    /// `pattern` lines, `%c` and `%u` standing for the client id and user
    /// name in patterns. Fails on a line it doesn't understand, or a topic
    /// that isn't a valid filter.
    pub fn parse(contents: &str) -> Result<Self, AclParseError> {
        let mut acl = AclFile::default();
        let mut current_user: Option<String> = None;

        for (number, line) in contents.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let (keyword, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let rest = rest.trim();
            let error = |message: &str| AclParseError {
                line: number + 1,
                message: message.to_string(),
            };

            match keyword {
                "user" => {
                    if rest.is_empty() {
                        return Err(error("`user` needs a user name"));
                    }
                    current_user = Some(rest.to_string());
                }
                "topic" | "pattern" => {
                    let rule = parse_rule(rest).map_err(|e| error(&e))?;
                    match (keyword, &current_user) {
                        ("pattern", _) => acl.patterns.push(rule),
                        (_, Some(user)) => acl.users.entry(user.clone()).or_default().push(rule),
                        (_, None) => acl.anonymous.push(rule),
                    }
                }
                _ => return Err(error(&format!("unknown keyword `{keyword}`"))),
            }
        }

        Ok(acl)
    }

    /// The rules that apply to `client`, patterns already substituted.
    fn rules_for(&self, client: &ClientInfo) -> Vec<Rule> {
        let own = match &client.username {
            Some(username) => self.users.get(username).map(Vec::as_slice),
            None => Some(self.anonymous.as_slice()),
        };
        let mut rules: Vec<Rule> = own.unwrap_or_default().to_vec();

        for pattern in &self.patterns {
            // A pattern naming the user can't apply to anonymous clients
            if pattern.filter.contains("%u") && client.username.is_none() {
                continue;
            }
            let username = client.username.as_deref().unwrap_or_default();
            // An identity with wildcards or levels in it would widen the
            // pattern, `+` as a client id granting every client's topics
            // (mosquitto's CVE-2017-7650). Denials stay, as widening one
            // only denies more.
            let widens = |identity: &str| identity.contains(['+', '#', '/']);
            if pattern.grant != Grant::Deny
                && ((pattern.filter.contains("%c") && widens(&client.client_id))
                    || (pattern.filter.contains("%u") && widens(username)))
            {
                continue;
            }
            // In one pass, so an identity that itself reads `%u` or `%c`
            // isn't substituted in turn, past the check above
            let mut filter = String::with_capacity(pattern.filter.len());
            let mut rest = pattern.filter.as_str();
            while let Some(at) = rest.find('%') {
                filter.push_str(&rest[..at]);
                let (identity, skip) = match rest.as_bytes().get(at + 1) {
                    Some(b'c') => (client.client_id.as_str(), 2),
                    Some(b'u') => (username, 2),
                    _ => ("%", 1),
                };
                filter.push_str(identity);
                rest = &rest[at + skip..];
            }
            filter.push_str(rest);
            // A pattern outside the `$` system namespace (`$CONTROL`, `$SYS`,
            // `$share`) must not grant access to one through a substituted
            // client id or user name.
            if pattern.grant != Grant::Deny
                && !pattern.filter.starts_with('$')
                && filter.starts_with('$')
            {
                continue;
            }
            rules.push(Rule {
                grant: pattern.grant,
                filter,
            });
        }

        rules
    }
}

fn parse_rule(rest: &str) -> Result<Rule, String> {
    if matches!(rest, "" | "read" | "write" | "readwrite" | "deny") {
        return Err("rule needs a topic".to_string());
    }
    // The access is optional and defaults to readwrite, as in mosquitto
    let (grant, filter) = match rest.split_once(char::is_whitespace) {
        Some(("read", filter)) => (Grant::Read, filter),
        Some(("write", filter)) => (Grant::Write, filter),
        Some(("readwrite", filter)) => (Grant::ReadWrite, filter),
        Some(("deny", filter)) => (Grant::Deny, filter),
        _ => (Grant::ReadWrite, rest),
    };
    let filter = filter.trim();
    // A misplaced wildcard, as in `a/#/b`, would match more than it reads
    validate_subscribe_filter(filter).map_err(|e| format!("invalid topic `{filter}`: {e}"))?;
    Ok(Rule {
        grant,
        filter: filter.to_string(),
    })
}

impl AclFile {
    /// Whether the file grants `client` `access` to `topic`, a topic filter
    /// when subscribing.
    pub fn allows(&self, client: &ClientInfo, topic: &str, access: Access) -> bool {
        let rules = self.rules_for(client);
        let matching = rules.iter().filter(|rule| match access {
            Access::Subscribe => filter_covers(&rule.filter, topic),
            _ => topic_matches_filter(topic, &rule.filter),
        });

        let mut allowed = false;
        for rule in matching {
            if rule.grant == Grant::Deny {
                return false;
            }
            allowed |= rule.grant.allows(access);
        }
        allowed
    }
}

impl Plugin for AclFile {
    fn name(&self) -> &str {
        "acl-file"
    }

    fn status(&self) -> PluginStatus {
        PluginStatus::new(self.name(), PluginKind::Builtin)
            .with_hooks(&["authorize", "authorize_control"])
    }

    /// Never defers: anything the file doesn't grant is denied.
    fn authorize<'a>(
        &'a self,
        client: &'a ClientInfo,
        topic: &'a str,
        access: Access,
    ) -> BoxFuture<'a, Decision> {
        ready(if self.allows(client, topic, access) {
            Decision::Allow
        } else {
            Decision::Deny
        })
    }

    /// Allows what a rule grants write access to, as for other topics.
    fn authorize_control<'a>(
        &'a self,
        client: &'a ClientInfo,
        topic: &'a str,
    ) -> BoxFuture<'a, Decision> {
        self.authorize(client, topic, Access::Write)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACL: &str = "
        # Anonymous clients
        topic read public/#

        user alice
        topic readwrite alice/#
        topic deny alice/secret
        topic sensors/+/temperature
        topic read feeds/+

        pattern write devices/%c/status
        pattern read users/%u/inbox
    ";

    fn client(client_id: &str, username: Option<&str>) -> ClientInfo {
        ClientInfo::new(client_id, username.map(Into::into))
    }

    #[test]
    fn test_rules_by_user() {
        let acl = AclFile::parse(ACL).unwrap();
        let anonymous = client("c1", None);
        let alice = client("c2", Some("alice"));

        assert!(acl.allows(&anonymous, "public/news", Access::Read));
        assert!(!acl.allows(&anonymous, "public/news", Access::Write));
        assert!(!acl.allows(&anonymous, "alice/notes", Access::Read));

        assert!(acl.allows(&alice, "alice/notes", Access::Write));
        assert!(!acl.allows(&alice, "alice/secret", Access::Read));
        assert!(acl.allows(&alice, "sensors/kitchen/temperature", Access::Write));
        // Rules for anonymous clients don't apply to named users
        assert!(!acl.allows(&alice, "public/news", Access::Read));
    }

    #[test]
    fn test_patterns_substitute_client_and_user() {
        let acl = AclFile::parse(ACL).unwrap();

        assert!(acl.allows(&client("dev7", None), "devices/dev7/status", Access::Write));
        assert!(!acl.allows(&client("dev7", None), "devices/dev8/status", Access::Write));
        assert!(acl.allows(&client("x", Some("bob")), "users/bob/inbox", Access::Read));
        assert!(!acl.allows(&client("x", None), "users//inbox", Access::Read));
    }

    #[test]
    fn test_identities_with_wildcards_or_levels_gain_nothing_from_patterns() {
        let acl = AclFile::parse(ACL).unwrap();

        for client_id in ["+", "#", "dev7/../dev8", "a/b"] {
            let client = client(client_id, None);
            assert!(!acl.allows(&client, "devices/dev8/status", Access::Write));
            assert!(!acl.allows(&client, "devices/a/b/status", Access::Write));
        }
        let bob = client("x", Some("+"));
        assert!(!acl.allows(&bob, "users/alice/inbox", Access::Read));

        // A pattern's denial still applies, however wide it becomes
        let acl =
            AclFile::parse("topic readwrite devices/#\npattern deny devices/%c/secret").unwrap();
        assert!(!acl.allows(&client("+", None), "devices/dev8/secret", Access::Read));
        assert!(acl.allows(&client("+", None), "devices/dev8/status", Access::Read));
    }

    #[test]
    fn test_a_substituted_identity_is_not_substituted_again() {
        let acl = AclFile::parse(ACL).unwrap();

        // A client id of `%u` names no user's topics
        let bob = client("%u", Some("bob"));
        assert!(acl.allows(&bob, "devices/%u/status", Access::Write));
        assert!(!acl.allows(&bob, "devices/bob/status", Access::Write));
        let wide = client("%u", Some("+"));
        assert!(!acl.allows(&wide, "devices/dev8/status", Access::Write));
        // Nor does a user name of `%c` name a client's
        let carol = client("dev8", Some("%c"));
        assert!(!acl.allows(&carol, "users/dev8/inbox", Access::Read));
    }

    #[test]
    fn test_rules_with_misplaced_wildcards_are_refused() {
        assert!(AclFile::parse("topic read devices/#/status").is_err());
        assert!(AclFile::parse("pattern write devices/a+/status").is_err());
    }

    #[test]
    fn test_subscription_filters_need_covering_rules() {
        let acl = AclFile::parse(ACL).unwrap();
        let alice = client("c", Some("alice"));

        assert!(acl.allows(&alice, "alice/#", Access::Subscribe));
        assert!(acl.allows(&alice, "sensors/+/temperature", Access::Subscribe));
        // Would also match topics no rule grants
        assert!(!acl.allows(&alice, "#", Access::Subscribe));
        assert!(!acl.allows(&alice, "sensors/#", Access::Subscribe));
        assert!(acl.allows(&alice, "feeds/+", Access::Subscribe));
        assert!(acl.allows(&alice, "feeds/news", Access::Subscribe));
        // `+` in the rule covers one level, `#` in the filter many
        assert!(!acl.allows(&alice, "feeds/#", Access::Subscribe));
        assert!(!acl.allows(&alice, "feeds/news/#", Access::Subscribe));
    }

    #[tokio::test]
    async fn test_control_needs_a_rule_naming_it() {
        let acl = AclFile::parse("topic readwrite #\nuser admin\ntopic write $CONTROL/broker/v1/#")
            .unwrap();
        let anonymous = client("c", None);
        let admin = client("a", Some("admin"));
        assert_eq!(
            acl.authorize_control(&anonymous, "$CONTROL/broker/v1")
                .await,
            Decision::Deny
        );
        assert_eq!(
            acl.authorize_control(&admin, "$CONTROL/broker/v1/listClients")
                .await,
            Decision::Allow
        );
        assert_eq!(
            acl.authorize_control(&admin, "$CONTROL/dynamic-security/v1")
                .await,
            Decision::Deny
        );
    }

    #[tokio::test]
    async fn test_pattern_substitution_cannot_enter_dollar_namespaces() {
        let acl = AclFile::parse("pattern readwrite %c/#\npattern readwrite %u/#").unwrap();

        let control_client = client("$CONTROL", Some("alice"));
        assert!(!acl.allows(&control_client, "$CONTROL/broker/v1", Access::Write));
        assert_eq!(
            acl.authorize_control(&control_client, "$CONTROL/broker/v1")
                .await,
            Decision::Deny
        );

        let sys_client = client("$SYS", None);
        assert!(!acl.allows(&sys_client, "$SYS/broker/version", Access::Read));

        let control_user = client("dev1", Some("$CONTROL"));
        assert_eq!(
            acl.authorize_control(&control_user, "$CONTROL/broker/v1")
                .await,
            Decision::Deny
        );

        // Normal identities still match, and explicit `$` patterns still work.
        assert!(acl.allows(&client("dev1", None), "dev1/status", Access::Write));
        let explicit = AclFile::parse("pattern read $SYS/broker/%c").unwrap();
        assert!(explicit.allows(
            &client("version", None),
            "$SYS/broker/version",
            Access::Read
        ));
    }

    #[test]
    fn test_parse_errors_name_the_line() {
        let err = AclFile::parse("user alice\nallow everything").unwrap_err();
        assert_eq!(err.line(), 2);
        assert_eq!(err.to_string(), "line 2: unknown keyword `allow`");

        let err = AclFile::parse("topic read").unwrap_err();
        assert_eq!(err.line(), 1);
        assert_eq!(err.to_string(), "line 1: rule needs a topic");
    }
}
