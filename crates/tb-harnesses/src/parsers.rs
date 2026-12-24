//! Live normalizers from harness stdout to ATIF steps and token/cost telemetry.
//!
//! One step is one model response where the harness exposes that boundary
//! (OpenCode, Claude Code, Pi), so parallel tool calls and their observations
//! stay together. Codex exposes only items, so each item is a step. A step grows
//! as events arrive: consumers must upsert [`ParserEvent::Step`] by `step_id`.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    sync::LazyLock,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tb_core::{
    AtifAgent, AtifStep, AtifTrajectory, ObservationResult, StepExtra, StepKind, StepMetrics,
    ToolCall,
};

pub const COST_REPORTED: &str = "harness_reported";
pub const COST_ESTIMATED: &str = "estimated";
/// Some tokens could not be priced (or no usage was seen); `cost_usd` is a lower bound.
pub const COST_UNKNOWN: &str = "unknown";

/// Cumulative usage, named after the `TrialRecord` columns it fills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TokenUsage {
    /// All prompt tokens, including cache reads and writes.
    pub tokens_in: u64,
    /// All completion tokens, including reasoning.
    pub tokens_out: u64,
    pub tokens_cache_read: u64,
    pub tokens_cache_write: u64,
    pub tokens_reasoning: u64,
    pub cost_usd: f64,
    /// [`COST_REPORTED`], [`COST_ESTIMATED`] or [`COST_UNKNOWN`].
    pub cost_source: String,
}
impl Default for TokenUsage {
    fn default() -> Self {
        Self {
            tokens_in: 0,
            tokens_out: 0,
            tokens_cache_read: 0,
            tokens_cache_write: 0,
            tokens_reasoning: 0,
            cost_usd: 0.,
            cost_source: COST_UNKNOWN.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParserEvent {
    /// A new step, or the full replacement of an earlier one with the same `step_id`.
    Step(Box<AtifStep>),
    /// Totals so far, never deltas.
    Usage(TokenUsage),
}

pub trait StreamParser {
    /// The requested model, used for pricing when the stream does not name one.
    fn set_model(&mut self, model: &str);
    /// Consume one complete line, without buffering across calls.
    fn parse_line(&mut self, line: &str) -> Vec<ParserEvent>;
    /// Flush at end of stream. A harness that died before producing any step
    /// yields an error step holding its last non-JSON output.
    fn finish(&mut self) -> Vec<ParserEvent>;
    fn steps(&self) -> &[AtifStep];
    fn usage(&self) -> TokenUsage;
}

/// Unrecognized names are treated as plain text, as custom commands are.
pub fn create_parser(harness: &str) -> Box<dyn StreamParser + Send> {
    Box::new(Parser::new(harness))
}

/// Parse a complete log. `extra_files` is searched for Codex rollouts, which
/// supply the model and (for killed runs) usage missing from its stdout, and for
/// a `trial.json` naming the requested model. It need not exist.
pub fn finalize(
    harness: &str,
    version: &str,
    raw_log: &str,
    extra_files: &Path,
) -> Result<(AtifTrajectory, TokenUsage)> {
    let mut parser = Parser::new(harness);
    if let Some(model) = trial_model(extra_files) {
        parser.set_model(&model);
    }
    // Only LF separates records: U+2028 and friends are legal inside JSON strings.
    for line in raw_log.trim_end_matches('\n').split('\n') {
        parser.consume(line);
    }
    if parser.format == Format::Codex {
        parser.rec.read_codex_rollout(extra_files);
    }
    parser.rec.diagnose_empty();
    let usage = parser.rec.usage();
    let rec = parser.rec;

    let mut trajectory = AtifTrajectory {
        session_id: rec.session.unwrap_or_else(|| {
            let hash = hex::encode(Sha256::digest(raw_log.as_bytes()));
            format!("{harness}-{}", &hash[..16])
        }),
        agent: AtifAgent {
            name: harness.into(),
            // The stream knows what actually ran; the argument is only the pin.
            version: [rec.version.as_deref(), Some(version)]
                .into_iter()
                .flatten()
                .find(|v| !v.is_empty())
                .unwrap_or("unknown")
                .into(),
            model_name: rec.model,
            ..Default::default()
        },
        steps: rec.steps,
        ..Default::default()
    };
    let mut metrics = json!({
        "total_prompt_tokens": usage.tokens_in,
        "total_completion_tokens": usage.tokens_out,
        "total_cached_tokens": usage.tokens_cache_read,
        "total_steps": trajectory.steps.len(),
        "extra": {
            "cache_write_tokens": usage.tokens_cache_write,
            "reasoning_tokens": usage.tokens_reasoning,
            "cost_source": usage.cost_source,
        },
    });
    if usage.cost_source != COST_UNKNOWN {
        metrics["total_cost_usd"] = json!(usage.cost_usd);
    }
    if usage.cost_source == COST_ESTIMATED {
        metrics["extra"]["pricing_snapshot"] = json!(PRICING_SNAPSHOT);
    }
    trajectory.fields.insert("final_metrics".into(), metrics);
    trajectory.validate()?;
    Ok((trajectory, usage))
}

// ---------------------------------------------------------------- pricing

/// Date of [`PRICES`], taken from models.dev list prices.
pub const PRICING_SNAPSHOT: &str = "2026-12-25";

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Rates {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}
#[derive(Debug, Clone, Copy, PartialEq)]
struct Price {
    base: Rates,
    /// Rates for a whole request whose prompt exceeds this many tokens.
    long: Option<(u64, Rates)>,
}

const fn rates(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Rates {
    Rates {
        input,
        output,
        cache_read,
        cache_write,
    }
}
const fn flat(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Price {
    Price {
        base: rates(input, output, cache_read, cache_write),
        long: None,
    }
}
/// OpenAI's long-context tier: double input, 1.5x output.
const fn openai(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Price {
    Price {
        base: rates(input, output, cache_read, cache_write),
        long: Some((
            272_000,
            rates(input * 2., output * 1.5, cache_read * 2., cache_write * 2.),
        )),
    }
}

/// Where a provider lists no separate cache price, the input price is used.
static PRICES: &[(&str, Price)] = &[
    ("claude-fable-5", flat(10., 50., 1., 12.5)),
    ("claude-fable-5-1", flat(10., 50., 0.25, 12.5)),
    ("claude-fable-5-2", flat(8., 40., 0.2, 10.)),
    ("claude-opus-4-5", flat(5., 25., 0.5, 6.25)),
    ("claude-opus-4-6", flat(5., 25., 0.5, 6.25)),
    ("claude-opus-4-7", flat(5., 25., 0.5, 6.25)),
    ("claude-opus-4-8", flat(5., 25., 0.5, 6.25)),
    ("claude-opus-5", flat(5., 25., 0.5, 6.25)),
    ("claude-opus-5-5", flat(4., 20., 0.2, 5.)),
    ("claude-opus-5-6", flat(4., 20., 0.2, 5.)),
    ("claude-sonnet-4-6", flat(3., 15., 0.3, 3.75)),
    ("claude-sonnet-5", flat(2., 10., 0.2, 2.5)),
    ("claude-sonnet-5-5", flat(2., 10., 0.1, 2.5)),
    ("claude-sonnet-5-6", flat(2., 10., 0.1, 2.5)),
    ("claude-haiku-4-5", flat(1., 5., 0.1, 1.25)),
    (
        "claude-haiku-5-5",
        Price {
            base: rates(0.1, 0.5, 0.01, 0.125),
            long: Some((100_000, rates(0.5, 2.5, 0.05, 0.625))),
        },
    ),
    ("gpt-5.1", flat(1.25, 10., 0.125, 1.25)),
    ("gpt-5.2", flat(1.75, 14., 0.175, 1.75)),
    ("gpt-5.3-codex", flat(1.75, 14., 0.175, 1.75)),
    ("gpt-5.4", openai(2.5, 15., 0.25, 2.5)),
    ("gpt-5.4-mini", flat(0.75, 4.5, 0.075, 0.75)),
    ("gpt-5.4-nano", flat(0.2, 1.25, 0.02, 0.2)),
    ("gpt-5.5", openai(5., 30., 0.5, 5.)),
    ("gpt-5.6", openai(5., 30., 0.5, 6.25)),
    ("gpt-5.6-sol", openai(5., 30., 0.5, 6.25)),
    ("gpt-5.6-terra", openai(2., 12., 0.2, 2.5)),
    ("gpt-5.6-luna", openai(0.2, 1.2, 0.02, 0.25)),
    ("gpt-6-astra", openai(10., 50., 1., 12.5)),
    ("gpt-6-sol", openai(2., 10., 0.2, 2.5)),
    ("gpt-6-luna", openai(0.1, 0.5, 0.01, 0.125)),
    ("gpt-6.1-sol", openai(2., 10., 0.1, 2.5)),
    ("gpt-6.1-terra", openai(1., 5., 0.05, 1.25)),
    ("gpt-6.2-astra", openai(8., 40., 0.4, 10.)),
    ("gpt-6.2-sol", openai(2., 10., 0.1, 2.5)),
    ("gpt-6.3-astra", openai(8., 40., 0.4, 10.)),
    (
        "~deepseek/deepseek-flash-latest",
        flat(0.012, 0.12, 0.01, 0.012),
    ),
    (
        "deepseek/deepseek-v4.1-flash",
        flat(0.13, 0.59, 0.002, 0.13),
    ),
];

/// Locally served weights cost nothing, whatever they are called, and neither do
/// OpenRouter's `:free` variants.
fn is_free(model: &str) -> bool {
    let provider = model.split_once('/').map_or("", |(provider, _)| provider);
    matches!(
        provider,
        "llama" | "llama.cpp" | "ollama" | "lmstudio" | "local"
    ) || model.ends_with(":free")
}

/// Look up a model as any harness spells it: optional `provider/` prefixes,
/// `#variant` or `[1m]` suffixes, a release date, and dotted Claude versions.
fn price(model: &str) -> Option<&'static Price> {
    let model = model.split(['#', '[']).next()?.trim();
    if is_free(model) {
        return None;
    }
    let find = |id: &str| PRICES.iter().find(|(k, _)| *k == id).map(|(_, p)| p);
    let slug = model.strip_prefix("openrouter/").unwrap_or(model);
    if let Some(price) = find(slug) {
        return Some(price);
    }
    let mut id = slug.rsplit('/').next()?.to_owned();
    if id.starts_with("claude") {
        id = id.replace('.', "-");
    }
    if let Some((stem, date)) = id.rsplit_once('-')
        && date.len() == 8
        && date.bytes().all(|b| b.is_ascii_digit())
    {
        id.truncate(stem.len());
    }
    find(&id)
}

/// Token counts normalized so that the three input classes are disjoint.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Usage {
    input: u64,
    cache_read: u64,
    cache_write: u64,
    /// Subset of `cache_write` with one-hour retention (Anthropic, 2x input).
    cache_write_1h: u64,
    /// Includes `reasoning`.
    output: u64,
    reasoning: u64,
    /// Sums many requests, so per-request price tiers cannot be applied.
    aggregate: bool,
    cost: Option<f64>,
}
impl Usage {
    fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    fn estimate(&self, model: Option<&str>) -> Option<f64> {
        let price = price(model?)?;
        let r = match price.long {
            Some((limit, long)) if !self.aggregate && self.prompt() > limit => long,
            _ => price.base,
        };
        let hour = self.cache_write_1h.min(self.cache_write);
        Some(
            (self.input as f64 * r.input
                + self.cache_read as f64 * r.cache_read
                + (self.cache_write - hour) as f64 * r.cache_write
                + hour as f64 * r.input * 2.
                + self.output as f64 * r.output)
                / 1e6,
        )
    }

    /// Harnesses also report zero for models they cannot price or that a
    /// subscription covers, so zero is believed only for models known to be free.
    /// Those cost nothing even when the harness reports no cost at all.
    fn priced(&self, model: Option<&str>) -> (f64, &'static str) {
        let reported = self.cost.filter(|c| c.is_finite() && *c >= 0.);
        if let Some(cost) = reported.filter(|c| *c > 0.) {
            return (cost, COST_REPORTED);
        }
        if let Some(cost) = self.estimate(model) {
            return (cost, COST_ESTIMATED);
        }
        if model.is_some_and(is_free) {
            let known = reported.is_some();
            return (0., if known { COST_REPORTED } else { COST_ESTIMATED });
        }
        (0., COST_UNKNOWN)
    }
}

// --------------------------------------------------------------- recorder

#[derive(Debug, Clone)]
struct Charge {
    model: Option<String>,
    usage: Usage,
}

#[derive(Default)]
struct Recorder {
    session: Option<String>,
    /// The model as the run asked for it, provider included.
    requested: Option<String>,
    model: Option<String>,
    version: Option<String>,
    steps: Vec<AtifStep>,
    /// Harness message/item ID to step index.
    messages: HashMap<String, usize>,
    /// Tool call ID to the latest step that issued it.
    calls: HashMap<String, usize>,
    /// Usage per model request, keyed so that repeated reports replace.
    charges: BTreeMap<String, Charge>,
    /// End-of-run totals, which supersede `charges`.
    totals: Option<Vec<Charge>>,
    dirty: BTreeSet<usize>,
    published: Option<TokenUsage>,
    usage_dirty: bool,
    /// Tail of non-JSON output, kept to explain a harness that never started.
    noise: std::collections::VecDeque<String>,
}

const NOISE_LINES: usize = 40;

impl Recorder {
    fn push(&mut self, kind: StepKind, text: impl Into<String>) -> usize {
        let step = AtifStep::new(self.steps.len() as u64 + 1, kind, text);
        self.steps.push(step);
        let index = self.steps.len() - 1;
        self.dirty.insert(index);
        index
    }

    /// The agent step for a harness message, created on first sight. Its kind is
    /// left unset so that `AtifStep::kind` follows the content as it grows.
    fn message(&mut self, id: &str) -> usize {
        if let Some(&index) = self.messages.get(id) {
            self.dirty.insert(index);
            return index;
        }
        let index = self.push(StepKind::Assistant, "");
        self.steps[index].extra = None;
        self.messages.insert(id.into(), index);
        index
    }

    fn stamp(&mut self, index: usize, time: Option<String>) {
        let slot = &mut self.steps[index].timestamp;
        if slot.is_none() {
            *slot = time;
        }
    }

    fn annotate(&mut self, index: usize, key: &str, value: Value) {
        self.steps[index]
            .extra
            .get_or_insert_with(StepExtra::default)
            .fields
            .insert(key.into(), value);
    }

    fn call(&mut self, index: usize, id: &str, name: &str, arguments: Value) {
        let id = call_id(id);
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let calls = &mut self.steps[index].tool_calls;
        match calls.iter_mut().find(|c| c.tool_call_id == id) {
            Some(call) => {
                call.function_name = name.into();
                call.arguments = arguments;
            }
            None => calls.push(ToolCall {
                tool_call_id: id.into(),
                function_name: name.into(),
                arguments,
                ..Default::default()
            }),
        }
        self.calls.insert(id.into(), index);
        self.dirty.insert(index);
    }

    /// Attach a result to the step that made the call. A result whose call was
    /// never seen becomes its own step, since ATIF forbids dangling references.
    fn result(&mut self, id: &str, content: String, extra: Map) {
        let id = call_id(id);
        let duration = extra.get("duration_ms").and_then(Value::as_u64);
        let mut result = ObservationResult {
            source_call_id: Some(id.into()),
            content: content.into(),
            ..Default::default()
        };
        let mut extra = extra;
        let index = match self.calls.get(id) {
            Some(&index) => index,
            None => {
                let index = self.push(StepKind::ToolResult, "");
                self.steps[index].observation = None;
                self.calls.insert(id.into(), index);
                index
            }
        };
        let step = &mut self.steps[index];
        if !step.tool_calls.iter().any(|c| c.tool_call_id == id) {
            result.source_call_id = None;
            extra.insert("unmatched_call_id".into(), id.into());
        }
        let results = &mut step
            .observation
            .get_or_insert_with(Default::default)
            .results;
        let previous = results.iter_mut().find(|r| match &r.source_call_id {
            Some(source) => source == id,
            None => r
                .fields
                .get("extra")
                .is_some_and(|e| e["unmatched_call_id"] == id),
        });
        match previous {
            Some(old) => {
                // A later report of the same result may carry fewer annotations.
                if let Some(Value::Object(before)) = old.fields.remove("extra") {
                    for (key, value) in before {
                        extra.entry(key).or_insert(value);
                    }
                }
                *old = result;
                set_extra(old, extra);
            }
            None => {
                set_extra(&mut result, extra);
                results.push(result);
            }
        }
        if let Some(ms) = duration {
            let slot = &mut step
                .extra
                .get_or_insert_with(StepExtra::default)
                .duration_ms;
            // Parallel calls: the slowest one bounds the step.
            *slot = Some(slot.unwrap_or(0).max(ms));
        }
        self.dirty.insert(index);
    }

    fn error(&mut self, message: String) -> usize {
        // Harnesses often announce the same failure twice in a row.
        if let Some(last) = self.steps.last()
            && last.kind() == StepKind::Error
            && last.message == message.as_str()
        {
            return self.steps.len() - 1;
        }
        self.push(StepKind::Error, message)
    }

    /// The spelling to price a model by. Harnesses drop the provider, which says
    /// whether the model is free, and gateways answer a `~vendor/x-latest` alias
    /// with a dated ID that has no list price of its own.
    fn billed<'a>(&'a self, model: Option<&'a str>) -> Option<&'a str> {
        let model = model.or(self.model.as_deref())?;
        let Some(requested) = self.requested.as_deref() else {
            return Some(model);
        };
        let native = crate::auth::split_model(requested).1;
        let native = native.split('#').next().unwrap_or(native);
        let same_vendor = || {
            let vendor = native.strip_prefix('~')?.split_once('/')?.0;
            let slug = model.strip_prefix("openrouter/").unwrap_or(model);
            slug.strip_prefix(vendor)?.strip_prefix('/')
        };
        if model == native || (price(model).is_none() && same_vendor().is_some()) {
            return Some(requested);
        }
        Some(model)
    }

    fn charge(&mut self, key: &str, model: Option<&str>, usage: Usage) {
        let model = model.or(self.model.as_deref()).map(str::to_owned);
        if let Some(&index) = self.messages.get(key) {
            let (cost, source) = usage.priced(self.billed(model.as_deref()));
            let mut metrics = StepMetrics {
                prompt_tokens: Some(usage.prompt()),
                completion_tokens: Some(usage.output),
                cached_tokens: Some(usage.cache_read),
                cost_usd: (source != COST_UNKNOWN).then_some(cost),
                ..Default::default()
            };
            metrics.fields.insert(
                "extra".into(),
                json!({
                    "cache_write_tokens": usage.cache_write,
                    "reasoning_tokens": usage.reasoning,
                    "cost_source": source,
                }),
            );
            if self.steps[index].metrics.as_ref() != Some(&metrics) {
                self.steps[index].metrics = Some(metrics);
                self.dirty.insert(index);
            }
        }
        self.charges.insert(key.into(), Charge { model, usage });
        self.usage_dirty = true;
    }

    fn usage(&self) -> TokenUsage {
        let mut total = TokenUsage::default();
        let mut sources = BTreeSet::new();
        let mut add = |charge: &Charge| {
            let u = &charge.usage;
            total.tokens_in += u.prompt();
            total.tokens_out += u.output;
            total.tokens_cache_read += u.cache_read;
            total.tokens_cache_write += u.cache_write;
            total.tokens_reasoning += u.reasoning;
            if u.prompt() + u.output > 0 || u.cost.is_some_and(|c| c > 0.) {
                // The requested model is a hint that may arrive after the charge.
                let (cost, source) = u.priced(self.billed(charge.model.as_deref()));
                total.cost_usd += cost;
                sources.insert(source);
            }
        };
        match &self.totals {
            Some(totals) => totals.iter().for_each(&mut add),
            None => self.charges.values().for_each(&mut add),
        }
        total.cost_source = if sources.is_empty() || sources.contains(COST_UNKNOWN) {
            COST_UNKNOWN
        } else if sources.contains(COST_ESTIMATED) {
            COST_ESTIMATED
        } else {
            COST_REPORTED
        }
        .into();
        total
    }

    fn drain(&mut self) -> Vec<ParserEvent> {
        let mut events: Vec<_> = std::mem::take(&mut self.dirty)
            .into_iter()
            .map(|i| ParserEvent::Step(Box::new(self.steps[i].clone())))
            .collect();
        if std::mem::take(&mut self.usage_dirty) {
            let usage = self.usage();
            if self.published.as_ref() != Some(&usage) {
                self.published = Some(usage.clone());
                events.push(ParserEvent::Usage(usage));
            }
        }
        events
    }

    fn diagnose_empty(&mut self) {
        if self.steps.is_empty() && !self.noise.is_empty() {
            let tail = self.noise.make_contiguous().join("\n");
            self.push(StepKind::Error, tail);
        }
    }
}

type Map = serde_json::Map<String, Value>;

fn set_extra(result: &mut ObservationResult, extra: Map) {
    if !extra.is_empty() {
        result.fields.insert("extra".into(), Value::Object(extra));
    }
}

fn append(slot: &mut String, text: &str) {
    if !slot.is_empty() && !text.is_empty() {
        slot.push_str("\n\n");
    }
    slot.push_str(text);
}
fn append_message(step: &mut AtifStep, text: &str) {
    if let Value::String(message) = &mut step.message {
        append(message, text);
    }
}
fn append_reasoning(step: &mut AtifStep, text: &str) {
    if !text.is_empty() {
        append(step.reasoning_content.get_or_insert_default(), text);
    }
}

/// ATIF rejects empty call IDs, which malformed provider output can contain.
fn call_id(id: &str) -> &str {
    if id.is_empty() { "missing-id" } else { id }
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
fn number(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or(0)
}
fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().map_or(&[], Vec::as_slice)
}
fn owned(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Milliseconds since the epoch, or an already formatted timestamp.
fn time(v: &Value) -> Option<String> {
    if let Some(ms) = v.as_i64() {
        let at = chrono::DateTime::from_timestamp_millis(ms)?;
        return Some(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    owned(v)
}

/// Flatten content blocks to text. Media is named, not inlined: base64 payloads
/// would swamp the trajectory and the search index, and agent.log keeps them.
fn flatten(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().map(flatten).collect::<Vec<_>>().join("\n"),
        Value::Object(o) => match o.get("type").and_then(Value::as_str) {
            Some("text") => text(v, "text").to_owned(),
            Some(kind @ ("image" | "audio" | "document" | "file")) => {
                let mime = [&v["mimeType"], &v["source"]["media_type"], &v["mime"]]
                    .into_iter()
                    .find_map(Value::as_str);
                format!("[{kind} {}]", mime.unwrap_or("omitted"))
            }
            _ => v.to_string(),
        },
        _ => v.to_string(),
    }
}

fn error_text(v: &Value) -> String {
    [&v["message"], &v["data"]["message"], v]
        .into_iter()
        .find_map(owned)
        .unwrap_or_else(|| v.to_string())
}

// ---------------------------------------------------------------- formats

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    OpenCode,
    Claude,
    Codex,
    Pi,
    Plain,
}

struct Parser {
    format: Format,
    rec: Recorder,
    /// OpenCode text part last appended to, per step.
    open_part: Option<(usize, String)>,
    /// Pi's in-flight assistant message and its blocks by content index.
    pi_open: Option<String>,
    pi_blocks: BTreeMap<u64, Value>,
    sequence: usize,
    plain_lines: usize,
}

impl Parser {
    fn new(harness: &str) -> Self {
        Self {
            format: match harness {
                "opencode" => Format::OpenCode,
                "claude-code" | "claude" => Format::Claude,
                "codex" => Format::Codex,
                "pi" => Format::Pi,
                _ => Format::Plain,
            },
            rec: Recorder::default(),
            open_part: None,
            pi_open: None,
            pi_blocks: BTreeMap::new(),
            sequence: 0,
            plain_lines: 0,
        }
    }

    fn consume(&mut self, line: &str) {
        let line = line.trim_end_matches(['\r', '\n']);
        if self.format == Format::Plain {
            return self.plain(line);
        }
        if line.trim().is_empty() {
            return;
        }
        let event = match serde_json::from_str::<Value>(line) {
            Ok(event) if event["type"].is_string() => event,
            _ => {
                if self.rec.noise.len() == NOISE_LINES {
                    self.rec.noise.pop_front();
                }
                self.rec.noise.push_back(clean(line));
                return;
            }
        };
        match self.format {
            Format::OpenCode => self.opencode(&event),
            Format::Claude => self.claude(&event),
            Format::Codex => self.codex(&event),
            Format::Pi => self.pi(&event),
            Format::Plain => {}
        }
    }

    /// `opencode run --format json`: one envelope per finished part.
    fn opencode(&mut self, v: &Value) {
        let rec = &mut self.rec;
        if rec.session.is_none() {
            rec.session = owned(&v["sessionID"]);
        }
        let part = &v["part"];
        let message = text(part, "messageID");
        let kind = text(v, "type");
        match kind {
            "step_start" => {
                // Emitted as an empty step so that viewers show the pending turn.
                let index = rec.message(message);
                rec.stamp(index, time(&v["timestamp"]));
            }
            "text" | "reasoning" => {
                let index = rec.message(message);
                rec.stamp(index, time(&part["time"]["start"]));
                // The same part is re-sent with only its new suffix after a reconnect.
                let key = (index, text(part, "id").to_owned());
                let resumed = self.open_part.as_ref() == Some(&key);
                let step = &mut rec.steps[index];
                match (kind, resumed) {
                    ("text", false) => append_message(step, text(part, "text")),
                    ("text", true) => {
                        if let Value::String(message) = &mut step.message {
                            message.push_str(text(part, "text"));
                        }
                    }
                    (_, false) => append_reasoning(step, text(part, "text")),
                    (_, true) => step
                        .reasoning_content
                        .get_or_insert_default()
                        .push_str(text(part, "text")),
                }
                self.open_part = Some(key);
            }
            "tool_use" => {
                let state = &part["state"];
                let index = rec.message(message);
                rec.stamp(index, time(&state["time"]["start"]));
                // V1 called this field callID, with `id` naming the part.
                let id = owned(&part["callID"]).or_else(|| owned(&part["id"]));
                let id = id.unwrap_or_else(|| format!("call_{}", rec.calls.len() + 1));
                rec.call(index, &id, text(part, "tool"), state["input"].clone());
                let mut extra = Map::new();
                let span = &state["time"];
                if let (Some(start), Some(end)) = (span["start"].as_u64(), span["end"].as_u64()) {
                    extra.insert("duration_ms".into(), end.saturating_sub(start).into());
                }
                let content = if state["status"] == "error" {
                    extra.insert("is_error".into(), true.into());
                    error_text(&state["error"])
                } else {
                    flatten(&state["output"])
                };
                rec.result(&id, content, extra);
            }
            "step_finish" => {
                let index = rec.message(message);
                rec.stamp(index, time(&v["timestamp"]));
                if let Some(reason) = part["reason"].as_str() {
                    rec.annotate(index, "finish_reason", reason.into());
                }
                let tokens = &part["tokens"];
                if tokens.is_object() {
                    let reasoning = number(tokens, "reasoning");
                    let usage = Usage {
                        input: number(tokens, "input"),
                        cache_read: number(&tokens["cache"], "read"),
                        cache_write: number(&tokens["cache"], "write"),
                        // OpenCode counts visible output and reasoning apart.
                        output: number(tokens, "output") + reasoning,
                        reasoning,
                        cost: part["cost"].as_f64(),
                        ..Default::default()
                    };
                    rec.charge(message, None, usage);
                }
            }
            "error" => {
                let index = rec.error(error_text(&v["error"]));
                rec.stamp(index, time(&v["timestamp"]));
            }
            "retry" => {
                let note = format!(
                    "retrying (attempt {}): {}",
                    number(v, "attempt"),
                    error_text(&v["error"])
                );
                let index = rec.push(StepKind::System, note);
                rec.stamp(index, time(&v["timestamp"]));
            }
            _ => {}
        }
    }

    /// `claude --output-format stream-json --verbose`: one `assistant` event per
    /// content block, all blocks of a response sharing `message.id`.
    fn claude(&mut self, v: &Value) {
        let rec = &mut self.rec;
        if rec.session.is_none() {
            rec.session = owned(&v["session_id"]);
        }
        let message = &v["message"];
        let parent = v["parent_tool_use_id"].as_str();
        let at = time(&v["timestamp"]);
        match (text(v, "type"), text(v, "subtype")) {
            ("system", "init") => {
                if let Some(model) = owned(&v["model"]) {
                    rec.model = Some(model);
                }
                rec.version = owned(&v["claude_code_version"]);
            }
            ("system", "api_retry") => {
                let note = format!(
                    "retrying (attempt {}): {}",
                    number(v, "attempt"),
                    error_text(&v["error"])
                );
                let index = rec.push(StepKind::System, note);
                rec.stamp(index, at);
            }
            ("assistant", _) => {
                let id = owned(&message["id"]).or_else(|| owned(&v["uuid"]));
                let id = id.unwrap_or_else(|| {
                    self.sequence += 1;
                    format!("message-{}", self.sequence)
                });
                let index = rec.message(&id);
                rec.stamp(index, at);
                for block in list(message, "content") {
                    match text(block, "type") {
                        "text" => append_message(&mut rec.steps[index], text(block, "text")),
                        "thinking" => {
                            append_reasoning(&mut rec.steps[index], text(block, "thinking"))
                        }
                        "tool_use" | "server_tool_use" | "mcp_tool_use" => rec.call(
                            index,
                            text(block, "id"),
                            text(block, "name"),
                            block["input"].clone(),
                        ),
                        kind if kind.ends_with("tool_result") => {
                            claude_result(rec, block);
                        }
                        _ => {}
                    }
                }
                if let Some(parent) = parent {
                    rec.annotate(index, "parent_tool_call_id", parent.into());
                }
                // Locally synthesized messages (such as API errors) are not requests.
                let model = message["model"].as_str().filter(|m| *m != "<synthetic>");
                if v["error"].is_string() || v["isApiErrorMessage"] == true {
                    rec.steps[index]
                        .extra
                        .get_or_insert_with(StepExtra::default)
                        .kind = Some(StepKind::Error);
                } else if let Some(model) = model {
                    if rec.model.is_none() && parent.is_none() {
                        rec.model = Some(model.into());
                    }
                    if message["usage"].is_object() {
                        rec.charge(&id, Some(model), claude_usage(&message["usage"]));
                    }
                }
            }
            ("user", _) => {
                let content = &message["content"];
                let mut prose = String::new();
                match content {
                    Value::Array(blocks) => {
                        for block in blocks {
                            if text(block, "type") == "tool_result" {
                                claude_result(rec, block);
                            } else {
                                append(&mut prose, &flatten(block));
                            }
                        }
                    }
                    other => prose = flatten(other),
                }
                if !prose.is_empty() {
                    let index = rec.push(StepKind::User, prose);
                    rec.stamp(index, at);
                    if let Some(parent) = parent {
                        rec.annotate(index, "parent_tool_call_id", parent.into());
                    }
                }
            }
            ("result", subtype) => {
                claude_totals(rec, v);
                if v["is_error"] == true {
                    let errors = list(v, "errors");
                    let message = owned(&v["result"]).unwrap_or_else(|| {
                        if errors.is_empty() {
                            subtype.to_owned()
                        } else {
                            errors.iter().map(flatten).collect::<Vec<_>>().join("\n")
                        }
                    });
                    // An API error already appeared as the final assistant message.
                    rec.error(message);
                }
            }
            _ => {}
        }
    }

    /// `codex exec --json`: thread items without model-response boundaries.
    fn codex(&mut self, v: &Value) {
        let rec = &mut self.rec;
        match text(v, "type") {
            "thread.started" => rec.session = owned(&v["thread_id"]),
            "turn.completed" => {
                // Codex resets this count after each turn.
                self.sequence += 1;
                let key = format!("turn-{}", self.sequence);
                rec.charge(&key, None, codex_usage(&v["usage"]));
            }
            "turn.failed" => {
                rec.error(error_text(&v["error"]));
            }
            "error" => {
                rec.error(error_text(v));
            }
            "item.started" | "item.updated" | "item.completed" => {
                let done = v["type"] == "item.completed";
                self.codex_item(&v["item"], done);
            }
            _ => {}
        }
    }

    fn codex_item(&mut self, item: &Value, done: bool) {
        let rec = &mut self.rec;
        let id = text(item, "id");
        let (name, arguments) = match text(item, "type") {
            "agent_message" => {
                let index = rec.message(id);
                rec.steps[index].message = text(item, "text").into();
                return;
            }
            "reasoning" => {
                let index = rec.message(id);
                rec.steps[index].reasoning_content = Some(text(item, "text").into());
                return;
            }
            // Such as missing metadata for a model Codex does not list.
            "error" if item["severity"] == "warning" => {
                rec.push(StepKind::System, error_text(item));
                return;
            }
            "error" => {
                rec.error(error_text(item));
                return;
            }
            // Things that happened to the thread, not calls the model made.
            kind @ ("hook_prompt" | "sub_agent_activity" | "function_call_output") => {
                if done {
                    let detail = [&item["kind"], &item["name"]]
                        .into_iter()
                        .find_map(Value::as_str);
                    let note = match detail {
                        Some(detail) => format!("{kind}: {detail}"),
                        None => kind.to_owned(),
                    };
                    rec.push(StepKind::System, note);
                }
                return;
            }
            // Codex withholds the inputs and outputs of these.
            "tool_call" => (text(item, "tool").to_owned(), Value::Null),
            "command_execution" => ("shell".into(), json!({"command": item["command"]})),
            "file_change" => ("apply_patch".into(), json!({"changes": item["changes"]})),
            "web_search" => (
                "web_search".into(),
                json!({"query": item["query"], "action": item["action"]}),
            ),
            "todo_list" => ("update_plan".into(), json!({"items": item["items"]})),
            "mcp_tool_call" => (
                format!("{}.{}", text(item, "server"), text(item, "tool")),
                item["arguments"].clone(),
            ),
            "collab_tool_call" => (
                text(item, "tool").to_owned(),
                json!({"prompt": item["prompt"], "receivers": item["receiver_thread_ids"]}),
            ),
            // Newer item types: keep the payload instead of dropping the action.
            other => (other.to_owned(), item.clone()),
        };
        let index = rec.message(id);
        rec.call(index, id, &name, arguments);
        if !done {
            return;
        }
        let mut extra = Map::new();
        let status = text(item, "status");
        if !item["exit_code"].is_null() {
            extra.insert("exit_code".into(), item["exit_code"].clone());
        }
        if matches!(status, "failed" | "declined" | "interrupted") {
            extra.insert("is_error".into(), true.into());
        }
        let content = match text(item, "type") {
            "command_execution" => text(item, "aggregated_output").to_owned(),
            "mcp_tool_call" if !item["error"].is_null() => error_text(&item["error"]),
            "mcp_tool_call" => flatten(&item["result"]["content"]),
            "collab_tool_call" => flatten(&item["agents_states"]),
            "web_search" => flatten(&item["results"]),
            _ => status.to_owned(),
        };
        rec.result(id, content, extra);
    }

    /// `pi --mode json`: streaming blocks, then an authoritative `message_end`.
    fn pi(&mut self, v: &Value) {
        let message = &v["message"];
        match text(v, "type") {
            "session" => self.rec.session = owned(&v["id"]),
            "message_start" if message["role"] == "assistant" => {
                self.pi_begin();
            }
            "message_update" => {
                let key = match &self.pi_open {
                    Some(key) => key.clone(),
                    None => self.pi_begin(),
                };
                let update = &v["assistantMessageEvent"];
                // Only finished blocks: re-sending the step per delta is quadratic.
                let block = match text(update, "type") {
                    "text_end" => json!({"type": "text", "text": update["content"]}),
                    "thinking_end" => json!({"type": "thinking", "thinking": update["content"]}),
                    "toolcall_end" => update["toolCall"].clone(),
                    _ => Value::Null,
                };
                if !block.is_null() {
                    self.pi_blocks.insert(number(update, "contentIndex"), block);
                    let blocks: Vec<_> = self.pi_blocks.values().cloned().collect();
                    let index = self.rec.message(&key);
                    pi_content(&mut self.rec, index, &blocks);
                }
                if number(&v["usage"], "totalTokens") > 0 {
                    self.rec.charge(&key, None, pi_usage(&v["usage"]));
                }
            }
            "message_end" => self.pi_message(message),
            "tool_execution_end" => {
                let mut extra = Map::new();
                if let Some(ms) = v["durationMs"].as_f64() {
                    extra.insert("duration_ms".into(), (ms.max(0.).round() as u64).into());
                }
                if v["isError"] == true {
                    extra.insert("is_error".into(), true.into());
                }
                let content = flatten(&v["result"]["content"]);
                self.rec.result(text(v, "toolCallId"), content, extra);
            }
            "auto_retry_start" => {
                let note = format!(
                    "retrying (attempt {}): {}",
                    number(v, "attempt"),
                    text(v, "errorMessage")
                );
                self.rec.push(StepKind::System, note);
            }
            "compaction_end" => {
                if let Some(message) = owned(&v["errorMessage"]) {
                    self.rec.error(message);
                } else if v["result"].is_object() {
                    self.sequence += 1;
                    let key = format!("compaction-{}", self.sequence);
                    let summary = text(&v["result"], "summary");
                    let index = self.rec.push(StepKind::System, summary);
                    self.rec.annotate(index, "compaction", true.into());
                    self.rec.messages.insert(key.clone(), index);
                    if v["result"]["usage"].is_object() {
                        self.rec.charge(&key, None, pi_usage(&v["result"]["usage"]));
                    }
                }
            }
            _ => {}
        }
    }

    fn pi_begin(&mut self) -> String {
        self.sequence += 1;
        let key = format!("message-{}", self.sequence);
        self.pi_blocks.clear();
        self.pi_open = Some(key.clone());
        self.rec.message(&key);
        key
    }

    fn pi_message(&mut self, message: &Value) {
        let at = time(&message["timestamp"]);
        match text(message, "role") {
            "assistant" => {
                let key = match self.pi_open.take() {
                    Some(key) => key,
                    None => {
                        let key = self.pi_begin();
                        self.pi_open = None;
                        key
                    }
                };
                let rec = &mut self.rec;
                let index = rec.message(&key);
                rec.stamp(index, at);
                pi_content(rec, index, list(message, "content"));
                let model = ["responseModel", "model"]
                    .iter()
                    .find_map(|k| owned(&message[*k]))
                    .map(|model| match text(message, "provider") {
                        "" => model,
                        provider => format!("{provider}/{model}"),
                    });
                if model.is_some() {
                    rec.model.clone_from(&model);
                }
                if message["usage"].is_object() {
                    rec.charge(&key, model.as_deref(), pi_usage(&message["usage"]));
                }
                let reason = text(message, "stopReason");
                if !reason.is_empty() {
                    rec.annotate(index, "finish_reason", reason.into());
                }
                if matches!(reason, "error" | "aborted") {
                    let step = &mut rec.steps[index];
                    append_message(step, message["errorMessage"].as_str().unwrap_or(reason));
                    step.extra.get_or_insert_with(StepExtra::default).kind = Some(StepKind::Error);
                }
            }
            "toolResult" => {
                let mut extra = Map::new();
                if message["isError"] == true {
                    extra.insert("is_error".into(), true.into());
                }
                let id = text(message, "toolCallId");
                self.rec.result(id, flatten(&message["content"]), extra);
                // Model work nested inside a tool is billed outside the main loop.
                if message["usage"].is_object() {
                    let key = format!("tool-{id}");
                    self.rec.charge(&key, None, pi_usage(&message["usage"]));
                }
            }
            role @ ("user" | "system") => {
                let kind = if role == "user" {
                    StepKind::User
                } else {
                    StepKind::System
                };
                let index = self.rec.push(kind, flatten(&message["content"]));
                self.rec.stamp(index, at);
            }
            _ => {}
        }
    }

    /// Batch lines into steps, bounded so that live re-sends stay cheap.
    fn plain(&mut self, line: &str) {
        const LINES: usize = 32;
        const BYTES: usize = 4096;
        let line = clean(line);
        let full = self.plain_lines >= LINES
            || self
                .rec
                .steps
                .last()
                .and_then(AtifStep::output)
                .is_some_and(|m| m.len() + line.len() > BYTES);
        if self.rec.steps.is_empty() || full {
            if line.is_empty() {
                return;
            }
            self.rec.push(StepKind::Assistant, line);
            self.plain_lines = 1;
            return;
        }
        let index = self.rec.steps.len() - 1;
        if let Value::String(message) = &mut self.rec.steps[index].message {
            message.push('\n');
            message.push_str(&line);
        }
        self.plain_lines += 1;
        self.rec.dirty.insert(index);
    }
}

impl StreamParser for Parser {
    fn set_model(&mut self, model: &str) {
        if !model.is_empty() {
            self.rec.requested = Some(model.into());
            self.rec.model.get_or_insert_with(|| model.into());
        }
    }
    fn parse_line(&mut self, line: &str) -> Vec<ParserEvent> {
        self.consume(line);
        self.rec.drain()
    }
    fn finish(&mut self) -> Vec<ParserEvent> {
        self.rec.diagnose_empty();
        self.rec.drain()
    }
    fn steps(&self) -> &[AtifStep] {
        &self.rec.steps
    }
    fn usage(&self) -> TokenUsage {
        self.rec.usage()
    }
}

/// Drop terminal escapes and everything a carriage return overwrote.
fn clean(line: &str) -> String {
    static ANSI: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
            .expect("valid pattern")
    });
    let line = ANSI.replace_all(line, "");
    line.rsplit('\r').next().unwrap_or_default().to_owned()
}

fn claude_result(rec: &mut Recorder, block: &Value) {
    let mut extra = Map::new();
    if block["is_error"] == true {
        extra.insert("is_error".into(), true.into());
    }
    let id = text(block, "tool_use_id");
    rec.result(id, flatten(&block["content"]), extra);
}

fn claude_usage(u: &Value) -> Usage {
    Usage {
        input: number(u, "input_tokens"),
        cache_read: number(u, "cache_read_input_tokens"),
        cache_write: number(u, "cache_creation_input_tokens"),
        cache_write_1h: number(&u["cache_creation"], "ephemeral_1h_input_tokens"),
        output: number(u, "output_tokens"),
        reasoning: number(&u["output_tokens_details"], "thinking_tokens"),
        ..Default::default()
    }
}

/// The closing `result` event is authoritative: per-message usage is sampled
/// when a block starts. `modelUsage` also covers subagents, unlike `usage`.
///
/// Its cost is computed locally, and a model Claude Code does not know is billed
/// at a Claude rate, so the cost of any other model is dropped here.
fn claude_totals(rec: &mut Recorder, v: &Value) {
    let cost = |model: Option<&str>, cost: &Value| {
        let slug = model.and_then(|m| m.rsplit('/').next());
        cost.as_f64()
            .filter(|_| slug.is_none_or(|slug| slug.starts_with("claude")))
    };
    let reasoning = rec.charges.values().map(|c| c.usage.reasoning).sum();
    let mut totals: Vec<Charge> = v["modelUsage"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(model, u)| Charge {
            model: Some(model.clone()),
            usage: Usage {
                input: number(u, "inputTokens"),
                cache_read: number(u, "cacheReadInputTokens"),
                cache_write: number(u, "cacheCreationInputTokens"),
                output: number(u, "outputTokens"),
                cost: cost(Some(model), &u["costUSD"]),
                aggregate: true,
                ..Default::default()
            },
        })
        .collect();
    if totals.is_empty() && v["usage"].is_object() {
        let mut usage = claude_usage(&v["usage"]);
        usage.cost = cost(rec.model.as_deref(), &v["total_cost_usd"]);
        usage.aggregate = true;
        totals.push(Charge {
            model: rec.model.clone(),
            usage,
        });
    }
    // A run that failed before its first request reports all zeroes.
    if totals
        .iter()
        .all(|c| c.usage.prompt() + c.usage.output == 0)
    {
        return;
    }
    totals[0].usage.reasoning = reasoning;
    rec.totals = Some(totals);
    rec.usage_dirty = true;
}

fn codex_usage(u: &Value) -> Usage {
    let cache_read = number(u, "cached_input_tokens");
    let cache_write = number(u, "cache_write_input_tokens");
    Usage {
        // Codex's input count includes both cache classes.
        input: number(u, "input_tokens").saturating_sub(cache_read + cache_write),
        cache_read,
        cache_write,
        output: number(u, "output_tokens"),
        reasoning: number(u, "reasoning_output_tokens"),
        aggregate: true,
        ..Default::default()
    }
}

fn pi_usage(u: &Value) -> Usage {
    Usage {
        input: number(u, "input"),
        cache_read: number(u, "cacheRead"),
        cache_write: number(u, "cacheWrite"),
        cache_write_1h: number(u, "cacheWrite1h"),
        output: number(u, "output"),
        reasoning: number(u, "reasoning"),
        cost: u["cost"]["total"].as_f64(),
        ..Default::default()
    }
}

/// Replace a step's content with the given blocks, keeping its observations.
fn pi_content(rec: &mut Recorder, index: usize, blocks: &[Value]) {
    let step = &mut rec.steps[index];
    step.message = "".into();
    step.reasoning_content = None;
    for block in blocks {
        let step = &mut rec.steps[index];
        match text(block, "type") {
            "text" => append_message(step, text(block, "text")),
            "thinking" => append_reasoning(step, text(block, "thinking")),
            "toolCall" => rec.call(
                index,
                text(block, "id"),
                text(block, "name"),
                block["arguments"].clone(),
            ),
            _ => {}
        }
    }
}

// ------------------------------------------------------------ extra files

fn trial_model(dir: &Path) -> Option<String> {
    let bytes = std::fs::read(dir.join("trial.json")).ok()?;
    owned(&serde_json::from_slice::<Value>(&bytes).ok()?["model"])
}

impl Recorder {
    /// Codex's own session file names the model and records usage after every
    /// request. Only this thread's file is read: subagent threads get their own,
    /// and a reused Codex home may hold unrelated ones.
    fn read_codex_rollout(&mut self, dir: &Path) {
        use std::io::{BufRead, BufReader};
        let Some(thread) = self.session.clone() else {
            return;
        };
        let suffix = format!("{thread}.jsonl");
        let rollout = walkdir::WalkDir::new(dir)
            .into_iter()
            .filter_map(Result::ok)
            .find(|e| {
                let name = e.file_name().to_string_lossy();
                e.file_type().is_file() && name.starts_with("rollout-") && name.ends_with(&suffix)
            });
        let Some(file) = rollout.and_then(|e| std::fs::File::open(e.path()).ok()) else {
            return;
        };
        // The running total can restart at a compaction, so add up its increases.
        let mut previous = Usage::default();
        let mut spent: Option<Usage> = None;
        for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
            let Ok(v) = serde_json::from_slice::<Value>(&line) else {
                continue; // a killed run may leave a partial last record
            };
            let payload = &v["payload"];
            match text(&v, "type") {
                "session_meta" => {
                    self.version = owned(&payload["cli_version"]).or(self.version.take())
                }
                "turn_context" => self.model = owned(&payload["model"]).or(self.model.take()),
                "event_msg" if payload["type"] == "token_count" => {
                    let total = &payload["info"]["total_token_usage"];
                    if total.is_object() {
                        let total = codex_usage(total);
                        let sum = spent.get_or_insert(Usage {
                            aggregate: true,
                            ..Default::default()
                        });
                        sum.input += total.input.saturating_sub(previous.input);
                        sum.cache_read += total.cache_read.saturating_sub(previous.cache_read);
                        sum.cache_write += total.cache_write.saturating_sub(previous.cache_write);
                        sum.output += total.output.saturating_sub(previous.output);
                        sum.reasoning += total.reasoning.saturating_sub(previous.reasoning);
                        previous = total;
                    }
                }
                _ => {}
            }
        }
        // Turns were charged before the model was known.
        for charge in self.charges.values_mut() {
            charge.model.clone_from(&self.model);
        }
        if self.charges.is_empty()
            && let Some(usage) = spent
        {
            self.charge("thread", None, usage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(events: &[Value]) -> String {
        events.iter().map(|e| format!("{e}\n")).collect()
    }
    fn run(harness: &str, events: &[Value]) -> (AtifTrajectory, TokenUsage) {
        run_in(harness, events, Path::new("/nonexistent"))
    }
    /// Also checks that replaying live events by `step_id` gives the final steps.
    fn run_in(harness: &str, events: &[Value], dir: &Path) -> (AtifTrajectory, TokenUsage) {
        let raw = log(events);
        let done = finalize(harness, "pin", &raw, dir).unwrap();
        let mut live = create_parser(harness);
        let mut seen = BTreeMap::new();
        let mut emitted: Vec<_> = raw.lines().flat_map(|l| live.parse_line(l)).collect();
        emitted.extend(live.finish());
        for event in emitted {
            if let ParserEvent::Step(step) = event {
                seen.insert(step.step_id, *step);
            }
        }
        assert_eq!(seen.into_values().collect::<Vec<_>>(), live.steps());
        assert_eq!(live.steps().len(), done.0.steps.len());
        done
    }
    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    fn opencode_events(cost: f64) -> Vec<Value> {
        let part = |mut p: Value| {
            p["messageID"] = "msg_1".into();
            p["sessionID"] = "ses_1".into();
            p
        };
        let event = |kind: &str, p: Value| json!({"type":kind,"timestamp":1766620800000_i64,"sessionID":"ses_1","part":part(p)});
        vec![
            event("step_start", json!({"id":"prt_1","type":"step-start"})),
            event(
                "text",
                json!({"id":"prt_2","type":"text","text":"look","time":{"start":1766620800000_i64,"end":1766620800100_i64}}),
            ),
            event(
                "text",
                json!({"id":"prt_2","type":"text","text":"ing","time":{"start":1766620800000_i64,"end":1766620800100_i64}}),
            ),
            event(
                "tool_use",
                json!({"partID":"prt_3","type":"tool","id":"c1","tool":"shell","state":{"status":"completed","input":{"command":"ls"},"output":"a.rs","time":{"start":1000,"end":1250}}}),
            ),
            event(
                "tool_use",
                json!({"partID":"prt_4","type":"tool","id":"c2","tool":"read","state":{"status":"error","input":{},"error":"missing path","time":{"start":1000,"end":1100}}}),
            ),
            event(
                "step_finish",
                json!({"id":"prt_5","type":"step-finish","reason":"tool-calls","cost":cost,"tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":1000,"write":10}}}),
            ),
        ]
    }

    #[test]
    fn opencode_groups_parallel_tools() {
        let (t, u) = run("opencode", &opencode_events(0.5));
        assert_eq!(t.session_id, "ses_1");
        assert_eq!(t.steps.len(), 1);
        let step = &t.steps[0];
        assert_eq!(step.kind(), StepKind::ToolCall);
        assert_eq!(step.message, "looking");
        assert_eq!(step.tool_calls.len(), 2);
        let results = &step.observation.as_ref().unwrap().results;
        assert_eq!(results[0].content, "a.rs");
        assert_eq!(results[1].content, "missing path");
        assert_eq!(results[1].fields["extra"]["is_error"], true);
        assert_eq!(step.extra.as_ref().unwrap().duration_ms, Some(250));
        assert_eq!(step.timestamp.as_deref(), Some("2025-12-25T00:00:00.000Z"));
        assert_eq!(
            (u.tokens_in, u.tokens_out, u.tokens_reasoning),
            (1110, 25, 5)
        );
        assert_eq!((u.tokens_cache_read, u.tokens_cache_write), (1000, 10));
        assert_eq!((u.cost_usd, u.cost_source.as_str()), (0.5, COST_REPORTED));
    }

    #[test]
    fn zero_cost_is_estimated_only_when_priced() {
        let dir = tempfile::tempdir().unwrap();
        let source = |model: &str| {
            std::fs::write(
                dir.path().join("trial.json"),
                json!({"model":model}).to_string(),
            )
            .unwrap();
            run_in("opencode", &opencode_events(0.), dir.path())
        };
        let (t, u) = source("openai/gpt-6.2-sol#high");
        assert_eq!(u.cost_source, COST_ESTIMATED);
        close(
            u.cost_usd,
            (100. * 2. + 1000. * 0.1 + 10. * 2.5 + 25. * 10.) / 1e6,
        );
        let metrics = &t.fields["final_metrics"];
        assert_eq!(metrics["extra"]["pricing_snapshot"], PRICING_SNAPSHOT);
        assert_eq!(source("llama/gpt-6.2-sol").1.cost_source, COST_REPORTED);
        assert_eq!(source("claude-agent/haiku").1.cost_source, COST_UNKNOWN);
    }

    fn claude_events() -> Vec<Value> {
        let usage = json!({"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":3,"cache_creation":{"ephemeral_1h_input_tokens":100}});
        let assistant = |block: Value| json!({"type":"assistant","session_id":"s","parent_tool_use_id":null,"message":{"id":"m1","model":"claude-opus-5-6","content":[block],"usage":usage}});
        vec![
            json!({"type":"system","subtype":"init","session_id":"s","model":"claude-opus-5-6","claude_code_version":"2.1.358"}),
            assistant(json!({"type":"thinking","thinking":"hmm","signature":"x"})),
            assistant(json!({"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}})),
            assistant(
                json!({"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"x.png"}}),
            ),
            json!({"type":"user","session_id":"s","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":[{"type":"image","source":{"media_type":"image/png","data":"AAAA"}}]}]}}),
            json!({"type":"user","session_id":"s","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"boom","is_error":true}]}}),
        ]
    }

    #[test]
    fn claude_blocks_share_a_step_and_usage() {
        // Killed before `result`: usage repeated on every block counts once.
        let (t, u) = run("claude-code", &claude_events());
        assert_eq!(t.agent.version, "2.1.358");
        assert_eq!(t.steps.len(), 1);
        assert_eq!(t.steps[0].reasoning_content.as_deref(), Some("hmm"));
        let results = &t.steps[0].observation.as_ref().unwrap().results;
        assert_eq!(results[0].content, "[image image/png]");
        assert_eq!(results[1].source_call_id.as_deref(), Some("t1"));
        assert_eq!((u.tokens_in, u.tokens_out), (1110, 3));
        assert_eq!(u.cost_source, COST_ESTIMATED);
        close(
            u.cost_usd,
            (10. * 4. + 100. * 8. + 1000. * 0.2 + 3. * 20.) / 1e6,
        );
    }

    #[test]
    fn claude_result_totals_win() {
        let mut events = claude_events();
        events.push(json!({"type":"result","subtype":"error_max_turns","is_error":true,"session_id":"s","total_cost_usd":0.3,"usage":{"input_tokens":1},"modelUsage":{
            "claude-opus-5-6":{"inputTokens":10,"outputTokens":50,"cacheReadInputTokens":1000,"cacheCreationInputTokens":100,"costUSD":0.2},
            "claude-haiku-5-5":{"inputTokens":7,"outputTokens":1,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"costUSD":0.1}}}));
        let (t, u) = run("claude-code", &events);
        assert_eq!((u.tokens_in, u.tokens_out), (1117, 51));
        close(u.cost_usd, 0.3);
        assert_eq!(u.cost_source, COST_REPORTED);
        let last = t.steps.last().unwrap();
        assert_eq!(
            (last.kind(), last.output()),
            (StepKind::Error, Some("error_max_turns"))
        );
    }

    fn codex_events() -> Vec<Value> {
        vec![
            json!({"type":"thread.started","thread_id":"019e"}),
            json!({"type":"turn.started"}),
            json!({"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"checking"}}),
            json!({"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"ls","aggregated_output":"","exit_code":null,"status":"in_progress"}}),
            json!({"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"ls","aggregated_output":"x\n","exit_code":2,"status":"failed"}}),
        ]
    }

    #[test]
    fn codex_items_and_failures() {
        let mut events = codex_events();
        events.push(json!({"type":"error","message":"quota"}));
        events.push(json!({"type":"turn.failed","error":{"message":"quota"}}));
        let (t, u) = run("codex", &events);
        assert_eq!(t.steps.len(), 3);
        assert_eq!(t.steps[1].tool_name(), Some("shell"));
        let result = &t.steps[1].observation.as_ref().unwrap().results[0];
        assert_eq!(result.content, "x\n");
        assert_eq!(
            result.fields["extra"],
            json!({"exit_code":2,"is_error":true})
        );
        assert_eq!(t.steps[2].kind(), StepKind::Error);
        assert_eq!(u, TokenUsage::default());
        assert!(t.fields["final_metrics"].get("total_cost_usd").is_none());
    }

    /// Item shapes from codex-rs/exec/src/exec_events.rs at rust-v0.180.0.
    #[test]
    fn codex_untyped_items_and_warnings() {
        let item = |v: Value| json!({"type":"item.completed","item":v});
        let events = [
            json!({"type":"thread.started","thread_id":"t"}),
            item(
                json!({"id":"item_0","type":"error","message":"Model metadata for `~deepseek/deepseek-flash-latest` not found.","severity":"warning"}),
            ),
            json!({"type":"item.started","item":{"id":"item_1","type":"tool_call","tool":"exec"}}),
            item(json!({"id":"item_1","type":"tool_call","tool":"exec"})),
            item(json!({"id":"item_2","type":"hook_prompt"})),
            item(json!({"id":"item_3","type":"sub_agent_activity","kind":"interrupted"})),
            item(
                json!({"id":"item_4","type":"web_search","call_id":"ws","query":"q","action":{"type":"other"},"results":[{"type":"text","text":"hit"}]}),
            ),
            item(
                json!({"id":"item_5","type":"collab_tool_call","tool":"wait","sender_thread_id":"t","receiver_thread_ids":[],"prompt":null,"agents_states":{},"status":"interrupted"}),
            ),
            item(json!({"id":"item_6","type":"error","message":"model rerouted"})),
        ];
        let (t, _) = run("codex", &events);
        let kinds: Vec<_> = t.steps.iter().map(AtifStep::kind).collect();
        assert_eq!(
            kinds,
            [
                StepKind::System,
                StepKind::ToolCall,
                StepKind::System,
                StepKind::System,
                StepKind::ToolCall,
                StepKind::ToolCall,
                StepKind::Error,
            ]
        );
        assert_eq!(t.steps[1].tool_name(), Some("exec"));
        assert_eq!(t.steps[3].message, "sub_agent_activity: interrupted");
        let result = |i: usize| &t.steps[i].observation.as_ref().unwrap().results[0];
        assert_eq!(result(4).content, "hit");
        assert_eq!(result(5).fields["extra"]["is_error"], true);
    }

    #[test]
    fn codex_turn_usage_adds_up() {
        let mut events = codex_events();
        for n in [10, 20] {
            events.push(json!({"type":"turn.completed","usage":{"input_tokens":n,"cached_input_tokens":0,"output_tokens":1,"reasoning_output_tokens":0}}));
        }
        let (_, u) = run("codex", &events);
        assert_eq!((u.tokens_in, u.tokens_out), (30, 2));
    }

    #[test]
    fn codex_rollout_survives_a_counter_reset() {
        let dir = tempfile::tempdir().unwrap();
        let count = |n: u64| json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":n,"cached_input_tokens":0,"output_tokens":n}}}});
        let rollout = log(&[count(100), count(400), count(50), count(80)]);
        std::fs::write(dir.path().join("rollout-x-019e.jsonl"), rollout).unwrap();
        let (_, u) = run_in("codex", &codex_events(), dir.path());
        // 400 before the reset, then the 30 added after it.
        assert_eq!((u.tokens_in, u.tokens_out), (430, 430));
    }

    /// Claude Code prices models it does not know as if they were Claude.
    #[test]
    fn claude_cost_is_ignored_for_other_models() {
        let run_as = |requested: &str, model: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("trial.json"),
                json!({"model":requested}).to_string(),
            )
            .unwrap();
            let events = [
                json!({"type":"system","subtype":"init","session_id":"s","model":model}),
                json!({"type":"result","subtype":"success","is_error":false,"session_id":"s","total_cost_usd":9.0,"modelUsage":{
                    model:{"inputTokens":1_000_000,"outputTokens":0,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"costUSD":9.0}}}),
            ];
            let usage = run_in("claude-code", &events, dir.path()).1;
            (usage.cost_usd, usage.cost_source)
        };
        let flash = "~deepseek/deepseek-flash-latest";
        let list = price(flash).unwrap().base.input;
        assert_eq!(run_as(flash, flash), (list, COST_ESTIMATED.into()));
        assert_eq!(run_as("llama/qwen", "qwen"), (0., COST_ESTIMATED.into()));
        assert_eq!(
            run_as("openrouter/x/new", "x/new"),
            (0., COST_UNKNOWN.into())
        );
        assert_eq!(
            run_as("claude-opus-5-6", "claude-opus-5-6"),
            (9., COST_REPORTED.into())
        );
    }

    #[test]
    fn alias_prices_the_dated_model_it_resolves_to() {
        let mut parser = Parser::new("claude-code");
        parser.set_model("~deepseek/deepseek-flash-latest#high");
        let dated = "deepseek/deepseek-v4.1-flash-20261214";
        assert_eq!(price(dated), None);
        assert_eq!(
            parser.rec.billed(Some(dated)),
            Some("~deepseek/deepseek-flash-latest#high")
        );
        // Another vendor's model, such as a subagent's, is not the alias.
        assert_eq!(parser.rec.billed(Some("x/new")), Some("x/new"));
    }

    #[test]
    fn codex_rollout_fills_model_and_missing_usage() {
        let dir = tempfile::tempdir().unwrap();
        let day = dir.path().join("sessions/2026/12/25");
        std::fs::create_dir_all(&day).unwrap();
        let count = |n: u64| json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":n,"cached_input_tokens":n / 2,"output_tokens":100,"reasoning_output_tokens":40}}}});
        let rollout = log(&[
            json!({"type":"session_meta","payload":{"cli_version":"0.180.0"}}),
            json!({"type":"turn_context","payload":{"model":"gpt-6.2-sol"}}),
            count(1000),
            count(1_000_000),
        ]);
        std::fs::write(day.join("rollout-x-019e.jsonl"), rollout + "{\"type\":\"ev").unwrap();
        std::fs::write(day.join("rollout-x-other.jsonl"), log(&[count(9)])).unwrap();
        let (t, u) = run_in("codex", &codex_events(), dir.path());
        assert_eq!(t.agent.version, "0.180.0");
        assert_eq!(t.agent.model_name.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(
            (u.tokens_in, u.tokens_out, u.tokens_reasoning),
            (1_000_000, 100, 40)
        );
        // A cumulative total must not trip the per-request long-context tier.
        close(u.cost_usd, 0.5 * 2. + 0.5 * 0.1 + 100. * 10. / 1e6);
        assert_eq!(u.cost_source, COST_ESTIMATED);

        let mut events = codex_events();
        events.push(json!({"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":1}}));
        assert_eq!(run_in("codex", &events, dir.path()).1.tokens_in, 10);
    }

    #[test]
    fn pi_streams_then_settles() {
        let usage = json!({"input":100,"output":20,"cacheRead":50,"cacheWrite":0,"reasoning":4,"totalTokens":170,"cost":{"total":0.01}});
        let call = json!({"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls"}});
        let events = [
            json!({"type":"session","version":3,"id":"uuid"}),
            json!({"type":"message_end","message":{"role":"user","content":"fix it","timestamp":1766620800000_i64}}),
            json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
            json!({"type":"message_update","usage":{"input":100,"output":1,"totalTokens":101,"cost":{"total":0}},"assistantMessageEvent":{"type":"text_end","contentIndex":0,"content":"ok"}}),
            json!({"type":"message_update","usage":{},"assistantMessageEvent":{"type":"toolcall_end","contentIndex":1,"toolCall":call}}),
            json!({"type":"message_end","message":{"role":"assistant","provider":"openai","model":"gpt-6.2-sol","content":[{"type":"text","text":"ok"},call],"usage":usage,"stopReason":"toolUse","timestamp":1766620800000_i64}}),
            json!({"type":"tool_execution_end","toolCallId":"c1","toolName":"bash","result":{"content":[{"type":"text","text":"a.rs"}]},"isError":false,"durationMs":12.4}),
            json!({"type":"message_end","message":{"role":"toolResult","toolCallId":"c1","content":[{"type":"text","text":"a.rs"}],"isError":false}}),
            json!({"type":"turn_end","message":{"role":"assistant"},"toolResults":[]}),
            json!({"type":"message_end","message":{"role":"assistant","provider":"openai","model":"gpt-6.2-sol","content":[],"stopReason":"error","errorMessage":"529 overloaded"}}),
        ];
        let (t, u) = run("pi", &events);
        assert_eq!(t.agent.model_name.as_deref(), Some("openai/gpt-6.2-sol"));
        assert_eq!(t.steps.len(), 3);
        assert_eq!(t.steps[1].message, "ok");
        assert_eq!(t.steps[1].tool_calls.len(), 1);
        let results = &t.steps[1].observation.as_ref().unwrap().results;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].fields["extra"]["duration_ms"], 12);
        assert_eq!(
            (t.steps[2].kind(), t.steps[2].output()),
            (StepKind::Error, Some("529 overloaded"))
        );
        assert_eq!(
            (u.tokens_in, u.tokens_out, u.tokens_reasoning),
            (150, 20, 4)
        );
        assert_eq!((u.cost_usd, u.cost_source.as_str()), (0.01, COST_REPORTED));
    }

    #[test]
    fn usage_is_published_live_and_only_on_change() {
        let mut parser = create_parser("claude-code");
        parser.set_model("claude-opus-5-6");
        let counts: Vec<_> = claude_events()
            .iter()
            .map(|e| parser.parse_line(&e.to_string()))
            .map(|e| {
                e.iter()
                    .filter(|e| matches!(e, ParserEvent::Usage(_)))
                    .count()
            })
            .collect();
        assert_eq!(counts, [0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn plaintext_is_batched_and_cleaned() {
        let raw: String = (0..70)
            .map(|i| format!("\u{1b}[32mline {i}\u{1b}[0m\r\n"))
            .collect();
        let (t, u) = finalize("oracle", "builtin", &raw, Path::new("/nonexistent")).unwrap();
        assert_eq!(t.steps.len(), 3);
        assert!(t.steps[0].output().unwrap().starts_with("line 0\nline 1\n"));
        assert!(t.steps[2].output().unwrap().ends_with("line 69"));
        assert_eq!(u.cost_source, COST_UNKNOWN);
    }

    #[test]
    fn hostile_logs_still_finalize() {
        for harness in ["opencode", "claude-code", "codex", "pi", "custom"] {
            for raw in ["", "\n\n", "{", "null", "[1]", "{\"type\":3}"] {
                finalize(harness, "", raw, Path::new("/nonexistent")).unwrap();
            }
            let events = [
                "tool_use",
                "text",
                "step_finish",
                "assistant",
                "user",
                "result",
                "item.completed",
                "turn.completed",
                "message_end",
                "message_update",
                "tool_execution_end",
                "compaction_end",
            ]
            .map(|kind| json!({"type":kind,"item":{},"message":{"role":"toolResult"}}));
            run(harness, &events);
        }
        let (t, _) = finalize("codex", "1", "sh: codex: not found\n", Path::new("/x")).unwrap();
        assert_eq!(t.steps[0].kind(), StepKind::Error);
        assert_eq!(t.steps[0].output(), Some("sh: codex: not found"));
    }

    #[test]
    fn model_spellings() {
        let opus = price("claude-opus-5-6").unwrap();
        for id in [
            "anthropic/claude-opus-5.6",
            "openrouter/anthropic/claude-opus-5.6",
            "claude-opus-5-6[1m]",
            "claude-opus-5-6-20261101",
            "litellm/claude-opus-5-6#max",
        ] {
            assert_eq!(price(id), Some(opus), "{id}");
        }
        assert!(price("openrouter/~deepseek/deepseek-flash-latest").is_some());
        assert!(price("gpt-6.2-sol-healthcare").is_none());
        let mut usage = Usage {
            input: 300_000,
            ..Default::default()
        };
        close(usage.estimate(Some("gpt-6.2-sol")).unwrap(), 1.2);
        usage.aggregate = true;
        close(usage.estimate(Some("gpt-6.2-sol")).unwrap(), 0.6);
    }
}
