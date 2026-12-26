//! The miner emits Markdown for the task directory. Show its goal first and use only the
//! generated evidence footer for counts, never similarly named lines in the user's prompt.

pub(super) struct Preview<'a> {
    pub goal: std::borrow::Cow<'a, str>,
    pub details: &'a str,
    pub messages: Option<u64>,
    pub failed: Option<u64>,
}

impl<'a> Preview<'a> {
    pub fn parse(src: &'a str) -> Self {
        let structured = src
            .strip_prefix("# ")
            .and_then(|s| s.split_once("\n\n## Goal\n\n"));
        let (body, evidence) = structured
            .and_then(|(_, s)| s.rsplit_once("\n\n## Session evidence\n\n"))
            .filter(|(_, footer)| footer.starts_with("- User prompts: "))
            .unwrap_or((src, ""));
        let count = |prefix: &str| {
            evidence
                .lines()
                .take(5)
                .find_map(|line| line.strip_prefix(prefix)?.parse().ok())
        };
        let end = if evidence.is_empty() {
            body.len()
        } else {
            [
                "\n\n## Follow-up requests\n\n",
                "\n\n## Acceptance criteria\n\n",
            ]
            .iter()
            .filter_map(|heading| body.rfind(heading))
            .min()
            .unwrap_or(body.len())
        };
        let limit = body[..end].char_indices().nth(520).map_or(end, |(i, _)| {
            body[..i]
                .rfind(char::is_whitespace)
                .filter(|&at| at > i / 2)
                .unwrap_or(i)
        });
        Self {
            goal: if limit < end {
                format!("{}…", body[..limit].trim().trim_end_matches(['.', '…'])).into()
            } else {
                body[..end].trim().into()
            },
            details: body.trim(),
            messages: count("- User prompts: "),
            failed: count("- Failed tool calls: "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_the_goal_from_the_miners_scaffolding() {
        let p = Preview::parse(
            "# Fix\n\n## Goal\n\nRepair `foo`.\n\n## Follow-up requests\n\n- Test it\n\n## Acceptance criteria\n\n- [ ] OK\n\n## Session evidence\n\n- User prompts: 12\n- Corrections: 1\n- Failed tool calls: 2\n- Retried after failure: 3\n- Tool calls: 47\n  - `bash`: 41\n",
        );
        assert_eq!(p.goal, "Repair `foo`.");
        assert!(p.details.contains("Test it"));
        assert!(!p.details.contains("Session evidence"));
        assert_eq!((p.messages, p.failed), (Some(12), Some(2)));
    }

    #[test]
    fn plain_prompts_are_not_evidence() {
        let src = format!("- User prompts: 7\n{}", "水".repeat(600));
        let p = Preview::parse(&src);
        assert_eq!(p.messages, None);
        assert_eq!(p.goal.chars().count(), 521);
        assert!(p.goal.ends_with('…'));
        assert_eq!(p.details, src);
    }
}
