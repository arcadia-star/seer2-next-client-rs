use anyhow::{Context, Result, ensure};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    File,
    Rewrite,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchMode {
    #[default]
    Exact,
    Auto,
    Contains,
    Wildcard,
    Regex,
}

impl MatchMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "match-auto",
            Self::Exact => "match-exact",
            Self::Contains => "match-contains",
            Self::Wildcard => "match-wildcard",
            Self::Regex => "match-regex",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Auto => "/seer2/(.*)",
            Self::Exact => "/seer2/res/pet/normal/516.swf",
            Self::Contains => "/res/pet/normal/",
            Self::Wildcard => "/seer2/res/pet/normal/*.swf",
            Self::Regex => r"^/seer2/res/pet/normal/\d+\.swf$",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rule {
    #[serde(default)]
    pub mode: MatchMode,
    #[serde(default)]
    pub method: Method,
    #[serde(skip)]
    matcher: Option<Arc<Regex>>,
    pub enabled: bool,
    pub source: String,
    pub match_query: bool,
    pub action: Action,
    pub target: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    pub enabled: bool,
    pub rules: Vec<Rule>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            rules: Vec::new(),
        }
    }
}

pub enum Target {
    File(PathBuf),
    Game(Url),
    Remote(Url),
}

fn parse_address(input: &str) -> Result<Url> {
    let input = input.trim();
    let url = if input.starts_with("/seer2/") {
        Url::parse("http://seer2.client")?.join(input)?
    } else {
        Url::parse(input)?
    };
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "Expected an HTTP(S) URL without credentials or fragment"
    );
    Ok(url)
}

fn game_path(url: &Url) -> Result<()> {
    ensure!(
        url.scheme() == "http"
            && super::seer2_virtual_http::is_virtual_host(url)
            && url.path().starts_with("/seer2/")
            && !url.path().ends_with('/')
            && url.path() != "/seer2/config/bloom-path.data",
        "Expected /seer2/<resource>"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    #[default]
    Get,
    Post,
    Any,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Any => "*",
        }
    }
}

pub fn strip_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|p| p.eq_ignore_ascii_case(prefix))
        .map(|_| s[prefix.len()..].trim())
}

pub fn group_reference() -> &'static Regex {
    static GROUP: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    GROUP.get_or_init(|| Regex::new(r"\$([0-9]+)").expect("group reference"))
}

fn template_root(target: &str) -> Result<&Path> {
    let group = group_reference().find(target).context("Missing capture")?;
    let prefix = &target[..group.start()];
    let slash = prefix
        .rfind(['/', '\\'])
        .context("Expected a fixed base directory before $1")?;
    let root = Path::new(&prefix[..=slash]);
    ensure!(root.is_absolute(), "Expected an absolute base directory");
    Ok(root)
}

// Check the resolved path as well as the captured segments to contain junctions.
pub fn read_file(path: &Path, template: &str) -> Result<Vec<u8>> {
    if group_reference().is_match(template) {
        let root = template_root(template)?.canonicalize()?;
        let file = path.canonicalize()?;
        ensure!(
            file.starts_with(&root) && file.is_file(),
            "File outside rule directory"
        );
        return Ok(fs::read(file)?);
    }
    Ok(fs::read(path)?)
}

impl Rule {
    pub fn new(source: &str, action: Action) -> Self {
        let source = Url::parse(source).map_or_else(
            |_| source.to_owned(),
            |url| {
                if url.scheme() == "http"
                    && super::seer2_virtual_http::is_virtual_host(&url)
                    && url.path().starts_with("/seer2/")
                {
                    url[url::Position::BeforePath..url::Position::AfterQuery].to_owned()
                } else {
                    url[..url::Position::AfterQuery].to_owned()
                }
            },
        );
        Self {
            mode: if source.is_empty() {
                MatchMode::Auto
            } else {
                MatchMode::Exact
            },
            method: Method::Get,
            matcher: None,
            enabled: true,
            match_query: source.is_empty(),
            source,
            action,
            target: String::new(),
        }
    }

