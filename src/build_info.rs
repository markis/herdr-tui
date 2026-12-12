//! Build identity helpers.

pub const BASE_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn channel() -> &'static str {
    non_empty(option_env!("HERDR_BUILD_CHANNEL")).unwrap_or("stable")
}

pub fn build_id() -> Option<&'static str> {
    non_empty(option_env!("HERDR_BUILD_ID"))
}

/// Marks this fork's binaries and servers, so a remote check can tell them from upstream herdr.
pub const FORK: &str = "herdr-tui";
/// The commit of a build made outside git.
pub const UNKNOWN_COMMIT: &str = "unknown";

/// The git commit this binary was built from, or `unknown`.
pub fn commit() -> &'static str {
    non_empty(option_env!("HERDR_GIT_COMMIT")).unwrap_or(UNKNOWN_COMMIT)
}

pub fn identity() -> crate::api::schema::BuildIdentity {
    crate::api::schema::BuildIdentity {
        fork: FORK.to_owned(),
        commit: commit().to_owned(),
    }
}

/// Whether two fork builds are known to differ; an `unknown` commit is never called stale.
pub fn commits_differ(local: &str, remote: &str) -> bool {
    local != UNKNOWN_COMMIT && remote != UNKNOWN_COMMIT && local != remote
}

pub fn version() -> String {
    match channel() {
        "stable" => BASE_VERSION.to_string(),
        channel => match build_id() {
            Some(build_id) => format!("{BASE_VERSION}-{channel}.{build_id}"),
            None => format!("{BASE_VERSION}-{channel}"),
        },
    }
}

pub fn is_preview() -> bool {
    channel() == "preview"
}

fn non_empty(value: Option<&'static str>) -> Option<&'static str> {
    value.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn stable_version_defaults_to_cargo_version() {
        assert!(!super::version().is_empty());
    }

    #[test]
    fn build_identity_names_the_fork_and_a_commit() {
        let identity = super::identity();
        assert_eq!(identity.fork, "herdr-tui");
        assert!(!identity.commit.is_empty());
    }

    #[test]
    fn only_two_known_and_different_commits_are_stale() {
        assert!(super::commits_differ("abc", "def"));
        assert!(!super::commits_differ("abc", "abc"));
        assert!(!super::commits_differ("unknown", "def"));
        assert!(!super::commits_differ("abc", "unknown"));
    }
}
