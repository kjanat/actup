//! Default command: look up the latest version of an action.
//!
//! `actup actions/checkout` prints the latest release.
//! `actup actions/checkout@v4.1.0` prints the commit and release `v4.1.0` names,
//! the latest `v4.1.x` and the latest `v4.x.x`.
//! `actup gitlab.com/group/project` asks the provider of `gitlab.com`.

use std::sync::Arc;

use actup_core::{
    ActionRef, Config, FileCache, check_ref_name, parse_action_path, provider,
    ref_resolution::{
        RefConsumerKind, RefNameResolutionRule, RefSelectionOutcome, select_ref_from_snapshot,
    },
    sanitize_line,
    version::{self, Series},
};
use anstream::{eprintln, println};
use owo_colors::OwoColorize;
use serde::Serialize;

use crate::{
    cli::{CliExitCode, LatestArgs, OutputFormat},
    scan::{batch_fetch_versions, versions_for},
};

/// Parsed action query from the positional argument.
struct ActionQuery {
    /// Host written before the owner, if any.
    host: Option<String>,
    owner: String,
    repo: String,
    /// Optional constraint ref (e.g. `v4` from `actions/checkout@v4`)
    constraint: Option<String>,
}

/// Result of a latest-version lookup, serializable for JSON/TOML output.
#[derive(Serialize)]
pub struct LookupResult {
    host: String,
    provider: String,
    owner: String,
    repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    constraint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exact_version: Option<String>,
    /// The ref written after `@`.
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_ref: Option<String>,
    /// The ref the host runs for `requested_ref`.
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_ref: Option<SelectedRefOutput>,
    /// The commit the provider resolved `requested_ref` to, when the ref listing could not decide.
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_lookup_after_incomplete_listing: Option<ProviderLookupOutput>,
    /// Why no ref was selected for `requested_ref`.
    #[serde(skip_serializing_if = "Option::is_none")]
    why_no_ref_was_selected: Option<String>,
    /// Other refs git could match with `requested_ref`, which lose to `selected_ref`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lower_priority_matching_refs: Vec<MatchingRefOutput>,
    /// The latest release in the `major.minor` of a semver `requested_ref`.
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_release_in_same_minor: Option<ReleaseOutput>,
    /// The latest release in the major of a semver `requested_ref`.
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_release_in_same_major: Option<ReleaseOutput>,
    /// The latest release of the repository, without a semver `requested_ref`.
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_release_overall: Option<ReleaseOutput>,
}

/// The ref a host runs for the requested ref.
#[derive(Serialize)]
struct SelectedRefOutput {
    /// The winning full ref name, absent when the request is a full commit SHA.
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_full_ref_name: Option<String>,
    object_sha_the_ref_points_to: String,
    commit_sha_after_peeling_tags: String,
    /// The highest release tag on `commit_sha_after_peeling_tags`.
    #[serde(skip_serializing_if = "Option::is_none")]
    highest_release_tag_on_commit: Option<String>,
}

/// The commit a provider resolved the requested ref to, without naming the ref.
#[derive(Serialize)]
struct ProviderLookupOutput {
    commit_sha: String,
    /// The highest release tag on `commit_sha`.
    #[serde(skip_serializing_if = "Option::is_none")]
    highest_release_tag_on_commit: Option<String>,
}

/// A listed ref that the requested ref also matches.
#[derive(Serialize)]
struct MatchingRefOutput {
    full_ref_name: String,
    object_sha_the_ref_points_to: String,
    commit_sha_after_peeling_tags: String,
}

/// A release tag and its commit.
#[derive(Serialize)]
struct ReleaseOutput {
    release_tag: String,
    commit_sha: String,
}

impl From<&version::Info> for ReleaseOutput {
    fn from(info: &version::Info) -> Self {
        Self {
            release_tag: info.version().to_string(),
            commit_sha: info.sha().to_string(),
        }
    }
}

/// What a lookup found in a [`version::Set`].
struct Lookup<'a> {
    selection: Option<RefSelectionOutcome>,
    latest_minor: Option<&'a version::Info>,
    latest: Option<&'a version::Info>,
}

