//! MQTT topic validation utilities.
//!
//! This module provides validation for MQTT topic names and topic filters
//! according to the MQTT specification.

use core::fmt;

/// Maximum topic name/filter length in bytes (UTF-8 encoded).
pub const MAX_TOPIC_LENGTH: usize = 65535;

/// Most levels a topic name or filter may have. MQTT sets no limit, but
/// brokers walk topics level by level, and an unbounded depth lets one
/// client exhaust a thread's stack; real topics rarely pass ten.
pub const MAX_TOPIC_LEVELS: usize = 256;

/// Error type for topic validation failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TopicValidationError {
    /// Topic is empty (zero length).
    Empty,
    /// Topic exceeds maximum length.
    TooLong,
    /// Topic has more than `MAX_TOPIC_LEVELS` levels.
    TooManyLevels,
    /// Topic contains null character (U+0000).
    ContainsNullChar,
    /// Wildcard characters not allowed in publish topics.
    WildcardInPublishTopic,
    /// Single-level wildcard (+) must occupy entire level.
    InvalidSingleLevelWildcard,
    /// Multi-level wildcard (#) must be at end and occupy entire level.
    InvalidMultiLevelWildcard,
    /// A `$share/` filter without a valid share name and topic filter.
    InvalidSharedSubscription,
}

impl fmt::Display for TopicValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TopicValidationError::Empty => write!(f, "topic name cannot be empty"),
            TopicValidationError::TooLong => {
                write!(
                    f,
                    "topic name exceeds maximum length of {} bytes",
                    MAX_TOPIC_LENGTH
                )
            }
            TopicValidationError::TooManyLevels => {
                write!(
                    f,
                    "topic name exceeds the maximum of {} levels",
                    MAX_TOPIC_LEVELS
                )
            }
            TopicValidationError::ContainsNullChar => {
                write!(f, "topic name cannot contain null character")
            }
            TopicValidationError::WildcardInPublishTopic => {
                write!(
                    f,
                    "wildcard characters (+, #) not allowed in publish topics"
                )
            }
            TopicValidationError::InvalidSingleLevelWildcard => {
                write!(
                    f,
                    "single-level wildcard (+) must occupy entire topic level"
                )
            }
            TopicValidationError::InvalidMultiLevelWildcard => {
                write!(
                    f,
                    "multi-level wildcard (#) must be at end and occupy entire level"
                )
            }
            TopicValidationError::InvalidSharedSubscription => {
                write!(
                    f,
                    "shared subscriptions must be $share/{{share name}}/{{topic filter}}"
                )
            }
        }
    }
}

impl core::error::Error for TopicValidationError {}

/// Validate a topic name for publishing.
///
/// Publish topic names must:
/// - Not be empty
/// - Not exceed 65535 bytes
/// - Not contain null characters
/// - Not contain wildcard characters (+ or #)
///
/// # Examples
///
/// ```
/// use mercurio_core::topic::validate_publish_topic;
///
/// assert!(validate_publish_topic("sensors/temperature/room1").is_ok());
/// assert!(validate_publish_topic("sensors/+/room1").is_err()); // wildcards not allowed
/// ```
pub fn validate_publish_topic(topic: &str) -> Result<(), TopicValidationError> {
    validate_common(topic)?;

    // Publish topics must not contain wildcards
    if topic.contains('+') || topic.contains('#') {
        return Err(TopicValidationError::WildcardInPublishTopic);
    }

    Ok(())
}

/// Validate a topic filter for subscribing.
///
/// Subscribe topic filters must:
/// - Not be empty
/// - Not exceed 65535 bytes
/// - Not contain null characters
/// - Single-level wildcard (+) must occupy entire level
/// - Multi-level wildcard (#) must be at end and occupy entire level
///
/// # Examples
///
/// ```
/// use mercurio_core::topic::validate_subscribe_filter;
///
/// // Valid filters
/// assert!(validate_subscribe_filter("sensors/temperature/room1").is_ok());
/// assert!(validate_subscribe_filter("sensors/+/room1").is_ok());
/// assert!(validate_subscribe_filter("sensors/#").is_ok());
/// assert!(validate_subscribe_filter("#").is_ok());
/// assert!(validate_subscribe_filter("+/+/+").is_ok());
///
/// // Invalid filters
/// assert!(validate_subscribe_filter("sensors/temp+/room1").is_err());
/// assert!(validate_subscribe_filter("sensors/#/room1").is_err());
/// ```
pub fn validate_subscribe_filter(filter: &str) -> Result<(), TopicValidationError> {
    validate_common(filter)?;

    if filter.starts_with(SHARED_PREFIX) {
        // The share name can't hold wildcards [MQTT-4.8.2-2], and the topic
        // filter after it must be a valid non-shared topic filter
        let (share_name, topic_filter) = parse_shared_subscription(filter)
            .ok_or(TopicValidationError::InvalidSharedSubscription)?;
        if share_name.is_empty() || share_name.contains(['+', '#']) {
            return Err(TopicValidationError::InvalidSharedSubscription);
        }
        return validate_topic_filter(topic_filter);
    }

    validate_topic_filter(filter)
}

