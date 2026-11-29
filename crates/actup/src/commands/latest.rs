//! Default command: look up the latest version of an action.
//!
//! `actup actions/checkout` prints the latest release.
//! `actup actions/checkout@v4.1.0` prints the commit and release `v4.1.0` names,
//! the latest `v4.1.x` and the latest `v4.x.x`.
//! `actup gitlab.com/group/project` asks the provider of `gitlab.com`.

use std::sync::Arc;

use actup_core::{
    ActionRef, Config, FileCache, RefKind, check_ref_name, parse_action_path, provider,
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
    /// The ref written after `@`.
    #[serde(skip_serializing_if = "Option::is_none")]
    constraint: Option<String>,
    /// The full name of the ref `constraint` names, like `refs/heads/v2`.
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_ref: Option<String>,
    /// The highest tag on the commit that `constraint` names.
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved: Option<String>,
    /// The commit that `constraint` names.
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_sha: Option<String>,
    /// The latest release in the `major.minor` of a semver `constraint`.
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_minor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_minor_sha: Option<String>,
    /// The latest release in the major of a semver `constraint`, else overall.
    latest: String,
    latest_sha: String,
}

/// The commit a ref names, with the tag that names that commit.
struct Resolved<'a> {
    kind: RefKind,
    sha: &'a str,
    tag: Option<&'a version::Info>,
}

/// What a lookup found in a [`version::Set`].
struct Lookup<'a> {
    resolved: Option<Resolved<'a>>,
    latest_minor: Option<&'a version::Info>,
    latest: &'a version::Info,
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

/// Look up what `constraint` names and the latest releases it allows.
///
/// Returns `None` when no release exists in the major of a semver
/// `constraint`, or in the repository without one.
fn lookup<'a>(
    versions: &'a version::Set,
    constraint: Option<&'a str>,
    prerelease: bool,
) -> Option<Lookup<'a>> {
    let (minor, major) = series_of(constraint);
    let latest = versions.newest(major, prerelease)?;
    let latest_minor = minor.and_then(|minor| versions.newest(minor, prerelease));
    let resolved = constraint
        .and_then(|name| versions.commit_of(name))
        .map(|(kind, sha)| Resolved {
            kind,
            sha,
            tag: versions.tag_on(sha).map(Arc::as_ref),
        });
    Some(Lookup {
        resolved,
        latest_minor: latest_minor.map(Arc::as_ref),
        latest,
    })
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

/// The full git name of the ref `name` of `kind`, or `None` for a commit SHA.
fn full_ref_name(kind: RefKind, name: &str) -> Option<String> {
    match kind {
        RefKind::Tag => Some(format!("refs/tags/{name}")),
        RefKind::Branch => Some(format!("refs/heads/{name}")),
        RefKind::Sha => None,
    }
}

/// One line of human lookup output.
struct Row<'a> {
    label: String,
    value: String,
    sha: Option<&'a str>,
    tag: Option<&'a str>,
}

fn print_human<'r>(query: &ActionQuery, result: &'r LookupResult) {
    let constraint = result.constraint.as_deref();
    let (minor, major) = series_of(constraint);
    let mut rows = Vec::new();
    if let Some(constraint) = constraint {
        rows.push(Row {
            label: constraint.to_string(),
            value: match (&result.resolved_ref, &result.resolved_sha) {
                (Some(name), _) => name.clone(),
                (None, Some(_)) => "commit".to_string(),
                (None, None) => "not found".to_string(),
            },
            sha: result.resolved_sha.as_deref(),
            tag: result.resolved.as_deref().filter(|tag| *tag != constraint),
        });
    }
    let release = |series: Series, tag: &str, sha: &'r str| Row {
        label: series_label(series, constraint),
        value: format!("refs/tags/{tag}"),
        sha: Some(sha),
        tag: None,
    };
    if let (Some(minor), Some(tag), Some(sha)) =
        (minor, &result.latest_minor, &result.latest_minor_sha)
    {
        rows.push(release(minor, tag, sha));
    }
    rows.push(release(major, &result.latest, &result.latest_sha));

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
        let label = sanitize_line(&row.label);
        let value = sanitize_line(&row.value);
        let tag = row
            .tag
            .map_or_default(|tag| format!("  {}", sanitize_line(tag)));
        match row.sha {
            Some(sha) if i == last => {
                println!(
                    "  {label:<label_width$}  {}  {}{tag}",
                    format!("{value:<width$}").green(),
                    sha.dimmed()
                );
            }
            Some(sha) => println!(
                "  {label:<label_width$}  {value:<width$}  {}{tag}",
                sha.dimmed()
            ),
            None => println!("  {label:<label_width$}  {}", value.yellow()),
        }
    }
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
    let Some(found) = lookup(versions, query.constraint.as_deref(), prerelease) else {
        let context = query
            .constraint
            .as_ref()
            .map_or_default(|c| format!(" matching {c}"));
        let message = format!(
            "No versions found for {}/{}{context}",
            query.owner, query.repo
        );
        eprintln!("{}", sanitize_line(&message));
        return CliExitCode::UserError;
    };

    let result = LookupResult {
        host: provider.host().to_string(),
        provider: provider.kind().to_string(),
        owner: query.owner.clone(),
        repo: query.repo.clone(),
        constraint: query.constraint.clone(),
        resolved: found
            .resolved
            .as_ref()
            .and_then(|r| r.tag)
            .map(|t| t.version().to_string()),
        resolved_ref: found.resolved.as_ref().and_then(|r| {
            query
                .constraint
                .as_deref()
                .and_then(|name| full_ref_name(r.kind, name))
        }),
        resolved_sha: found.resolved.as_ref().map(|r| r.sha.to_string()),
        latest_minor: found.latest_minor.map(|t| t.version().to_string()),
        latest_minor_sha: found.latest_minor.map(|t| t.sha().to_string()),
        latest: found.latest.version().to_string(),
        latest_sha: found.latest.sha().to_string(),
    };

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

    CliExitCode::Success
}

