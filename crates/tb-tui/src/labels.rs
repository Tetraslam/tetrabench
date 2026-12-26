//! Shared run identity and verdicts. Summary.finished includes cancellations.
use crate::{app::State, charts::verdict};
use std::collections::BTreeSet;
use tb_core::{TrialRecord, TrialStatus};

pub(crate) fn model(id: &str) -> &str {
    let name = id.rsplit('/').next().unwrap_or(id).trim_start_matches('~');
    name.strip_suffix("-latest").unwrap_or(name)
}

pub(crate) fn scored(s: &State, index: usize) -> usize {
    s.records(index)
        .iter()
        .filter(|t| verdict(t).is_some())
        .count()
}

fn tasks(s: &State, index: usize) -> BTreeSet<&str> {
    s.records(index)
        .iter()
        .map(|t| t.task_id.as_str())
        .collect()
}

pub(crate) fn comparable(s: &State, a: usize, b: usize) -> bool {
    a != b && !s.records(a).is_empty() && tasks(s, a) == tasks(s, b)
}

pub(crate) fn title(s: &State, index: usize) -> String {
    let Some(run) = s.data.runs.get(index) else {
        return String::new();
    };
    let models: BTreeSet<_> = s
        .records(index)
        .iter()
        .map(|t| {
            if t.model.is_empty() {
                &t.harness
            } else {
                &t.model
            }
        })
        .collect();
    let tasks = tasks(s, index);
    let name = run.name.trim();
    let generated = name.is_empty()
        || name == run.run_id
        || name
            .strip_prefix("run-")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    let scope = match tasks.len() {
        0 if generated => run.run_id.clone(),
        0 => name.into(),
        1 if generated || name == "all" => tasks.first().unwrap().to_string(),
        1 => format!("{name} (1 task)"),
        n if generated => format!("{n} tasks"),
        n => format!("{name} ({n} tasks)"),
    };
    match models.len() {
        0 => scope,
        1 => {
            let label = model(models.first().unwrap());
            if label.is_empty() || scope.contains(label) {
                scope
            } else {
                format!("{label} · {scope}")
            }
        }
        n => format!("{n} models · {scope}"),
    }
}

pub(crate) fn reason(t: &TrialRecord) -> Option<String> {
    let gates: Vec<_> = t
        .reward
        .iter()
        .flat_map(|r| &r.gates)
        .filter(|(_, g)| !g.passed)
        .map(|(name, _)| name.as_str())
        .collect();
    if !gates.is_empty() {
        return Some(gates.join(", "));
    }
    t.error
        .as_deref()?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// Show the executable, never its arguments or shell environment assignments.
pub(crate) fn tool(call: &tb_core::ToolCall) -> String {
    let name = &call.function_name;
    if matches!(name.as_str(), "bash" | "shell" | "exec_command" | "sh")
        && let Some(command) = call
            .arguments
            .get("command")
            .or_else(|| call.arguments.get("cmd"))
        && let Some(word) = command.as_str().and_then(|c| c.split_whitespace().next())
        && !word.contains('=')
        && let Some(exe) = word.rsplit('/').next()
        && !exe.is_empty()
        && exe.len() <= 32
        && exe
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return format!("{name}: {exe}");
    }
    name.clone()
}

pub(crate) fn activity(s: &State, t: &TrialRecord) -> String {
    match t.status {
        TrialStatus::Preparing => "preparing".into(),
        TrialStatus::Grading => "grading".into(),
        TrialStatus::RunningAgent => match s.live_steps.get(&t.trial_id) {
            Some(n) => match s.live_tools.get(&t.trial_id) {
                Some(tool) => format!("step {n} · {tool}"),
                None => format!("step {n}"),
            },
            None => "running".into(),
        },
        status => status.as_str().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_provider_and_alias_only() {
        assert_eq!(model("~deepseek/deepseek-flash-latest"), "deepseek-flash");
        assert_eq!(model("openai/gpt-6.3-astra"), "gpt-6.3-astra");
        assert_eq!(model("local/latest-test"), "latest-test");
    }

    #[test]
    fn command_summary_omits_arguments_and_assignments() {
        let mut call = tb_core::ToolCall {
            function_name: "shell".into(),
            arguments: serde_json::json!({"command": "/bin/pytest --token private"}),
            ..Default::default()
        };
        assert_eq!(tool(&call), "shell: pytest");
        call.arguments = serde_json::json!({"command": "TOKEN=private pytest"});
        assert_eq!(tool(&call), "shell");
    }
}
