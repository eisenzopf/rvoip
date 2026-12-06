use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Deserializer};

use crate::user_agent::is_token;
use crate::Action;

/// Current declarative policy schema.
pub const SCHEMA_VERSION: u16 = 1;
/// Maximum number of rules in one pack.
pub const MAX_RULES: usize = 128;
/// Maximum length of an encoded JSON pack in bytes.
pub const MAX_PACK_BYTES: usize = 65_536;
/// Largest accepted rule priority.
pub const MAX_PRIORITY: u16 = 1000;
/// Maximum rule identifier and listener identifier length in bytes.
pub const MAX_IDENTIFIER_BYTES: usize = 64;
/// Maximum configured product name or version length in bytes.
pub const MAX_TOKEN_BYTES: usize = 128;

/// Point in the processing path where the caller evaluates a policy decision.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Stage {
    /// After SIP decoding and before transaction processing.
    Ingress,
    /// After the stack has classified the transaction.
    Transaction,
    /// After authentication and route lookup, before a protected side effect.
    Authorization,
}

/// Application listener scope of a rule.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuleScope {
    /// Evaluate for any listener.
    Any,
    /// Evaluate for one exact, case-sensitive listener ID.
    Listener {
        /// Configured listener identifier.
        listener_id: String,
    },
}

impl RuleScope {
    pub(crate) fn contains(&self, observed_listener: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Listener { listener_id } => listener_id == observed_listener,
        }
    }

    fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Any, _) | (_, Self::Any) => true,
            (Self::Listener { listener_id: left }, Self::Listener { listener_id: right }) => {
                left == right
            }
        }
    }
}

/// Rule condition evaluated by the policy engine.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuleCondition {
    /// Match one complete product from decoded, typed request User-Agent values.
    UserAgentProduct {
        /// Product name matched ASCII case-insensitively.
        product: String,
        /// Optional exact ASCII case-insensitive version constraint.
        version: Option<String>,
    },
    /// Require an exact grant for operations other than published inbound delivery.
    RequireRoutePermission,
}

impl RuleCondition {
    fn required_stage(&self) -> Stage {
        match self {
            Self::UserAgentProduct { .. } => Stage::Ingress,
            Self::RequireRoutePermission => Stage::Authorization,
        }
    }

    fn default_action(&self) -> Action {
        match self {
            Self::UserAgentProduct { .. } => Action::Discard,
            Self::RequireRoutePermission => Action::Deny,
        }
    }
}

/// A policy rule, before validation of its configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    id: Arc<str>,
    stage: Stage,
    condition: RuleCondition,
    priority: u16,
    scope: RuleScope,
    action: Action,
    initial_request_only: bool,
}

impl Rule {
    /// Describe the condition and stage with priority zero and the default action.
    pub fn new(id: impl Into<Arc<str>>, stage: Stage, condition: RuleCondition) -> Self {
        let action = condition.default_action();
        Self {
            id: id.into(),
            stage,
            condition,
            priority: 0,
            scope: RuleScope::Any,
            action,
            initial_request_only: false,
        }
    }

    /// Set priority. Higher values are evaluated first within the same stage.
    #[must_use]
    pub fn with_priority(mut self, priority: u16) -> Self {
        self.priority = priority;
        self
    }

    /// Restrict evaluation to the supplied listener scope.
    #[must_use]
    pub fn with_scope(mut self, scope: RuleScope) -> Self {
        self.scope = scope;
        self
    }

    /// Set the action for a matching ingress rule or missing route permission.
    #[must_use]
    pub fn with_action(mut self, action: Action) -> Self {
        self.action = action;
        self
    }

    /// Restrict an ingress product rule to an initial INVITE, REGISTER or OPTIONS.
    ///
    /// These requests must carry one parsed To header without a tag. This
    /// restriction leaves dialog controls to the application's normal SIP path.
    #[must_use]
    pub fn with_initial_request_scope(mut self) -> Self {
        self.initial_request_only = true;
        self
    }