/// The release the `latest`, `latest_sha` and `exact_version` fields report, with `exact_version`.
///
/// A semver `constraint` takes the major tag of its major, else the newest
/// release in that major. Without a constraint, the major tag of the newest
/// release's major wins over that release. `exact_version` names the full
/// release tag on a major tag's commit.
fn release_for_the_stable_json_fields<'a>(
    versions: &'a version::Set,
    constraint: Option<&str>,
) -> Option<(&'a version::Info, Option<String>)> {
    let full_tag_on_the_major_tag = |major_tag: &'a Arc<version::Info>| {
        let exact_version = versions
            .full_tag_on(major_tag.sha())
            .map(|t| t.version().to_string());
        (major_tag.as_ref(), exact_version)
    };
    let Some(constraint) = constraint else {
        let latest = versions.latest()?;
        return Some(
            latest
                .version()
                .major()
                .and_then(|major| versions.major_tags().get(&major))
                .map_or_else(|| (latest.as_ref(), None), full_tag_on_the_major_tag),
        );
    };
    let version::Version::Semver { major, .. } = version::Version::parse(constraint) else {
        return None;
    };
    versions
        .major_tags()
        .get(&major)
        .map(full_tag_on_the_major_tag)
        .or_else(|| {
            versions
                .latest_per_major()
                .get(&major)
                .map(|release| (release.as_ref(), None))
        })
}

/// The series a semver `constraint` names: its `major.minor`, then its major.
fn series_of(constraint: Option<&str>) -> (Option<Series>, Series) {
    let spec = constraint.map(version::Version::parse);
    let major = spec.as_ref().and_then(version::Version::major);
    let minor = spec.as_ref().and_then(version::Version::minor);
    (
        major
            .zip(minor)
            .map(|(major, minor)| Series::Minor(major, minor)),
        major.map_or(Series::All, Series::Major),
    )
}

/// Parse `[host/]owner/repo` or `[host/]owner/repo@ref` into an [`ActionQuery`].
fn parse_action_query(input: &str) -> Option<ActionQuery> {
    let (slug, constraint) = input.split_once('@').map_or((input, None), |(slug, r)| {
        (slug, (!r.is_empty()).then(|| r.to_string()))
    });

    if constraint
        .as_deref()
        .is_some_and(|r| check_ref_name(r).is_err())
    {
        return None;
    }
    let id = parse_action_path(slug).ok()?;
    if id.subpath().is_some() {
        return None;
    }

    Some(ActionQuery {
        host: id.host().map(str::to_owned),
        owner: id.owner().to_string(),
        repo: id.repo().to_string(),
        constraint,
    })
}

/// Look up the ref `constraint` selects under `rule` and the latest releases it allows.
///
/// Returns `None` when the repository has no release in the series of
/// `constraint` and no listed ref matches `constraint`.
fn lookup<'a>(
    versions: &'a version::Set,
    action_ref: &ActionRef,
    constraint: Option<&str>,
    prerelease: bool,
    rule: &dyn RefNameResolutionRule,
) -> Option<Lookup<'a>> {
    let (minor, major) = series_of(constraint);
    let latest = versions.newest(major, prerelease).map(Arc::as_ref);
    let latest_minor = minor.and_then(|minor| versions.newest(minor, prerelease));
    let selection = constraint.map(|requested| {
        select_ref_from_snapshot(
            rule,
            &action_ref.to_repo_id().without_subpath(),
            RefConsumerKind::of(action_ref),
            requested,
            &versions.ref_snapshot(),
        )
    });
    let no_ref_can_match_the_constraint = selection.as_ref().is_none_or(|outcome| {
        matches!(outcome, RefSelectionOutcome::NoMatchingRefExists)
            && !the_provider_must_decide(outcome, versions)
    });
    if latest.is_none() && no_ref_can_match_the_constraint {
        return None;
    }
    Some(Lookup {
        selection,
        latest_minor: latest_minor.map(Arc::as_ref),
        latest,
    })
}

/// Whether the provider decides which commit the requested ref names.
///
/// A listing read from the cache proves no ref missing.
const fn the_provider_must_decide(outcome: &RefSelectionOutcome, versions: &version::Set) -> bool {
    match outcome {
        RefSelectionOutcome::SnapshotIsMissingRefNeededToDecide(_)
        | RefSelectionOutcome::SnapshotIsMissingObjectNeededToDecide(_) => true,
        RefSelectionOutcome::NoMatchingRefExists => versions.restored_from_cache(),
        RefSelectionOutcome::Selected(_)
        | RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers { .. } => false,
    }
}

