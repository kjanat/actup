//! Remote ref listing over the git smart-HTTP protocol.

use std::{collections::HashMap, sync::Arc, time::Duration};

use actup_core::{Error, Result, ref_resolution::RefListingCompleteness, version};
use git_remote_refs::{
    Discovery, Method, RefList, Remote, Request, Response, parse_discovery, parse_ls_refs,
};
use reqwest::{Client, header::CONTENT_TYPE};
use tracing::debug;

use crate::{TagLike, process_tags};

const TAGS: &str = "refs/tags/";
const HEADS: &str = "refs/heads/";

/// A tag from a remote ref listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTag {
    name: String,
    sha: String,
}

impl RemoteTag {
    /// Create a tag from its short name and commit SHA.
    #[must_use]
    pub fn new(name: impl Into<String>, sha: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            sha: sha.into(),
        }
    }
}

impl TagLike for RemoteTag {
    fn name(&self) -> &str {
        &self.name
    }

    fn sha(&self) -> &str {
        &self.sha
    }
}

/// Every ref of a remote repository except those under the skipped prefixes.
#[derive(Debug, Clone, Default)]
pub struct RemoteRefs {
    tags: Vec<RemoteTag>,
    branches: HashMap<String, String>,
    tag_objects: HashMap<String, String>,
    other_refs: HashMap<String, String>,
    default_branch: Option<version::BranchInfo>,
    skipped_prefixes: Vec<String>,
}

impl RemoteRefs {
    /// Get the tags.
    #[must_use]
    pub fn tags(&self) -> &[RemoteTag] {
        &self.tags
    }

    /// Get the default branch, absent for an empty repository.
    #[must_use]
    pub const fn default_branch(&self) -> Option<&version::BranchInfo> {
        self.default_branch.as_ref()
    }

    /// Resolve a tag or branch name to its commit SHA, preferring tags.
    #[must_use]
    pub fn resolve(&self, ref_name: &str) -> Option<&str> {
        self.tags
            .iter()
            .find(|t| t.name == ref_name)
            .map(|t| t.sha.as_str())
            .or_else(|| self.branches.get(ref_name).map(String::as_str))
    }

    /// Convert into a [`version::Set`] that lists every ref this listing holds.
    #[must_use]
    pub fn into_version_set(self) -> version::Set {
        let mut set = process_tags(self.tags);
        if let Some(branch) = self.default_branch {
            set.set_default_branch(branch);
        }
        set.set_branches(self.branches);
        set.set_tag_objects(self.tag_objects);
        set.set_other_refs(self.other_refs);
        set.set_ref_listing_completeness(if self.skipped_prefixes.is_empty() {
            RefListingCompleteness::EveryRefIsListed
        } else {
            RefListingCompleteness::EveryRefIsListedExceptRefsStartingWith(self.skipped_prefixes)
        });
        set
    }
}

/// An HTTP client that lists the refs of remote repositories over git smart HTTP.
#[derive(Debug, Clone)]
pub struct GitSmartHttpRefListingClient {
    http_client: Client,
}

impl GitSmartHttpRefListingClient {
    /// Create a client, bypassing any configured proxy when the remotes are on the loopback interface.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Network`] when the HTTP client cannot be built.
    pub fn new(remotes_are_on_the_loopback_interface: bool) -> Result<Self> {
        let mut builder = Client::builder()
            .user_agent(agent_name())
            .timeout(Duration::from_secs(30));
        if remotes_are_on_the_loopback_interface {
            builder = builder.no_proxy();
        }
        let http_client = builder.build().map_err(|e| Error::Network {
            operation: "create git smart-HTTP client".into(),
            message: String::new(),
            source: Some(Arc::new(e)),
        })?;
        Ok(Self { http_client })
    }

