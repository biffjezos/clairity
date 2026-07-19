//! Minimal robots.txt fetching, parsing, and per-domain caching.
//!
//! Handles the common subset of the spec: `User-agent` groups with
//! `Disallow`/`Allow` prefix rules, picking the most specific matching
//! group (falling back to `*`), and the longest-matching-prefix-wins
//! precedence between `Allow` and `Disallow`. Doesn't support the `*`/`$`
//! wildcard extensions within paths - real-world robots.txt files rarely
//! need them for a simple "is this path crawlable" check, and skipping them
//! keeps this dependency-free.

use std::collections::HashMap;
use std::sync::Mutex;

/// One `User-agent` group's rules, in the order they appeared.
#[derive(Debug, Clone, Default)]
struct RuleSet {
    /// (path prefix, is_allow) pairs.
    rules: Vec<(String, bool)>,
    /// Whether this host actually served a robots.txt (vs one that's
    /// missing/unfetchable, which produces this same empty,
    /// allow-everything `RuleSet` by default - `found` is what lets a
    /// caller tell those two cases apart).
    found: bool,
}

impl RuleSet {
    /// Whether `path` is allowed: the longest matching prefix wins; no
    /// match at all defaults to allowed (the spec's default with no
    /// applicable rule).
    fn is_allowed(&self, path: &str) -> bool {
        let mut best: Option<(usize, bool)> = None;
        for (prefix, allow) in &self.rules {
            if prefix.is_empty() || path.starts_with(prefix.as_str()) {
                let len = prefix.len();
                let is_better = match best {
                    Some((best_len, _)) => len > best_len,
                    None => true,
                };
                if is_better {
                    best = Some((len, *allow));
                }
            }
        }
        best.map(|(_, allow)| allow).unwrap_or(true)
    }
}

/// Parse a robots.txt body, returning the rule set that applies to
/// `user_agent_token` - the most specific `User-agent` group whose token is
/// a case-insensitive substring match against ours, or the `*` group if
/// none matches, or an empty (allow-everything) set if there's no `*`
/// group either.
fn parse_robots_txt(body: &str, user_agent_token: &str) -> RuleSet {
    let mut groups: Vec<(Vec<String>, Vec<(String, bool)>)> = Vec::new();
    let mut current_agents: Vec<String> = Vec::new();
    let mut current_rules: Vec<(String, bool)> = Vec::new();

    for raw_line in body.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_lowercase();
        let value = value.trim().to_string();

        match key.as_str() {
            "user-agent" => {
                // A User-agent line following at least one directive starts
                // a new group; consecutive User-agent lines (no directives
                // between them) belong to the same group.
                if !current_agents.is_empty() && !current_rules.is_empty() {
                    groups.push((
                        std::mem::take(&mut current_agents),
                        std::mem::take(&mut current_rules),
                    ));
                }
                current_agents.push(value.to_lowercase());
            }
            "disallow" if !value.is_empty() => current_rules.push((value, false)),
            "disallow" => current_rules.push((String::new(), true)), // empty Disallow means allow all
            "allow" => current_rules.push((value, true)),
            _ => {} // ignore Crawl-delay, Sitemap, and anything else.
        }
    }
    if !current_agents.is_empty() {
        groups.push((current_agents, current_rules));
    }

    let ua_lower = user_agent_token.to_lowercase();
    let matched = groups.iter().find(|(agents, _)| {
        agents
            .iter()
            .any(|a| a != "*" && (ua_lower.contains(a.as_str()) || a.contains(ua_lower.as_str())))
    });
    let chosen =
        matched.or_else(|| groups.iter().find(|(agents, _)| agents.iter().any(|a| a == "*")));

    RuleSet {
        rules: chosen.map(|(_, rules)| rules.clone()).unwrap_or_default(),
        found: false,
    }
}

/// Result of a robots.txt check for one URL - `found` is whether that host
/// actually served a robots.txt at all (vs missing/unfetchable, which
/// defaults to allow-everything per the spec), `allowed` is whether the
/// crawl is actually permitted for this specific path.
#[derive(Debug, Clone, Copy)]
pub struct RobotsCheck {
    pub found: bool,
    pub allowed: bool,
}