/// Why `outcome` selected no ref, or `None` when it did.
fn why_no_ref_was_selected(outcome: &RefSelectionOutcome) -> Option<String> {
    match outcome {
        RefSelectionOutcome::Selected(_) => None,
        RefSelectionOutcome::NoMatchingRefExists => Some("no matching ref exists".to_string()),
        RefSelectionOutcome::SnapshotIsMissingRefNeededToDecide(name) => Some(format!(
            "the ref listing does not show whether {name} exists"
        )),
        RefSelectionOutcome::SnapshotIsMissingObjectNeededToDecide(sha) => {
            Some(format!("no listed ref names object {sha}"))
        }
        RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers { reason } => {
            Some((*reason).to_string())
        }
    }
}

/// The label of a row for `series`, with the `v` prefix of `constraint`.
fn series_label(series: Series, constraint: Option<&str>) -> String {
    let v = if constraint.is_some_and(|c| c.starts_with('v')) {
        "v"
    } else {
        ""
    };
    match series {
        Series::All => "latest".to_string(),
        Series::Major(major) => format!("{v}{major}.x.x"),
        Series::Minor(major, minor) => format!("{v}{major}.{minor}.x"),
    }
}

/// One line of human lookup output.
struct Row<'a> {
    label: &'a str,
    value: String,
    sha: Option<&'a str>,
    note: Option<&'a str>,
}

fn print_human(query: &ActionQuery, result: &LookupResult) {
    let constraint = result.requested_ref.as_deref();
    let (minor, major) = series_of(constraint);
    let labels = (
        minor.map(|minor| series_label(minor, constraint)),
        series_label(major, constraint),
    );
    let mut rows = Vec::new();
    if let Some(constraint) = constraint {
        let selected = result.selected_ref.as_ref();
        let looked_up = result.provider_lookup_after_incomplete_listing.as_ref();
        let (value, sha, tag) = match (selected, looked_up) {
            (Some(s), _) => (
                s.matched_full_ref_name
                    .clone()
                    .unwrap_or_else(|| "commit".to_string()),
                Some(s.commit_sha_after_peeling_tags.as_str()),
                s.highest_release_tag_on_commit.as_deref(),
            ),
            (None, Some(l)) => (
                "provider lookup".to_string(),
                Some(l.commit_sha.as_str()),
                l.highest_release_tag_on_commit.as_deref(),
            ),
            (None, None) => (
                result.why_no_ref_was_selected.clone().unwrap_or_default(),
                None,
                None,
            ),
        };
        rows.push(Row {
            label: constraint,
            value,
            sha,
            note: tag.filter(|tag| *tag != constraint),
        });
        for shadowed in &result.lower_priority_matching_refs {
            rows.push(Row {
                label: "",
                value: shadowed.full_ref_name.clone(),
                sha: Some(&shadowed.commit_sha_after_peeling_tags),
                note: Some("lower priority"),
            });
        }
    }
    let minor_release = labels
        .0
        .as_deref()
        .zip(result.latest_release_in_same_minor.as_ref());
    let major_release = result
        .latest_release_in_same_major
        .as_ref()
        .or(result.latest_release_overall.as_ref())
        .map(|found| (labels.1.as_str(), found));
    for (label, found) in minor_release.into_iter().chain(major_release) {
        rows.push(Row {
            label,
            value: format!("refs/tags/{}", found.release_tag),
            sha: Some(&found.commit_sha),
            note: None,
        });
    }

    let header = query.constraint.as_ref().map_or_else(
        || format!("{}/{}", query.owner, query.repo),
        |c| format!("{}/{}@{c}", query.owner, query.repo),
    );
    println!("{}", sanitize_line(&header));
    let label_width = rows
        .iter()
        .map(|row| row.label.chars().count())
        .max()
        .unwrap_or(0);
    let width = rows
        .iter()
        .filter(|row| row.sha.is_some())
        .map(|row| row.value.chars().count())
        .max()
        .unwrap_or(0);
    let last = rows.len().saturating_sub(1);
    for (i, row) in rows.into_iter().enumerate() {
        let label = sanitize_line(row.label);
        let value = sanitize_line(&row.value);
        let note = row
            .note
            .map_or_default(|note| format!("  {}", sanitize_line(note)));
        match row.sha.map(sanitize_line) {
            Some(sha) if i == last => {
                println!(
                    "  {label:<label_width$}  {}  {}{note}",
                    format!("{value:<width$}").green(),
                    sha.dimmed()
                );
            }
            Some(sha) => println!(
                "  {label:<label_width$}  {value:<width$}  {}{note}",
                sha.dimmed()
            ),
            None => println!("  {label:<label_width$}  {}", value.yellow()),
        }
    }
}