    /// List every ref of the repository at `url`, keeping none whose full name starts with one of `skipped_prefixes`.
    ///
    /// `token` authenticates as an HTTP basic-auth password, which is how GitHub,
    /// GitLab and Gitea all accept tokens over the git smart-HTTP transport.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Auth`] when the remote rejects the credentials,
    /// [`Error::NotFound`] when the repository does not exist, and
    /// [`Error::Network`] for any other transport or protocol failure.
    pub async fn list_every_ref_except_skipped_prefixes(
        &self,
        url: &str,
        token: Option<&str>,
        repo: &RepoLabel,
        skipped_prefixes: &[&str],
    ) -> Result<RemoteRefs> {
        debug!(url = %url, "listing refs over git smart HTTP");

        let remote = Remote::new(url).map_err(|e| listing_error(e, repo))?;
        let discovery = self.send(remote.discovery_request(), token, repo).await?;
        let listing =
            match parse_discovery(&discovery.as_response()).map_err(|e| listing_error(e, repo))? {
                Discovery::V0(listing) => listing,
                Discovery::V2(capabilities) => {
                    let request = remote
                        .ls_refs_request(&capabilities, &[])
                        .map_err(|e| listing_error(e, repo))?;
                    let answer = self.send(request, token, repo).await?;
                    parse_ls_refs(&capabilities, &answer.as_response(), &[])
                        .map_err(|e| listing_error(e, repo))?
                }
            };

        Ok(collect(listing, skipped_prefixes))
    }

    async fn send(
        &self,
        request: Request,
        token: Option<&str>,
        repo: &RepoLabel,
    ) -> Result<ReceivedHttpResponse> {
        let method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
        };
        let mut builder = self
            .http_client
            .request(method, &request.url)
            .body(request.body);
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        if let Some(token) = token {
            builder = builder.basic_auth("x-access-token", Some(token));
        }

        async {
            let response = builder.send().await?;
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = response.bytes().await?;
            Ok(ReceivedHttpResponse {
                status,
                content_type,
                body: body.into(),
            })
        }
        .await
        .map_err(|e: reqwest::Error| Error::Network {
            operation: format!("ls-refs {}/{}", repo.owner, repo.repo),
            message: String::new(),
            source: Some(Arc::new(e)),
        })
    }
}

struct ReceivedHttpResponse {
    status: u16,
    content_type: Option<String>,
    body: Vec<u8>,
}

impl ReceivedHttpResponse {
    fn as_response(&self) -> Response<'_> {
        Response {
            status: self.status,
            content_type: self.content_type.as_deref(),
            body: &self.body,
        }
    }
}

/// Repository identity used to build structured errors.
#[derive(Debug, Clone)]
pub struct RepoLabel {
    owner: String,
    repo: String,
    host: Option<String>,
}

impl RepoLabel {
    /// Create a label from owner, repo and optional host.
    #[must_use]
    pub fn new(owner: impl Into<String>, repo: impl Into<String>, host: Option<String>) -> Self {
        Self {
            owner: owner.into(),
            repo: repo.into(),
            host,
        }
    }
}

fn agent_name() -> String {
    format!("actup/{}", env!("CARGO_PKG_VERSION"))
}

fn collect(listing: RefList, skipped_prefixes: &[&str]) -> RemoteRefs {
    let mut out = RemoteRefs {
        skipped_prefixes: skipped_prefixes.iter().map(ToString::to_string).collect(),
        ..RemoteRefs::default()
    };

    for (name, advertised) in listing.refs {
        if name == "HEAD" {
            match advertised.symref_target {
                Some(target) => {
                    let branch = target.strip_prefix(HEADS).unwrap_or(&target).to_string();
                    out.default_branch =
                        Some(version::BranchInfo::new(branch, advertised.oid.to_hex()));
                }
                None => {
                    out.other_refs.insert(name, advertised.oid.to_hex());
                }
            }
            continue;
        }
        if skipped_prefixes.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let commit = match advertised.peeled {
            Some(peeled) => {
                out.tag_objects
                    .insert(name.clone(), advertised.oid.to_hex());
                peeled.to_hex()
            }
            None => advertised.oid.to_hex(),
        };
        if let Some(tag) = name.strip_prefix(TAGS) {
            out.tags.push(RemoteTag::new(tag, commit));
        } else if let Some(branch) = name.strip_prefix(HEADS) {
            out.branches.insert(branch.to_string(), commit);
        } else {
            out.other_refs.insert(name, commit);
        }
    }

    out
}

