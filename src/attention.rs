//! Stable attention issues with sustained activation and recovery hysteresis.
//!
//! Providers submit facts; this model decides when a condition is actionable.
//! Unknown or stale readings never count as recovery and never fabricate an
//! issue.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum AttentionSeverity {
    #[default]
    Warning,
    Critical,
}

impl AttentionSeverity {
    fn rank(self) -> u8 {
        match self {
            Self::Critical => 0,
            Self::Warning => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Critical => "Critical",
            Self::Warning => "Warning",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttentionTarget {
    pub tab: String,
    pub label: String,
}

impl AttentionTarget {
    pub fn new(tab: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            tab: tab.into(),
            label: label.into(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttentionSpec {
    pub issue_id: String,
    pub source: String,
    pub severity: AttentionSeverity,
    pub label: String,
    pub detail: String,
    pub target: AttentionTarget,
    pub sustained_samples: u32,
}

impl AttentionSpec {
    pub fn new(
        issue_id: impl Into<String>,
        source: impl Into<String>,
        severity: AttentionSeverity,
        label: impl Into<String>,
        detail: impl Into<String>,
        target: AttentionTarget,
        sustained_samples: u32,
    ) -> Self {
        Self {
            issue_id: issue_id.into(),
            source: source.into(),
            severity,
            label: label.into(),
            detail: detail.into(),
            target,
            sustained_samples: sustained_samples.max(1),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttentionIssue {
    pub issue_id: String,
    pub source: String,
    pub severity: AttentionSeverity,
    pub label: String,
    pub detail: String,
    pub target: AttentionTarget,
    pub started_at_ms: u64,
    pub last_seen_ms: u64,
    pub freshness_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttentionState {
    AllClear,
    Limited,
    Warning,
    Critical,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttentionSummary {
    pub state: AttentionState,
    pub label: String,
    pub detail: String,
    pub primary_target: Option<AttentionTarget>,
    pub issues: Vec<AttentionIssue>,
    pub unknowns: Vec<String>,
}

impl AttentionSummary {
    pub fn is_actionable(&self) -> bool {
        matches!(
            self.state,
            AttentionState::Warning | AttentionState::Critical
        )
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Hysteresis {
    bad_samples: u32,
    good_samples: u32,
    active: bool,
    started_at_ms: u64,
    last_seen_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AttentionConfig {
    pub sustained_samples: u32,
    pub recovery_samples: u32,
}

impl Default for AttentionConfig {
    fn default() -> Self {
        Self {
            sustained_samples: 3,
            recovery_samples: 2,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AttentionModel {
    config: AttentionConfig,
    states: BTreeMap<String, Hysteresis>,
    issues: BTreeMap<String, AttentionIssue>,
    unknowns: BTreeSet<String>,
}

impl Default for AttentionModel {
    fn default() -> Self {
        Self::new(AttentionConfig::default())
    }
}

impl AttentionModel {
    pub fn new(config: AttentionConfig) -> Self {
        Self {
            config: AttentionConfig {
                sustained_samples: config.sustained_samples.max(1),
                recovery_samples: config.recovery_samples.max(1),
            },
            states: BTreeMap::new(),
            issues: BTreeMap::new(),
            unknowns: BTreeSet::new(),
        }
    }

    pub fn begin_cycle(&mut self) {
        self.unknowns.clear();
    }

    /// Applies one provider fact. None means unknown/stale, not healthy.
    pub fn update(&mut self, spec: AttentionSpec, condition: Option<bool>, now_ms: u64) {
        let issue_id = spec.issue_id.clone();
        let state = self.states.entry(issue_id.clone()).or_default();
        let threshold = spec.sustained_samples.max(self.config.sustained_samples);
        let recovery = self.config.recovery_samples;
        match condition {
            None => {
                self.unknowns.insert(spec.label);
            }
            Some(true) => {
                state.bad_samples = state.bad_samples.saturating_add(1);
                state.good_samples = 0;
                if !state.active && state.bad_samples < threshold {
                    return;
                }
                if !state.active {
                    state.active = true;
                    state.started_at_ms = now_ms;
                }
                state.last_seen_ms = now_ms;
                self.issues.insert(
                    issue_id.clone(),
                    AttentionIssue {
                        issue_id,
                        source: spec.source,
                        severity: spec.severity,
                        label: spec.label,
                        detail: spec.detail,
                        target: spec.target,
                        started_at_ms: state.started_at_ms,
                        last_seen_ms: now_ms,
                        freshness_ms: 0,
                    },
                );
            }
            Some(false) => {
                state.bad_samples = 0;
                state.good_samples = state.good_samples.saturating_add(1);
                if state.active && state.good_samples >= recovery {
                    state.active = false;
                    self.issues.remove(&issue_id);
                }
            }
        }
    }

    pub fn summary_at(&self, now_ms: u64) -> AttentionSummary {
        let mut issues: Vec<_> = self
            .issues
            .values()
            .cloned()
            .map(|mut issue| {
                issue.freshness_ms = now_ms.saturating_sub(issue.last_seen_ms);
                issue
            })
            .collect();
        issues.sort_by_key(|issue| {
            (
                issue.severity.rank(),
                issue.started_at_ms,
                issue.issue_id.clone(),
            )
        });
        if let Some(first) = issues.first() {
            let visible = issues
                .iter()
                .take(2)
                .map(|issue| issue.label.as_str())
                .collect::<Vec<_>>()
                .join(" · ");
            let suffix = (issues.len() > 2).then(|| format!(" +{}", issues.len() - 2));
            let label = format!("⚠ {visible}{}", suffix.unwrap_or_default());
            let detail = issues
                .iter()
                .map(|issue| {
                    format!(
                        "{}: {} — {}",
                        issue.severity.label(),
                        issue.label,
                        issue.detail
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            return AttentionSummary {
                state: if first.severity == AttentionSeverity::Critical {
                    AttentionState::Critical
                } else {
                    AttentionState::Warning
                },
                label,
                detail,
                primary_target: Some(first.target.clone()),
                issues,
                unknowns: self.unknowns.iter().cloned().collect(),
            };
        }
        if self.unknowns.is_empty() {
            AttentionSummary {
                state: AttentionState::AllClear,
                label: "All clear".to_string(),
                detail: "No sustained resource, storage, or Home Lab issues detected.".to_string(),
                primary_target: None,
                issues,
                unknowns: Vec::new(),
            }
        } else {
            let unknowns = self.unknowns.iter().cloned().collect::<Vec<_>>();
            AttentionSummary {
                state: AttentionState::Limited,
                label: "Telemetry limited".to_string(),
                detail: format!("Unavailable or stale readings: {}", unknowns.join(", ")),
                primary_target: None,
                issues,
                unknowns,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AttentionConfig, AttentionModel, AttentionSeverity, AttentionSpec, AttentionState,
        AttentionTarget,
    };

    fn spec(id: &str, severity: AttentionSeverity) -> AttentionSpec {
        AttentionSpec::new(
            id,
            "test",
            severity,
            id,
            "sustained test condition",
            AttentionTarget::new("Performance", id),
            1,
        )
    }

    #[test]
    fn sustained_bad_samples_activate_and_good_samples_recover() {
        let mut model = AttentionModel::new(AttentionConfig {
            sustained_samples: 2,
            recovery_samples: 2,
        });
        model.begin_cycle();
        model.update(spec("cpu", AttentionSeverity::Warning), Some(true), 1);
        assert_eq!(model.summary_at(1).state, AttentionState::AllClear);
        model.update(spec("cpu", AttentionSeverity::Warning), Some(true), 2);
        assert_eq!(model.summary_at(2).state, AttentionState::Warning);
        model.update(spec("cpu", AttentionSeverity::Warning), Some(false), 3);
        assert_eq!(model.summary_at(3).state, AttentionState::Warning);
        model.update(spec("cpu", AttentionSeverity::Warning), Some(false), 4);
        assert_eq!(model.summary_at(4).state, AttentionState::AllClear);
    }

    #[test]
    fn unknown_does_not_clear_an_active_issue_or_activate_one() {
        let mut model = AttentionModel::new(AttentionConfig {
            sustained_samples: 1,
            recovery_samples: 1,
        });
        model.update(spec("cpu", AttentionSeverity::Critical), Some(true), 1);
        model.begin_cycle();
        model.update(spec("cpu", AttentionSeverity::Critical), None, 2);
        assert_eq!(model.summary_at(2).state, AttentionState::Critical);

        let mut limited = AttentionModel::default();
        limited.begin_cycle();
        limited.update(spec("memory", AttentionSeverity::Warning), None, 1);
        let summary = limited.summary_at(1);
        assert_eq!(summary.state, AttentionState::Limited);
        assert!(!summary.is_actionable());
    }

    #[test]
    fn critical_issues_sort_before_warnings_and_keep_stable_ids() {
        let mut model = AttentionModel::new(AttentionConfig {
            sustained_samples: 1,
            recovery_samples: 1,
        });
        model.update(spec("warning", AttentionSeverity::Warning), Some(true), 2);
        model.update(spec("critical", AttentionSeverity::Critical), Some(true), 1);
        let summary = model.summary_at(3);
        assert_eq!(summary.state, AttentionState::Critical);
        assert_eq!(summary.issues[0].issue_id, "critical");
        assert_eq!(summary.primary_target.unwrap().tab, "Performance");
    }
}
