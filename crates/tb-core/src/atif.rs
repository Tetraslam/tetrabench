//! ATIF v1.5 wire format. Keep streaming annotations under `extra` and
//! preserve parallel tool calls and their observations on the same step.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

type Fields = BTreeMap<String, Value>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifTrajectory {
    pub schema_version: String,
    pub session_id: String,
    pub agent: AtifAgent,
    pub steps: Vec<AtifStep>,
    #[serde(flatten)]
    pub fields: Fields,
}
impl Default for AtifTrajectory {
    fn default() -> Self {
        Self {
            schema_version: "ATIF-v1.5".into(),
            session_id: String::new(),
            agent: AtifAgent::default(),
            steps: vec![],
            fields: Fields::new(),
        }
    }
}

impl AtifTrajectory {
    /// Prepends verbatim context/prompt preamble steps, renumbering every step
    /// sequentially `1..=N` and keeping `final_metrics.total_steps` in sync.
    pub fn prepend_steps(&mut self, mut preamble: Vec<AtifStep>) {
        if preamble.is_empty() {
            return;
        }
        preamble.append(&mut self.steps);
        for (i, step) in preamble.iter_mut().enumerate() {
            step.step_id = i as u64 + 1;
        }
        self.steps = preamble;
        if let Some(metrics) = self
            .fields
            .get_mut("final_metrics")
            .and_then(Value::as_object_mut)
        {
            metrics.insert("total_steps".into(), Value::from(self.steps.len()));
        }
    }