/// Validates a non-shared topic filter (after any outer `$share/{name}/` has
/// been stripped) without heap allocation.
fn validate_topic_filter(filter: &str) -> Result<(), TopicValidationError> {
    validate_common(filter)?;

    let mut levels = filter.split('/').peekable();
    while let Some(level) = levels.next() {
        // Check single-level wildcard (+)
        if level.contains('+') && level != "+" {
            // + must be the entire level, not mixed with other characters
            return Err(TopicValidationError::InvalidSingleLevelWildcard);
        }

        // Check multi-level wildcard (#)
        if level.contains('#') {
            // # must be the entire level
            if level != "#" {
                return Err(TopicValidationError::InvalidMultiLevelWildcard);
            }
            // # must be the last level
            if levels.peek().is_some() {
                return Err(TopicValidationError::InvalidMultiLevelWildcard);
            }
        }
    }

    Ok(())
}

const SHARED_PREFIX: &str = "$share/";

/// Splits a shared subscription filter, `$share/{share name}/{topic filter}`,
/// into its share name and topic filter. Returns None for other filters.
pub fn parse_shared_subscription(filter: &str) -> Option<(&str, &str)> {
    filter.strip_prefix(SHARED_PREFIX)?.split_once('/')
}

/// Common validation rules for both publish topics and subscribe filters.
fn validate_common(topic: &str) -> Result<(), TopicValidationError> {
    // Check empty
    if topic.is_empty() {
        return Err(TopicValidationError::Empty);
    }

    // Check length (UTF-8 encoded bytes)
    if topic.len() > MAX_TOPIC_LENGTH {
        return Err(TopicValidationError::TooLong);
    }

    // Check for null character
    if topic.contains('\0') {
        return Err(TopicValidationError::ContainsNullChar);
    }

    if topic.bytes().filter(|&b| b == b'/').count() >= MAX_TOPIC_LEVELS {
        return Err(TopicValidationError::TooManyLevels);
    }

    Ok(())
}

/// Whether `topic` matches the subscription `filter`, wildcards included.
pub fn topic_matches_filter(topic: &str, filter: &str) -> bool {
    // Wildcards at the first level never match topics starting with `$`,
    // which are reserved for server use [MQTT-4.7.2-1]
    if topic.starts_with('$') && (filter.starts_with('+') || filter.starts_with('#')) {
        return false;
    }

    let mut topic_levels = topic.split('/');
    for filter_level in filter.split('/') {
        if filter_level == "#" {
            return true;
        }
        match topic_levels.next() {
            Some(level) if filter_level == "+" || filter_level == level => {}
            _ => return false,
        }
    }
    topic_levels.next().is_none()
}

