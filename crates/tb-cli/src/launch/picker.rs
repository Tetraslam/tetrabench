use super::{
    RunArgs,
    terminal::{Key, Terminal, key},
};
use crate::Context;
use anyhow::{Result, ensure};
use std::{collections::BTreeSet, fs, time::Duration};
use tb_core::{DiscoverOptions, RunRecord, discover_suites, discover_tasks_lenient};
use tb_tui::launch::{FIELDS, Field, RunForm, command};

impl RunArgs {
    pub(crate) fn missing_targets(&self) -> bool {
        self.targets.is_empty() && self.tag.is_empty()
    }
    pub(crate) fn picker_mode(
        &self,
        explicit: bool,
        json: bool,
        input: bool,
        output: bool,
    ) -> Result<bool> {
        if explicit {
            ensure!(
                input && output,
                "--interactive requires a TTY on both stdin and stdout"
            );
            ensure!(!json, "--interactive cannot be combined with --json");
            ensure!(
                self.matrix.is_none() && self.model.len() <= 1,
                "use non-interactive targets for matrix runs"
            );
            return Ok(true);
        }
        if !self.missing_targets() {
            return Ok(false);
        }
        ensure!(
            input && output && !json && self.matrix.is_none(),
            "tb run requires a target or --tag (example: tb run @all --oracle)"
        );
        ensure!(
            self.model.len() <= 1,
            "specify a target for multiple models"
        );
        Ok(true)
    }
    pub(crate) async fn pick(&mut self, ctx: &Context) -> Result<bool> {
        let mut options = DiscoverOptions::from_config(&ctx.config, None);
        options.tags.clone_from(&self.tag);
        let items = if self.targets.is_empty() {
            catalog(&options)?
        } else {
            vec![]
        };
        let mut form = RunForm::new(&ctx.config.defaults, recent(ctx).await);
        if self.oracle {
            form.set(Field::Harness, "oracle");
        } else if let Some(a) = &self.agent {
            form.set(Field::Harness, a);
        }
        if let Some(m) = self.model.first() {
            form.set(Field::Model, m);
        }
        if let Some(e) = &self.engine {
            form.set(Field::Engine, e);
        }
        if let Some(k) = self.attempts {
            form.set(Field::Attempts, &k.to_string());
        }
        if !self.mods.is_empty() {
            form.set(Field::Mod, &self.mods.join("+"));
        }
        let mut tty = Terminal::open()?;
        if self.targets.is_empty() {
            let Some(mut targets) = choose(&mut tty, &items)? else {
                return Ok(false);
            };
            // A positional target changes --tag from a filter into a run label.
            if !self.tag.is_empty() {
                targets.retain(|t| t != "@all");
                targets.extend(self.tag.iter().map(|tag| format!("tag:{tag}")));
            }
            self.targets = targets;
        }
        let extra = self.extra_flags(ctx);
        let mut row = 0;
        let mut edit: Option<String> = None;
        loop {
            let field = FIELDS[row];
            let spec = form.spec(&self.targets);
            let preview = command(&spec, &extra);
            let mut lines = vec![format!(
                "  2/2  Configure run   {}",
                self.targets.join("  ")
            )];
            for f in FIELDS {
                let value = if f == field
                    && let Some(text) = &edit
                {
                    format!("{text}▏")
                } else {
                    form.value(f).into()
                };
                lines.push(format!("  {:<12} {value}", f.label()));
            }
            lines.push(
                if edit.is_some() {
                    "  Enter save   Esc cancel"
                } else {
                    "  ↑↓ field   ←→ change   e edit model/mod   Enter launch   Esc cancel"
                }
                .into(),
            );
            let width = crate::terminal_size().0.saturating_sub(3).max(1);
            let safe = crate::credentials().text(&preview);
            for chunk in safe.chars().collect::<Vec<_>>().chunks(width) {
                lines.push(format!("  {}", chunk.iter().collect::<String>()));
            }
            tty.draw(&lines, row + 1)?;
            let k = key()?;
            if k == Key::Cancel {
                return Ok(false);
            }
            if let Some(text) = &mut edit {
                match k {
                    Key::Enter => {
                        let value = text.trim();
                        ensure!(
                            !value.starts_with('-')
                                && !crate::credentials().contains(value.as_bytes()),
                            "invalid value or literal credentials"
                        );
                        if !value.is_empty() {
                            form.set(field, value);
                        }
                        edit = None;
                    }
                    Key::Char(c) => text.push(c),
                    Key::Backspace => {
                        text.pop();
                    }
                    _ => {}
                }
                continue;
            }
            match k {
                Key::Up => row = (row + FIELDS.len() - 1) % FIELDS.len(),
                Key::Down => row = (row + 1) % FIELDS.len(),
                Key::Right | Key::Char(' ') => form.cycle(field, 1),
                Key::Left => form.cycle(field, -1),
                Key::Char(c)
                    if matches!(field, Field::Model | Field::Mod) && form.editable(field) =>
                {
                    edit = Some(if c == 'e' {
                        String::new()
                    } else {
                        c.to_string()
                    })
                }
                Key::Enter => {
                    drop(tty);
                    ensure!(
                        !preview.contains(char::is_control)
                            && !crate::credentials().contains(preview.as_bytes()),
                        "invalid run arguments or literal credentials"
                    );
                    self.oracle = spec.harnesses == ["oracle"];
                    self.agent = (!self.oracle).then(|| spec.harnesses[0].clone());
                    self.model = spec.models;
                    self.engine = Some(spec.engine);
                    self.attempts = Some(spec.k);
                    self.mods = spec.mods;
                    println!("{preview}");
                    return Ok(true);
                }
                _ => {}
            }
        }
    }
    fn extra_flags(&self, ctx: &Context) -> Vec<String> {
        let mut args = Vec::new();
        for (flag, enabled) in [
            ("--offline", ctx.offline),
            ("--detach", self.detach),
            ("--notify", self.notify),
            (
                "--mod-strip-missing-secrets",
                self.mod_strip_missing_secrets,
            ),
        ] {
            if enabled {
                args.push(flag.into());
            }
        }
        for (flag, value) in [
            ("-j", self.concurrency.map(|n| n.to_string())),
            ("--budget", self.budget.map(|n| n.to_string())),
            ("--timeout", self.timeout.map(|n| n.to_string())),
            ("--name", self.name.clone()),
            (
                "--runs-dir",
                (ctx.runs_dir != ctx.config.runs_dir()).then(|| ctx.runs_dir.display().to_string()),
            ),
            (
                "--daemon",
                (ctx.url != format!("http://{}", ctx.config.daemon.bind)).then(|| ctx.url.clone()),
            ),
        ] {
            if let Some(v) = value {
                args.extend([flag.into(), v]);
            }
        }
        for (flag, values) in [
            ("--mod-enable", &self.mod_enable),
            ("--mod-disable", &self.mod_disable),
            ("--mod-set", &self.mod_set),
            ("--tag", &self.tag),
        ] {
            for v in values {
                args.extend([flag.into(), v.clone()]);
            }
        }
        args
    }
}

