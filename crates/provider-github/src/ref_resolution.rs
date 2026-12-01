//! GitHub.com's measured ref resolution for actions and reusable workflows, from `commitish`.

use actup_core::{
    action_ref::ActionRepoId,
    ref_resolution::{
        FullRefName, RefConsumerKind, RefNameResolutionRule, RefPresenceInSnapshot,
        RefSelectionOutcome, RefTargetObjects, RepositoryRefSnapshot, SelectedRef,
    },
};
use commitish::{
    Content, EvidenceRequest, EvidenceSet, Object, ObjectId, Profile, RefObservation, Repository,
    RepositoryLocator, Resolution, SelectionRoute, Unsupported, resolve_reference,
};

/// The ref GitHub.com runs for a step's action or a job's reusable workflow, as `commitish` measured it.
///
/// An action tries `refs/<ref>`, then `refs/tags/<ref>`, then
/// `refs/heads/<ref>`. A reusable workflow skips `refs/<ref>` and refuses
/// `refs/…` and `HEAD` spellings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GitHubMeasuredActionsRefResolutionRule;

impl RefNameResolutionRule for GitHubMeasuredActionsRefResolutionRule {
    fn select_ref_from_snapshot(
        &self,
        repository: &ActionRepoId,
        consumer_kind: RefConsumerKind,
        requested_ref: &str,
        snapshot: &RepositoryRefSnapshot,
    ) -> RefSelectionOutcome {
        let profile = match consumer_kind {
            RefConsumerKind::StepLevelAction => Profile::GithubAction,
            RefConsumerKind::JobLevelReusableWorkflow => Profile::GithubWorkflow,
        };
        let name = format!("{}/{}", repository.owner(), repository.repo());
        let Ok(locator) = RepositoryLocator::new(crate::GITHUB_HOST, name) else {
            return RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers {
                reason: "commitish cannot name this repository",
            };
        };
        let mut evidence = EvidenceSet::new(Repository::new(locator, None), "ref snapshot");
        loop {
            let request = match resolve_reference(&evidence, profile, requested_ref) {
                Resolution::Resolved(selection) => {
                    return selected(
                        requested_ref,
                        selection.route(),
                        selection.object(),
                        selection.content(),
                    );
                }
                Resolution::NameNotFound => return RefSelectionOutcome::NoMatchingRefExists,
                Resolution::Unsupported(unsupported) => {
                    return RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers {
                        reason: reason(&unsupported),
                    };
                }
                Resolution::FetchRequired(request) => request,
                _ => {
                    return RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers {
                        reason: "commitish answered in a way actup does not know",
                    };
                }
            };
            if let Err(outcome) = answer(&mut evidence, &request, snapshot) {
                return outcome;
            }
        }
    }
}

/// Record what `snapshot` knows about `request`, or the outcome when it knows nothing.
fn answer(
    evidence: &mut EvidenceSet,
    request: &EvidenceRequest,
    snapshot: &RepositoryRefSnapshot,
) -> Result<(), RefSelectionOutcome> {
    let conflict = |_| RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers {
        reason: "the ref snapshot contradicts itself",
    };
    match request {
        EvidenceRequest::GetRef(name) => {
            let missing = || {
                FullRefName::new(name.as_str()).map_or(
                    RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers {
                        reason: "commitish asked for a ref name git cannot hold",
                    },
                    RefSelectionOutcome::SnapshotIsMissingRefNeededToDecide,
                )
            };
            let full = FullRefName::new(name.as_str()).ok_or_else(missing)?;
            let observation = match snapshot.presence_of(&full) {
                RefPresenceInSnapshot::Present(target) => {
                    RefObservation::Present(object_id(target.object_sha_the_ref_points_to())?)
                }
                RefPresenceInSnapshot::Absent => RefObservation::Absent,
                RefPresenceInSnapshot::Unknown => return Err(missing()),
            };
            evidence
                .record_ref(name.as_str(), observation)
                .map_err(conflict)
        }
        EvidenceRequest::GetObject(id) => {
            let sha = id.to_string();
            let Some(target) = snapshot.ref_target_naming_object(&sha) else {
                return Err(RefSelectionOutcome::SnapshotIsMissingObjectNeededToDecide(
                    sha,
                ));
            };
            let commit = object_id(target.commit_sha_after_peeling_tags())?;
            if target.points_to_a_tag_object()
                && &object_id(target.object_sha_the_ref_points_to())? == id
            {
                evidence
                    .record_object(
                        id.clone(),
                        Object::PeeledTag {
                            commit: commit.clone(),
                        },
                    )
                    .map_err(conflict)?;
            }
            evidence
                .record_object(commit, Object::Commit)
                .map_err(conflict)
        }
        _ => Err(RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers {
            reason: "commitish asked for evidence actup does not know",
        }),
    }
}