/// Describe `found` for output.
fn lookup_result(
    provider: &dyn provider::Provider,
    query: &ActionQuery,
    versions: &version::Set,
    found: &Lookup<'_>,
) -> LookupResult {
    let selected = found
        .selection
        .as_ref()
        .and_then(RefSelectionOutcome::selected);
    let semver = series_of(query.constraint.as_deref()).1 != Series::All;
    let stable = release_for_the_stable_json_fields(versions, query.constraint.as_deref());
    LookupResult {
        host: provider.host().to_string(),
        provider: provider.kind().to_string(),
        owner: query.owner.clone(),
        repo: query.repo.clone(),
        latest: stable
            .as_ref()
            .map(|(release, _)| release.version().to_string()),
        latest_sha: stable
            .as_ref()
            .map(|(release, _)| release.sha().to_string()),
        constraint: query.constraint.clone(),
        exact_version: stable.and_then(|(_, exact_version)| exact_version),
        requested_ref: query.constraint.clone(),
        selected_ref: selected.map(|s| SelectedRefOutput {
            matched_full_ref_name: s.matched_full_ref_name().map(ToString::to_string),
            object_sha_the_ref_points_to: s
                .target_objects()
                .object_sha_the_ref_points_to()
                .to_string(),
            commit_sha_after_peeling_tags: s.commit_sha().to_string(),
            highest_release_tag_on_commit: versions
                .tag_on(s.commit_sha())
                .map(|t| t.version().to_string()),
        }),
        provider_lookup_after_incomplete_listing: None,
        why_no_ref_was_selected: found.selection.as_ref().and_then(why_no_ref_was_selected),
        lower_priority_matching_refs: selected.map_or_else(Vec::new, |s| {
            s.lower_priority_matching_refs()
                .iter()
                .map(|(name, target)| MatchingRefOutput {
                    full_ref_name: name.to_string(),
                    object_sha_the_ref_points_to: target.object_sha_the_ref_points_to().to_string(),
                    commit_sha_after_peeling_tags: target
                        .commit_sha_after_peeling_tags()
                        .to_string(),
                })
                .collect()
        }),
        latest_release_in_same_minor: found.latest_minor.map(ReleaseOutput::from),
        latest_release_in_same_major: found.latest.filter(|_| semver).map(ReleaseOutput::from),
        latest_release_overall: found.latest.filter(|_| !semver).map(ReleaseOutput::from),
    }
}

fn report_that_no_versions_were_found(query: &ActionQuery) -> CliExitCode {
    let context = query
        .constraint
        .as_ref()
        .map_or_default(|c| format!(" matching {c}"));
    let message = format!(
        "No versions found for {}/{}{context}",
        query.owner, query.repo
    );
    eprintln!("{}", sanitize_line(&message));
    CliExitCode::UserError
}

/// Run the latest-version lookup.
pub async fn run(
    args: &LatestArgs,
    config: &Config,
    registry: &provider::Registry,
    cache: &Arc<FileCache>,
) -> CliExitCode {
    let Some(action_str) = args.action.as_deref() else {
        // No action provided — caller should have printed help already
        return CliExitCode::Success;
    };

    let Some(query) = parse_action_query(action_str) else {
        eprintln!(
            "Invalid action reference: {}\n\
             Expected format: owner/repo or owner/repo@ref",
            sanitize_line(action_str)
        );
        return CliExitCode::UserError;
    };

    // Build a synthetic ActionRef for provider lookup
    let ref_str = query.constraint.as_deref().unwrap_or("v0");
    let action_ref = ActionRef::new(query.host.clone(), &query.owner, &query.repo, None, ref_str);

    let Some(provider) = registry.find(action_ref.host()) else {
        let host = action_ref.host().map_or_else(
            || "the default host".to_string(),
            |host| format!("host {host}"),
        );
        eprintln!("No provider configured for {host}");
        return CliExitCode::EnvironmentError;
    };

    let repo_id = action_ref.to_repo_id().without_subpath();
    let fetched =
        batch_fetch_versions(std::slice::from_ref(&repo_id), config, registry, cache).await;
    let versions = match versions_for(&fetched, &repo_id) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{}", sanitize_line(&actup_core::error::chain(&e)));
            return if e.is_environment_error() {
                CliExitCode::EnvironmentError
            } else {
                CliExitCode::UserError
            };
        }
    };

    let prerelease = config.policy_for(&action_ref).prerelease;
    let Some(found) = lookup(
        versions,
        &action_ref,
        query.constraint.as_deref(),
        prerelease,
        provider.ref_name_resolution_rule(),
    ) else {
        return report_that_no_versions_were_found(&query);
    };

    let mut result = lookup_result(provider, &query, versions, &found);
    let mut exit_code = CliExitCode::Success;
    if let (Some(requested), Some(outcome)) = (query.constraint.as_deref(), &found.selection)
        && the_provider_must_decide(outcome, versions)
    {
        match provider
            .resolve_ref_to_the_commit_the_host_runs(
                &repo_id,
                RefConsumerKind::of(&action_ref),
                requested,
            )
            .await
        {
            Ok(sha) => {
                result.why_no_ref_was_selected = None;
                result.provider_lookup_after_incomplete_listing = Some(ProviderLookupOutput {
                    highest_release_tag_on_commit: versions
                        .tag_on(sha.as_str())
                        .map(|t| t.version().to_string()),
                    commit_sha: sha.to_string(),
                });
            }
            Err(e) if e.is_environment_error() => {
                result.why_no_ref_was_selected = Some(actup_core::error::chain(&e));
                exit_code = CliExitCode::EnvironmentError;
            }
            Err(_) if found.latest.is_none() => {
                return report_that_no_versions_were_found(&query);
            }
            Err(_) => {
                result.why_no_ref_was_selected =
                    Some("the provider found no matching ref".to_string());
            }
        }
    }

    match args.format {
        OutputFormat::Human => print_human(&query, &result),
        OutputFormat::Json => match crate::structured::json_pretty(&result) {
            Ok(json) => println!("{json}"),
            Err(e) => eprintln!("Error serializing result: {e}"),
        },
        OutputFormat::Toml => match crate::structured::toml(&result) {
            Ok(t) => println!("{t}"),
            Err(e) => eprintln!("Error serializing result: {e}"),
        },
    }

    exit_code
}

