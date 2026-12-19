//! Pure link helpers the research executor needs: URL normalisation,
//! same-origin checks and robots directives. Moved verbatim (semantics
//! unchanged) from the dropped upstream crawler module.
// trimmed for Mehhcode embedded use

use scraper::{Html, Selector};
use url::Url;

/// The token page reading announces in its User-Agent and robots.txt groups;
/// agent-scoped `X-Robots-Tag` and `meta[name=...]` rules match on it.
pub const WEB_AGENT: &str = "mehhsearch";

/// Query parameters that only track visitors and never change the page.
fn is_tracking_param(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("utm_")
        || matches!(
            name.as_str(),
            "fbclid" | "gclid" | "msclkid" | "mc_cid" | "mc_eid" | "yclid" | "ref_src" | "igshid"
        )
}

/// Normalise a URL so the same page is not read twice: no fragment, no
/// tracking parameters, no default port, and a stable query.
pub fn normalize_url(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.host_str()?;
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if url.query().is_some() {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(name, _)| !is_tracking_param(name))
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        if kept.is_empty() {
            url.set_query(None);
        } else {
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            pairs.extend_pairs(kept.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        }
    }
    Some(url.to_string())
}

/// What a page and its headers allow doing with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Directives {
    pub noindex: bool,
    pub nofollow: bool,
}

impl Directives {
    /// Merge another source's rules: a page that says noindex in either
    /// meta or the header restricts indexing.
    pub fn merge(&mut self, other: Directives) {
        self.noindex |= other.noindex;
        self.nofollow |= other.nofollow;
    }

    fn absorb(&mut self, text: &str) {
        let lowered = text.to_ascii_lowercase();
        for token in lowered
            .split(|c: char| c == ',' || c == ';' || c.is_ascii_whitespace())
            .map(str::trim)
        {
            match token {
                "noindex" => self.noindex = true,
                "nofollow" => self.nofollow = true,
                "none" => {
                    self.noindex = true;
                    self.nofollow = true;
                }
                _ => {}
            }
        }
    }
}

/// Directives from an `X-Robots-Tag` header value. A value may start with a
/// user agent token; only tokens for `agent` (or `*`) apply.
pub fn header_directives(value: &str, our_agent: &str) -> Directives {
    let mut directives = Directives::default();
    let mut applies = true;
    for part in value.split([',', ';']) {
        let part = part.trim();
        match part.split_once(':') {
            Some((agent, rest)) if !agent.is_empty() && !agent.contains(char::is_whitespace) => {
                let agent = agent.trim().to_ascii_lowercase();
                if matches!(
                    agent.as_str(),
                    "max-snippet" | "max-image-preview" | "max-video-preview" | "unavailable_after"
                ) {
                    continue;
                }
                if rest.trim().is_empty() {
                    if applies {
                        directives.absorb(&agent);
                    }
                    continue;
                }
                applies = agent == our_agent || agent == "*";
                if applies {
                    directives.absorb(rest);
                }
            }
            _ if applies => directives.absorb(part),
            _ => {}
        }
    }
    directives
}

/// Directives from `<meta name="robots">` / `<meta name="<our_agent>">`.
pub fn meta_directives(html: &Html, our_agent: &str) -> Directives {
    let mut directives = Directives::default();
    let Ok(selector) = Selector::parse("meta[name][content]") else {
        return directives;
    };
    for element in html.select(&selector) {
        let name = element
            .value()
            .attr("name")
            .unwrap_or("")
            .to_ascii_lowercase();
        if name == "robots" || name == our_agent {
            directives.absorb(element.value().attr("content").unwrap_or(""));
        }
    }
    directives
}

/// Two URLs share an origin when scheme, host and port all match.
pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.origin() == b.origin()
}

/// Whether a link carries `rel="nofollow"` (or `ugc` / `sponsored`).
pub fn rel_forbids_following(rel: &str) -> bool {
    rel.split_whitespace().any(|token| {
        token.eq_ignore_ascii_case("nofollow")
            || token.eq_ignore_ascii_case("ugc")
            || token.eq_ignore_ascii_case("sponsored")
    })
}

/// The same-origin links a page may be followed to, normalised and
/// deduplicated, returning after at most `limit` unique links.
pub fn crawlable_links_limited(document: &Html, base: &Url, limit: usize) -> Vec<String> {
    let Ok(selector) = Selector::parse("a[href]") else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut links = Vec::new();
    for element in document.select(&selector) {
        if element
            .value()
            .attr("rel")
            .is_some_and(rel_forbids_following)
        {
            continue;
        }
        let Some(href) = element.value().attr("href") else {
            continue;
        };
        let Ok(resolved) = base.join(href) else {
            continue;
        };
        let Some(normalised) = normalize_url(resolved.as_str()) else {
            continue;
        };
        let Ok(candidate) = Url::parse(&normalised) else {
            continue;
        };
        if !same_origin(base, &candidate) {
            continue;
        }
        if seen.insert(normalised.clone()) {
            links.push(normalised);
            if links.len() >= limit {
                break;
            }
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalisation_drops_fragments_tracking_and_credentials() {
        assert_eq!(
            normalize_url("HTTPS://User:pw@Example.COM:443/a/b?utm_source=x&id=7&fbclid=z#top"),
            Some("https://example.com/a/b?id=7".to_string())
        );
        assert_eq!(normalize_url("mailto:a@b.c"), None);
    }

    #[test]
    fn directives_honour_agent_prefixes() {
        assert!(header_directives("noindex, nofollow", WEB_AGENT).noindex);
        assert!(header_directives("none", WEB_AGENT).nofollow);
        assert!(!header_directives("googlebot: noindex", WEB_AGENT).noindex);
        assert!(header_directives("*: noindex", WEB_AGENT).noindex);
    }

    #[test]
    fn same_origin_compares_parsed_origins() {
        let a = Url::parse("https://example.com/a").unwrap();
        let b = Url::parse("https://example.com:443/b").unwrap();
        let evil = Url::parse("https://example.com.evil.test/").unwrap();
        assert!(same_origin(&a, &b));
        assert!(!same_origin(&a, &evil));
    }
}