    /// Validate a completed trajectory, not a paginated slice or partial SSE frame.
    pub fn validate(&self) -> anyhow::Result<()> {
        use anyhow::ensure;
        ensure!(
            self.schema_version.starts_with("ATIF-v1."),
            "expected ATIF v1"
        );
        ensure!(!self.session_id.is_empty(), "missing session ID");
        ensure!(
            !self.agent.name.is_empty() && !self.agent.version.is_empty(),
            "missing agent identity"
        );
        for (i, step) in self.steps.iter().enumerate() {
            let id = step.step_id;
            ensure!(id == i as u64 + 1, "nonsequential step ID {id}");
            ensure!(
                step.message.is_string() || step.message.is_array(),
                "missing message at step {id}"
            );
            let mut calls = std::collections::HashSet::new();
            for call in &step.tool_calls {
                ensure!(
                    step.source == StepSource::Agent
                        && !call.tool_call_id.is_empty()
                        && calls.insert(call.tool_call_id.as_str()),
                    "invalid or duplicate tool call at step {id}"
                );
            }
            if let Some(observation) = &step.observation {
                for result in &observation.results {
                    if let Some(source) = &result.source_call_id {
                        ensure!(
                            calls.contains(source.as_str()),
                            "unmatched tool result at step {id}"
                        );
                    }
                }
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AtifAgent {
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(flatten)]
    pub fields: Fields,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepSource {
    System,
    User,
    #[default]
    Agent,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Thinking,
    ToolCall,
    ToolResult,
    Assistant,
    System,
    User,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool_call_id: String,
    pub function_name: String,
    pub arguments: Value,
    #[serde(flatten)]
    pub fields: Fields,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ObservationResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_call_id: Option<String>,
    pub content: Value,
    #[serde(flatten)]
    pub fields: Fields,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    pub results: Vec<ObservationResult>,
    #[serde(flatten)]
    pub fields: Fields,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(flatten)]
    pub fields: Fields,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepExtra {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<StepKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(flatten)]
    pub fields: Fields,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AtifStep {
    /// One-based within a session.
    pub step_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    pub source: StepSource,
    /// Text or an ATIF array of multimodal content parts.
    pub message: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<Observation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<StepMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<StepExtra>,
    #[serde(flatten)]
    pub fields: Fields,
}
impl AtifStep {
    pub fn new(step_id: u64, kind: StepKind, output: impl Into<String>) -> Self {
        let output = output.into();
        let mut step = Self {
            step_id,
            source: match kind {
                StepKind::System => StepSource::System,
                StepKind::User => StepSource::User,
                _ => StepSource::Agent,
            },
            extra: Some(StepExtra {
                kind: Some(kind),
                ..Default::default()
            }),
            message: Value::String(String::new()),
            ..Default::default()
        };
        match kind {
            StepKind::Thinking => step.reasoning_content = Some(output),
            StepKind::ToolResult => {
                step.observation = Some(Observation {
                    results: vec![ObservationResult {
                        content: output.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
            }
            _ => step.message = output.into(),
        }
        step
    }
    pub fn kind(&self) -> StepKind {
        if let Some(kind) = self.extra.as_ref().and_then(|e| e.kind) {
            return kind;
        }
        match self.source {
            StepSource::System => StepKind::System,
            StepSource::User => StepKind::User,
            StepSource::Agent if !self.tool_calls.is_empty() => StepKind::ToolCall,
            StepSource::Agent if self.observation.is_some() => StepKind::ToolResult,
            StepSource::Agent
                if self.reasoning_content.is_some()
                    && self.message.as_str().is_none_or(str::is_empty) =>
            {
                StepKind::Thinking
            }
            StepSource::Agent => StepKind::Assistant,
        }
    }
    pub fn tool_name(&self) -> Option<&str> {
        Some(&self.tool_calls.first()?.function_name)
    }
    pub fn tool_args(&self) -> Option<&Value> {
        Some(&self.tool_calls.first()?.arguments)
    }
    pub fn output(&self) -> Option<&str> {
        match self.kind() {
            StepKind::Thinking => self.reasoning_content.as_deref(),
            StepKind::ToolResult => self.observation.as_ref()?.results.first()?.content.as_str(),
            _ => self.message.as_str(),
        }
    }
}
/// Secret-free summary of what the model actually saw when the trial started.
///
/// Stored on the leading `system` step under `fields["model_context"]` alongside
/// a human-readable summary in `message`, followed by the verbatim `instruction.md`
/// prompt on the `user` step. Never includes secret values or raw credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelContext {
    pub harness: String,
    pub harness_version: String,
    pub model: String,
    pub engine: String,
    pub workdir: String,
    pub network: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mod_spec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mod_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    /// Verbatim `AGENTS.md` / `CLAUDE.md` / instruction overlay mounted into the sandbox.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions_overlay: Option<String>,
    /// Starter files visible under `workdir` before the agent ran.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_files: Vec<String>,
    /// Total starter files if `workspace_files` was capped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_files_total: Option<usize>,
}

impl ModelContext {
    /// Human-readable summary suitable for the `system` ATIF step `message`.
    pub fn render_summary(&self) -> String {
        let mut lines = Vec::new();
        let harness = if self.harness_version.is_empty() {
            self.harness.clone()
        } else {
            format!("{} {}", self.harness, self.harness_version)
        };
        let mut head = format!("Harness: {harness}");
        if !self.model.is_empty() {
            head.push_str(&format!(" · Model: {}", self.model));
        }
        if !self.engine.is_empty() {
            head.push_str(&format!(" · Engine: {}", self.engine));
        }
        lines.push(head);

        let mut env_line = format!("Workdir: {}", self.workdir);
        if !self.network.is_empty() {
            env_line.push_str(&format!(" · Network: {}", self.network));
        }
        if let Some(secs) = self.timeout_secs {
            env_line.push_str(&format!(" · Timeout: {secs}s"));
        }
        lines.push(env_line);

        if let Some(spec) = self.mod_spec.as_deref().filter(|s| !s.is_empty()) {
            let digest = self
                .mod_digest
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| format!(" ({})", &d[..d.len().min(12)]))
                .unwrap_or_default();
            lines.push(format!("Mod stack: {spec}{digest}"));
        }
        if !self.plugins.is_empty() {
            lines.push(format!("Plugins: {}", self.plugins.join(", ")));
        }
        if !self.mcp_servers.is_empty() {
            lines.push(format!("MCP servers: {}", self.mcp_servers.join(", ")));
        }
        if !self.skills.is_empty() {
            lines.push(format!("Skills: {}", self.skills.join(", ")));
        }
        if !self.agents.is_empty() {
            lines.push(format!("Subagents: {}", self.agents.join(", ")));
        }
        if !self.workspace_files.is_empty() {
            let total = self
                .workspace_files_total
                .unwrap_or(self.workspace_files.len());
            let mut block = format!("Initial workspace ({total} files):");
            for path in &self.workspace_files {
                block.push('\n');
                block.push_str("  ");
                block.push_str(path);
            }
            if total > self.workspace_files.len() {
                block.push_str(&format!(
                    "\n  … and {} more files",
                    total - self.workspace_files.len()
                ));
            }
            lines.push(block);
        }
        if let Some(overlay) = self
            .instructions_overlay
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            lines.push(format!("Instructions overlay:\n{overlay}"));
        }
        lines.join("\n")
    }

    /// Builds the canonical leading `[system, user]` ATIF preamble steps.
    pub fn into_preamble_steps(self, prompt: &str, timestamp: Option<String>) -> Vec<AtifStep> {
        let mut sys = AtifStep::new(1, StepKind::System, self.render_summary());
        sys.timestamp.clone_from(&timestamp);
        if let Ok(val) = serde_json::to_value(&self) {
            sys.fields.insert("model_context".into(), val);
        }
        let mut steps = vec![sys];
        if !prompt.trim().is_empty() {
            let mut user = AtifStep::new(2, StepKind::User, prompt);
            user.timestamp = timestamp;
            steps.push(user);
        }
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn upstream_parallel_calls_are_lossless() {
        let v = json!({"schema_version":"ATIF-v1.5","session_id":"s","agent":{"name":"agent","version":"1","model_name":"m"},"steps":[{"step_id":1,"source":"user","message":"hi"},{"step_id":2,"source":"agent","timestamp":"2025-10-11T10:30:02Z","message":"checking","reasoning_content":"parallel","tool_calls":[{"tool_call_id":"1","function_name":"ls","arguments":{}},{"tool_call_id":"2","function_name":"cat","arguments":{"file":"README"}}],"observation":{"results":[{"source_call_id":"2","content":"ok"},{"source_call_id":"1","content":"README"}]},"metrics":{"cost_usd":0.01,"prompt_tokens":10,"completion_token_ids":[1,2]}}],"final_metrics":{"total_steps":2}});
        let t: AtifTrajectory = serde_json::from_value(v.clone()).unwrap();
        t.validate().unwrap();
        assert_eq!(t.steps[0].kind(), StepKind::User);
        assert_eq!(t.steps[1].kind(), StepKind::ToolCall);
        assert_eq!(t.steps[1].tool_name(), Some("ls"));
        assert_eq!(serde_json::to_value(&t).unwrap(), v);
        let mut malformed = t;
        malformed.steps[1].tool_calls.pop();
        assert!(malformed.validate().is_err());
        malformed.steps[1].observation = None;
        malformed.steps[1].step_id = 4;
        assert!(malformed.validate().is_err());
    }
    #[test]
    fn stream_annotations_roundtrip() {
        for kind in [
            StepKind::Thinking,
            StepKind::ToolResult,
            StepKind::System,
            StepKind::Assistant,
            StepKind::Error,
        ] {
            let step = AtifStep::new(1, kind, "output");
            let decoded: AtifStep =
                serde_json::from_slice(&serde_json::to_vec(&step).unwrap()).unwrap();
            assert_eq!(decoded.kind(), kind);
            assert_eq!(decoded.output(), Some("output"));
        }
    }
}
