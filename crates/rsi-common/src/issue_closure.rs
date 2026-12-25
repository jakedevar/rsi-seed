// #8700: the one closure predicate; the queue settlement and a topology land both ask it.

#[must_use]
pub fn issue_landing_hold(labels: &[String]) -> bool {
    labels.iter().any(|label| {
        matches!(
            label.as_str(),
            "chronic" | "standing" | "efficiency-plan" | "e19" | "multi-slice"
        )
    })
}

#[must_use]
pub fn review_acknowledged_label(label: &str) -> bool {
    matches!(label, "review" | "review-required") || label.starts_with("review:")
}

#[must_use]
pub fn manager_acknowledged_label(label: &str) -> bool {
    label == "operator-request" || review_acknowledged_label(label)
}

// #9144: what a queue claim releases; a stated claim frees every acknowledgement label, an approved independent review of the landed source only the review labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimRelease {
    Held,
    Reviewed,
    Stated,
}

impl ClaimRelease {
    #[must_use]
    pub fn frees(self, label: &str) -> bool {
        match self {
            Self::Held => false,
            Self::Reviewed => review_acknowledged_label(label),
            Self::Stated => true,
        }
    }
}

pub const HELD_MANAGER_CLOSURE: &str =
    "held: standing or multi-slice Issue requires manager closure";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueClosureHold {
    ManagerClosure,
    OpenDependencies,
    LiveQueueEntry,
    ManagerAcknowledgement,
}

impl IssueClosureHold {
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::ManagerClosure => HELD_MANAGER_CLOSURE,
            Self::ManagerAcknowledgement => "held: manager acknowledgement required",
            Self::OpenDependencies => "held: Issue has open slices or dependencies",
            Self::LiveQueueEntry => "held: another queue entry for this Issue is still live",
        }
    }

    #[must_use]
    pub fn of(
        labels: &[String],
        open_slices: bool,
        later_entry: bool,
        release: ClaimRelease,
    ) -> Option<Self> {
        if issue_landing_hold(labels) {
            Some(Self::ManagerClosure)
        } else if open_slices {
            Some(Self::OpenDependencies)
        } else if later_entry {
            Some(Self::LiveQueueEntry)
        } else if labels
            .iter()
            .any(|label| manager_acknowledged_label(label) && !release.frees(label))
        {
            Some(Self::ManagerAcknowledgement)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_hold_names_the_first_reason_in_the_queue_settlement_order_8700() {
        let both = labels(&["operator-request", "multi-slice"]);
        assert_eq!(
            IssueClosureHold::of(&both, true, true, ClaimRelease::Held),
            Some(IssueClosureHold::ManagerClosure)
        );
        let plain = labels(&["bug"]);
        assert_eq!(
            IssueClosureHold::of(&plain, true, true, ClaimRelease::Held),
            Some(IssueClosureHold::OpenDependencies)
        );
        assert_eq!(
            IssueClosureHold::of(&plain, false, true, ClaimRelease::Held),
            Some(IssueClosureHold::LiveQueueEntry)
        );
        assert_eq!(
            IssueClosureHold::of(&plain, false, false, ClaimRelease::Held),
            None
        );
    }

    #[test]
    fn review_and_operator_labels_hold_until_the_claim_is_stated_8700() {
        for label in [
            "operator-request",
            "review",
            "review-required",
            "review:required",
        ] {
            let held = labels(&[label]);
            assert_eq!(
                IssueClosureHold::of(&held, false, false, ClaimRelease::Held),
                Some(IssueClosureHold::ManagerAcknowledgement),
                "{label}"
            );
            assert_eq!(
                IssueClosureHold::of(&held, false, false, ClaimRelease::Stated),
                None,
                "{label}"
            );
        }
    }

    #[test]
    fn a_review_release_frees_review_labels_only_and_never_a_stronger_hold_9144() {
        for label in ["review", "review-required", "review:required"] {
            let held = labels(&[label]);
            assert_eq!(
                IssueClosureHold::of(&held, false, false, ClaimRelease::Reviewed),
                None,
                "{label}"
            );
        }
        let both = labels(&["review:required", "operator-request"]);
        assert_eq!(
            IssueClosureHold::of(&both, false, false, ClaimRelease::Reviewed),
            Some(IssueClosureHold::ManagerAcknowledgement)
        );
        let operator = labels(&["operator-request"]);
        assert_eq!(
            IssueClosureHold::of(&operator, false, false, ClaimRelease::Reviewed),
            Some(IssueClosureHold::ManagerAcknowledgement)
        );
        for stronger in ["chronic", "standing", "multi-slice"] {
            let held = labels(&["review:required", stronger]);
            assert_eq!(
                IssueClosureHold::of(&held, false, false, ClaimRelease::Reviewed),
                Some(IssueClosureHold::ManagerClosure),
                "{stronger}"
            );
        }
        let review = labels(&["review:required"]);
        assert_eq!(
            IssueClosureHold::of(&review, true, false, ClaimRelease::Reviewed),
            Some(IssueClosureHold::OpenDependencies)
        );
        assert_eq!(
            IssueClosureHold::of(&review, false, true, ClaimRelease::Reviewed),
            Some(IssueClosureHold::LiveQueueEntry)
        );
    }

    #[test]
    fn claim_release_reviewed_frees_only_explicit_review_labels_9252() {
        for label in [
            "review",
            "review-required",
            "review:required",
            "review:post-land",
        ] {
            assert!(ClaimRelease::Reviewed.frees(label), "{label}");
            assert!(ClaimRelease::Stated.frees(label), "{label}");
            assert!(!ClaimRelease::Held.frees(label), "{label}");
        }
        for label in [
            "operator-request",
            "bug",
            "future-hold",
            "review-other",
            "reviews",
            "",
        ] {
            assert!(!ClaimRelease::Reviewed.frees(label), "{label}");
            assert!(ClaimRelease::Stated.frees(label), "{label}");
            assert!(!ClaimRelease::Held.frees(label), "{label}");
        }
    }
}