    fn validate(&self) -> Result<(), PackError> {
        let required_stage = self.condition.required_stage();
        if self.stage != required_stage {
            return Err(PackError::Stage(RuleStageError {
                rule_id: Arc::clone(&self.id),
                stage: self.stage,
                required_stage,
            }));
        }
        if !valid_identifier(&self.id) {
            return Err(PackError::InvalidRuleId {
                rule_id: Arc::clone(&self.id),
            });
        }
        if self.priority > MAX_PRIORITY {
            return Err(PackError::InvalidPriority {
                rule_id: Arc::clone(&self.id),
                priority: self.priority,
            });
        }
        if self.initial_request_only && self.stage != Stage::Ingress {
            return Err(PackError::InvalidScope {
                rule_id: Arc::clone(&self.id),
                detail: "initial request scope is available only at ingress",
            });
        }
        if let RuleScope::Listener { listener_id } = &self.scope {
            let detail = if self.stage != Stage::Ingress {
                Some("listener scope is available only at ingress")
            } else if !valid_identifier(listener_id) {
                Some("invalid listener identifier")
            } else {
                None
            };
            if let Some(detail) = detail {
                return Err(PackError::InvalidScope {
                    rule_id: Arc::clone(&self.id),
                    detail,
                });
            }
        }

        match &self.condition {
            RuleCondition::UserAgentProduct { product, version } => {
                if !matches!(self.action, Action::Continue | Action::Discard) {
                    return Err(self.invalid_action());
                }
                if !valid_configured_token(product) {
                    return Err(self.invalid_pattern("product"));
                }
                if version
                    .as_deref()
                    .is_some_and(|version| !valid_configured_token(version))
                {
                    return Err(self.invalid_pattern("version"));
                }
            }
            RuleCondition::RequireRoutePermission => {
                if self.action != Action::Deny {
                    return Err(self.invalid_action());
                }
            }
        }

        Ok(())
    }

    fn invalid_action(&self) -> PackError {
        PackError::InvalidAction {
            rule_id: Arc::clone(&self.id),
            action: self.action,
        }
    }

    fn invalid_pattern(&self, field: &'static str) -> PackError {
        PackError::InvalidPattern {
            rule_id: Arc::clone(&self.id),
            field,
        }
    }
}

fn valid_identifier(value: &str) -> bool {
    value.len() <= MAX_IDENTIFIER_BYTES
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn valid_configured_token(value: &str) -> bool {
    value.len() <= MAX_TOKEN_BYTES && is_token(value)
}

/// Versioned input to validate and compile before enabling policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyPack {
    schema_version: u16,
    revision: u64,
    rules: Vec<Rule>,
}

impl PolicyPack {
    /// Create typed input for a versioned rule pack.
    pub fn new(schema_version: u16, revision: u64, rules: Vec<Rule>) -> Self {
        Self {
            schema_version,
            revision,
            rules,
        }
    }

    /// Create a current-schema pack with one rule for the supplied revision.
    pub fn single(revision: u64, rule: Rule) -> Self {
        Self::new(SCHEMA_VERSION, revision, vec![rule])
    }

    /// Decode a bounded JSON pack. The engine validates rule semantics before use.
    pub fn from_json(input: &[u8]) -> Result<Self, PackError> {
        if input.len() > MAX_PACK_BYTES {
            return Err(PackError::InputTooLarge {
                length: input.len(),
            });
        }
        let json: JsonPack = serde_json::from_slice(input).map_err(PackError::InvalidJson)?;
        Ok(Self::new(
            json.schema_version,
            json.revision,
            json.rules.into_iter().map(JsonRule::into_rule).collect(),
        ))
    }

