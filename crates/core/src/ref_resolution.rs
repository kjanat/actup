//! Selecting the ref that a `uses:` reference names in a repository's ref listing.
//!
//! Each provider supplies a [`RefNameResolutionRule`] for how its host turns a
//! requested ref into a full ref name. [`select_ref_from_snapshot`] applies a
//! rule to a [`RepositoryRefSnapshot`] and also reports every other ref that
//! git could match with the same request.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    action_ref::{ActionRef, ActionRepoId},
    compat::{MaybeSend, MaybeSync},
    resolution::RefKind,
};

const TAGS: &str = "refs/tags/";
const HEADS: &str = "refs/heads/";

/// A ref name as git writes it in full, like `refs/tags/v2`, `refs/heads/v2` or `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FullRefName(String);

impl FullRefName {
    /// Accept `HEAD` and names below `refs/`.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Option<Self> {
        let name = name.into();
        let below_refs = name
            .strip_prefix("refs/")
            .is_some_and(|rest| !rest.is_empty());
        (name == "HEAD" || below_refs).then_some(Self(name))
    }

    /// The full name of the tag `short_name`.
    #[must_use]
    pub fn tag(short_name: &str) -> Self {
        Self(format!("{TAGS}{short_name}"))
    }

    /// The full name of the branch `short_name`.
    #[must_use]
    pub fn branch(short_name: &str) -> Self {
        Self(format!("{HEADS}{short_name}"))
    }

    /// The full name as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `Tag` below `refs/tags/`, `Branch` below `refs/heads/`, and `None` for any other ref.
    #[must_use]
    pub fn ref_kind(&self) -> Option<RefKind> {
        if self.0.starts_with(TAGS) {
            Some(RefKind::Tag)
        } else if self.0.starts_with(HEADS) {
            Some(RefKind::Branch)
        } else {
            None
        }
    }
}

impl TryFrom<String> for FullRefName {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value.clone()).ok_or_else(|| format!("{value:?} is not a full ref name"))
    }
}

impl From<FullRefName> for String {
    fn from(value: FullRefName) -> Self {
        value.0
    }
}

impl std::fmt::Display for FullRefName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The objects one ref names, as the ref listing reported them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefTargetObjects {
    object_sha_the_ref_points_to: String,
    commit_sha_after_peeling_tags: String,
}

impl RefTargetObjects {
    /// A ref that points at a tag object, which peels to `commit`.
    #[must_use]
    pub fn annotated_tag(tag_object: impl Into<String>, commit: impl Into<String>) -> Self {
        Self {
            object_sha_the_ref_points_to: tag_object.into(),
            commit_sha_after_peeling_tags: commit.into(),
        }
    }

    /// A ref that points straight at `commit`.
    #[must_use]
    pub fn commit(commit: impl Into<String>) -> Self {
        let commit = commit.into();
        Self {
            object_sha_the_ref_points_to: commit.clone(),
            commit_sha_after_peeling_tags: commit,
        }
    }

    /// The object the ref points at, a tag object for an annotated tag.
    #[must_use]
    pub fn object_sha_the_ref_points_to(&self) -> &str {
        &self.object_sha_the_ref_points_to
    }

    /// The commit after following every tag object.
    #[must_use]
    pub fn commit_sha_after_peeling_tags(&self) -> &str {
        &self.commit_sha_after_peeling_tags
    }

    /// Whether the ref points at a tag object.
    #[must_use]
    pub fn points_to_a_tag_object(&self) -> bool {
        self.object_sha_the_ref_points_to != self.commit_sha_after_peeling_tags
    }
}

/// Which refs a listing omits, so that a ref it does not list may still exist.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefListingCompleteness {
    /// The listing holds every ref of the repository.
    EveryRefIsListed,
    /// The listing holds every ref except those whose full name starts with one of these prefixes.
    EveryRefIsListedExceptRefsStartingWith(Vec<String>),
    /// The listing holds every ref whose full name starts with one of these prefixes, and no other.
    OnlyRefsStartingWithTheseAreListed(Vec<String>),
    /// A ref the listing omits may exist, as with a capped API listing.
    #[default]
    UnlistedRefsAreUnknown,
}

