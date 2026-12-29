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
        let mut fence = None;
        for line in body.lines() {
            let line = line.trim_start();
            if let Some(marker) = fence {
                if line.starts_with(marker) {
                    fence = None;
                }
                continue;
            }
            if line.starts_with("~~~") || line.starts_with("```") {
                fence = Some(&line[..3]);
                continue;
            }
            // Intentionally accept only simple single-line links. Skip images,
            // inline code, nested destinations and malformed URLs.
            for span in line.split('`').step_by(2) {
                let mut rest = span;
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
                    let Some((url, tail)) = right.split_once(')') else {
                        continue;
                    };
                    if url.contains(['(', '[', ']']) || url.chars().any(char::is_whitespace) {
                        continue;
                    }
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