fn object_id(sha: &str) -> Result<ObjectId, RefSelectionOutcome> {
    sha.parse().map_err(
        |_| RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers {
            reason: "the ref snapshot holds an object ID that is not a full SHA",
        },
    )
}

fn selected(
    requested_ref: &str,
    route: &SelectionRoute,
    object: &ObjectId,
    content: &Content,
) -> RefSelectionOutcome {
    let Content::Commit(commit) = content else {
        return RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers {
            reason: "the ref names a tree, which has no commit to pin",
        };
    };
    let matched = match route {
        SelectionRoute::Ref(name) => FullRefName::new(name.as_str()),
        _ => None,
    };
    let target = if object == commit {
        RefTargetObjects::commit(commit.to_string())
    } else {
        RefTargetObjects::annotated_tag(object.to_string(), commit.to_string())
    };
    RefSelectionOutcome::Selected(SelectedRef::new(requested_ref, matched, target))
}

const fn reason(unsupported: &Unsupported) -> &'static str {
    match unsupported {
        Unsupported::HashAlgorithm(_) => "GitHub was measured with SHA-1 object IDs only",
        Unsupported::RefSyntax => "the ref uses syntax GitHub was not measured with",
        Unsupported::WorkflowSpelling => {
            "a reusable workflow ref spelled with refs/, HEAD or an uppercase SHA was not measured"
        }
        Unsupported::WorkflowObject => {
            "a reusable workflow pinned to a tag object or tree was not measured"
        }
        Unsupported::ActionObject => "an action that names a tree fails to set up",
        Unsupported::Host => "commitish covers github.com only",
        _ => "commitish does not cover this request",
    }
}

#[cfg(test)]
mod tests {
    use actup_core::ref_resolution::{RefListingCompleteness, select_ref_from_snapshot};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const T: &str = "1111111111111111111111111111111111111111";

    fn full(name: &str) -> Result<FullRefName, String> {
        FullRefName::new(name).ok_or_else(|| format!("{name} is not a full ref name"))
    }

    fn select(
        consumer: RefConsumerKind,
        requested: &str,
        snapshot: &RepositoryRefSnapshot,
    ) -> RefSelectionOutcome {
        select_ref_from_snapshot(
            &GitHubMeasuredActionsRefResolutionRule,
            &ActionRepoId::simple("o", "r"),
            consumer,
            requested,
            snapshot,
        )
    }

    fn listing() -> RepositoryRefSnapshot {
        RepositoryRefSnapshot::new(
            RefListingCompleteness::EveryRefIsListedExceptRefsStartingWith(vec![
                "refs/pull/".into(),
            ]),
        )
    }

