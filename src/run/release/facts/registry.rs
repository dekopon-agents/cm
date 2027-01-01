//! Publication on an OCI registry with a public tags endpoint.

use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::time::Duration;

use reqwest::{Client, Url};
use serde::Deserialize;

use super::{Read, Version};

#[derive(Deserialize)]
#[serde(try_from = "String")]
pub(in crate::run::release) struct Registry(Url);

impl TryFrom<String> for Registry {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let invalid =
            "registry needs a public OCI repository URL like https://registry.example/v2/org/app";
        let mut url = Url::parse(&value).map_err(|e| format!("{invalid}: {e}"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url
                .path()
                .strip_prefix("/v2/")
                .is_none_or(|p| p.trim_matches('/').is_empty())
        {
            return Err(invalid.into());
        }
        url.path_segments_mut()
            .map_err(|_| invalid)?
            .pop_if_empty()
            .extend(["tags", "list"]);
        Ok(Self(url))
    }
}

#[derive(Deserialize)]
struct Tags {
    tags: Vec<String>,
}

impl Registry {
    pub(super) async fn versions(&self, prefix: &str) -> Result<BTreeSet<Version>, Read> {
        static HTTP: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
            Client::builder()
                .no_gzip()
                .user_agent(concat!("cm/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .build()
        });
        let unread = |e: reqwest::Error| Read::Unread(format!("registry: {}", e.without_url()));
        let http = HTTP
            .as_ref()
            .map_err(|e| Read::Unread(format!("registry: {e}")))?;
        let mut url = self.0.clone();
        let mut versions = BTreeSet::new();
        for _ in 0..super::PAGES {
            let response = http.get(url.clone()).send().await.map_err(unread)?;
            if response.status() != 200 {
                return Err(Read::Unread(format!(
                    "registry answered HTTP {}",
                    response.status()
                )));
            }
            let more = response.headers().contains_key(reqwest::header::LINK);
            let Tags { tags } = response.json().await.map_err(unread)?;
            versions.extend(
                tags.iter()
                    .filter_map(|t| Version::parse(t.strip_prefix(prefix)?)),
            );
            if !more {
                return Ok(versions);
            }
            // Stay on the configured repository even when the Link is absolute.
            let Some(last) = tags.last() else { break };
            url.query_pairs_mut().clear().append_pair("last", last);
        }
        Err(Read::Unread("incomplete registry tag list".into()))
    }
}
