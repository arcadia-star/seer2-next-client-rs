//! Fiddler Classic AutoResponder XML. Only file and URL actions are executable.
use crate::resource_rules::{
    Action, Config, MatchMode, Method, Rule, group_reference, strip_prefix,
};
use anyhow::{Context, Result, bail, ensure};
use std::io::{Read, Write};
use std::path::Path;

pub struct Import {
    pub config: Config,
    pub skipped: Vec<String>,
}

fn enabled(node: roxmltree::Node<'_, '_>) -> bool {
    node.attribute("Enabled")
        .is_none_or(|x| x.eq_ignore_ascii_case("true") || x == "1")
}

fn classic_regex(expr: &str, target: &str) -> Result<String> {
    // Fiddler commonly emits (?insx). .NET 'n' disables unnamed captures.
    if let Some((flags, rest)) = expr.strip_prefix("(?").and_then(|s| s.split_once(')'))
        && flags.chars().all(|c| "imsnx".contains(c))
        && flags.contains('n')
    {
        ensure!(
            !group_reference().is_match(target),
            "ExplicitCapture with numbered groups"
        );
        let flags = flags.replace('n', "");
        return Ok(if flags.is_empty() {
            rest.to_owned()
        } else {
            format!("(?{flags}){rest}")
        });
    }
    Ok(expr.to_owned())
}

fn parse_rule(node: roxmltree::Node<'_, '_>) -> Result<Rule> {
    ensure!(
        node.attribute("Latency").is_none_or(|v| v == "0")
            && node.attribute("MaxMatchCount").is_none_or(|v| v == "0"),
        "Latency or match limit"
    );
    let raw = node.attribute("Match").context("Missing Match")?.trim();
    let target = node.attribute("Action").context("Missing Action")?.trim();
    ensure!(
        !raw.starts_with('{')
            && !target.starts_with(['*', '['])
            && node.attribute("Headers").is_none()
            && node.attribute("Body").is_none(),
        "Unsupported action or embedded response"
    );
    // Round-trip query handling and path shortcuts only if the public fields
    // still describe precisely the same rule. Edited FARX fields always win.
    if let Some(value) = node.attribute("ClientRule")
        && let Ok(mut r) = serde_json::from_str::<Rule>(value)
        && r.normalize().is_ok()
        && fields(&r) == (raw.to_owned(), target.to_owned())
    {
        r.enabled = enabled(node);
        return Ok(r);
    }
    let action = if strip_prefix(target, "http://").is_some()
        || strip_prefix(target, "https://").is_some()
    {
        Action::Rewrite
    } else if Path::new(target).is_absolute() {
        Action::File
    } else {
        bail!("Expected a URL or absolute file path")
    };
    let mut r = Rule::new("", action);
    r.enabled = enabled(node);
    r.target = target.to_owned();
    r.method = Method::Any;
    let mut expr = raw;
    if let Some(rest) = strip_prefix(raw, "METHOD:") {
        let (method, rest) = rest
            .split_once(char::is_whitespace)
            .context("Missing URL condition")?;
        r.method = match method.to_ascii_uppercase().as_str() {
            "GET" => Method::Get,
            "POST" => Method::Post,
            _ => bail!("Unsupported method {method}"),
        };
        expr = rest.trim();
    }
    ensure!(
        ![
            "not:",
            "urlwithbody:",
            "header:",
            "flag:",
            "body:",
            "method:"
        ]
        .iter()
        .any(|p| strip_prefix(expr, p).is_some()),
        "Unsupported condition"
    );
    if let Some(re) = strip_prefix(expr, "regex:") {
        r.mode = MatchMode::Regex;
        r.source = classic_regex(re, target)?;
    } else {
        r.source = expr.to_owned();
        if expr != "*" && strip_prefix(expr, "exact:").is_none() {
            r.mode = MatchMode::Contains;
        }
    }
    r.normalize()?;
    Ok(r)
}