impl RefListingCompleteness {
    /// Whether a ref named `name` would appear in the listing if it existed.
    #[must_use]
    pub fn would_list(&self, name: &FullRefName) -> bool {
        let starts = |prefixes: &[String]| prefixes.iter().any(|p| name.as_str().starts_with(p));
        match self {
            Self::EveryRefIsListed => true,
            Self::EveryRefIsListedExceptRefsStartingWith(skipped) => !starts(skipped),
            Self::OnlyRefsStartingWithTheseAreListed(listed) => starts(listed),
            Self::UnlistedRefsAreUnknown => false,
        }
    }
}

/// What a snapshot knows about one full ref name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefPresenceInSnapshot<'a> {
    /// The listing holds the ref.
    Present(&'a RefTargetObjects),
    /// The listing would hold the ref if it existed, and does not.
    Absent,
    /// The listing does not cover the ref.
    Unknown,
}

/// The refs of one repository at the time a provider listed them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepositoryRefSnapshot {
    ref_targets_by_full_name: BTreeMap<FullRefName, RefTargetObjects>,
    listing_completeness: RefListingCompleteness,
}

impl RepositoryRefSnapshot {
    /// An empty snapshot of a listing with `listing_completeness`.
    #[must_use]
    pub const fn new(listing_completeness: RefListingCompleteness) -> Self {
        Self {
            ref_targets_by_full_name: BTreeMap::new(),
            listing_completeness,
        }
    }

    /// Record that the ref `name` names `target`.
    pub fn insert(&mut self, name: FullRefName, target: RefTargetObjects) {
        self.ref_targets_by_full_name.insert(name, target);
    }

    /// This snapshot with the ref `name` naming `target`.
    #[must_use]
    pub fn with_ref(mut self, name: FullRefName, target: RefTargetObjects) -> Self {
        self.insert(name, target);
        self
    }

    /// Which refs the listing omits.
    #[must_use]
    pub const fn listing_completeness(&self) -> &RefListingCompleteness {
        &self.listing_completeness
    }

    /// What the snapshot knows about the ref `name`.
    #[must_use]
    pub fn presence_of(&self, name: &FullRefName) -> RefPresenceInSnapshot<'_> {
        match self.ref_targets_by_full_name.get(name) {
            Some(target) => RefPresenceInSnapshot::Present(target),
            None if self.listing_completeness.would_list(name) => RefPresenceInSnapshot::Absent,
            None => RefPresenceInSnapshot::Unknown,
        }
    }

    /// Every listed ref with the objects it names, ordered by full name.
    pub fn refs(&self) -> impl Iterator<Item = (&FullRefName, &RefTargetObjects)> {
        self.ref_targets_by_full_name.iter()
    }

    /// The objects of a listed ref that points at, or peels to, the object `sha`.
    #[must_use]
    pub fn ref_target_naming_object(&self, sha: &str) -> Option<&RefTargetObjects> {
        let matches = |found: &str| found.eq_ignore_ascii_case(sha);
        let targets = || self.ref_targets_by_full_name.values();
        targets()
            .find(|t| matches(t.object_sha_the_ref_points_to()))
            .or_else(|| targets().find(|t| matches(t.commit_sha_after_peeling_tags())))
    }
}

/// Where a `uses:` reference sits, which decides how some hosts spell refs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefConsumerKind {
    /// A step's `uses:`, naming an action.
    StepLevelAction,
    /// A job's `uses:`, naming a reusable workflow file.
    JobLevelReusableWorkflow,
}

impl RefConsumerKind {
    /// A reference into `.github/workflows/` names a reusable workflow, and any other names an action.
    #[must_use]
    pub fn of(action_ref: &ActionRef) -> Self {
        if action_ref
            .subpath()
            .is_some_and(|path| path.starts_with(".github/workflows/"))
        {
            Self::JobLevelReusableWorkflow
        } else {
            Self::StepLevelAction
        }
    }
}