#[cfg(test)]
mod tests {
    use actup_core::{
        RefKind,
        ref_resolution::{PlainGitTagsBeforeBranchesRule, RefListingCompleteness},
    };

    use super::*;

    #[test]
    fn parse_simple() -> Result<(), Box<dyn std::error::Error>> {
        let q = parse_action_query("actions/checkout").ok_or("query must parse")?;
        assert_eq!(q.owner, "actions");
        assert_eq!(q.repo, "checkout");
        assert!(q.constraint.is_none());
        Ok(())
    }

    #[test]
    fn parse_with_ref() -> Result<(), Box<dyn std::error::Error>> {
        let q = parse_action_query("actions/checkout@v4").ok_or("query must parse")?;
        assert_eq!(q.owner, "actions");
        assert_eq!(q.repo, "checkout");
        assert_eq!(q.constraint.as_deref(), Some("v4"));
        Ok(())
    }

    #[test]
    fn parse_with_semver_ref() -> Result<(), Box<dyn std::error::Error>> {
        let q = parse_action_query("actions/setup-node@v4.2.1").ok_or("query must parse")?;
        assert_eq!(q.owner, "actions");
        assert_eq!(q.repo, "setup-node");
        assert_eq!(q.constraint.as_deref(), Some("v4.2.1"));
        Ok(())
    }

    #[test]
    fn parse_rejects_empty_owner() {
        assert!(parse_action_query("/checkout").is_none());
    }

    #[test]
    fn parse_rejects_empty_repo() {
        assert!(parse_action_query("actions/").is_none());
    }

    #[test]
    fn parse_rejects_no_slash() {
        assert!(parse_action_query("actions-checkout").is_none());
    }

    #[test]
    fn parse_rejects_an_invalid_git_ref() {
        for query in ["o/r@../../x/y", "o/r@./x", "o/r@a/.b"] {
            assert!(parse_action_query(query).is_none(), "{query}");
        }
    }

    #[test]
    fn parse_rejects_subpath() {
        assert!(parse_action_query("owner/repo/subpath").is_none());
    }