fn listing_error(source: git_remote_refs::Error, repo: &RepoLabel) -> Error {
    match source {
        git_remote_refs::Error::NotFound => Error::NotFound {
            owner: repo.owner.clone(),
            repo: repo.repo.clone(),
            host: repo.host.clone(),
        },
        git_remote_refs::Error::AuthRequired(_) => Error::Auth {
            provider: repo.host.clone().unwrap_or_else(|| "git".into()),
            reason: format!("{}/{}", repo.owner, repo.repo),
            source: Some(Arc::new(source)),
        },
        _ => Error::Network {
            operation: format!("ls-refs {}/{}", repo.owner, repo.repo),
            message: String::new(),
            source: Some(Arc::new(source)),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use actup_core::error;
    use git_remote_refs::{ObjectFormat, ObjectId, Ref};

    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn oid(byte: u8) -> std::result::Result<ObjectId, &'static str> {
        ObjectId::from_raw(ObjectFormat::Sha1, &[byte; 20]).ok_or("not a SHA-1 object ID")
    }

    fn direct(object: ObjectId) -> Ref {
        Ref {
            oid: object,
            peeled: None,
            symref_target: None,
        }
    }

    fn annotated_tag(tag_object: ObjectId, commit: ObjectId) -> Ref {
        Ref {
            oid: tag_object,
            peeled: Some(commit),
            symref_target: None,
        }
    }

    fn symref(target: &str, object: ObjectId) -> Ref {
        Ref {
            oid: object,
            peeled: None,
            symref_target: Some(target.into()),
        }
    }

    fn listing<const N: usize>(refs: [(&str, Ref); N]) -> RefList {
        RefList {
            format: ObjectFormat::Sha1,
            refs: refs
                .into_iter()
                .map(|(name, advertised)| (name.to_string(), advertised))
                .collect(),
            unborn: BTreeMap::new(),
            prefixes: None,
        }
    }

    #[test]
    fn peeled_tag_yields_the_commit_not_the_tag_object() -> TestResult {
        let refs = listing([("refs/tags/v6.0.3", annotated_tag(oid(0xaa)?, oid(0xbb)?))]);

        let collected = collect(refs, &[]);

        assert_eq!(collected.tags().len(), 1);
        assert_eq!(collected.tags()[0].name(), "v6.0.3");
        assert_eq!(collected.tags()[0].sha(), oid(0xbb)?.to_hex());
        assert_eq!(
            collected.tag_objects.get("refs/tags/v6.0.3"),
            Some(&oid(0xaa)?.to_hex())
        );
        Ok(())
    }

    #[test]
    fn head_symref_becomes_the_default_branch() -> TestResult {
        let refs = listing([
            ("HEAD", symref("refs/heads/main", oid(0x11)?)),
            ("refs/heads/main", direct(oid(0x11)?)),
        ]);

        let collected = collect(refs, &[]);
        let branch = collected
            .default_branch()
            .ok_or("`collected.default_branch()` is None")?;

        assert_eq!(branch.name(), "main");
        assert_eq!(branch.sha(), oid(0x11)?.to_hex());
        assert_eq!(
            collected
                .resolve("main")
                .ok_or("`collected.resolve(..)` is None")?,
            oid(0x11)?.to_hex()
        );
        Ok(())
    }

    #[test]
    fn an_unborn_head_leaves_the_default_branch_unset() {
        let mut refs = listing([]);
        refs.unborn.insert("HEAD".into(), "refs/heads/main".into());

        assert!(collect(refs, &[]).default_branch().is_none());
    }

    #[test]
    fn a_head_without_a_symref_target_stays_listed_at_its_object() -> TestResult {
        use actup_core::ref_resolution::{FullRefName, RefPresenceInSnapshot, RefTargetObjects};

        let refs = listing([("HEAD", direct(oid(0x11)?))]);

        let collected = collect(refs, &[]);

        assert!(collected.default_branch().is_none());
        assert_eq!(collected.other_refs.get("HEAD"), Some(&oid(0x11)?.to_hex()));
        let snapshot = collected.into_version_set().ref_snapshot();
        assert_eq!(
            snapshot.presence_of(&FullRefName::new("HEAD").ok_or("HEAD is a full ref name")?),
            RefPresenceInSnapshot::Present(&RefTargetObjects::commit(oid(0x11)?.to_hex()))
        );
        Ok(())
    }

    #[test]
    fn a_symref_other_than_head_is_listed_at_its_object() -> TestResult {
        let refs = listing([(
            "refs/remotes/origin/HEAD",
            symref("refs/remotes/origin/main", oid(0x44)?),
        )]);

        let collected = collect(refs, &[]);

        assert_eq!(
            collected.other_refs.get("refs/remotes/origin/HEAD"),
            Some(&oid(0x44)?.to_hex())
        );
        Ok(())
    }

    #[test]
    fn resolve_prefers_a_tag_over_a_branch_of_the_same_name() -> TestResult {
        let refs = listing([
            ("refs/tags/v2", direct(oid(0x22)?)),
            ("refs/heads/v2", direct(oid(0x33)?)),
        ]);

        let collected = collect(refs, &[]);

        assert_eq!(
            collected
                .resolve("v2")
                .ok_or("`collected.resolve(..)` is None")?,
            oid(0x22)?.to_hex()
        );
        Ok(())
    }

    #[test]
    fn unknown_ref_does_not_resolve() {
        assert!(RemoteRefs::default().resolve("v9").is_none());
    }

    #[test]
    fn version_set_carries_every_tag_and_the_default_branch() -> TestResult {
        let refs = listing([
            ("refs/tags/v2", direct(oid(0x01)?)),
            ("refs/tags/v2.83.2", direct(oid(0x01)?)),
            ("refs/tags/cargo-hack", direct(oid(0x02)?)),
            ("HEAD", symref("refs/heads/main", oid(0x03)?)),
        ]);

        let set = collect(refs, &[]).into_version_set();

        assert!(set.has_exact_tag("v2"));
        assert_eq!(set.major_tags().len(), 1);
        assert_eq!(
            set.latest()
                .ok_or("`set.latest()` is None")?
                .version()
                .to_string(),
            "v2.83.2"
        );
        assert_eq!(
            set.default_branch()
                .ok_or("`set.default_branch()` is None")?
                .name(),
            "main"
        );
        assert_eq!(
            set.other_tag_sha("cargo-hack"),
            Some(oid(0x02)?.to_hex().as_str())
        );
        assert_eq!(
            set.ref_listing_completeness(),
            &RefListingCompleteness::EveryRefIsListed
        );
        Ok(())
    }

    #[test]
    fn a_listing_keeps_tag_objects_and_other_refs_and_drops_skipped_refs() -> TestResult {
        use actup_core::ref_resolution::{FullRefName, RefPresenceInSnapshot, RefTargetObjects};

        let refs = listing([
            ("refs/tags/v1.0.0", annotated_tag(oid(0xaa)?, oid(0xbb)?)),
            ("refs/remotes/origin/main", direct(oid(0xcc)?)),
            ("refs/pull/1/head", direct(oid(0xdd)?)),
        ]);

        let set = collect(refs, &["refs/pull/"]).into_version_set();
        let snapshot = set.ref_snapshot();
        let full = |name: &str| FullRefName::new(name).ok_or("not a full ref name");

        assert_eq!(
            snapshot.presence_of(&FullRefName::tag("v1.0.0")),
            RefPresenceInSnapshot::Present(&RefTargetObjects::annotated_tag(
                oid(0xaa)?.to_hex(),
                oid(0xbb)?.to_hex()
            ))
        );
        assert_eq!(
            snapshot.presence_of(&full("refs/remotes/origin/main")?),
            RefPresenceInSnapshot::Present(&RefTargetObjects::commit(oid(0xcc)?.to_hex()))
        );
        assert_eq!(
            snapshot.presence_of(&full("refs/pull/1/head")?),
            RefPresenceInSnapshot::Unknown
        );
        assert_eq!(
            snapshot.presence_of(&full("refs/v1.0.0")?),
            RefPresenceInSnapshot::Absent
        );
        Ok(())
    }

    fn label() -> RepoLabel {
        RepoLabel::new("o", "r", Some("ghe.corp.com".into()))
    }

    #[test]
    fn listing_errors_keep_the_protocol_error_as_source() {
        let err = listing_error(git_remote_refs::Error::Http(500), &label());
        assert!(matches!(err, Error::Network { .. }), "{err:?}");
        assert_eq!(
            error::chain(&err),
            "network error during ls-refs o/r: Git server returned HTTP 500"
        );

        let err = listing_error(git_remote_refs::Error::AuthRequired(401), &label());
        assert!(matches!(err, Error::Auth { .. }), "{err:?}");
        assert_eq!(
            error::chain(&err),
            "authentication failed for ghe.corp.com: o/r: repository requires authentication or does not exist (HTTP 401)"
        );

        let err = listing_error(git_remote_refs::Error::NotFound, &label());
        assert!(
            matches!(&err, Error::NotFound { owner, repo, host: Some(host) }
                if owner == "o" && repo == "r" && host == "ghe.corp.com"),
            "{err:?}"
        );
    }

    #[test]
    fn an_auth_error_without_a_host_names_git() {
        let err = listing_error(
            git_remote_refs::Error::AuthRequired(403),
            &RepoLabel::new("o", "r", None),
        );
        assert!(
            matches!(&err, Error::Auth { provider, .. } if provider == "git"),
            "{err:?}"
        );
    }
}