    pub fn destination(&self) -> Result<Target> {
        if self.action == Action::File {
            let path = PathBuf::from(&self.target);
            ensure!(path.is_absolute(), "Expected an absolute file path");
            #[cfg(windows)]
            ensure!(
                matches!(path.components().next(),Some(std::path::Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_))),
                "Only local drive paths are supported"
            );
            return Ok(Target::File(path));
        }
        let url = parse_address(&self.target)?;
        if url.host_str() == Some("seer2.client") {
            game_path(&url)?;
            Ok(Target::Game(url))
        } else {
            Ok(Target::Remote(url))
        }
    }

    pub fn normalize(&mut self) -> Result<()> {
        self.target = self.target.trim().to_owned();
        self.source = self.source.trim().to_owned();
        if let Some(expr) = strip_prefix(&self.source, "regex:") {
            self.mode = MatchMode::Regex;
            self.source = expr.to_owned();
        } else if let Some(expr) = strip_prefix(&self.source, "exact:") {
            self.mode = MatchMode::Exact;
            self.source = expr.to_owned();
        } else if self.mode == MatchMode::Auto {
            self.mode = if self.source == "*" {
                MatchMode::Wildcard
            } else if self.source.starts_with('^')
                || self.source.contains("(.*")
                || self.source.contains("(.+")
                || self.source.contains(r"(\d")
                || self.source.starts_with("(?")
            {
                MatchMode::Regex
            } else {
                MatchMode::Contains
            };
        }
        ensure!(!self.source.is_empty(), "Empty match pattern");
        self.matcher = None;
        if self.mode == MatchMode::Exact {
            let mut source = parse_address(&self.source)?;
            if !self.match_query {
                source.set_query(None);
            }
            self.source = if self.source.starts_with('/') {
                source[url::Position::BeforePath..].to_owned()
            } else {
                source.to_string()
            };
            if let Target::Game(dest) = self.destination()? {
                ensure!(source != dest, "Source and destination are identical");
            }
        } else {
            let pattern = match self.mode {
                MatchMode::Contains => regex::escape(&self.source),
                MatchMode::Wildcard => {
                    let glob = regex::escape(&self.source)
                        .replace(r"\*", ".*")
                        .replace(r"\?", ".");
                    format!(r"\A{glob}\z")
                }
                MatchMode::Regex => self.source.clone(),
                _ => unreachable!(),
            };
            self.matcher = Some(Arc::new(
                RegexBuilder::new(&pattern)
                    .case_insensitive(self.mode != MatchMode::Regex)
                    .size_limit(1024 * 1024)
                    .build()?,
            ));
        }
        let dest = self.destination()?;
        if let Some(first) = group_reference().find(&self.target) {
            ensure!(
                self.mode == MatchMode::Regex,
                "Use regex: with a capture group for $1"
            );
            let matcher = self.matcher.as_ref().context("Missing regex")?;
            for cap in group_reference().captures_iter(&self.target) {
                let index = cap[1].parse::<usize>()?;
                ensure!(index < matcher.captures_len(), "Unknown capture ${index}");
            }
            match dest {
                Target::File(_) => {
                    template_root(&self.target)?;
                }
                Target::Game(_) | Target::Remote(_) => {
                    let prefix = &self.target[..first.start()];
                    ensure!(
                        prefix.starts_with("/seer2/")
                            || prefix
                                .split_once("://")
                                .is_some_and(|(_, rest)| rest.contains('/')),
                        "Use a fixed scheme and host before $1"
                    );
                }
            }
        }
        Ok(())
    }

    pub fn matches(&self, url: &Url) -> bool {
        let end = if self.match_query {
            url::Position::AfterQuery
        } else {
            url::Position::AfterPath
        };
        let key = &url[url::Position::BeforePath..end];
        if let Some(matcher) = &self.matcher {
            matcher.is_match(&url[..end])
                || (self.mode != MatchMode::Contains && matcher.is_match(key))
        } else if self.source.starts_with('/') {
            url.scheme() == "http"
                && super::seer2_virtual_http::is_virtual_host(url)
                && self.source == key
        } else {
            self.source == url[..end]
        }
    }

    pub fn expand(&self, url: &Url) -> Result<String> {
        if !group_reference().is_match(&self.target) {
            return Ok(self.target.clone());
        }
        let end = if self.match_query {
            url::Position::AfterQuery
        } else {
            url::Position::AfterPath
        };
        let matcher = self.matcher.as_ref().context("Missing matcher")?;
        let groups = matcher
            .captures(&url[..end])
            .or_else(|| matcher.captures(&url[url::Position::BeforePath..end]))
            .context("Missing match")?;
        let mut out = String::new();
        let mut from = 0;
        for cap in group_reference().captures_iter(&self.target) {
            let group = cap.get(0).context("Missing group reference")?;
            out.push_str(&self.target[from..group.start()]);
            let value = groups
                .get(cap[1].parse::<usize>()?)
                .map_or("", |s| s.as_str());
            if self.action == Action::File {
                let decoded = urlencoding::decode(value.split('?').next().unwrap_or_default())?;
                ensure!(
                    !decoded.contains([':', '\0'])
                        && !decoded.starts_with(['/', '\\'])
                        && !decoded
                            .split(['/', '\\'])
                            .any(|s| s == ".." || s.ends_with('.') || s.ends_with(' ')),
                    "Unsafe file capture"
                );
                out.push_str(&decoded.replace(['/', '\\'], std::path::MAIN_SEPARATOR_STR));
            } else {
                out.push_str(value);
            }
            ensure!(out.len() <= 65536, "Expanded target too long");
            from = group.end();
        }
        out.push_str(&self.target[from..]);
        if self.action == Action::Rewrite {
            ensure!(
                parse_address(&self.target)?.origin() == parse_address(&out)?.origin(),
                "Changed target origin"
            );
        }
        Ok(out)
    }
}