    #[test]
    fn parse_keeps_a_host_prefix() -> Result<(), Box<dyn std::error::Error>> {
        let q = parse_action_query("GitLab.com/group/project@v1").ok_or("no query")?;
        assert_eq!(
            (q.host.as_deref(), q.owner.as_str(), q.repo.as_str()),
            (Some("gitlab.com"), "group", "project")
        );
        assert_eq!(q.constraint.as_deref(), Some("v1"));
        assert!(parse_action_query("gitlab.com/group/project/sub").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn run_without_a_provider_for_the_host_is_an_environment_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let config = Config::default();
        let registry = crate::build_registry(&config)?;
        let args = LatestArgs {
            action: Some("git.example.org/group/project".to_string()),
            format: crate::cli::OutputFormat::Json,
        };
        assert_eq!(
            run(
                &args,
                &config,
                &registry,
                &Arc::new(FileCache::from_config(
                    &config,
                    actup_core::Access::ReadWrite
                ))
            )
            .await,
            CliExitCode::EnvironmentError
        );
        Ok(())
    }

    #[cfg(feature = "gitlab")]
    #[tokio::test]
    async fn run_resolves_a_gitlab_ref_through_the_gitlab_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        let project = "/api/v4/projects/group%2Fproject";
        let sha = "b".repeat(40);
        let tags = format!(
            r#"[{{"name": "v1.4.0", "target": "{sha}", "commit": null, "release": null}}]"#
        );
        for (url, body) in [
            (format!("{project}/repository/tags"), tags),
            (
                project.to_string(),
                r#"{"id": 1, "name": "project", "path": "project", "path_with_namespace": "group/project", "default_branch": "main", "description": null, "web_url": "w"}"#.to_string(),
            ),
            (
                format!("{project}/repository/branches/main"),
                format!(r#"{{"name": "main", "commit": {{"id": "{sha}", "short_id": "bbbbbbb", "title": "t"}}, "default": true}}"#),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(url))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
        }
        let mut config = Config::default();
        config.cache.enabled = false;
        config.hosts.insert(
            "gitlab.com".to_string(),
            actup_core::config::Host {
                kind: None,
                api_base: Some(format!("{}/api/v4", server.uri())),
                token_env: Some("_ACTUP_TEST_UNSET_GITLAB_TOKEN".to_string()),
                api_mode: None,
                max_tags_per_repo: None,
            },
        );
        let registry = crate::build_registry(&config)?;
        let args = LatestArgs {
            action: Some("gitlab.com/group/project".to_string()),
            format: crate::cli::OutputFormat::Json,
        };

        assert_eq!(
            run(
                &args,
                &config,
                &registry,
                &Arc::new(FileCache::from_config(
                    &config,
                    actup_core::Access::ReadWrite
                ))
            )
            .await,
            CliExitCode::Success
        );
        let requests = server.received_requests().await.unwrap_or_default();
        assert!(
            requests
                .iter()
                .any(|r| r.url.path() == format!("{project}/repository/tags")),
            "{requests:?}"
        );
        Ok(())
    }

    #[test]
    fn parse_at_sign_no_ref() -> Result<(), Box<dyn std::error::Error>> {
        // "actions/checkout@" — trailing @ with empty ref is treated as no constraint
        let q = parse_action_query("actions/checkout@").ok_or("query must parse")?;
        assert!(q.constraint.is_none());
        Ok(())
    }

    fn sbom_action() -> version::Set {
        let mut set = version::Set::from_tags(
            [
                ("v0", "c240"),
                ("v0.23.0", "c230"),
                ("v0.23.1", "c231"),
                ("v0.24.0", "c240"),
                ("v0.24.1", "c241"),
                ("v0.24.4", "c244"),
                ("v0.25.0-rc.1", "c25r"),
            ]
            .map(|(n, s)| (n.to_string(), s.to_string())),
        );
        set.set_branches(std::collections::HashMap::from([(
            "main".to_string(),
            "head".to_string(),
        )]));
        set.set_ref_listing_completeness(RefListingCompleteness::EveryRefIsListed);
        set
    }

    fn look<'a>(
        versions: &'a version::Set,
        constraint: Option<&str>,
        prerelease: bool,
    ) -> Option<Lookup<'a>> {
        let action_ref = ActionRef::simple("anchore", "sbom-action", constraint.unwrap_or("v0"));
        lookup(
            versions,
            &action_ref,
            constraint,
            prerelease,
            &PlainGitTagsBeforeBranchesRule,
        )
    }