/// How a rule looks up one requested ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefLookupPlan {
    /// The request is a full commit SHA.
    UseFullCommitShaDirectly(String),
    /// The first of these refs that exists wins.
    TryFullRefNamesInOrder(Vec<FullRefName>),
    /// The rule has no answer for this request.
    RequestIsOutsideWhatThisRuleCovers {
        /// Why the rule has no answer.
        reason: &'static str,
    },
}

/// How a host turns a requested ref into the ref it runs.
pub trait RefNameResolutionRule: MaybeSend + MaybeSync {
    /// Select the ref that `requested_ref` names in `snapshot`, a listing of `repository`.
    ///
    /// The returned [`SelectedRef`] leaves its lower-priority matches empty;
    /// [`select_ref_from_snapshot`] fills them in.
    fn select_ref_from_snapshot(
        &self,
        repository: &ActionRepoId,
        consumer_kind: RefConsumerKind,
        requested_ref: &str,
        snapshot: &RepositoryRefSnapshot,
    ) -> RefSelectionOutcome;
}

/// A full SHA names itself, then a tag wins over a branch of the same name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlainGitTagsBeforeBranchesRule;

impl PlainGitTagsBeforeBranchesRule {
    /// The lookups this rule makes for `requested_ref`.
    #[must_use]
    pub fn full_ref_names_to_try_in_order(requested_ref: &str) -> RefLookupPlan {
        if is_full_sha(requested_ref) {
            return RefLookupPlan::UseFullCommitShaDirectly(requested_ref.to_ascii_lowercase());
        }
        if requested_ref.is_empty() {
            return RefLookupPlan::RequestIsOutsideWhatThisRuleCovers {
                reason: "the requested ref is empty",
            };
        }
        RefLookupPlan::TryFullRefNamesInOrder(vec![
            FullRefName::tag(requested_ref),
            FullRefName::branch(requested_ref),
        ])
    }
}

impl RefNameResolutionRule for PlainGitTagsBeforeBranchesRule {
    fn select_ref_from_snapshot(
        &self,
        _repository: &ActionRepoId,
        _consumer_kind: RefConsumerKind,
        requested_ref: &str,
        snapshot: &RepositoryRefSnapshot,
    ) -> RefSelectionOutcome {
        follow_ref_lookup_plan(
            Self::full_ref_names_to_try_in_order(requested_ref),
            requested_ref,
            snapshot,
        )
    }
}

/// Follow `plan` in `snapshot`. An earlier ref the snapshot does not cover stops the lookup.
#[must_use]
pub fn follow_ref_lookup_plan(
    plan: RefLookupPlan,
    requested_ref: &str,
    snapshot: &RepositoryRefSnapshot,
) -> RefSelectionOutcome {
    match plan {
        RefLookupPlan::UseFullCommitShaDirectly(sha) => {
            let target = snapshot
                .ref_target_naming_object(&sha)
                .filter(|t| t.object_sha_the_ref_points_to().eq_ignore_ascii_case(&sha))
                .map_or_else(
                    || RefTargetObjects::commit(sha.clone()),
                    |t| {
                        RefTargetObjects::annotated_tag(
                            sha.clone(),
                            t.commit_sha_after_peeling_tags(),
                        )
                    },
                );
            RefSelectionOutcome::Selected(SelectedRef::new(requested_ref, None, target))
        }
        RefLookupPlan::TryFullRefNamesInOrder(names) => {
            for name in names {
                match snapshot.presence_of(&name) {
                    RefPresenceInSnapshot::Present(target) => {
                        let target = target.clone();
                        return RefSelectionOutcome::Selected(SelectedRef::new(
                            requested_ref,
                            Some(name),
                            target,
                        ));
                    }
                    RefPresenceInSnapshot::Absent => {}
                    RefPresenceInSnapshot::Unknown => {
                        return RefSelectionOutcome::SnapshotIsMissingRefNeededToDecide(name);
                    }
                }
            }
            RefSelectionOutcome::NoMatchingRefExists
        }
        RefLookupPlan::RequestIsOutsideWhatThisRuleCovers { reason } => {
            RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers { reason }
        }
    }
}

