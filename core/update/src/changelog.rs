//! `CHANGELOG.md`, compiled in, so the dashboard can say what an update
//! changed without asking GitHub.

use crate::version::{parse_version, Version};

const CHANGELOG: &str = include_str!("../../../CHANGELOG.md");

/// One `## [x.y.z] - date` section.
struct Section<'a> {
    version: Version,
    heading: &'a str,
    body: &'a str,
}

fn sections(log: &str) -> Vec<Section<'_>> {
    log.split("\n## [")
        .skip(1)
        .filter_map(|chunk| {
            let (heading, body) = chunk.split_once('\n')?;
            let (version, _) = heading.split_once(']')?;
            Some(Section {
                version: parse_version(version)?,
                heading: heading.trim_end(),
                body: body.trim(),
            })
        })
        .collect()
}

fn between(log: &str, from: Option<&str>, current: &str) -> Option<String> {
    let current = parse_version(current)?;
    // A downgrade or reinstall shows just the running version's notes.
    let from = from.and_then(parse_version).filter(|f| *f < current);
    let text = sections(log)
        .into_iter()
        .filter(|s| match &from {
            Some(from) => s.version > *from && s.version <= current,
            None => s.version == current,
        })
        .map(|s| format!("## {}\n\n{}", s.heading.replacen(']', "", 1), s.body))
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.is_empty()).then_some(text)
}

/// The notes for every release after `from` up to `current` (only `current`'s
/// without `from`), newest first, as markdown.
pub fn whats_new(from: Option<&str>, current: &str) -> Option<String> {
    between(&CHANGELOG.replace("\r\n", "\n"), from, current)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "# Changelog\n\nIntro.\n\n## [1.2.0] - 2027-03-01\n\n- c\n\n## [1.1.0] - 2027-02-01\n\n- b\n\n## [1.0.0] - 2027-01-01\n\n- a\n";

    #[test]
    fn lists_every_release_since_the_old_one() {
        assert_eq!(
            between(LOG, Some("v1.0.0"), "1.2.0").unwrap(),
            "## 1.2.0 - 2027-03-01\n\n- c\n\n## 1.1.0 - 2027-02-01\n\n- b"
        );
        assert_eq!(
            between(LOG, None, "v1.1.0").unwrap(),
            "## 1.1.0 - 2027-02-01\n\n- b"
        );
        // A downgrade shows the running version only.
        assert_eq!(
            between(LOG, Some("1.2.0"), "1.0.0").unwrap(),
            "## 1.0.0 - 2027-01-01\n\n- a"
        );
        assert_eq!(between(LOG, None, "0.1.0"), None);
    }

    #[test]
    fn the_shipped_changelog_parses() {
        assert!(whats_new(Some("1.0.0"), "1.0.2").is_some());
    }
}