/// Per-domain robots.txt cache. Fetches and parses a domain's robots.txt on
/// first use, then reuses the parsed rules for the lifetime of the process
/// (matches the crawl queue/seen-list's own not-persisted-across-restarts
/// tradeoff).
pub struct RobotsCache {
    client: reqwest::Client,
    user_agent: String,
    cache: Mutex<HashMap<String, RuleSet>>,
}

impl RobotsCache {
    pub fn new(user_agent: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            user_agent: user_agent.into(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Whether `url` is allowed to be fetched, per that host's robots.txt,
    /// and whether that host actually served one in the first place. A
    /// missing, unfetchable, or unparseable robots.txt is treated as
    /// "allow everything" - the spec's own default when no rule applies.
    pub async fn check(&self, url: &str) -> RobotsCheck {
        let Ok(parsed) = url::Url::parse(url) else {
            return RobotsCheck { found: false, allowed: true };
        };
        let Some(host) = parsed.host_str() else {
            return RobotsCheck { found: false, allowed: true };
        };
        let origin = format!("{}://{}", parsed.scheme(), host);

        if let Some(rules) = self.cache.lock().unwrap().get(&origin) {
            return RobotsCheck {
                found: rules.found,
                allowed: rules.is_allowed(parsed.path()),
            };
        }

        let rules = self.fetch_and_parse(&origin).await;
        let found = rules.found;
        let allowed = rules.is_allowed(parsed.path());
        self.cache.lock().unwrap().insert(origin, rules);
        RobotsCheck { found, allowed }
    }

    async fn fetch_and_parse(&self, origin: &str) -> RuleSet {
        let robots_url = format!("{}/robots.txt", origin);
        let response = self
            .client
            .get(&robots_url)
            .header("User-Agent", &self.user_agent)
            .send()
            .await;

        match response {
            Ok(resp) if resp.status().is_success() => match resp.text().await {
                Ok(body) => RuleSet {
                    found: true,
                    ..parse_robots_txt(&body, &self.user_agent)
                },
                Err(_) => RuleSet::default(),
            },
            _ => RuleSet::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UA: &str = "clairity by hammeley.info";

    #[test]
    fn allows_everything_when_no_rules_apply() {
        let rules = parse_robots_txt("User-agent: OtherBot\nDisallow: /", UA);
        assert!(rules.is_allowed("/anything"));
    }

    #[test]
    fn disallow_blocks_matching_prefix() {
        let rules = parse_robots_txt("User-agent: *\nDisallow: /admin/", UA);
        assert!(!rules.is_allowed("/admin/dashboard"));
        assert!(rules.is_allowed("/articles/1"));
    }

    #[test]
    fn longest_matching_rule_wins() {
        let body = "User-agent: *\nDisallow: /files/\nAllow: /files/public/";
        let rules = parse_robots_txt(body, UA);
        assert!(!rules.is_allowed("/files/secret.pdf"));
        assert!(rules.is_allowed("/files/public/report.pdf"));
    }

    #[test]
    fn prefers_specific_user_agent_group_over_wildcard() {
        let body = "User-agent: *\nDisallow: /\nUser-agent: clairity\nDisallow: /private/";
        let rules = parse_robots_txt(body, UA);
        assert!(rules.is_allowed("/anything"));
        assert!(!rules.is_allowed("/private/notes"));
    }

    #[test]
    fn grouped_user_agent_lines_share_rules() {
        let body = "User-agent: FooBot\nUser-agent: clairity\nDisallow: /nope/";
        let rules = parse_robots_txt(body, UA);
        assert!(!rules.is_allowed("/nope/thing"));
        assert!(rules.is_allowed("/ok"));
    }

    #[test]
    fn empty_disallow_value_means_allow_all() {
        let rules = parse_robots_txt("User-agent: *\nDisallow:", UA);
        assert!(rules.is_allowed("/anything"));
    }

    #[test]
    fn ignores_comments_and_unknown_directives() {
        let body = "# comment\nUser-agent: *\nCrawl-delay: 10\nDisallow: /x # inline comment";
        let rules = parse_robots_txt(body, UA);
        assert!(!rules.is_allowed("/x/y"));
        assert!(rules.is_allowed("/y"));
    }
}