    #[test]
    fn an_action_takes_the_tag_and_reports_the_branch_of_the_same_name() -> TestResult {
        let snapshot = listing()
            .with_ref(
                FullRefName::tag("v2"),
                RefTargetObjects::annotated_tag(T, A),
            )
            .with_ref(FullRefName::branch("v2"), RefTargetObjects::commit(B));

        let outcome = select(RefConsumerKind::StepLevelAction, "v2", &snapshot);
        let selected = outcome.selected().ok_or("v2 selected nothing")?;

        assert_eq!(
            selected.matched_full_ref_name(),
            Some(&FullRefName::tag("v2"))
        );
        assert_eq!(
            selected.target_objects(),
            &RefTargetObjects::annotated_tag(T, A)
        );
        assert_eq!(
            selected.lower_priority_matching_refs(),
            [(FullRefName::branch("v2"), RefTargetObjects::commit(B))]
        );
        Ok(())
    }

    #[test]
    fn a_top_level_ref_wins_for_an_action_and_loses_for_a_reusable_workflow() -> TestResult {
        let snapshot = listing()
            .with_ref(full("refs/v2")?, RefTargetObjects::commit(C))
            .with_ref(FullRefName::tag("v2"), RefTargetObjects::commit(A));

        let action = select(RefConsumerKind::StepLevelAction, "v2", &snapshot);
        let workflow = select(RefConsumerKind::JobLevelReusableWorkflow, "v2", &snapshot);

        assert_eq!(
            action
                .selected()
                .and_then(SelectedRef::matched_full_ref_name),
            Some(&full("refs/v2")?)
        );
        assert_eq!(
            workflow
                .selected()
                .and_then(SelectedRef::matched_full_ref_name),
            Some(&FullRefName::tag("v2"))
        );
        Ok(())
    }

    #[test]
    fn a_heads_prefix_names_the_branch_for_an_action_and_a_literal_branch_for_a_workflow() {
        let snapshot = listing()
            .with_ref(FullRefName::branch("shared"), RefTargetObjects::commit(A))
            .with_ref(
                FullRefName::branch("heads/shared"),
                RefTargetObjects::commit(B),
            );

        let action = select(RefConsumerKind::StepLevelAction, "heads/shared", &snapshot);
        let workflow = select(
            RefConsumerKind::JobLevelReusableWorkflow,
            "heads/shared",
            &snapshot,
        );

        assert_eq!(action.selected().map(SelectedRef::commit_sha), Some(A));
        assert_eq!(workflow.selected().map(SelectedRef::commit_sha), Some(B));
    }

    #[test]
    fn a_ref_below_a_skipped_prefix_is_missing_from_the_snapshot() -> TestResult {
        let outcome = select(RefConsumerKind::StepLevelAction, "pull/1/head", &listing());

        assert_eq!(
            outcome,
            RefSelectionOutcome::SnapshotIsMissingRefNeededToDecide(full("refs/pull/1/head")?)
        );
        Ok(())
    }

    #[test]
    fn a_complete_listing_without_the_name_finds_nothing() {
        assert_eq!(
            select(RefConsumerKind::StepLevelAction, "v9", &listing()),
            RefSelectionOutcome::NoMatchingRefExists
        );
    }

    #[test]
    fn a_partial_listing_cannot_rule_out_a_top_level_ref() -> TestResult {
        let snapshot = RepositoryRefSnapshot::new(RefListingCompleteness::UnlistedRefsAreUnknown)
            .with_ref(FullRefName::tag("v2"), RefTargetObjects::commit(A));

        assert_eq!(
            select(RefConsumerKind::StepLevelAction, "v2", &snapshot),
            RefSelectionOutcome::SnapshotIsMissingRefNeededToDecide(full("refs/v2")?)
        );
        Ok(())
    }

    #[test]
    fn a_full_sha_resolves_when_a_listed_ref_names_its_object() -> TestResult {
        let snapshot = listing().with_ref(
            FullRefName::tag("v1"),
            RefTargetObjects::annotated_tag(T, A),
        );

        let commit = select(RefConsumerKind::StepLevelAction, A, &snapshot);
        let tag_object = select(RefConsumerKind::StepLevelAction, T, &snapshot);
        let workflow_tag_object = select(RefConsumerKind::JobLevelReusableWorkflow, T, &snapshot);

        assert_eq!(
            commit.selected().map(SelectedRef::target_objects),
            Some(&RefTargetObjects::commit(A))
        );
        let peeled = tag_object.selected().ok_or("tag object selected nothing")?;
        assert_eq!(peeled.matched_full_ref_name(), None);
        assert_eq!(
            peeled.target_objects(),
            &RefTargetObjects::annotated_tag(T, A)
        );
        assert!(matches!(
            workflow_tag_object,
            RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers { .. }
        ));
        Ok(())
    }