/// The ref a rule selected for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedRef {
    requested_ref: String,
    matched_full_ref_name: Option<FullRefName>,
    target_objects: RefTargetObjects,
    lower_priority_matching_refs: Vec<(FullRefName, RefTargetObjects)>,
}

impl SelectedRef {
    /// `requested_ref` selected `matched_full_ref_name`, or the commit itself when that is `None`.
    #[must_use]
    pub fn new(
        requested_ref: impl Into<String>,
        matched_full_ref_name: Option<FullRefName>,
        target_objects: RefTargetObjects,
    ) -> Self {
        Self {
            requested_ref: requested_ref.into(),
            matched_full_ref_name,
            target_objects,
            lower_priority_matching_refs: Vec::new(),
        }
    }

    /// The ref as the `uses:` reference spells it.
    #[must_use]
    pub fn requested_ref(&self) -> &str {
        &self.requested_ref
    }

    /// The winning full ref name, absent when the request is a full commit SHA.
    #[must_use]
    pub const fn matched_full_ref_name(&self) -> Option<&FullRefName> {
        self.matched_full_ref_name.as_ref()
    }

    /// The objects the selected ref names.
    #[must_use]
    pub const fn target_objects(&self) -> &RefTargetObjects {
        &self.target_objects
    }

    /// The commit the selection runs.
    #[must_use]
    pub fn commit_sha(&self) -> &str {
        self.target_objects.commit_sha_after_peeling_tags()
    }

    /// `Sha` for a full commit SHA, else the kind of the matched ref.
    #[must_use]
    pub fn ref_kind(&self) -> Option<RefKind> {
        self.matched_full_ref_name
            .as_ref()
            .map_or(Some(RefKind::Sha), FullRefName::ref_kind)
    }

    /// Other listed refs that git could match with the same request, which lose to the selection.
    #[must_use]
    pub fn lower_priority_matching_refs(&self) -> &[(FullRefName, RefTargetObjects)] {
        &self.lower_priority_matching_refs
    }
}

/// What selecting a requested ref in a snapshot found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefSelectionOutcome {
    /// The rule selected a ref or commit.
    Selected(SelectedRef),
    /// The snapshot proves that no ref the rule would try exists.
    NoMatchingRefExists,
    /// The rule must know whether this ref exists, and the snapshot does not cover it.
    SnapshotIsMissingRefNeededToDecide(FullRefName),
    /// The rule must know what this object is, and no listed ref names it.
    SnapshotIsMissingObjectNeededToDecide(String),
    /// The rule has no answer for this request.
    RequestIsOutsideWhatThisRuleCovers {
        /// Why the rule has no answer.
        reason: &'static str,
    },
}

impl RefSelectionOutcome {
    /// The selection, when the rule made one.
    #[must_use]
    pub const fn selected(&self) -> Option<&SelectedRef> {
        match self {
            Self::Selected(selected) => Some(selected),
            _ => None,
        }
    }
}

/// Select the ref `requested_ref` names under `rule`, with every lower-priority ref git could match.
#[must_use]
pub fn select_ref_from_snapshot(
    rule: &dyn RefNameResolutionRule,
    repository: &ActionRepoId,
    consumer_kind: RefConsumerKind,
    requested_ref: &str,
    snapshot: &RepositoryRefSnapshot,
) -> RefSelectionOutcome {
    let mut outcome =
        rule.select_ref_from_snapshot(repository, consumer_kind, requested_ref, snapshot);
    if let RefSelectionOutcome::Selected(selected) = &mut outcome {
        selected.lower_priority_matching_refs = full_ref_names_git_could_match(requested_ref)
            .into_iter()
            .filter(|name| selected.matched_full_ref_name.as_ref() != Some(name))
            .filter_map(|name| match snapshot.presence_of(&name) {
                RefPresenceInSnapshot::Present(target) => Some((name, target.clone())),
                RefPresenceInSnapshot::Absent | RefPresenceInSnapshot::Unknown => None,
            })
            .collect();
    }
    outcome
}