    pub(crate) fn compile(mut self) -> Result<CompiledPack, PackError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(PackError::UnsupportedSchema {
                found: self.schema_version,
            });
        }
        if self.rules.len() > MAX_RULES {
            return Err(PackError::TooManyRules {
                count: self.rules.len(),
            });
        }

        let mut ids = HashSet::with_capacity(self.rules.len());
        for rule in &self.rules {
            rule.validate()?;
            if !ids.insert(rule.id.as_ref()) {
                return Err(PackError::DuplicateRuleId {
                    rule_id: Arc::clone(&rule.id),
                });
            }
        }

        self.rules.sort_unstable_by(|left, right| {
            right
                .priority
                .cmp(&left.priority)
                .then_with(|| left.id.cmp(&right.id))
        });
        for (index, left) in self.rules.iter().enumerate() {
            for right in &self.rules[index + 1..] {
                if left.priority != right.priority {
                    break;
                }
                // Different product predicates can match the same request
                // because User-Agent can contain multiple products.
                if left.stage == right.stage
                    && left.action != right.action
                    && left.scope.overlaps(&right.scope)
                {
                    return Err(PackError::ConflictingRules {
                        first: Arc::clone(&left.id),
                        second: Arc::clone(&right.id),
                    });
                }
            }
        }

        let mut ingress_rules = Vec::new();
        let mut authorization_rule_id = None;
        for rule in self.rules {
            match rule.condition {
                RuleCondition::UserAgentProduct { product, version } => {
                    ingress_rules.push(IngressRule {
                        id: rule.id,
                        scope: rule.scope,
                        action: rule.action,
                        product,
                        version,
                        initial_request_only: rule.initial_request_only,
                    });
                }
                RuleCondition::RequireRoutePermission => {
                    authorization_rule_id.get_or_insert(rule.id);
                }
            }
        }
        Ok(CompiledPack {
            revision: self.revision,
            ingress_rules,
            authorization_rule_id,
        })
    }
}

pub(crate) struct CompiledPack {
    pub(crate) revision: u64,
    pub(crate) ingress_rules: Vec<IngressRule>,
    pub(crate) authorization_rule_id: Option<Arc<str>>,
}