#[cfg(test)]
mod tests {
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
        set
    }

    type Found<'a> = (
        Option<(RefKind, &'a str)>,
        Option<&'a str>,
        Option<&'a str>,
        &'a str,
    );

    fn row<'a>(found: &Lookup<'a>) -> Found<'a> {
        (
            found.resolved.as_ref().map(|r| (r.kind, r.sha)),
            found
                .resolved
                .as_ref()
                .and_then(|r| r.tag)
                .map(|t| t.version().as_str()),
            found.latest_minor.map(|t| t.version().as_str()),
            found.latest.version().as_str(),
        )
    }

    #[test]
    fn lookup_reports_the_commit_a_ref_names_and_the_releases_after_it() {
        let set = sbom_action();
        for (constraint, expected) in [
            (None, (None, None, None, "v0.24.4")),
            (
                Some("v0"),
                (
                    Some((RefKind::Tag, "c240")),
                    Some("v0.24.0"),
                    None,
                    "v0.24.4",
                ),
            ),
            (Some("v0.23"), (None, None, Some("v0.23.1"), "v0.24.4")),
            (
                Some("v0.24.1"),
                (
                    Some((RefKind::Tag, "c241")),
                    Some("v0.24.1"),
                    Some("v0.24.4"),
                    "v0.24.4",
                ),
            ),
            (
                Some("v0.24.4"),
                (
                    Some((RefKind::Tag, "c244")),
                    Some("v0.24.4"),
                    Some("v0.24.4"),
                    "v0.24.4",
                ),
            ),
            (Some("v0.24.9"), (None, None, Some("v0.24.4"), "v0.24.4")),
            (Some("v0.26.0"), (None, None, None, "v0.24.4")),
            (
                Some("main"),
                (Some((RefKind::Branch, "head")), None, None, "v0.24.4"),
            ),
        ] {
            let Some(found) = lookup(&set, constraint, false) else {
                panic!("expected a lookup for {constraint:?}");
            };
            assert_eq!(row(&found), expected, "{constraint:?}");
        }
    }

    #[test]
    fn lookup_names_the_release_of_a_pinned_sha() -> Result<(), Box<dyn std::error::Error>> {
        let sha = "a".repeat(40);
        let set = version::Set::from_tags([("v2.1.0".to_string(), sha.clone())]);
        let found = lookup(&set, Some(&sha), false).ok_or("no lookup")?;
        assert_eq!(
            row(&found),
            (
                Some((RefKind::Sha, sha.as_str())),
                Some("v2.1.0"),
                None,
                "v2.1.0"
            )
        );
        Ok(())
    }

    #[test]
    fn lookup_counts_prereleases_when_the_policy_allows_them()
    -> Result<(), Box<dyn std::error::Error>> {
        let set = sbom_action();
        let found = lookup(&set, Some("v0.25"), true).ok_or("no lookup")?;
        assert_eq!(
            row(&found),
            (None, None, Some("v0.25.0-rc.1"), "v0.25.0-rc.1")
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
    fn full_ref_name_spells_the_git_name_of_a_tag_or_branch() {
        assert_eq!(
            full_ref_name(RefKind::Tag, "v0").as_deref(),
            Some("refs/tags/v0")
        );
        assert_eq!(
            full_ref_name(RefKind::Branch, "v2").as_deref(),
            Some("refs/heads/v2")
        );
        assert_eq!(full_ref_name(RefKind::Sha, &"a".repeat(40)), None);
    }

    #[test]
    fn lookup_finds_nothing_outside_every_major() {
        assert!(lookup(&sbom_action(), Some("v99"), false).is_none());
        assert!(lookup(&version::Set::new(), None, false).is_none());
    }
}
