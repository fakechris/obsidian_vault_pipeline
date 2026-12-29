//! Bounded discovery hints from inline Markdown links to other saved URLs.
//! A link's display text is untrusted, never an assertion of equivalence.
use std::collections::BTreeMap;

use ovp_domain::crystal::source_identity::canonical_source_url;

use crate::model::{LinkTitle, SourceRow};

pub(crate) struct LinkTitles {
    targets: BTreeMap<String, Option<usize>>,
    pending: BTreeMap<usize, Vec<LinkTitle>>,
}

impl LinkTitles {
    pub fn new(rows: &[SourceRow]) -> Self {
        let mut targets = BTreeMap::new();
        for (i, row) in rows.iter().enumerate() {
            if let Some(key) = row.url.as_deref().and_then(canonical_source_url)
                && key.split('?').next().is_some_and(|s| s.contains('/'))
            {
                // Multiple captures of the same URL cannot be disambiguated here.
                targets
                    .entry(key)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(i));
            }
        }
        Self {
            targets,
            pending: BTreeMap::new(),
        }
    }

    pub fn observe(&mut self, from: usize, source_id: &str, body: &str) {
        let mut fence: Option<(char, usize)> = None;
        for line in body.lines() {
            let mut line = line.trim_start();
            if let Some((marker, width)) = fence {
                let tail = line.trim_start_matches(marker);
                if line.len() - tail.len() >= width && tail.trim().is_empty() {
                    fence = None;
                }
                continue;
            }
            if let Some(marker @ ('~' | '`')) = line.chars().next() {
                let width = line.len() - line.trim_start_matches(marker).len();
                if width >= 3 {
                    fence = Some((marker, width));
                    continue;
                }
            }
            // Only inspect single-line prose. Code spans close on a run of
            // exactly the opening length, even when they contain lone ticks.
            let mut code_width = 0;
            while !line.is_empty() {
                if line.starts_with('`') {
                    let tail = line.trim_start_matches('`');
                    let width = line.len() - tail.len();
                    if code_width == 0 {
                        code_width = width;
                    } else if code_width == width {
                        code_width = 0;
                    }
                    line = tail;
                    continue;
                }
                let (mut rest, tail) = line.split_at(line.find('`').unwrap_or(line.len()));
                line = tail;
                if code_width != 0 {
                    continue;
                }
                while let Some((left, right)) = rest.split_once("](") {
                    rest = right;
                    let Some((before, label)) = left.rsplit_once('[') else {
                        continue;
                    };
                    let label = label.trim();
                    if before.ends_with(['!', '\\'])
                        || label.len() > 384
                        || label
                            .chars()
                            .filter(|c| c.is_alphanumeric())
                            .take(6)
                            .count()
                            < 6
                        || label.contains(['[', ']'])
                        || label.contains("://")
                    {
                        continue;
                    }
                    // Stop at the first invalid character. A nested opener
                    // can start a new link, so leave it for the next iteration.
                    let Some(end) = right
                        .find(|c: char| matches!(c, '(' | ')' | '[' | ']') || c.is_whitespace())
                    else {
                        break;
                    };
                    let (url, suffix) = right.split_at(end);
                    let Some(tail) = suffix.strip_prefix(')') else {
                        continue;
                    };
                    rest = tail;
                    let Some(key) = canonical_source_url(url) else {
                        continue;
                    };
                    let Some(&Some(target)) = self.targets.get(&key) else {
                        continue;
                    };
                    if target == from {
                        continue;
                    }
                    let labels = self.pending.entry(target).or_default();
                    if labels.len() < 12 && !labels.iter().any(|t| t.label == label) {
                        labels.push(LinkTitle {
                            label: label.to_owned(),
                            from_source_id: source_id.to_owned(),
                        });
                    }
                }
            }
        }
    }

    pub fn attach(self, rows: &mut [SourceRow]) {
        for (i, titles) in self.pending {
            rows[i].link_titles = titles;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SourceStatus;

    #[test]
    fn code_and_broken_destinations_do_not_hide_real_links_or_create_aliases() {
        let mut rows = [SourceRow::blank("target", SourceStatus::Queued)];
        rows[0].url = Some("https://example.org/post".into());
        let mut links = LinkTitles::new(&rows);
        let body = "````md
```
[Short fence](https://example.org/post)
```` not a closer
[Invalid fence](https://example.org/post)
`````
Before ``literal ` [Code label](https://example.org/post)`` [Real label](https://example.org/post)
[Broken](bad [Another title](https://example.org/post)";
        links.observe(1, "ref", body);
        let malformed = "[abcdef](".repeat(40_000);
        links.observe(1, "ref", &malformed);
        links.observe(
            1,
            "ref",
            &format!("{malformed}[Last title](https://example.org/post)"),
        );
        links.attach(&mut rows);
        let labels: Vec<_> = rows[0]
            .link_titles
            .iter()
            .map(|t| t.label.as_str())
            .collect();
        assert_eq!(labels, ["Real label", "Another title", "Last title"]);
    }

    #[test]
    fn link_titles_require_a_unique_other_saved_destination() {
        let mut rows = ["post", "dup", "dup/", "", "ref"].map(|path| {
            let mut row = SourceRow::blank(path, SourceStatus::Queued);
            row.url = Some(format!("https://example.org/{path}"));
            row
        });
        let mut links = LinkTitles::new(&rows);
        links.observe(
            4,
            "ref",
            "![Ignore image](https://example.org/post)
~~~md
[Ignore code](https://example.org/post)
~~~
[Ambiguous](https://example.org/dup) [Home page](https://example.org/)
[Different post](https://example.org/post?v=1) [Self link](https://example.org/ref)
[Winter Atlas](https://www.example.org/post/?utm_source=news#part)
[Winter Atlas](https://example.org/post)",
        );
        links.attach(&mut rows);
        assert_eq!(
            rows[0].link_titles,
            [LinkTitle {
                label: "Winter Atlas".into(),
                from_source_id: "ref".into()
            }]
        );
        assert!(rows[1..].iter().all(|r| r.link_titles.is_empty()));
    }
}