pub(crate) struct IngressRule {
    pub(crate) id: Arc<str>,
    pub(crate) scope: RuleScope,
    pub(crate) action: Action,
    pub(crate) product: String,
    pub(crate) version: Option<String>,
    pub(crate) initial_request_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonPack {
    schema_version: u16,
    revision: u64,
    rules: Vec<JsonRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonRule {
    id: String,
    stage: Stage,
    condition: JsonCondition,
    #[serde(default, deserialize_with = "deserialize_present")]
    priority: Option<u16>,
    #[serde(default, deserialize_with = "deserialize_present")]
    scope: Option<JsonScope>,
    #[serde(default, deserialize_with = "deserialize_present")]
    action: Option<Action>,
    #[serde(default, deserialize_with = "deserialize_present")]
    initial_request_only: Option<bool>,
}

impl JsonRule {
    fn into_rule(self) -> Rule {
        let condition = match self.condition {
            JsonCondition::UserAgentProduct { product, version } => {
                RuleCondition::UserAgentProduct { product, version }
            }
            JsonCondition::RequireRoutePermission {} => RuleCondition::RequireRoutePermission,
        };
        let scope = match self.scope {
            Some(JsonScope::Listener { listener_id }) => RuleScope::Listener { listener_id },
            Some(JsonScope::Any {}) | None => RuleScope::Any,
        };
        let default_action = condition.default_action();
        // A User-Agent rule screens new work by default, so an in-dialog BYE,
        // ACK, CANCEL or re-INVITE from a matching product still completes.
        let initial_request_only = self
            .initial_request_only
            .unwrap_or(matches!(condition, RuleCondition::UserAgentProduct { .. }));
        let rule = Rule::new(self.id, self.stage, condition)
            .with_priority(self.priority.unwrap_or_default())
            .with_scope(scope)
            .with_action(self.action.unwrap_or(default_action));
        if initial_request_only {
            rule.with_initial_request_scope()
        } else {
            rule
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum JsonCondition {
    UserAgentProduct {
        product: String,
        #[serde(default, deserialize_with = "deserialize_present")]
        version: Option<String>,
    },
    RequireRoutePermission {},
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum JsonScope {
    Any {},
    Listener { listener_id: String },
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    // An omitted field uses its default. A present field must decode as T.
    T::deserialize(deserializer).map(Some)
}

/// A rule requests facts that are unavailable at its configured stage.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RuleStageError {
    /// Identifier of the invalid rule.
    pub rule_id: Arc<str>,
    /// Configured stage of the rule.
    pub stage: Stage,
    /// Stage at which the required facts are available.
    pub required_stage: Stage,
}

impl fmt::Display for RuleStageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "rule {} requires {:?} facts and is configured for {:?}",
            self.rule_id, self.required_stage, self.stage
        )
    }
}

impl std::error::Error for RuleStageError {}

/// A pack cannot be decoded or compiled.
#[derive(Debug)]
#[non_exhaustive]
pub enum PackError {
    /// A rule requires facts from another stage.
    Stage(RuleStageError),
    /// Unsupported schema version.
    UnsupportedSchema {
        /// Schema version obtained from the pack.
        found: u16,
    },
    /// Encoded input exceeds the byte limit.
    InputTooLarge {
        /// Size of the encoded input.
        length: usize,
    },
    /// Invalid JSON, field, or field value.
    InvalidJson(serde_json::Error),
    /// Pack contains more than the maximum number of rules.
    TooManyRules {
        /// Number of specified rules.
        count: usize,
    },
    /// Rule identifier violates the allowed syntax or length.
    InvalidRuleId {
        /// Invalid identifier.
        rule_id: Arc<str>,
    },
    /// More than one rule shares an identifier.
    DuplicateRuleId {
        /// Identifier that appears more than once.
        rule_id: Arc<str>,
    },
    /// Rule priority exceeds the supported range.
    InvalidPriority {
        /// Identifier of the invalid rule.
        rule_id: Arc<str>,
        /// Specified priority.
        priority: u16,
    },
    /// Scope is invalid or unavailable at the configured stage.
    InvalidScope {
        /// Identifier of the invalid rule.
        rule_id: Arc<str>,
        /// Reason the scope failed validation.
        detail: &'static str,
    },
    /// The action cannot be used for the specified condition.
    InvalidAction {
        /// Identifier of the invalid rule.
        rule_id: Arc<str>,
        /// Specified action.
        action: Action,
    },
    /// A configured product name or version is an invalid SIP token.
    InvalidPattern {
        /// Identifier of the invalid rule.
        rule_id: Arc<str>,
        /// Invalid field name.
        field: &'static str,
    },
    /// Equal-priority rules can match the same input with incompatible actions.
    ConflictingRules {
        /// First rule identifier in stable sorted order.
        first: Arc<str>,
        /// Second rule identifier in stable sorted order.
        second: Arc<str>,
    },
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stage(error) => error.fmt(f),
            Self::UnsupportedSchema { found } => {
                write!(
                    f,
                    "unsupported policy schema {found}. Expected {SCHEMA_VERSION}"
                )
            }
            Self::InputTooLarge { length } => {
                write!(
                    f,
                    "policy input is {length} bytes. Limit is {MAX_PACK_BYTES}"
                )
            }
            Self::InvalidJson(error) => write!(f, "invalid policy JSON: {error}"),
            Self::TooManyRules { count } => {
                write!(f, "policy has {count} rules. Limit is {MAX_RULES}")
            }
            Self::InvalidRuleId { rule_id } => write!(f, "invalid policy rule ID {rule_id:?}"),
            Self::DuplicateRuleId { rule_id } => write!(f, "duplicate policy rule ID {rule_id:?}"),
            Self::InvalidPriority { rule_id, priority } => {
                write!(
                    f,
                    "rule {rule_id} priority {priority} exceeds {MAX_PRIORITY}"
                )
            }
            Self::InvalidScope { rule_id, detail } => write!(f, "rule {rule_id} scope: {detail}"),
            Self::InvalidAction { rule_id, action } => {
                write!(f, "rule {rule_id} does not support action {action:?}")
            }
            Self::InvalidPattern { rule_id, field } => {
                write!(f, "rule {rule_id} has an invalid {field} token")
            }
            Self::ConflictingRules { first, second } => {
                write!(f, "rules {first} and {second} can match with incompatible actions at equal priority")
            }
        }
    }
}

impl std::error::Error for PackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Stage(error) => Some(error),
            Self::InvalidJson(error) => Some(error),
            _ => None,
        }
    }
}