/// The full ref names git tries for `requested_ref`, in the order of gitrevisions(7).
#[must_use]
pub fn full_ref_names_git_could_match(requested_ref: &str) -> Vec<FullRefName> {
    [
        requested_ref.to_owned(),
        format!("refs/{requested_ref}"),
        format!("{TAGS}{requested_ref}"),
        format!("{HEADS}{requested_ref}"),
        format!("refs/remotes/{requested_ref}"),
        format!("refs/remotes/{requested_ref}/HEAD"),
    ]
    .into_iter()
    .filter_map(FullRefName::new)
    .collect()
}

fn is_full_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const T: &str = "1111111111111111111111111111111111111111";

    fn repo() -> ActionRepoId {
        ActionRepoId::simple("o", "r")
    }

    fn name(full: &str) -> Result<FullRefName, String> {
        FullRefName::new(full).ok_or_else(|| format!("{full} is not a full ref name"))
    }

    fn select(snapshot: &RepositoryRefSnapshot, requested: &str) -> RefSelectionOutcome {
        select_ref_from_snapshot(
            &PlainGitTagsBeforeBranchesRule,
            &repo(),
            RefConsumerKind::StepLevelAction,
            requested,
            snapshot,
        )
    }

    #[test]
    fn full_ref_names_accept_head_and_names_below_refs() {
        assert!(FullRefName::new("HEAD").is_some());
        assert!(FullRefName::new("refs/tags/v1").is_some());
        assert!(FullRefName::new("refs/").is_none());
        assert!(FullRefName::new("v1").is_none());
        assert_eq!(FullRefName::tag("v1").ref_kind(), Some(RefKind::Tag));
        assert_eq!(FullRefName::branch("v1").ref_kind(), Some(RefKind::Branch));
        assert_eq!(FullRefName::new("HEAD").and_then(|n| n.ref_kind()), None);
    }

    #[test]
    fn a_tag_wins_over_a_branch_and_the_branch_is_a_lower_priority_match() -> TestResult {
        let snapshot = RepositoryRefSnapshot::new(RefListingCompleteness::EveryRefIsListed)
            .with_ref(
                FullRefName::tag("v2"),
                RefTargetObjects::annotated_tag(T, A),
            )
            .with_ref(FullRefName::branch("v2"), RefTargetObjects::commit(B));

        let outcome = select(&snapshot, "v2");
        let selected = outcome.selected().ok_or("v2 selected nothing")?;

        assert_eq!(
            selected.matched_full_ref_name(),
            Some(&FullRefName::tag("v2"))
        );
        assert_eq!(selected.ref_kind(), Some(RefKind::Tag));
        assert_eq!(selected.commit_sha(), A);
        assert_eq!(selected.target_objects().object_sha_the_ref_points_to(), T);
        assert_eq!(
            selected.lower_priority_matching_refs(),
            [(FullRefName::branch("v2"), RefTargetObjects::commit(B))]
        );
        Ok(())
    }

    #[test]
    fn a_branch_is_selected_when_a_complete_listing_has_no_tag_of_that_name() -> TestResult {
        let snapshot = RepositoryRefSnapshot::new(RefListingCompleteness::EveryRefIsListed)
            .with_ref(FullRefName::branch("main"), RefTargetObjects::commit(B));

        let outcome = select(&snapshot, "main");
        let selected = outcome.selected().ok_or("main selected nothing")?;

        assert_eq!(selected.ref_kind(), Some(RefKind::Branch));
        assert_eq!(selected.lower_priority_matching_refs(), []);
        Ok(())
    }

    #[test]
    fn an_uncovered_earlier_ref_stops_the_lookup() {
        let snapshot = RepositoryRefSnapshot::new(RefListingCompleteness::UnlistedRefsAreUnknown)
            .with_ref(FullRefName::branch("main"), RefTargetObjects::commit(B));

        assert_eq!(
            select(&snapshot, "main"),
            RefSelectionOutcome::SnapshotIsMissingRefNeededToDecide(FullRefName::tag("main"))
        );
    }

    #[test]
    fn a_complete_listing_proves_that_nothing_matches() {
        let snapshot = RepositoryRefSnapshot::new(RefListingCompleteness::EveryRefIsListed);

        assert_eq!(
            select(&snapshot, "v9"),
            RefSelectionOutcome::NoMatchingRefExists
        );
    }

    #[test]
    fn listing_completeness_decides_which_unlisted_refs_are_absent() -> TestResult {
        let except_pulls = RefListingCompleteness::EveryRefIsListedExceptRefsStartingWith(vec![
            "refs/pull/".into(),
        ]);
        let only_tags = RefListingCompleteness::OnlyRefsStartingWithTheseAreListed(vec![
            TAGS.into(),
            "HEAD".into(),
        ]);

        assert!(except_pulls.would_list(&name("refs/remotes/x")?));
        assert!(!except_pulls.would_list(&name("refs/pull/1/head")?));
        assert!(only_tags.would_list(&FullRefName::tag("v1")));
        assert!(only_tags.would_list(&name("HEAD")?));
        assert!(!only_tags.would_list(&FullRefName::branch("v1")));
        assert!(!RefListingCompleteness::UnlistedRefsAreUnknown.would_list(&name("HEAD")?));
        Ok(())
    }

    #[test]
    fn a_full_sha_names_itself_and_peels_when_it_is_a_listed_tag_object() -> TestResult {
        let snapshot = RepositoryRefSnapshot::new(RefListingCompleteness::UnlistedRefsAreUnknown)
            .with_ref(
                FullRefName::tag("v1"),
                RefTargetObjects::annotated_tag(T, A),
            );

        let outcome = select(&snapshot, &T.to_ascii_uppercase());
        let selected = outcome.selected().ok_or("tag object selected nothing")?;
        assert_eq!(selected.matched_full_ref_name(), None);
        assert_eq!(selected.ref_kind(), Some(RefKind::Sha));
        assert_eq!(selected.commit_sha(), A);

        let outcome = select(&snapshot, B);
        let selected = outcome
            .selected()
            .ok_or("unlisted commit selected nothing")?;
        assert_eq!(selected.target_objects(), &RefTargetObjects::commit(B));

        let outcome = select(&snapshot, A);
        let selected = outcome.selected().ok_or("peeled commit selected nothing")?;
        assert_eq!(selected.target_objects(), &RefTargetObjects::commit(A));
        Ok(())
    }

    #[test]
    fn an_empty_request_is_outside_the_plain_rule() {
        let snapshot = RepositoryRefSnapshot::new(RefListingCompleteness::EveryRefIsListed);

        assert!(matches!(
            select(&snapshot, ""),
            RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers { .. }
        ));
    }

    #[test]
    fn git_could_match_a_name_in_six_places() {
        let names: Vec<String> = full_ref_names_git_could_match("v1")
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            names,
            [
                "refs/v1",
                "refs/tags/v1",
                "refs/heads/v1",
                "refs/remotes/v1",
                "refs/remotes/v1/HEAD"
            ]
        );
        let names: Vec<String> = full_ref_names_git_could_match("HEAD")
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(names[0], "HEAD");
    }

    #[test]
    fn a_reusable_workflow_reference_is_a_job_level_consumer() {
        let workflow = ActionRef::new(
            None,
            "o",
            "r",
            Some(".github/workflows/ci.yml".into()),
            "v1",
        );
        let action = ActionRef::simple("o", "r", "v1");

        assert_eq!(
            RefConsumerKind::of(&workflow),
            RefConsumerKind::JobLevelReusableWorkflow
        );
        assert_eq!(
            RefConsumerKind::of(&action),
            RefConsumerKind::StepLevelAction
        );
    }

    #[test]
    fn full_ref_names_reject_invalid_names_when_deserialized() {
        assert!(serde_json::from_str::<FullRefName>("\"refs/tags/v1\"").is_ok());
        assert!(serde_json::from_str::<FullRefName>("\"v1\"").is_err());
    }
}
