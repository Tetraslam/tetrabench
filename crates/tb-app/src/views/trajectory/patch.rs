use super::*;

/// A git file header also covers renames and binary files without a hunk.
fn files(patch: &str) -> Vec<(&str, &str)> {
    let git = patch.starts_with("diff --git ") || patch.contains("\ndiff --git ");
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ")
            || (!git
                && line.starts_with("--- ")
                && patch[offset + line.len()..].starts_with("+++ "))
        {
            starts.push(offset);
        }
        offset += line.len();
    }
    if starts.is_empty() {
        return vec![("Workspace", patch)];
    }
    starts.push(patch.len());
    starts
        .windows(2)
        .enumerate()
        .map(|(i, range)| {
            let section = &patch[range[0]..range[1]];
            let header = section.lines().next().unwrap_or_default();
            let mut name = header.split_once(" b/").map_or(header, |(_, name)| name);
            for line in section.lines().take_while(|l| !l.starts_with("@@")) {
                if let Some(path) = line
                    .strip_prefix("+++ ")
                    .or_else(|| line.strip_prefix("--- "))
                {
                    let path = path.split('\t').next().unwrap_or_default();
                    if path != "/dev/null" {
                        name = path
                            .strip_prefix("a/")
                            .or_else(|| path.strip_prefix("b/"))
                            .unwrap_or(path);
                    }
                }
            }
            (name, if i == 0 { &patch[..range[1]] } else { section })
        })
        .collect()
}

fn binary(src: &str) -> bool {
    src.lines()
        .take_while(|line| !line.starts_with("@@"))
        .any(|line| line == "GIT binary patch" || line.starts_with("Binary files "))
}

fn generated(name: &str, src: &str) -> bool {
    name.ends_with(".pyc") || name.split('/').any(|part| part == "__pycache__") || binary(src)
}

pub(super) fn view(p: Paint, trial: &Trial, expanded: bool) -> El {
    if trial.diff.trim().is_empty() {
        return quiet_line(p, "no workspace diff recorded", false);
    }
    let (binaries, files): (Vec<_>, Vec<_>) = files(&trial.diff)
        .into_iter()
        .partition(|(name, src)| generated(name, src));
    let mut list = col().w_full();
    let mut body = col().key("workspace-diff").w_full().gap(14.0);
    let mut remaining = MAX_LINES;
    for (i, &(name, src)) in files.iter().enumerate() {
        if remaining == 0 {
            body = body.child(ui::word(
                p,
                "Preview limit reached · see diff.patch",
                p.muted(),
            ));
            break;
        }
        let (added, removed) = ui::diff_stat(src);
        let key = format!("file-{i}");
        let target = key.clone();
        list = list.child(
            ui::tactile(
                row()
                    .key(format!("jump-file-{i}"))
                    .role("button")
                    .label(format!("Show {name}"))
                    .w_full()
                    .min_h(26.0)
                    .gap(12.0)
                    .center_y(),
                p,
            )
            .on_press(move |s: &mut App, tx: &mut Tx| {
                if let Some((_, t)) = current(s) {
                    tx.scroll_into_view_in(scroll_key(t, Tab::Diff), target.clone());
                }
            })
            .child(
                text(name.to_owned())
                    .font(ui::fig(p, 12.5))
                    .color(p.text())
                    .wrap()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
            )
            .child(ui::word(p, &format!("+{added}"), p.text()))
            .child(ui::word(p, &format!("−{removed}"), p.muted())),
        );
        body = body
            .child(
                text(name.to_owned())
                    .key(key)
                    .font(ui::fig_strong(p, 12.5))
                    .color(p.text())
                    .wrap()
                    .w_full(),
            )
            .child(block(p, &format!("patch-{i}"), src, remaining));
        remaining = remaining.saturating_sub(src.lines().count());
    }
    let count = files.len() + binaries.len();
    let mut label = format!("{count} file{}", if count == 1 { "" } else { "s" });
    if !binaries.is_empty() {
        label.push_str(&format!(" · {} generated or binary", binaries.len()));
        list = list.child(
            ui::tactile(
                row()
                    .key("jump-binary")
                    .role("button")
                    .label("Jump to generated and binary files")
                    .h(26.0)
                    .center_y(),
                p,
            )
            .child(ui::word(p, "Generated and binary files ↓", p.muted()))
            .on_press(|s: &mut App, tx: &mut Tx| {
                if let Some((_, t)) = current(s) {
                    tx.scroll_into_view_in(scroll_key(t, Tab::Diff), "binary-files");
                }
            }),
        );
        let action = if expanded { "Hide" } else { "Show" };
        let title = format!("{action} generated and binary files ({})", binaries.len());
        body = body.child(ui::hrule(p)).child(
            ui::tactile(
                row()
                    .key("binary-files")
                    .role("button")
                    .label(title.clone())
                    .w_full()
                    .h(32.0)
                    .center_y(),
                p,
            )
            .child(ui::word(p, &title, p.text()))
            .on_press(toggle),
        );
        if expanded {
            for (name, src) in binaries {
                body = body
                    .child(
                        text(name.to_owned())
                            .font(ui::fig_strong(p, 12.5))
                            .color(p.text())
                            .wrap()
                            .w_full(),
                    )
                    .child(ui::well(
                        p,
                        col().w_full().px(10.0).py(6.0).child(
                            text(src.to_owned())
                                .font(ui::fig(p, 12.0))
                                .color(p.muted())
                                .wrap()
                                .w_full()
                                .selectable(true),
                        ),
                    ));
            }
        }
    }
    page(
        p,
        trial,
        Tab::Diff,
        col()
            .child(ui::section(
                p,
                "file-list",
                "Changes",
                Some(ui::word(p, &label, p.muted())),
                list,
            ))
            .child(body),
    )
}