    type Found<'a> = (
        Option<(Option<RefKind>, String)>,
        Option<String>,
        Option<&'a str>,
        Option<&'a str>,
    );

    fn row<'a>(versions: &version::Set, found: &Lookup<'a>) -> Found<'a> {
        let selected = found
            .selection
            .as_ref()
            .and_then(RefSelectionOutcome::selected);
        (
            selected.map(|s| (s.ref_kind(), s.commit_sha().to_string())),
            selected
                .and_then(|s| versions.tag_on(s.commit_sha()))
                .map(|t| t.version().to_string()),
            found.latest_minor.map(|t| t.version().as_str()),
            found.latest.map(|t| t.version().as_str()),
        )
    }

    #[test]
    fn lookup_reports_the_commit_a_ref_names_and_the_releases_after_it() {
        let set = sbom_action();
        let tag = |sha: &str| Some((Some(RefKind::Tag), sha.to_string()));
        let named = |tag: &str| Some(tag.to_string());
        for (constraint, expected) in [
            (None, (None, None, None, Some("v0.24.4"))),
            (
                Some("v0"),
                (tag("c240"), named("v0.24.0"), None, Some("v0.24.4")),
            ),
            (
                Some("v0.23"),
                (None, None, Some("v0.23.1"), Some("v0.24.4")),
            ),
            (
                Some("v0.24.1"),
                (
                    tag("c241"),
                    named("v0.24.1"),
                    Some("v0.24.4"),
                    Some("v0.24.4"),
                ),
            ),
            (
                Some("v0.24.4"),
                (
                    tag("c244"),
                    named("v0.24.4"),
                    Some("v0.24.4"),
                    Some("v0.24.4"),
                ),
            ),
            (
                Some("v0.24.9"),
                (None, None, Some("v0.24.4"), Some("v0.24.4")),
            ),
            (Some("v0.26.0"), (None, None, None, Some("v0.24.4"))),
            (
                Some("main"),
                (
                    Some((Some(RefKind::Branch), "head".to_string())),
                    None,
                    None,
                    Some("v0.24.4"),
                ),
            ),
        ] {
            let Some(found) = look(&set, constraint, false) else {
                panic!("expected a lookup for {constraint:?}");
            };
            assert_eq!(row(&set, &found), expected, "{constraint:?}");
        }
    }

    #[test]
    fn lookup_names_the_release_of_a_pinned_sha() -> Result<(), Box<dyn std::error::Error>> {
        let sha = "a".repeat(40);
        let set = version::Set::from_tags([("v2.1.0".to_string(), sha.clone())]);
        let found = look(&set, Some(&sha), false).ok_or("no lookup")?;
        assert_eq!(
            row(&set, &found),
            (
                Some((Some(RefKind::Sha), sha)),
                Some("v2.1.0".to_string()),
                None,
                Some("v2.1.0")
            )
        );
        Ok(())
    }

    #[test]
    fn lookup_counts_prereleases_when_the_policy_allows_them()
    -> Result<(), Box<dyn std::error::Error>> {
        let set = sbom_action();
        let found = look(&set, Some("v0.25"), true).ok_or("no lookup")?;
        assert_eq!(
            row(&set, &found),
            (None, None, Some("v0.25.0-rc.1"), Some("v0.25.0-rc.1"))
        );
        Ok(())
    }

    #[test]
    fn lookup_reports_a_branch_that_loses_to_a_tag_of_the_same_name()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut set = sbom_action();
        set.set_branches(std::collections::HashMap::from([(
            "v0".to_string(),
            "c999".to_string(),
        )]));
        let found = look(&set, Some("v0"), false).ok_or("no lookup")?;
        let selected = found
            .selection
            .as_ref()
            .and_then(RefSelectionOutcome::selected)
            .ok_or("v0 selected nothing")?;
        assert_eq!(selected.commit_sha(), "c240");
        assert_eq!(
            selected.lower_priority_matching_refs(),
            [(
                actup_core::ref_resolution::FullRefName::branch("v0"),
                actup_core::ref_resolution::RefTargetObjects::commit("c999")
            )]
        );
        Ok(())
    }

    #[test]
    fn why_no_ref_was_selected_names_the_missing_evidence() -> Result<(), Box<dyn std::error::Error>>
    {
        let set = sbom_action();
        let found = look(&set, Some("v0.24.9"), false).ok_or("no lookup")?;
        let outcome = found.selection.as_ref().ok_or("no selection")?;
        assert_eq!(
            why_no_ref_was_selected(outcome).as_deref(),
            Some("no matching ref exists")
        );

        let partial = version::Set::from_tags([("v1.0.0".to_string(), "c100".to_string())]);
        let found = look(&partial, Some("main"), false).ok_or("no lookup")?;
        let outcome = found.selection.as_ref().ok_or("no selection")?;
        assert_eq!(
            why_no_ref_was_selected(outcome).as_deref(),
            Some("the ref listing does not show whether refs/tags/main exists")
        );
        assert_eq!(
            why_no_ref_was_selected(&RefSelectionOutcome::SnapshotIsMissingObjectNeededToDecide(
                "a".repeat(40)
            )),
            Some(format!("no listed ref names object {}", "a".repeat(40)))
        );
        assert_eq!(
            why_no_ref_was_selected(&RefSelectionOutcome::RequestIsOutsideWhatThisRuleCovers {
                reason: "r"
            })
            .as_deref(),
            Some("r")
        );
        Ok(())
    }

    #[test]
    fn series_label_names_the_range_in_the_style_of_the_constraint() {
        for (series, constraint, expected) in [
            (Series::All, None, "latest"),
            (Series::All, Some("main"), "latest"),
            (Series::Major(0), Some("v0"), "v0.x.x"),
            (Series::Minor(0, 24), Some("v0.24.3"), "v0.24.x"),
            (Series::Minor(1, 2), Some("1.2.3"), "1.2.x"),
        ] {
            assert_eq!(series_label(series, constraint), expected, "{series:?}");
        }
    }

    #[test]
    fn lookup_finds_nothing_outside_every_major() {
        assert!(look(&sbom_action(), Some("v99"), false).is_none());
        assert!(look(&version::Set::new(), None, false).is_none());
    }

    fn repo_without_releases(completeness: RefListingCompleteness) -> version::Set {
        let mut set = version::Set::new();
        set.set_branches(std::collections::HashMap::from([(
            "master".to_string(),
            "head".to_string(),
        )]));
        set.set_ref_listing_completeness(completeness);
        set
    }

    #[test]
    fn lookup_selects_a_branch_of_a_repo_without_releases() -> Result<(), Box<dyn std::error::Error>>
    {
        let set = repo_without_releases(RefListingCompleteness::EveryRefIsListed);
        let found = look(&set, Some("master"), false).ok_or("no lookup")?;
        assert_eq!(
            row(&set, &found),
            (
                Some((Some(RefKind::Branch), "head".to_string())),
                None,
                None,
                None
            )
        );
        assert!(look(&set, Some("no-such-branch"), false).is_none());
        assert!(look(&set, None, false).is_none());
        Ok(())
    }

    #[test]
    fn lookup_of_a_repo_without_releases_keeps_an_undecided_ref_for_the_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        let set = repo_without_releases(RefListingCompleteness::UnlistedRefsAreUnknown);
        let found = look(&set, Some("main"), false).ok_or("no lookup")?;
        assert!(matches!(
            found.selection,
            Some(RefSelectionOutcome::SnapshotIsMissingRefNeededToDecide(_))
        ));
        assert!(found.latest.is_none());
        Ok(())
    }

    #[test]
    fn a_cached_listing_leaves_a_missing_ref_to_the_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        let fetched = repo_without_releases(RefListingCompleteness::EveryRefIsListed);
        let cached: version::Set = serde_json::from_str(&serde_json::to_string(&fetched)?)?;
        let found = look(&cached, Some("created-after-caching"), false).ok_or("no lookup")?;
        let outcome = found.selection.as_ref().ok_or("no selection")?;
        assert!(matches!(outcome, RefSelectionOutcome::NoMatchingRefExists));
        assert!(the_provider_must_decide(outcome, &cached));
        assert!(!the_provider_must_decide(outcome, &fetched));
        assert!(look(&fetched, Some("created-after-caching"), false).is_none());

        let releases: version::Set = serde_json::from_str(&serde_json::to_string(&sbom_action())?)?;
        let found = look(&releases, Some("v0.24.9"), false).ok_or("no lookup")?;
        let outcome = found.selection.as_ref().ok_or("no selection")?;
        assert!(the_provider_must_decide(outcome, &releases));
        Ok(())
    }

    #[test]
    fn the_stable_json_fields_name_the_major_tag_and_the_release_on_its_commit() {
        let set = sbom_action();
        let without_major_tags =
            version::Set::from_tags([("v2.1.0".to_string(), "c210".to_string())]);
        for (versions, constraint, expected) in [
            (&set, None, Some(("v0", "c240", Some("v0.24.0")))),
            (&set, Some("v0.23"), Some(("v0", "c240", Some("v0.24.0")))),
            (&set, Some("main"), None),
            (&set, Some("v99"), None),
            (
                &without_major_tags,
                Some("v2"),
                Some(("v2.1.0", "c210", None)),
            ),
            (&without_major_tags, None, Some(("v2.1.0", "c210", None))),
        ] {
            let found = release_for_the_stable_json_fields(versions, constraint);
            assert_eq!(
                found.as_ref().map(|(release, exact_version)| (
                    release.version().as_str(),
                    release.sha(),
                    exact_version.as_deref()
                )),
                expected,
                "{constraint:?}"
            );
        }
    }
}
