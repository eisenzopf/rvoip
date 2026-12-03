use std::fmt;
use std::sync::Arc;

/// Point in the processing path where the caller evaluates a policy decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stage {
    /// After SIP decoding and before transaction processing.
    Ingress,
    /// After the stack has classified the transaction.
    Transaction,
    /// After authentication and route lookup, before a protected side effect.
    Authorization,
}

/// Rule condition evaluated by the policy engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuleCondition {
    /// Require an exact grant for operations other than published inbound delivery.
    RequireRoutePermission,
}

impl RuleCondition {
    fn required_stage(self) -> Stage {
        match self {
            Self::RequireRoutePermission => Stage::Authorization,
        }
    }
}

/// A policy rule, before validation of the configured stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub(crate) id: Arc<str>,
    stage: Stage,
    pub(crate) condition: RuleCondition,
}

impl Rule {
    /// Describe the condition and the processing stage that should receive it.
    pub fn new(id: impl Into<Arc<str>>, stage: Stage, condition: RuleCondition) -> Self {
        Self {
            id: id.into(),
            stage,
            condition,
        }
    }
}

/// Revision and rules to validate before enabling policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyPack {
    pub(crate) revision: u64,
    pub(crate) rule: Rule,
}

impl PolicyPack {
    /// Create a pack with one rule for the supplied revision.
    pub fn single(revision: u64, rule: Rule) -> Self {
        Self { revision, rule }
    }

    pub(crate) fn validate(&self) -> Result<(), RuleStageError> {
        let required_stage = self.rule.condition.required_stage();
        if self.rule.stage != required_stage {
            return Err(RuleStageError {
                rule_id: Arc::clone(&self.rule.id),
                stage: self.rule.stage,
                required_stage,
            });
        }

        Ok(())
    }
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