pub(super) fn block(p: Paint, key: &str, patch: &str, limit: usize) -> El {
    let mut content = col().key(key.to_owned()).w_full().py(6.0);
    let mut lines = patch.lines();
    for line in lines.by_ref().take(limit) {
        if line.starts_with("diff --git ") || line.starts_with("index ") {
            continue;
        }
        if line == "GIT binary patch" {
            content = content.child(ui::word(p, "Binary patch", p.muted()));
            break;
        }
        let (ink, change) = match line.as_bytes().first() {
            Some(b'+') if !line.starts_with("+++ ") => (p.text(), true),
            Some(b'-') if !line.starts_with("--- ") => (p.muted(), true),
            Some(b'@') => (p.text(), false),
            Some(b' ') => (p.text(), false),
            _ => (p.muted(), false),
        };
        let mut r = row().w_full().min_h(LOG_ROW).px(10.0);
        if change {
            r = r.fill(ink.alpha(0.09));
        }
        content = content.child(
            r.child(
                text(line.to_owned())
                    .font(ui::fig(p, 12.0))
                    .color(ink)
                    .wrap()
                    .w_full()
                    .selectable(true),
            ),
        );
    }
    let omitted = lines.count();
    if omitted > 0 {
        content = content.child(ui::word(p, &ui::more_lines(omitted), p.muted()));
    }
    ui::well(p, content)
}

pub(super) fn toggle(s: &mut App, tx: &mut Tx) {
    s.traj.show_generated = !s.traj.show_generated;
    tx.instant();
}
pub(super) fn jump(s: &mut App, forward: bool, tx: &mut Tx) {
    let Some((_, t)) = current(s) else { return };
    let parts = files(&t.diff);
    let count = parts
        .iter()
        .filter(|(name, src)| !generated(name, src))
        .count();
    let last = count.saturating_sub(usize::from(count == parts.len()));
    let i = match (s.traj.diff_file, forward) {
        (None, true) => 0,
        (None, false) => last,
        (Some(i), true) => (i + 1).min(last),
        (Some(i), false) => i.saturating_sub(1),
    };
    tx.scroll_into_view_in(
        scroll_key(t, Tab::Diff),
        if i == count {
            "binary-files".into()
        } else {
            format!("file-{i}")
        },
    );
    s.traj.diff_file = Some(i);
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_headers_are_not_hunk_contents() {
        assert!(generated("a/__pycache__/foo", "text"));
        assert!(generated("test.pyc", "text"));
        assert!(binary(
            "diff --git a/a b/a\nGIT binary patch\nliteral 127\n"
        ));
        assert!(binary("Binary files /dev/null and b/a differ"));
        assert!(!binary("@@ -0,0 +1 @@\n+GIT binary patch"));
    }

    #[test]
    fn patch_index_preserves_the_source_and_names_deleted_files() {
        let src = "diff --git a/new file b/new file\n--- /dev/null\n+++ b/new file\n@@ x\n+ok\ndiff --git a/gone b/gone\n--- a/gone\n+++ /dev/null\n@@ x\n-old";
        let indexed = files(src);
        assert_eq!(
            indexed.iter().map(|f| f.0).collect::<Vec<_>>(),
            ["new file", "gone"]
        );
        assert_eq!(indexed.iter().map(|f| f.1).collect::<String>(), src);
        assert_eq!(files("--- a/foo\n+++ b/foo\n@@ x\n+ok")[0].0, "foo");
    }
}