    #[test]
    fn an_unlisted_full_sha_needs_its_object_type() {
        assert_eq!(
            select(RefConsumerKind::StepLevelAction, B, &listing()),
            RefSelectionOutcome::SnapshotIsMissingObjectNeededToDecide(B.into())
        );
    }

    #[test]
    fn a_workflow_refuses_a_qualified_spelling_and_head() {
        for requested in ["refs/tags/v1", "HEAD"] {
            assert!(
                matches!(
                    select(
                        RefConsumerKind::JobLevelReusableWorkflow,
                        requested,
                        &listing()
                    ),
                    RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers { .. }
                ),
                "{requested}"
            );
        }
    }

    #[test]
    fn an_action_follows_head_to_the_default_branch() -> TestResult {
        let snapshot = listing().with_ref(full("HEAD")?, RefTargetObjects::commit(A));

        let outcome = select(RefConsumerKind::StepLevelAction, "HEAD", &snapshot);

        assert_eq!(outcome.selected().map(SelectedRef::commit_sha), Some(A));
        Ok(())
    }

    #[test]
    fn requests_outside_the_measurements_say_why() {
        let outside = |repo: &ActionRepoId, requested: &str| match select_ref_from_snapshot(
            &GitHubMeasuredActionsRefResolutionRule,
            repo,
            RefConsumerKind::StepLevelAction,
            requested,
            &listing(),
        ) {
            RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers { reason } => reason,
            other => panic!("{requested}: {other:?}"),
        };
        let repo = ActionRepoId::simple("o", "r");

        assert_eq!(
            outside(&repo, &"a".repeat(64)),
            "GitHub was measured with SHA-1 object IDs only"
        );
        assert_eq!(
            outside(&repo, "v1^{}"),
            "the ref uses syntax GitHub was not measured with"
        );
        assert_eq!(
            outside(&ActionRepoId::simple("o!", "r"), "v1"),
            "commitish cannot name this repository"
        );
    }

    #[test]
    fn github_com_uses_the_measured_rule_and_enterprise_hosts_use_the_plain_rule() -> TestResult {
        use actup_core::Provider;

        let snapshot = RepositoryRefSnapshot::new(RefListingCompleteness::UnlistedRefsAreUnknown)
            .with_ref(FullRefName::tag("v2"), RefTargetObjects::commit(A));
        let outcome = |provider: &crate::GitHubProvider| {
            select_ref_from_snapshot(
                provider.ref_name_resolution_rule(),
                &ActionRepoId::simple("o", "r"),
                RefConsumerKind::StepLevelAction,
                "v2",
                &snapshot,
            )
        };

        let github = crate::GitHubProvider::new(None)?;
        let enterprise = crate::GitHubProvider::with_host(
            "https://ghe.example.com/api/v3",
            "ghe.example.com",
            None,
        )?;

        assert_eq!(
            outcome(&github),
            RefSelectionOutcome::SnapshotIsMissingRefNeededToDecide(full("refs/v2")?)
        );
        assert_eq!(
            outcome(&enterprise).selected().map(SelectedRef::commit_sha),
            Some(A)
        );
        Ok(())
    }

    #[test]
    fn a_snapshot_sha_that_is_not_a_full_object_id_is_outside_the_rule() {
        let snapshot = listing().with_ref(FullRefName::tag("v1"), RefTargetObjects::commit("abc"));

        assert!(matches!(
            select(RefConsumerKind::StepLevelAction, "v1", &snapshot),
            RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers { .. }
        ));
    }
}
