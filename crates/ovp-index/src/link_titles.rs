//! Bounded discovery hints from inline Markdown links to other saved URLs.
//! A link's display text is untrusted, never an assertion of equivalence.
use std::collections::BTreeMap;

use ovp_domain::crystal::source_identity::canonical_source_url;
use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};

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
        if !body.contains("](") {
            return;
        }
        // The parser handles code blocks, escapes and inline formatting.
        // Reject images (including links inside alt text) and partial labels.
        let mut image_depth = 0;
        let mut target = None;
        let mut label = String::new();
        for event in Parser::new(body) {
            match event {
                Event::Start(Tag::Image { .. }) => {
                    image_depth += 1;
                    target = None;
                }
                Event::End(TagEnd::Image) => image_depth -= 1,
                Event::Start(Tag::Link {
                    link_type: LinkType::Inline,
                    dest_url,
                    ..
                }) if image_depth == 0 => {
                    label.clear();
                    target = canonical_source_url(&dest_url)
                        .and_then(|key| self.targets.get(&key).copied().flatten())
                        .filter(|&i| i != from);
                }
                Event::Text(text) | Event::Code(text) if target.is_some() => {
                    if label.len() + text.len() > 384 {
                        target = None;
                    } else {
                        label.push_str(&text);
                    }
                }
                Event::SoftBreak | Event::HardBreak | Event::InlineHtml(_) => target = None,
                Event::End(TagEnd::Link) => {
                    let Some(i) = target.take() else { continue };
                    let label = label.trim();
                    if label.contains("://")
                        || label
                            .chars()
                            .filter(|c| c.is_alphanumeric())
                            .take(6)
                            .count()
                            < 6
                    {
                        continue;
                    }
                    let labels = self.pending.entry(i).or_default();
                    if labels.len() < 12 && !labels.iter().any(|t| t.label == label) {
                        labels.push(LinkTitle {
                            label: label.to_owned(),
                            from_source_id: source_id.to_owned(),
                        });
                    }
                }
                _ => {}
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
    fn only_rendered_links_in_prose_and_list_continuations_are_hints() {
        let mut rows = [SourceRow::blank("target", SourceStatus::Queued)];
        rows[0].url = Some("https://example.org/post".into());
        let mut links = LinkTitles::new(&rows);
        for line in [
            "Intro\n\n    [Indented code](https://example.org/post)",
            "- List item\n\n    [**List link**](https://example.org/post)",
            "Before ``literal [Unmatched run](https://example.org/post)",
            r"Escaped \`see [Escaped ticks](https://example.org/post)\`",
            r"Even \\`[Hidden link](https://example.org/post)`",
            r"Code `literal\` [Outside span](https://example.org/post)",
            "![image [Nested image text](https://example.org/post)](a.png)",
        ] {
            links.observe(1, "ref", line);
        }
        links.attach(&mut rows);
        let labels: Vec<_> = rows[0]
            .link_titles
            .iter()
            .map(|t| t.label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "List link",
                "Unmatched run",
                "Escaped ticks",
                "Outside span"
            ]
        );
    }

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