/// Whether `filter` matches every topic the subscription filter `subset`
/// can match, so that a grant on `filter` may allow subscribing to `subset`.
/// A shared subscription, `$share/{share name}/{topic filter}`, is decided
/// on its topic filter.
///
/// [`topic_matches_filter`] can't answer this with `subset` as the topic:
/// `+` there matches a literal `#` level, so `x/+` would cover `x/#`.
pub fn filter_covers(filter: &str, subset: &str) -> bool {
    let subset = parse_shared_subscription(subset).map_or(subset, |(_, filter)| filter);

    // A first-level wildcard never matches `$` topics [MQTT-4.7.2-1], so it
    // covers a subset only if the subset can't match them either
    if subset.starts_with('$') && (filter.starts_with('+') || filter.starts_with('#')) {
        return false;
    }

    let mut subset_levels = subset.split('/');
    for filter_level in filter.split('/') {
        if filter_level == "#" {
            return true;
        }
        match subset_levels.next() {
            // `#` in the subset matches any number of levels, which only a
            // `#` in the filter matches too
            Some("#") | None => return false,
            Some("+") if filter_level != "+" => return false,
            Some(level) if filter_level == "+" || filter_level == level => {}
            Some(_) => return false,
        }
    }
    subset_levels.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shared_subscription_filters() {
        assert_eq!(
            parse_shared_subscription("$share/workers/jobs/#"),
            Some(("workers", "jobs/#"))
        );
        assert_eq!(parse_shared_subscription("jobs/#"), None);

        assert!(validate_subscribe_filter("$share/workers/jobs/#").is_ok());
        // A nested `$share/` inside the inner filter is treated as a literal
        // topic filter, not recursively parsed as a second shared subscription.
        assert!(validate_subscribe_filter("$share/workers/$share/inner").is_ok());
        for invalid in [
            "$share/workers",
            "$share//jobs",
            "$share/w+/jobs",
            "$share/w/",
        ] {
            assert!(validate_subscribe_filter(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn test_topic_matches_filter() {
        assert!(topic_matches_filter("a/b/c", "a/b/c"));
        assert!(topic_matches_filter("a/b/c", "a/+/c"));
        assert!(topic_matches_filter("a/b/c", "a/#"));
        assert!(topic_matches_filter("a", "a/#"));
        assert!(topic_matches_filter("a/", "a/+"));
        assert!(!topic_matches_filter("a/b", "a/b/c"));
        assert!(!topic_matches_filter("a/b/c", "a/+"));

        assert!(!topic_matches_filter("$SYS/load", "#"));
        assert!(!topic_matches_filter("$SYS/load", "+/load"));
        assert!(topic_matches_filter("$SYS/load", "$SYS/#"));
    }

    #[test]
    fn test_filter_covers() {
        assert!(filter_covers("x/+", "x/a"));
        assert!(filter_covers("x/+", "x/+"));
        assert!(!filter_covers("x/+", "x/#"));
        assert!(!filter_covers("x/+", "x/a/b"));
        assert!(!filter_covers("x/+", "x"));

        assert!(filter_covers("x/#", "x/+"));
        assert!(filter_covers("x/#", "x/a/b"));
        assert!(filter_covers("x/#", "x/#"));
        assert!(filter_covers("x/#", "x"));
        assert!(filter_covers("x/#", "x/+/#"));
        assert!(!filter_covers("x/#", "y/a"));
        assert!(!filter_covers("x/#", "+/a"));
        assert!(!filter_covers("x/#", "#"));

        assert!(!filter_covers("+/+", "#"));
        assert!(!filter_covers("+/+", "a/#"));
        assert!(filter_covers("+/+", "+/a"));
        assert!(!filter_covers("+/+", "+"));

        assert!(filter_covers("#", "#"));
        assert!(filter_covers("#", "+/a/#"));
        assert!(filter_covers("#", "a/b"));
        assert!(filter_covers("+", "+"));
        assert!(!filter_covers("#", "$SYS/load"));
        assert!(!filter_covers("#", "$SYS/#"));
        assert!(!filter_covers("+/load", "$SYS/load"));

        assert!(filter_covers("a/b/c", "a/b/c"));
        assert!(!filter_covers("a/b/c", "a/b"));
        assert!(!filter_covers("a/b/c", "a/b/c/d"));
        assert!(!filter_covers("a/b/c", "a/+/c"));
        assert!(filter_covers("a/+", "a/"));

        assert!(filter_covers("$SYS/#", "$SYS/load"));
        assert!(filter_covers("$SYS/#", "$SYS/+"));
        assert!(!filter_covers("$SYS/#", "+/load"));
        assert!(!filter_covers("$SYS/#", "#"));

        assert!(filter_covers("jobs/#", "$share/workers/jobs/+"));
        assert!(!filter_covers("jobs/+", "$share/workers/jobs/#"));
        assert!(!filter_covers("jobs/#", "$share/jobs/x"));
    }

    #[test]
    fn test_valid_publish_topics() {
        assert!(validate_publish_topic("a").is_ok());
        assert!(validate_publish_topic("a/b/c").is_ok());
        assert!(validate_publish_topic("sensors/temperature/room1").is_ok());
        assert!(validate_publish_topic("/leading/slash").is_ok());
        assert!(validate_publish_topic("trailing/slash/").is_ok());
        assert!(validate_publish_topic("//double//slash").is_ok());
        assert!(validate_publish_topic("$SYS/broker/clients/connected").is_ok());
    }

    #[test]
    fn test_publish_topic_empty() {
        assert_eq!(validate_publish_topic(""), Err(TopicValidationError::Empty));
    }

    #[test]
    fn test_publish_topic_null_char() {
        assert_eq!(
            validate_publish_topic("foo\0bar"),
            Err(TopicValidationError::ContainsNullChar)
        );
    }

    #[test]
    fn test_publish_topic_wildcards_rejected() {
        assert_eq!(
            validate_publish_topic("sensors/+/room1"),
            Err(TopicValidationError::WildcardInPublishTopic)
        );
        assert_eq!(
            validate_publish_topic("sensors/#"),
            Err(TopicValidationError::WildcardInPublishTopic)
        );
        assert_eq!(
            validate_publish_topic("+"),
            Err(TopicValidationError::WildcardInPublishTopic)
        );
        assert_eq!(
            validate_publish_topic("#"),
            Err(TopicValidationError::WildcardInPublishTopic)
        );
    }

    #[test]
    fn test_publish_topic_too_long() {
        let long_topic = "a".repeat(MAX_TOPIC_LENGTH + 1);
        assert_eq!(
            validate_publish_topic(&long_topic),
            Err(TopicValidationError::TooLong)
        );

        // Exactly at limit should be fine
        let max_topic = "a".repeat(MAX_TOPIC_LENGTH);
        assert!(validate_publish_topic(&max_topic).is_ok());
    }

    #[test]
    fn test_valid_subscribe_filters() {
        // Exact topics (no wildcards)
        assert!(validate_subscribe_filter("a").is_ok());
        assert!(validate_subscribe_filter("a/b/c").is_ok());
        assert!(validate_subscribe_filter("sensors/temperature/room1").is_ok());

        // Single-level wildcard
        assert!(validate_subscribe_filter("+").is_ok());
        assert!(validate_subscribe_filter("+/+/+").is_ok());
        assert!(validate_subscribe_filter("sensors/+/room1").is_ok());
        assert!(validate_subscribe_filter("+/temperature/+").is_ok());

        // Multi-level wildcard
        assert!(validate_subscribe_filter("#").is_ok());
        assert!(validate_subscribe_filter("sensors/#").is_ok());
        assert!(validate_subscribe_filter("sensors/temperature/#").is_ok());

        // Combined wildcards
        assert!(validate_subscribe_filter("+/#").is_ok());
        assert!(validate_subscribe_filter("sensors/+/#").is_ok());
        assert!(validate_subscribe_filter("+/+/#").is_ok());

        // Edge cases
        assert!(validate_subscribe_filter("/").is_ok());
        assert!(validate_subscribe_filter("/+").is_ok());
        assert!(validate_subscribe_filter("/#").is_ok());
    }

    #[test]
    fn test_subscribe_filter_empty() {
        assert_eq!(
            validate_subscribe_filter(""),
            Err(TopicValidationError::Empty)
        );
    }

    #[test]
    fn test_subscribe_filter_null_char() {
        assert_eq!(
            validate_subscribe_filter("foo\0bar"),
            Err(TopicValidationError::ContainsNullChar)
        );
    }

    #[test]
    fn test_subscribe_filter_invalid_single_wildcard() {
        // + must occupy entire level
        assert_eq!(
            validate_subscribe_filter("sensors/temp+/room1"),
            Err(TopicValidationError::InvalidSingleLevelWildcard)
        );
        assert_eq!(
            validate_subscribe_filter("sensors/+temp/room1"),
            Err(TopicValidationError::InvalidSingleLevelWildcard)
        );
        assert_eq!(
            validate_subscribe_filter("sensors/te+mp/room1"),
            Err(TopicValidationError::InvalidSingleLevelWildcard)
        );
        assert_eq!(
            validate_subscribe_filter("+abc"),
            Err(TopicValidationError::InvalidSingleLevelWildcard)
        );
    }

    #[test]
    fn test_subscribe_filter_invalid_multi_wildcard() {
        // # must be at end
        assert_eq!(
            validate_subscribe_filter("sensors/#/room1"),
            Err(TopicValidationError::InvalidMultiLevelWildcard)
        );
        assert_eq!(
            validate_subscribe_filter("#/sensors"),
            Err(TopicValidationError::InvalidMultiLevelWildcard)
        );

        // # must occupy entire level
        assert_eq!(
            validate_subscribe_filter("sensors/temp#"),
            Err(TopicValidationError::InvalidMultiLevelWildcard)
        );
        assert_eq!(
            validate_subscribe_filter("sensors/#temp"),
            Err(TopicValidationError::InvalidMultiLevelWildcard)
        );
        assert_eq!(
            validate_subscribe_filter("#abc"),
            Err(TopicValidationError::InvalidMultiLevelWildcard)
        );
    }

    #[test]
    fn test_subscribe_filter_too_long() {
        let long_filter = "a".repeat(MAX_TOPIC_LENGTH + 1);
        assert_eq!(
            validate_subscribe_filter(&long_filter),
            Err(TopicValidationError::TooLong)
        );
    }

    #[test]
    fn test_topic_levels_are_capped() {
        let deepest = "a/".repeat(MAX_TOPIC_LEVELS - 1) + "a";
        assert!(validate_publish_topic(&deepest).is_ok());
        assert_eq!(
            validate_publish_topic(&format!("{deepest}/a")),
            Err(TopicValidationError::TooManyLevels)
        );
        assert_eq!(
            validate_subscribe_filter(&"/".repeat(8000)),
            Err(TopicValidationError::TooManyLevels)
        );
    }
}