impl Config {
    fn normalize(&mut self) -> Result<()> {
        for rule in &mut self.rules {
            rule.normalize()?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct RuleStore {
    path: PathBuf,
    config: Arc<RwLock<Config>>,
    pub load_error: Option<String>,
}

impl RuleStore {
    pub fn open(path: PathBuf) -> Self {
        let loaded = (|| -> Result<Config> {
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
                Err(e) => return Err(e.into()),
            };
            let mut config: Config = serde_json::from_slice(&bytes)?;
            config.normalize()?;
            Ok(config)
        })();
        let load_error = loaded
            .as_ref()
            .err()
            .map(|e| format!("{} — {e}", path.display()));
        if let Some(message) = &load_error {
            tracing::warn!("Unable to read resource rules: {message}");
        }
        Self {
            path,
            config: Arc::new(RwLock::new(loaded.unwrap_or_default())),
            load_error,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn snapshot(&self) -> Config {
        self.config.read().expect("resource rules").clone()
    }

    pub fn save(&self, mut config: Config) -> Result<()> {
        ensure!(
            self.load_error.is_none(),
            "Repair the configuration file and restart before saving"
        );
        config.normalize()?;
        let folder = self.path.parent().context("Missing config directory")?;
        fs::create_dir_all(folder)?;
        let mut temp = tempfile::NamedTempFile::new_in(folder)?;
        serde_json::to_writer_pretty(&mut temp, &config)?;
        temp.flush()?;
        temp.persist(&self.path)?;
        *self.config.write().expect("resource rules") = config;
        Ok(())
    }

    pub fn find(&self, url: &Url, method: Method) -> Option<Rule> {
        let config = self.config.read().expect("resource rules");
        if !config.enabled {
            return None;
        }
        config
            .rules
            .iter()
            .find(|r| {
                r.enabled && (r.method == Method::Any || r.method == method) && r.matches(url)
            })
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_and_template_targets() -> Result<()> {
        let url = Url::parse("http://example.com/seer2/res/pet/516.swf?v=123")?;
        for src in [
            "http://example.com/",
            "/seer2/",
            "/seer2/(.*)",
            "regex:/seer2/(.*)",
        ] {
            let mut rule = Rule::new("", Action::Rewrite);
            rule.source = src.into();
            rule.target = "http://example.com/2".into();
            rule.normalize()?;
            assert!(rule.matches(&url));
            assert_eq!(rule.expand(&url)?, "http://example.com/2");
            if rule.mode == MatchMode::Regex {
                rule.target.push_str("/$1");
                rule.normalize()?;
                assert_eq!(
                    rule.expand(&url)?,
                    "http://example.com/2/res/pet/516.swf?v=123"
                );
                rule.match_query = false;
                assert_eq!(rule.expand(&url)?, "http://example.com/2/res/pet/516.swf");
            }
        }
        let mut multi = Rule::new("", Action::Rewrite);
        multi.source = r"regex:/seer2/res/([^/]+)/(\d+)\.swf".into();
        multi.target = "https://example.com/$2/$1.swf".into();
        multi.normalize()?;
        assert_eq!(multi.expand(&url)?, "https://example.com/516/pet.swf");
        multi.target = "https://example.com/$3".into();
        assert!(multi.normalize().is_err());
        multi.target = "https://$1.example.com/a".into();
        assert!(multi.normalize().is_err());
        Ok(())
    }
    #[test]
    fn pattern_modes_and_list_priority() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rules.json");
        fs::write(
            &path,
            r#"{"enabled":true,"rules":[{"enabled":true,"source":"/seer2/a.swf","match_query":false,"action":"rewrite","target":"/seer2/b.swf"}]}"#,
        )?;
        let store = RuleStore::open(path.clone());
        let mut config = store.snapshot();
        let url = Url::parse("http://seer2.client/seer2/a.swf?v=1")?;
        let mut pattern = Rule::new("A.SWF", Action::Rewrite);
        pattern.mode = MatchMode::Contains;
        pattern.target = "/seer2/c.swf".into();
        config.rules.insert(0, pattern.clone());
        store.save(config.clone())?;
        assert_eq!(
            store
                .find(&url, Method::Get)
                .context("contains match")?
                .target,
            "/seer2/c.swf"
        );
        config.rules[1].enabled = false;
        config.rules.push(Rule {
            mode: MatchMode::Wildcard,
            source: "/seer2/?.swf".into(),
            ..pattern
        });
        store.save(config.clone())?;
        assert_eq!(
            RuleStore::open(path)
                .find(&url, Method::Get)
                .context("reopened contains match")?
                .mode,
            MatchMode::Contains
        );
        config.rules.swap(0, 2);
        store.save(config.clone())?;
        assert_eq!(
            store
                .find(&url, Method::Get)
                .context("wildcard match")?
                .mode,
            MatchMode::Wildcard
        );
        assert!(store.find(&url.join("ab.swf")?, Method::Get).is_none());
        let rule = &mut config.rules[0];
        rule.mode = MatchMode::Regex;
        rule.match_query = true;
        rule.source = r"^http://seer2\.client/seer2/\w+\.swf\?v=\d+$".into();
        store.save(config.clone())?;
        assert_eq!(
            store.find(&url, Method::Get).context("regex match")?.mode,
            MatchMode::Regex
        );
        config.rules[0].source = "(".into();
        assert!(store.save(config).is_err());
        assert_eq!(
            store
                .find(&url, Method::Get)
                .context("preserved regex match")?
                .mode,
            MatchMode::Regex
        );
        Ok(())
    }
}