// Read only a bounded tail of run metadata, never trajectories or trials.
async fn recent(ctx: &Context) -> Vec<String> {
    let mut entries: Vec<_> = fs::read_dir(&ctx.runs_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join("run.json"))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    entries.sort_unstable_by(|a, b| b.cmp(a));
    let mut models: Vec<_> = entries
        .into_iter()
        .take(20)
        .filter_map(|(_, path)| tb_core::read_json::<RunRecord>(&path).ok())
        .flat_map(|r| r.spec.models)
        .collect();
    if models.is_empty() {
        let remote = async {
            let daemon = ctx.daemon().await?;
            let runs = daemon.get("/api/runs?limit=5").await.ok()?;
            for run in runs.as_array()? {
                let id = urlencoding::encode(run["run_id"].as_str()?);
                if let Ok(detail) = daemon.get(&format!("/api/runs/{id}")).await
                    && let Some(values) = detail["run"]["spec"]["models"].as_array()
                {
                    models.extend(values.iter().filter_map(|v| v.as_str().map(str::to_owned)));
                }
            }
            Some(())
        };
        let _ = tokio::time::timeout(Duration::from_millis(150), remote).await;
    }
    models
}

struct Item {
    target: String,
    label: String,
}
fn catalog(opts: &DiscoverOptions) -> Result<Vec<Item>> {
    let found = discover_tasks_lenient::<&str>(&[], opts)?;
    ensure!(
        !found.tasks.is_empty(),
        "no matching tasks; check paths.task_dirs or run tb task ls"
    );
    let suites = discover_suites(opts)?;
    let mut items = vec![Item {
        target: "@all".into(),
        label: format!("@all  ({} tasks)", found.tasks.len()),
    }];
    for suite in &suites {
        let target = format!("@{}", suite.name);
        let n = if suite.path.join(tb_core::SUITE_FILE).exists() {
            discover_tasks_lenient(&[&target], opts)?.tasks.len()
        } else {
            found
                .tasks
                .iter()
                .filter(|t| t.path.starts_with(&suite.path))
                .count()
        };
        if n > 0 {
            items.push(Item {
                label: format!("{target}  ({n} tasks)"),
                target,
            });
        }
    }
    let mut tasks: Vec<_> = found
        .tasks
        .iter()
        .map(|task| Item {
            target: task.id.clone(),
            label: format!(
                "{}/{}  {}  {}",
                crate::task::suite_name(task, &suites),
                task.id,
                task.difficulty.as_deref().unwrap_or("-"),
                task.tags.join(", ")
            ),
        })
        .collect();
    tasks.sort_by(|a, b| a.label.cmp(&b.label));
    items.extend(tasks);
    Ok(items)
}
fn fuzzy(label: &str, query: &str) -> bool {
    let mut chars = label.chars().flat_map(char::to_lowercase);
    query
        .chars()
        .flat_map(char::to_lowercase)
        .all(|q| chars.any(|c| c == q))
}
#[derive(Default)]
struct Selection {
    query: String,
    row: usize,
    marked: BTreeSet<usize>,
}
impl Selection {
    fn apply(&mut self, k: Key, visible: &[usize]) -> Option<Vec<usize>> {
        let n = visible.len().max(1);
        match k {
            Key::Up => self.row = (self.row + n - 1) % n,
            Key::Down => self.row = (self.row + 1) % n,
            Key::Char(' ') => {
                if let Some(&i) = visible.get(self.row)
                    && !self.marked.remove(&i)
                {
                    if i == 0 {
                        self.marked.clear();
                    } else {
                        self.marked.remove(&0);
                    }
                    self.marked.insert(i);
                }
            }
            Key::Char(c) => {
                self.query.push(c);
                self.row = 0;
            }
            Key::Backspace => {
                self.query.pop();
                self.row = 0;
            }
            Key::Enter if !self.marked.is_empty() => {
                return Some(self.marked.iter().copied().collect());
            }
            Key::Enter => return visible.get(self.row).map(|&i| vec![i]),
            _ => {}
        }
        None
    }
}
fn choose(tty: &mut Terminal, items: &[Item]) -> Result<Option<Vec<String>>> {
    let mut s = Selection::default();
    loop {
        let visible: Vec<_> = (0..items.len())
            .filter(|&i| fuzzy(&items[i].label, &s.query))
            .collect();
        let count = crate::terminal_size().1.saturating_sub(3).clamp(1, 12);
        let start = (s.row + 1).saturating_sub(count);
        let mut lines = vec![
            format!("  1/2  Pick tasks / suites   {} selected", s.marked.len()),
            format!("  Filter  {}▏", s.query),
        ];
        for i in visible.iter().skip(start).take(count) {
            let mark = if s.marked.contains(i) { "●" } else { "○" };
            lines.push(format!("  {mark}  {}", items[*i].label));
        }
        if visible.is_empty() {
            lines.push("  No matches".into());
        }
        lines.push("  ↑↓ move   Space toggle   Enter configure   Esc cancel".into());
        tty.draw(&lines, 2 + s.row - start)?;
        let k = key()?;
        if k == Key::Cancel {
            return Ok(None);
        }
        if let Some(chosen) = s.apply(k, &visible) {
            return Ok(Some(
                chosen.iter().map(|&i| items[i].target.clone()).collect(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn fuzzy_matches_ordered_subsequences() {
        assert!(fuzzy("WAL-mvcc-crash", "wmcR"));
        assert!(fuzzy("systems", ""));
        assert!(!fuzzy("systems", "myst"));
        assert!(!fuzzy("wal", "ww"));
    }
    #[test]
    fn selection_is_stable_across_filtering() {
        let mut s = Selection::default();
        assert_eq!(s.apply(Key::Enter, &[]), None);
        s.apply(Key::Up, &[0, 1, 2]);
        assert_eq!(s.apply(Key::Enter, &[0, 1, 2]), Some(vec![2]));
        s.apply(Key::Char(' '), &[0, 1, 2]);
        s.apply(Key::Char('w'), &[0, 1, 2]);
        s.apply(Key::Char(' '), &[1]);
        assert_eq!(s.apply(Key::Enter, &[1]), Some(vec![1, 2]));
        s.apply(Key::Backspace, &[1]);
        s.apply(Key::Char(' '), &[0, 1, 2]);
        assert_eq!(s.apply(Key::Enter, &[0, 1, 2]), Some(vec![0]));
        s.apply(Key::Down, &[0, 1, 2]);
        s.apply(Key::Char(' '), &[0, 1, 2]);
        assert_eq!(s.apply(Key::Enter, &[0, 1, 2]), Some(vec![1]));
    }
    fn parse(args: &[&str]) -> RunArgs {
        let cli = crate::Cli::try_parse_from(["tb", "run"].into_iter().chain(args.iter().copied()))
            .unwrap();
        let crate::Command::Run { run, .. } = cli.command else {
            unreachable!()
        };
        run
    }
    #[test]
    fn never_prompts_scripts_or_matrix_runs() {
        for (json, input, output) in [
            (true, true, true),
            (false, false, true),
            (false, true, false),
            (false, false, false),
        ] {
            for explicit in [true, false] {
                assert!(
                    parse(&[])
                        .picker_mode(explicit, json, input, output)
                        .is_err()
                );
            }
        }
        for args in [&["task"][..], &["--tag", "a"]] {
            assert!(!parse(args).picker_mode(false, false, true, true).unwrap());
        }
        assert!(
            parse(&["--matrix", "model=a,b"])
                .picker_mode(false, false, true, true)
                .is_err()
        );
        assert!(parse(&[]).picker_mode(false, false, true, true).unwrap());
        assert!(
            parse(&["task"])
                .picker_mode(true, false, true, true)
                .unwrap()
        );
    }
    #[test]
    fn preview_quotes_shell_metacharacters_and_preserves_flags() {
        let mut form = RunForm::new(&Default::default(), []);
        form.set(Field::Model, "~deepseek/deepseek-flash-latest");
        form.set(Field::Mod, "/tmp/agent's $mod");
        form.set(Field::Engine, "docker");
        form.set(Field::Attempts, "3");
        let spec = form.spec(&["@systems".into(), "a b".into()]);
        assert_eq!(
            command(&spec, &["--detach".into()]),
            "tb run @systems 'a b' --harness opencode --model '~deepseek/deepseek-flash-latest' --engine docker -k 3 --mod '/tmp/agent'\\''s $mod' --detach"
        );
        form.set(Field::Harness, "oracle");
        assert_eq!(
            command(&form.spec(&["@all".into()]), &[]),
            "tb run @all --oracle --engine docker -k 3 --mod none"
        );
    }
}