pub fn load(path: &Path) -> Result<Import> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 8 * 1024 * 1024, "FARX exceeds 8 MiB");
    let xml = if bytes.starts_with(&[255, 254]) || bytes.starts_with(&[254, 255]) {
        ensure!(bytes.len() % 2 == 0, "Incomplete UTF-16");
        let decode = if bytes[0] == 255 {
            u16::from_le_bytes
        } else {
            u16::from_be_bytes
        };
        String::from_utf16(
            &bytes[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| decode(b))
                .collect::<Vec<_>>(),
        )?
    } else {
        String::from_utf8(bytes)?
    };
    parse(xml.trim_start_matches('\u{feff}'))
}

fn parse(xml: &str) -> Result<Import> {
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 50000,
        },
    )?;
    let root = doc.root_element();
    ensure!(
        root.has_tag_name("AutoResponder"),
        "Expected Fiddler Classic AutoResponder"
    );
    let state = root
        .children()
        .find(|n| n.has_tag_name("State"))
        .context("Missing State")?;
    let mut result = Import {
        config: Config {
            enabled: enabled(state),
            rules: vec![],
        },
        skipped: vec![],
    };
    for (i, node) in root
        .descendants()
        .filter(|n| n.has_tag_name("ResponseRule"))
        .enumerate()
    {
        ensure!(i < 2048, "FARX exceeds 2048 rules");
        match parse_rule(node) {
            Ok(rule) => result.config.rules.push(rule),
            Err(e) => result.skipped.push(format!(
                "#{}  {}  —  {}",
                i + 1,
                node.attribute("Match")
                    .unwrap_or("")
                    .chars()
                    .take(80)
                    .collect::<String>(),
                e.to_string().chars().take(180).collect::<String>()
            )),
        }
    }
    Ok(result)
}

fn fields(rule: &Rule) -> (String, String) {
    let method = match rule.method {
        Method::Get => "METHOD:GET ",
        Method::Post => "METHOD:POST ",
        Method::Any => "",
    };
    let target = if rule.action == Action::Rewrite && rule.target.starts_with("/seer2/") {
        format!("http://seer2.client{}", rule.target)
    } else {
        rule.target.clone()
    };
    let src = &rule.source;
    let query = if rule.match_query { "" } else { r"(?:\?.*)?" };
    let match_text = match rule.mode {
        MatchMode::Exact => {
            if src.starts_with('/') {
                format!(
                    r"regex:^http://(?:seer2\.client|localhost|127(?:\.\d+){{3}}|\[::1\])(?::\d+)?{}{query}$",
                    regex::escape(src)
                )
            } else if rule.match_query {
                format!("EXACT:{src}")
            } else {
                format!("regex:^{}{query}$", regex::escape(src))
            }
        }
        MatchMode::Contains if rule.match_query => src.clone(),
        MatchMode::Contains => format!(r"regex:(?i)^[^?]*{}[^?]*{query}$", regex::escape(src)),
        MatchMode::Wildcard => {
            let many = if rule.match_query { ".*" } else { "[^?]*" };
            let one = if rule.match_query { "." } else { "[^?]" };
            let glob = regex::escape(src).replace(r"\*", many).replace(r"\?", one);
            let host = if src.starts_with('/') {
                r"https?://[^/]+"
            } else {
                ""
            };
            format!("regex:(?i)^{host}{glob}{query}$")
        }
        MatchMode::Regex => {
            // Classic substitutes within the full URL. Consume the origin for
            // path rules so it cannot be prepended to the replacement.
            let path = src.strip_prefix('^').unwrap_or(src);
            let include_query = rule.match_query && rule.action != Action::File;
            let rest = if include_query { "" } else { r"(?:\?.*)?" };
            let expr = if path.starts_with('/') {
                let path = path.strip_suffix('$').unwrap_or(path);
                let path = if !include_query && path.ends_with("(.*)") {
                    format!("{}([^?]*)", &path[..path.len() - 4])
                } else {
                    path.to_owned()
                };
                let tail = if src.ends_with('$') { "" } else { ".*" };
                format!("^https?://[^/]+(?:{path}){tail}{rest}$")
            } else {
                src.clone()
            };
            format!("regex:{expr}")
        }
        MatchMode::Auto => unreachable!("normalized before export"),
    };
    (format!("{method}{match_text}"), target)
}

fn escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\n', "&#10;")
        .replace('\r', "&#13;")
        .replace('\t', "&#9;")
}

