//! actup-core: Provider-neutral engine for GitHub Actions version management
//!
//! This crate provides:
//! - Parsing and discovery of `uses:` references in workflow/action files
//! - Version policy and resolution orchestration
//! - Provider trait interface (implementations live in separate crates)
//! - Caching interface (not storage implementation)
//! - Patch planning for safe YAML edits

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod action_ref;
#[cfg(not(target_arch = "wasm32"))]
pub mod atomic_write;
pub mod cache;
pub mod caching_provider;
pub mod clock;
pub mod compat;
pub mod config;
pub mod discovery;
pub mod error;
pub mod fetch;
#[cfg(not(target_arch = "wasm32"))]
pub mod file_cache;
pub mod parser;
pub mod patch;
pub mod policy;
pub mod provider;
pub mod ref_resolution;
pub mod resolution;
pub mod rewrite;
pub mod suggest;
pub mod syntax;
pub mod text;
pub mod url_path;
pub mod version;
pub mod yaml;

// Re-export primary types at crate root
pub use action_ref::{ActionRef, ActionRepoId};
#[cfg(not(target_arch = "wasm32"))]
pub use atomic_write::{resolve_within, rewrite_atomic, write_atomic};
pub use caching_provider::{CacheStats, CachingProvider, Retention};
pub use clock::Clock;
pub use compat::{BoxFuture, MaybeSend, MaybeSync};
pub use config::{
    ApiMode, CONFIG_EXTENSIONS, Config, FetchSettings, HostKind, Source as ConfigSource,
    canonical_path,
    discovery::find_repo_config,
    iter_config_candidates,
    registration::{
        Capabilities, Preset, ProviderConfig, Registration, validate_no_duplicate_presets,
    },
    repo_search_dirs,
    resolution::{effective_host, resolve_default_host},
    user_config_path,
    validation::{validate_api_base, validate_hostname, validate_provider_config},
};
pub use discovery::{DiscoveredFile, ExtraPath, FileKind, discover_files};
pub use error::{Error, Result};
#[cfg(not(target_arch = "wasm32"))]
pub use file_cache::{Access, FileCache};
pub use parser::{
    EditValidationError, Uses, UsesLocation, check_ref_name, classify_uses, extract_uses_from_yaml,
    is_host_segment, line_spans, lines_ending_in_scalars, parse_action_path, parse_uses,
    validate_edit,
};
pub use policy::Update;
pub use provider::Provider;
pub use resolution::{
    CheckResult, CheckStatus, NO_VERSIONS_FOUND_REASON, RefKind, SHORT_SHA_REASON, check_action,
    check_action_fetched, check_action_with_comment, check_action_with_provider,
};
pub use suggest::closest_tag;
pub use syntax::SourceFormat;
pub use text::{
    neutralize_workflow_commands, replace_unsafe_characters, sanitize_for_terminal, sanitize_line,
};
pub use url_path::{encode_path, encode_segment};
pub use version::{BranchInfo, Info, Version};