fn encode(config: &Config) -> Result<String> {
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<AutoResponder LastSave=\"{}\" FiddlerVersion=\"5.0.0.0\">\r\n  <State Enabled=\"{}\" Fallthrough=\"true\" UseLatency=\"false\">\r\n",
        chrono::Utc::now().to_rfc3339(),
        config.enabled
    );
    for rule in &config.rules {
        let (expr, action) = fields(rule);
        out.push_str(&format!(
            "    <ResponseRule Match=\"{}\" Action=\"{}\" Enabled=\"{}\" ClientRule=\"{}\" />\r\n",
            escape(&expr),
            escape(&action),
            rule.enabled,
            escape(&serde_json::to_string(rule)?)
        ));
    }
    out.push_str("  </State>\r\n</AutoResponder>\r\n");
    Ok(out)
}

pub fn save(path: &Path, config: &Config) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("Missing directory")?)?;
    file.write_all(encode(config)?.as_bytes())?;
    file.flush()?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;
    #[test]
    fn classic_import_export_roundtrip() -> Result<()> {
        let xml = r#"<AutoResponder><State Enabled="false" Fallthrough="true" UseLatency="false">
            <ResponseRule Match="METHOD:GET regex:/seer2/(.*)" Action="http://example.com/2/$1" Enabled="true"/>
            <ResponseRule Match="EXACT:https://test.example/a?x=1&amp;y=2" Action="https://example.com/?a=1&amp;b=2" Enabled="false"/>
            <ResponseRule Match="regex:(?insx)^http://example\.com/.*" Action="https://test.example/" Enabled="true"/>
            <ResponseRule Match="/seer2/" Action="*drop" Enabled="true"/>
            <ResponseRule Match="regex:(?=abc)" Action="http://example.com/2" Enabled="true"/>
            <ResponseRule Match="METHOD:POST /test/" Action="http://example.com/2" Enabled="true"/>
            <ResponseRule Match="*" Action="http://example.com/2" Latency="250"/>
        </State></AutoResponder>"#;
        let import = parse(xml)?;
        assert_eq!(import.skipped.len(), 3, "{:?}", import.skipped);
        let mut config = import.config;
        assert_eq!(config.rules.len(), 4);
        assert!(!config.enabled && !config.rules[1].enabled);
        assert_eq!(config.rules[3].method, Method::Post);
        assert!(config.rules[2].matches(&Url::parse("http://example.com/a")?));
        let url = Url::parse("http://seer2.client/seer2/a.swf?v=1")?;
        assert_eq!(
            config.rules[0].expand(&url)?,
            "http://example.com/2/a.swf?v=1"
        );
        let dir = tempfile::tempdir()?;
        let mut file = Rule::new("", Action::File);
        file.source = "/seer2/(.*)".into();
        file.target = dir.path().join("$1").display().to_string();
        file.normalize()?;
        config.rules.push(file);
        let mut glob = Rule::new("", Action::Rewrite);
        glob.mode = MatchMode::Wildcard;
        glob.source = "/seer2/*.swf".into();
        glob.match_query = false;
        glob.target = "/seer2/res/other.swf".into();
        glob.normalize()?;
        config.rules.push(glob);
        let path = dir.path().join("rules.farx");
        save(&path, &config)?;
        let check = load(&path)?;
        assert!(check.skipped.is_empty(), "{:?}", check.skipped);
        assert_eq!(
            serde_json::to_string(&config)?,
            serde_json::to_string(&check.config)?
        );
        let data = std::fs::read_to_string(path)?;
        let stripped = regex::Regex::new(r#" ClientRule="[^"]*""#)?.replace_all(&data, "");
        let plain = parse(&stripped)?;
        assert!(plain.skipped.is_empty(), "{:?}", plain.skipped);
        assert!(plain.config.rules[5].matches(&url));
        assert_eq!(
            plain.config.rules[0].expand(&url)?,
            "http://example.com/2/a.swf?v=1"
        );
        assert!(plain.config.rules[4].expand(&url)?.ends_with("a.swf"));
        assert!(parse("<!DOCTYPE a SYSTEM 'file:///example'><AutoResponder/>").is_err());
        Ok(())
    }
}
