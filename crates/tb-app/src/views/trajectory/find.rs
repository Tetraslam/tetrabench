//! Search beyond the open trace. `tbd`'s FTS5 index answers while it is reachable; otherwise the
//! attempts already in memory are matched here by the same rule (every word, `"a phrase"` whole).
//! Both produce `SearchHit`s, so one strip of results shows either.

use std::collections::HashSet;
use std::ops::Range;

use rune::{El, ScrollSnapAlign, ScrollSnapType, ScrollSpec, Span, Tx, col, el, rich, row, text};
use rune_ui::{Paint, interact, ornament};
use tb_core::{AtifStep, SearchHit, StepSource};

use super::{Tab, current, narrow, open_attempt, select, status_word};
use crate::app::{App, Conn, GHOST_DELAY, Press, View};
use crate::client::{Req, SEARCH_LIMIT, locate_any};
use crate::data::{self, Trial};
use crate::theme::verdict;
use crate::ui;

const LIST: &str = "find-list";
/// What the index calls each text it holds. Anything else is shown by its own name.
const STEPS: &str = "trajectory";
const DIFF: &str = "diff.patch";
const VERIFIER: &str = "verifier.log";
const AGENT: &str = "agent.log";
/// Bytes of a snippet kept ahead of its first match, so the match survives truncation.
const LEAD: usize = 32;
const SNIPPET: usize = 280;
/// Results listed. Past the best few dozen, a longer query finds faster than scrolling.
const MOST_ROWS: usize = 50;
/// Results shown while the trace has the keyboard, so it keeps the page.
const REST_ROWS: usize = 4;
/// Width of the column that says whose a result is, when they are all this task's.
const WHOSE_W: f32 = 116.0;

/// A query's words and phrases, lowercased. A text matches when it holds every one.
#[derive(Debug, Default)]
pub struct Terms {
    words: Vec<String>,
    /// The index holds no punctuation, so a query of nothing else can only be matched here.
    indexed: bool,
}

impl Terms {
    pub fn parse(q: &str) -> Self {
        let mut words: Vec<String> = Vec::new();
        for (i, part) in q.split('"').enumerate() {
            if i % 2 == 1 {
                words.push(part.trim().to_ascii_lowercase());
            } else {
                let bare = part.split_whitespace().map(|w| w.trim_end_matches('*'));
                words.extend(bare.map(str::to_ascii_lowercase));
            }
        }
        words.retain(|w| w.contains(char::is_alphanumeric));
        let indexed = !words.is_empty();
        let whole = q.trim();
        if !indexed && !whole.is_empty() {
            words.push(whole.to_ascii_lowercase());
        }
        Self { words, indexed }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// How often the words occur in `text`, or `None` when one is missing.
    fn count(&self, text: &str) -> Option<usize> {
        // ASCII folding keeps byte offsets those of the text.
        let text = text.to_ascii_lowercase();
        let mut n = 0;
        for w in &self.words {
            match text.matches(w.as_str()).count() {
                0 => return None,
                found => n += found,
            }
        }
        (n > 0).then_some(n)
    }

    pub fn in_step(&self, step: &AtifStep) -> bool {
        !self.is_empty() && self.count(&haystack(step)).is_some()
    }

    pub fn any_in(&self, line: &str) -> bool {
        let line = line.to_ascii_lowercase();
        self.words.iter().any(|w| line.contains(w.as_str()))
    }

    /// Where the words fall in `text`, in order and never overlapping.
    pub fn ranges(&self, text: &str) -> Vec<Range<usize>> {
        let text = text.to_ascii_lowercase();
        let mut all: Vec<Range<usize>> = (self.words.iter())
            .flat_map(|w| text.match_indices(w.as_str()))
            .map(|(at, m)| at..at + m.len())
            .collect();
        all.sort_by_key(|r| (r.start, r.end));
        let mut out: Vec<Range<usize>> = Vec::new();
        for r in all {
            match out.last_mut() {
                Some(last) if r.start < last.end => last.end = last.end.max(r.end),
                _ => out.push(r),
            }
        }
        out
    }

    /// The line of the first match, from shortly before it.
    fn snippet(&self, text: &str) -> String {
        let at = self.ranges(text).first().map_or(0, |r| r.start);
        let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
        let end = text[at..].find('\n').map_or(text.len(), |i| at + i);
        let mut from = text.floor_char_boundary(at.saturating_sub(LEAD)).max(start);
        if from > start {
            // Start on a word rather than inside one.
            from += text[from..at].find(char::is_whitespace).unwrap_or(0);
        }
        let to = text.floor_char_boundary(from + SNIPPET).min(end);
        let words: Vec<&str> = text[from..to].split_whitespace().collect();
        let open = if from > start { "… " } else { "" };
        let close = if to < end { " …" } else { "" };
        format!("{open}{}{close}", words.join(" "))
    }
}

/// Everything the trace shows of a step.
fn haystack(step: &AtifStep) -> String {
    let mut text = data::step_text(step);
    if !step.message.is_string() {
        text.push_str(&super::message_text(step));
    }
    text
}

/// One question to the daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    pub q: String,
    pub run_id: Option<String>,
}

#[derive(Debug)]
struct Pending {
    ask: Ask,
    /// When the window first saw it waiting.
    since: Option<f64>,
    /// It has waited long enough to say so.
    late: bool,
}

/// The best hit in one text of one attempt (its steps count as one text), and how many more
/// that text holds.
#[derive(Clone, Debug)]
pub struct Row {
    pub hit: SearchHit,
    pub trial_id: String,
    whose: Whose,
    more: usize,
}

/// How near a result is to the open trace; the nearest are listed first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Whose {
    /// The open attempt's own diff or logs.
    Here,
    /// Another attempt at the same task, in any run searched.
    Task,
    Other,
}

/// Where a chosen result leads. Held while its run or steps are still being fetched.
#[derive(Clone, Debug)]
struct Goal {
    trial_id: String,
    step_id: Option<u64>,
    source: String,
}

#[derive(Debug, Default)]
pub struct Find {
    /// Every run rather than the open one.
    pub everywhere: bool,
    /// Best first, from the daemon or from here.
    hits: Vec<SearchHit>,
    /// The question `hits` answers, when the daemon answered it.
    answered: Option<Ask>,
    /// The one request in flight. Whatever is typed meanwhile is asked once it returns.
    pending: Option<Pending>,
    failed: Option<(Ask, String)>,
    pub rows: Vec<Row>,
    /// The results have the keyboard.
    pub focus: bool,
    pick: usize,
    goal: Option<Goal>,
}

impl Find {
    /// Results in the open attempt, which lead the list.
    fn here(&self) -> usize {
        self.rows.partition_point(|r| r.whose == Whose::Here)
    }

    /// The user went somewhere else, so a result still loading no longer pulls them along.
    pub fn let_go(&mut self) {
        self.goal = None;
    }
}

/// What to ask the daemon now, if it can be asked.
fn wanted(s: &App) -> Option<Ask> {
    let q = s.traj.query();
    if s.bridge.is_none() || !matches!(s.conn, Conn::Online { .. }) || !Terms::parse(q).indexed {
        return None;
    }
    let run = current(s).filter(|_| !s.traj.find.everywhere);
    Some(Ask {
        q: q.to_owned(),
        run_id: run.map(|(r, _)| r.id.clone()),
    })
}

/// Whether the results shown are matched here, not by the index.
pub fn is_local(s: &App) -> bool {
    match wanted(s) {
        None => true,
        want => (s.traj.find.failed.as_ref()).is_some_and(|(ask, _)| want.as_ref() == Some(ask)),
    }
}

/// Brings the results in line with the query, the scope and the connection.
pub fn sync(s: &mut App) {
    if is_local(s) {
        s.traj.find.hits = local(s);
        s.traj.find.answered = None;
    } else {
        ask(s, false);
    }
    refold(s);
}

fn ask(s: &mut App, late: bool) {
    let want = wanted(s);
    let f = &mut s.traj.find;
    let Some(ask) = want.filter(|w| f.pending.is_none() && f.answered.as_ref() != Some(w)) else {
        return;
    };
    f.failed = None;
    f.pending = Some(Pending {
        ask: ask.clone(),
        since: None,
        late,
    });
    s.send(Req::Search {
        q: ask.q,
        run_id: ask.run_id,
    });
}

/// `Enter` asks again after a failure.
pub fn retry(s: &mut App) {
    if s.traj.find.failed.take().is_some() {
        sync(s);
    }
}

/// The daemon's word on `ask`. One that is no longer the question is dropped, and the question
/// that replaced it goes out.
pub fn answer(s: &mut App, to: Ask, got: Result<Vec<SearchHit>, String>) {
    let f = &mut s.traj.find;
    let Some(p) = f.pending.take_if(|p| p.ask == to) else {
        return;
    };
    if wanted(s).as_ref() != Some(&to) {
        ask(s, p.late);
        return sync(s);
    }
    let f = &mut s.traj.find;
    match got {
        Ok(hits) => {
            f.hits = hits;
            f.answered = Some(to);
        }
        Err(error) => f.failed = Some((to, error)),
    }
    let had = !s.traj.matches.is_empty();
    sync(s);
    // Matches found here were already moved to; never pull the reader off one.
    if !had {
        super::to_match(s);
    }
}

/// The connection dropped, and any answer with it.
pub fn offline(s: &mut App) {
    s.traj.find.pending = None;
    sync(s);
}

/// Says a request is slow once it has been, and not before. True when that needs drawing.
pub fn tick(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    let Some(p) = s.traj.find.pending.as_mut().filter(|p| !p.late) else {
        return false;
    };
    let due = *p.since.get_or_insert(now) + GHOST_DELAY;
    p.late = now >= due;
    if !p.late {
        tx.wake_at(due);
    }
    p.late
}

/// Matches in the attempts in memory, ranked by how often the words occur.
fn local(s: &App) -> Vec<SearchHit> {
    let terms = Terms::parse(s.traj.query());
    if terms.is_empty() {
        return Vec::new();
    }
    let only = (s.traj.trial)
        .filter(|_| !s.traj.find.everywhere)
        .map(|(r, _)| r);
    let mut hits = Vec::new();
    for (r, run) in s.data.runs.iter().enumerate() {
        if only.is_some_and(|o| o != r) {
            continue;
        }
        for t in &run.trials {
            let mut add = |source: &str, step_id: Option<u64>, prompt: bool, text: &str| {
                if let Some(n) = terms.count(text) {
                    hits.push(SearchHit {
                        run_id: Some(run.id.clone()),
                        trial_id: Some(t.rec.trial_id.clone()),
                        task_id: Some(t.rec.task_id.clone()),
                        step_id,
                        source: source.to_owned(),
                        snippet: terms.snippet(text),
                        // Every attempt opens on the same prompt, so it tells them apart least.
                        rank: if prompt { 0.0 } else { -(n as f64) },
                    });
                }
            };
            for step in &t.steps {
                let prompt = step.source != StepSource::Agent;
                add(STEPS, Some(step.step_id), prompt, &haystack(step));
            }
            add(DIFF, None, false, &t.diff);
            add(VERIFIER, None, false, &t.verifier_log);
        }
    }
    hits.sort_by(|a, b| a.rank.total_cmp(&b.rank));
    hits
}

/// Splits the hits into steps of the open trace and rows for everything else.
pub(super) fn refold(s: &mut App) {
    let terms = Terms::parse(s.traj.query());
    let mut open_steps = HashSet::new();
    let mut rows: Vec<Row> = Vec::new();
    let open = current(s).map(|(_, t)| t);
    for hit in &s.traj.find.hits {
        // A task's instruction belongs to no attempt.
        let Some(trial_id) = &hit.trial_id else {
            continue;
        };
        if let Some(id) = hit.step_id
            && open.is_some_and(|t| t.rec.trial_id == *trial_id)
        {
            open_steps.insert(id);
            continue;
        }
        let same = |r: &&mut Row| r.trial_id == *trial_id && r.hit.source == hit.source;
        match rows.iter_mut().find(same) {
            Some(row) => row.more += 1,
            None => rows.push(Row {
                whose: match open {
                    Some(t) if t.rec.trial_id == *trial_id => Whose::Here,
                    Some(t) if hit.task_id.as_ref() == Some(&t.rec.task_id) => Whose::Task,
                    _ => Whose::Other,
                },
                hit: SearchHit {
                    snippet: terms.snippet(&hit.snippet),
                    ..hit.clone()
                },
                trial_id: trial_id.clone(),
                more: 0,
            }),
        }
    }
    // The open trace is also matched here: a live one is not indexed until it ends.
    let matches = open.map_or_else(Vec::new, |t| {
        (t.steps.iter().enumerate())
            .filter(|(_, step)| {
                s.traj.trace.includes(step)
                    && (!terms.is_empty() && open_steps.contains(&step.step_id)
                        || terms.in_step(step))
            })
            .map(|(i, _)| i)
            .collect()
    });
    // Stable, so rank still orders each kind.
    rows.sort_by_key(|r| r.whose);
    s.traj.matches = matches;
    let f = &mut s.traj.find;
    f.rows = if terms.is_empty() { Vec::new() } else { rows };
    f.pick = f.pick.min(f.rows.len().min(MOST_ROWS).saturating_sub(1));
    f.focus &= !f.rows.is_empty();
}

/// The query changed under the user's hands: start from the top of whatever it finds.
pub fn typed(s: &mut App) {
    let f = &mut s.traj.find;
    f.pick = 0;
    f.focus = false;
    f.let_go();
    sync(s);
}

pub fn clear(s: &mut App) {
    s.traj.find = Find {
        everywhere: s.traj.find.everywhere,
        ..Find::default()
    };
}

pub fn set_scope(s: &mut App, everywhere: bool) {
    s.traj.find.everywhere = everywhere;
    s.traj.find.pick = 0;
    sync(s);
}

/// Opens result `i`: its attempt, at its step or on the tab that holds its text.
pub fn open(s: &mut App, i: usize, tx: &mut Tx) {
    let Some(row) = s.traj.find.rows.get(i).cloned() else {
        return;
    };
    let f = &mut s.traj.find;
    f.pick = i;
    f.focus = false;
    f.goal = Some(Goal {
        trial_id: row.trial_id.clone(),
        step_id: row.hit.step_id,
        source: row.hit.source,
    });
    s.traj.search.open = false;
    tx.blur();
    if locate_any(&s.data, &row.trial_id).is_none()
        && let Some(run) = row.hit.run_id
    {
        s.send(Req::LoadRun(run));
    }
    land(s, tx);
}

/// Goes as far towards the chosen result as what has been fetched allows.
fn land(s: &mut App, tx: &mut Tx) {
    let Some(goal) = s.traj.find.goal.clone() else {
        return;
    };
    if s.view != View::Trajectory {
        return s.traj.find.let_go();
    }
    let Some((r, t)) = locate_any(&s.data, &goal.trial_id) else {
        return;
    };
    if s.traj.trial != Some((r, t)) {
        open_attempt(s, r, t, tx);
    }
    s.traj.tab = match goal.source.as_str() {
        DIFF => Tab::Diff,
        VERIFIER => Tab::Verifier,
        AGENT => Tab::Logs,
        _ => Tab::Timeline,
    };
    let trial = &s.data.runs[r].trials[t];
    let step = (goal.step_id).and_then(|id| trial.steps.iter().position(|x| x.step_id == id));
    let waiting = goal.step_id.is_some() && step.is_none() && !trial.steps_loaded;
    if let Some(step) = step {
        if !s.traj.trace.includes(&trial.steps[step]) {
            s.traj.trace = super::Trace::All;
            refold(s);
        }
        select(s, step, tx);
    }
    s.traj.find.goal = waiting.then_some(goal);
}

/// A run or a trajectory arrived: match it, and finish going to a result that waited on it.
pub fn arrived(s: &mut App, tx: &mut Tx) {
    if !s.traj.query().is_empty() {
        sync(s);
        land(s, tx);
    }
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if s.traj.query().is_empty() {
        return false;
    }
    let n = s.traj.find.rows.len().min(MOST_ROWS);
    let f = &mut s.traj.find;
    match press {
        Press::Char('a') => {
            let all = !f.everywhere;
            set_scope(s, all);
            return true;
        }
        Press::Char('o') if n > 0 => f.focus = !f.focus,
        _ if !f.focus => return false,
        Press::Down => f.pick = (f.pick + 1).min(n - 1),
        Press::Up => f.pick = f.pick.saturating_sub(1),
        Press::Home => f.pick = 0,
        Press::End => f.pick = n - 1,
        Press::Tab => f.focus = false,
        Press::Enter => {
            let at = f.pick;
            open(s, at, tx);
            return true;
        }
        _ => return false,
    }
    tx.instant();
    if s.traj.find.focus {
        tx.scroll_into_view_in(LIST, key(s.traj.find.pick));
    }
    true
}

pub fn scope_hint(s: &App) -> &'static str {
    if s.traj.find.everywhere {
        "this run"
    } else {
        "all runs"
    }
}

fn key(i: usize) -> String {
    format!("found-{i}")
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// What the results amount to, and whether it is a warning.
fn status(s: &App) -> (String, bool) {
    let f = &s.traj.find;
    let local = is_local(s);
    // The fixture is all in memory; against a daemon only what was opened is.
    let partial = local && !s.is_demo();
    if let Some((_, error)) = f.failed.as_ref().filter(|_| local && wanted(s).is_some()) {
        return (
            format!("fts5: {error}. local matches, \u{21b5} retries"),
            true,
        );
    }
    let place = match (f.everywhere, partial) {
        (true, false) => "any run",
        (false, false) => "this run",
        (true, true) => "loaded attempts",
        (false, true) => "loaded attempts of this run",
    };
    let rows = &f.rows[f.here()..];
    if rows.is_empty() {
        let none = if local || f.answered.is_some() {
            format!("nothing else in {place}")
        } else {
            String::new()
        };
        return (none, false);
    }
    let attempts: HashSet<&str> = rows.iter().map(|r| r.trial_id.as_str()).collect();
    let attempts = plural(attempts.len(), "attempt");
    let mut attempts = format!("{} in {attempts}", plural(rows.len(), "result"));
    if f.rows.len() > MOST_ROWS {
        attempts.push_str(&format!(", best {MOST_ROWS} listed"));
    }
    let copy = if f.answered.is_some() && f.hits.len() >= SEARCH_LIMIT {
        format!("{attempts}, from the best {SEARCH_LIMIT} hits")
    } else if partial {
        format!("{attempts}, loaded only")
    } else {
        attempts
    };
    (copy, false)
}

/// The strip over the trace for as long as there is a query: what else this attempt holds, then
/// what others do. A few rows until it has the keyboard, and always whole ones.
pub fn strip(s: &App, p: Paint) -> Option<El> {
    if s.traj.query().is_empty() {
        return None;
    }
    let f = &s.traj.find;
    let here = f.here();
    let listed = f.rows.len().min(MOST_ROWS);
    let room = if !f.focus {
        REST_ROWS.saturating_sub(here).max(1)
    } else if s.pane_h() < 700.0 {
        6
    } else {
        10
    };
    let shown = (listed - here).min(room);
    let rest = listed - here - shown;

    let mut head = row()
        .key("find-head")
        .w_full()
        .h(32.0)
        .px(ui::PAD)
        .gap(12.0)
        .center_y()
        .child(ui::eyebrow(p, "Elsewhere"));
    if f.pending.as_ref().is_some_and(|w| w.late) {
        head = head
            .child(ui::live_dot(p.faint(), 6.0))
            .child(ui::word(p, "searching", p.muted()));
    } else {
        let (copy, warn) = status(s);
        let ink = if warn { verdict(p).warn } else { p.muted() };
        head = head.child(ui::word(p, &copy, ink).truncate().shrink().min_w(0.0));
    }
    head = head.child(row().grow(1.0).min_w(12.0).child(ui::hrule(p)));
    if f.focus && listed - here > REST_ROWS.saturating_sub(here).max(1) {
        head = head.child(unfold(p, "fold", false));
    } else if rest > 0 {
        head = head.child(unfold(p, &format!("+{rest} more"), true));
    }
    head = head.child(scope(s, p));

    let model = |r: &Row| trial_of(s, r).map(|t| t.rec.model.clone());
    let first = f.rows.first().and_then(model);
    let cols = Cols {
        task: f.rows.iter().any(|r| r.whose == Whose::Other),
        model: !narrow(s) && f.rows.iter().any(|r| model(r) != first),
    };
    let mut strip = col()
        .key("find")
        .w_full()
        .children((0..here).map(|i| found(s, p, i, cols)))
        .child(head);
    if shown > 0 {
        // Not virtual: at this rune rev a second virtual list mounting above the trace's trips
        // its retained-paint check, and a capped list has no need of it.
        let end = if f.focus { listed } else { here + shown };
        let rows =
            (here..end).map(|i| found(s, p, i, cols).scroll_snap_align(ScrollSnapAlign::Start));
        let list = col()
            .key(LIST)
            .role("list")
            .label("Matches in other attempts")
            .w_full()
            .h(shown as f32 * ui::ROW_H)
            .scroll(ScrollSpec::default())
            .scroll_snap_type(ScrollSnapType::y_mandatory())
            .instant_changes()
            .child(col().key("found").w_full().children(rows));
        strip = strip.child(ui::scroller(p, list));
    }
    Some(strip.child(ui::hrule(p)))
}

/// Shows the rest of the results and hands them the keyboard, or gives both back.
fn unfold(p: Paint, copy: &str, open: bool) -> El {
    ui::tactile(p.corner(row().key("find-more"), p.m.radii.sm), p)
        .role("button")
        .label(if open {
            "Show every result"
        } else {
            "Show fewer results"
        })
        .h(24.0)
        .px(7.0)
        .center_y()
        .on_press(move |s: &mut App, tx: &mut Tx| {
            s.traj.search.open = false;
            s.traj.find.focus = open;
            tx.blur();
            tx.instant();
        })
        .child(ui::word(p, copy, p.text()))
}

fn scope(s: &App, p: Paint) -> El {
    let mut pair = row().key("find-scope").gap(2.0).center_y();
    for (all, copy) in [(false, "this run"), (true, "all runs")] {
        let on = s.traj.find.everywhere == all;
        let tab = p.corner(row().key(format!("scope-{all}")), p.m.radii.sm);
        let mut cell = ui::tactile(tab, p)
            .role("button")
            .label(format!("Search {copy}"))
            .h(24.0)
            .px(7.0)
            .center_y()
            .on_press(move |s: &mut App| set_scope(s, all))
            .child(ui::word(p, copy, if on { p.text() } else { p.muted() }));
        if on {
            cell = cell.child(
                el().pin(Some(7.0), None, Some(7.0), Some(0.0))
                    .h(1.5)
                    .fill(p.accent())
                    .inert()
                    .a11y_hidden(),
            );
        }
        pair = pair.child(cell);
    }
    pair
}

fn trial_of<'a>(s: &'a App, r: &Row) -> Option<&'a Trial> {
    let (run, trial) = locate_any(&s.data, &r.trial_id)?;
    s.data.runs.get(run)?.trials.get(trial)
}

fn place(hit: &SearchHit) -> String {
    match (hit.step_id, hit.source.as_str()) {
        (Some(id), _) => format!("step {id}"),
        (None, DIFF) => "diff".to_owned(),
        (None, VERIFIER) => "verifier".to_owned(),
        (None, AGENT) => "agent log".to_owned(),
        (None, other) => other.to_owned(),
    }
}

/// The columns these results need; what they all share is left out.
#[derive(Clone, Copy)]
struct Cols {
    task: bool,
    model: bool,
}

/// One result on one line: whose attempt, where in it, and the words in place.
fn found(s: &App, p: Paint, i: usize, cols: Cols) -> El {
    let f = &s.traj.find;
    let Some(r) = f.rows.get(i) else {
        return el();
    };
    let on = f.focus && i == f.pick;
    let (ink, second) = if on {
        ornament::selected_inks(p)
    } else {
        (p.text(), p.muted())
    };
    let trial = trial_of(s, r);
    let task = r.hit.task_id.clone().unwrap_or_default();
    let place = place(&r.hit);
    let base = row()
        .key(key(i))
        .role("button")
        .label(format!("Open {task}, {place}"))
        .w_full()
        .h(ui::ROW_H)
        .px(ui::PAD)
        .gap(12.0)
        .center_y();
    let line = if on {
        ornament::selected(base, p, 0.0)
    } else {
        interact::hover_row(base, p, 0.0)
    };
    let cell =
        |copy: String, w: f32, ink| text(copy).font(ui::fig(p, 12.0)).color(ink).truncate().w(w);
    let mut line = line.on_press(move |s: &mut App, tx: &mut Tx| open(s, i, tx));
    let task_w = if narrow(s) { 172.0 } else { 224.0 };
    if r.whose == Whose::Here {
        // One label for the group, over the columns that would only name the open attempt.
        let mut w = if cols.task { task_w + 34.0 } else { WHOSE_W };
        if f.everywhere {
            w += 68.0;
        }
        if cols.model {
            w += 136.0;
        }
        let label = (i == 0).then(|| ui::eyebrow(p, "In this attempt"));
        line = line.child(row().w(w).children(label));
    } else {
        let (attempt, word, verdict_ink) = trial.map_or_else(
            || ("\u{2013}".to_owned(), "", second),
            |t| {
                let (word, ink, _) = status_word(p, t);
                (format!("a{}", t.rec.attempt), word, ink)
            },
        );
        if cols.task {
            // The repeat of a task is quiet, so its attempts read as one group.
            let repeat = i > f.here() && f.rows[i - 1].hit.task_id == r.hit.task_id;
            line = line
                .child(cell(task, task_w, if repeat { second } else { ink }))
                .child(cell(attempt, 22.0, verdict_ink));
        } else {
            line = line.child(cell(format!("{attempt} {word}"), WHOSE_W, verdict_ink));
        }
        if f.everywhere {
            let run = r.hit.run_id.clone().unwrap_or_default();
            line = line.child(cell(run, 56.0, second));
        }
        if cols.model {
            let model = trial.map(|t| t.rec.model.clone()).unwrap_or_default();
            line = line.child(cell(model, 124.0, second));
        }
    }
    line = line.child(cell(place, 72.0, second));

    let snippet = &r.hit.snippet;
    let spans = (Terms::parse(s.traj.query()).ranges(snippet).into_iter())
        .map(|m| Span::new(m.start, m.end).color(p.accent()))
        .collect();
    line = line.child(
        rich(snippet.clone(), spans)
            .font(ui::fig(p, 12.0))
            .color(second)
            .truncate()
            .grow(1.0)
            .shrink()
            .min_w(0.0),
    );
    if r.more > 0 {
        line = line.child(ui::word(p, &format!("+{}", r.more), second));
    }
    line
}

#[cfg(test)]
mod tests {
    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    use tb_core::TrialRecord;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::super::{clear_search, on_key as press_key, scene_search, selected};
    use super::*;
    use crate::app::{self, WINDOW};
    use crate::client::Bridge;

    fn runtime(mut app: App) -> Runtime<App> {
        app.view = View::Trajectory;
        let mut rt = Runtime::new(app, app::view, WINDOW, Env::new(true, 2.0));
        rt.frame(0.0);
        rt
    }

    /// The fixture's runs behind a daemon that only listens.
    fn online() -> (Runtime<App>, UnboundedReceiver<Req>) {
        let mut app = App::demo();
        let (bridge, reqs) = Bridge::tap();
        app.bridge = Some(bridge);
        app.conn = Conn::Online {
            version: "2.0.0".into(),
        };
        (runtime(app), reqs)
    }

    fn key(rt: &mut Runtime<App>, key: Key) {
        rt.key(KeyEvent {
            key,
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
    }

    fn press(rt: &mut Runtime<App>, press: Press) {
        rt.update(|s, tx| assert!(press_key(s, press, tx), "{press:?}"));
        rt.frame(1.0 / 60.0);
    }

    fn type_in(rt: &mut Runtime<App>, q: &str) {
        press(rt, Press::Char('/'));
        rt.frame(1.0 / 60.0);
        for c in q.chars() {
            key(rt, Key::Text(c.to_string()));
        }
        assert_eq!(rt.state.traj.query(), q);
    }

    fn searches(reqs: &mut UnboundedReceiver<Req>) -> Vec<Ask> {
        std::iter::from_fn(|| reqs.try_recv().ok())
            .filter_map(|r| match r {
                Req::Search { q, run_id } => Some(Ask { q, run_id }),
                _ => None,
            })
            .collect()
    }

    fn reply(rt: &mut Runtime<App>, to: &Ask, got: Result<Vec<SearchHit>, String>) {
        let to = to.clone();
        rt.update(|s, _| answer(s, to, got));
        rt.frame(1.0 / 60.0);
    }

    fn hit(run: &str, trial: &TrialRecord, step_id: Option<u64>, source: &str) -> SearchHit {
        SearchHit {
            run_id: Some(run.into()),
            trial_id: Some(trial.trial_id.clone()),
            task_id: Some(trial.task_id.clone()),
            step_id,
            source: source.into(),
            snippet: "a zebra crossed".into(),
            rank: -1.0,
        }
    }

    fn open_run(s: &App) -> String {
        current(s).unwrap().0.id.clone()
    }

    /// Another attempt of the open run, with enough steps to jump into.
    fn other(s: &App) -> (usize, usize) {
        let (r, open) = s.traj.trial.unwrap();
        let trials = &s.data.runs[r].trials;
        let t = (0..trials.len())
            .find(|&t| t != open && trials[t].steps.len() > 4)
            .unwrap();
        (r, t)
    }

    #[test]
    fn terms_follow_the_index() {
        let t = Terms::parse(r#"WAL "torn write" fsy* --"#);
        assert_eq!(t.words, ["wal", "torn write", "fsy"]);
        assert_eq!(t.count("fsync the wal; a Torn Write, wal"), Some(4));
        assert_eq!(t.count("fsync the wal; torn"), None);
        assert!(Terms::parse("  ").is_empty());
        let punctuation = Terms::parse("->");
        assert!(!punctuation.indexed && punctuation.any_in("a -> b"));
        // Overlaps merge, so spans never cross.
        assert_eq!(
            Terms::parse("sync fsy").ranges("fsync x fsy"),
            [0..5, 8..11]
        );
        assert_eq!(Terms::parse("aa").ranges("\u{e9}aa aa"), [2..4, 5..7]);
    }

    #[test]
    fn snippets_keep_the_match_near_the_front() {
        let t = Terms::parse("needle");
        assert_eq!(t.snippet("up\n  a  needle\ndown"), "a needle");
        let long = format!("{}needle {}", "h\u{e9}y ".repeat(200), "\u{e9}".repeat(400));
        let cut = t.snippet(&long);
        assert!(cut.starts_with('…') && cut.ends_with('…'), "{cut}");
        assert!(cut.find("needle").unwrap() < 48, "{cut}");
        assert_eq!(t.snippet("no match"), "no match");
        assert_eq!(t.snippet(""), "");
    }

    #[test]
    fn online_typing_asks_the_index_one_question_at_a_time() {
        let (mut rt, mut reqs) = online();
        let run = Some(open_run(&rt.state));
        type_in(&mut rt, "zebra");
        let asked = searches(&mut reqs);
        assert_eq!(asked.len(), 1, "one in flight however fast the typing");
        assert_eq!((asked[0].q.as_str(), &asked[0].run_id), ("z", &run));

        // The stale answer is dropped, and the query as it now stands goes out.
        let (r, t) = other(&rt.state);
        let rec = rt.state.data.runs[r].trials[t].rec.clone();
        let id = open_run(&rt.state);
        reply(&mut rt, &asked[0], Ok(vec![hit(&id, &rec, Some(1), STEPS)]));
        assert!(rt.state.traj.find.rows.is_empty());
        let asked = searches(&mut reqs);
        assert_eq!(asked.len(), 1);
        assert_eq!((asked[0].q.as_str(), &asked[0].run_id), ("zebra", &run));

        let hits = vec![
            hit(&id, &rec, Some(3), STEPS),
            hit(&id, &rec, Some(1), STEPS),
            hit(&id, &rec, None, DIFF),
        ];
        reply(&mut rt, &asked[0], Ok(hits));
        assert!(!is_local(&rt.state));
        let rows = &rt.state.traj.find.rows;
        assert_eq!(rows.len(), 2, "one row a text");
        assert_eq!((rows[0].hit.step_id, rows[0].more), (Some(3), 1));
        assert!(
            searches(&mut reqs).is_empty(),
            "answered, so not asked again"
        );

        // Every run is a new question.
        press(&mut rt, Press::Down);
        press(&mut rt, Press::Char('a'));
        let asked = searches(&mut reqs);
        assert_eq!((asked.len(), &asked[0].run_id), (1, &None));
    }

    #[test]
    fn hits_in_the_open_trace_are_its_matches() {
        let (mut rt, mut reqs) = online();
        type_in(&mut rt, "zebra");
        assert!(rt.state.traj.matches.is_empty());
        let first = searches(&mut reqs).remove(0);
        reply(&mut rt, &first, Ok(vec![]));
        let ask = searches(&mut reqs).remove(0);
        let rec = current(&rt.state).unwrap().1.rec.clone();
        let run = open_run(&rt.state);
        let hits = [4, 2, 99].map(|id| hit(&run, &rec, Some(id), STEPS));
        reply(&mut rt, &ask, Ok(hits.to_vec()));
        assert_eq!(rt.state.traj.matches, [1, 3]);
        assert!(rt.state.traj.find.rows.is_empty());
        assert_eq!(selected(&rt.state), 1);
        key(&mut rt, Key::Enter);
        assert_eq!(selected(&rt.state), 3);
    }

    #[test]
    fn a_failure_is_said_matched_here_and_retried() {
        let (mut rt, mut reqs) = online();
        type_in(&mut rt, "f");
        let ask = searches(&mut reqs).remove(0);
        reply(&mut rt, &ask, Err("500 database is locked".into()));
        assert!(is_local(&rt.state));
        let (copy, warn) = status(&rt.state);
        assert!(warn && copy.contains("500 database is locked"), "{copy}");
        assert!(!rt.state.traj.find.rows.is_empty(), "matched here instead");
        assert!(searches(&mut reqs).is_empty(), "no retry loop");
        key(&mut rt, Key::Enter);
        assert_eq!(searches(&mut reqs), [ask]);
    }

    #[test]
    fn only_a_slow_search_says_it_is_searching() {
        let (mut rt, mut reqs) = online();
        type_in(&mut rt, "z");
        let late = |rt: &Runtime<App>| rt.state.traj.find.pending.as_ref().is_some_and(|p| p.late);
        rt.update(|s, tx| assert!(!tick(s, 5.0, tx)));
        rt.update(|s, tx| assert!(!tick(s, 5.1, tx)));
        assert!(!late(&rt));
        rt.update(|s, tx| assert!(tick(s, 5.21, tx)));
        assert!(late(&rt));
        rt.update(|s, tx| assert!(!tick(s, 5.3, tx), "drawn once"));
        let ask = searches(&mut reqs).remove(0);
        reply(&mut rt, &ask, Ok(vec![]));
        assert!(!late(&rt));
    }

    #[test]
    fn offline_matches_what_is_loaded() {
        let (mut rt, mut reqs) = online();
        rt.state.conn = Conn::Offline {
            attempt: 1,
            error: "connection refused".into(),
            retry_secs: 1.0,
        };
        let q = crate::data::kind_label(tb_core::StepKind::System);
        let word = {
            let (r, t) = other(&rt.state);
            let step = &mut rt.state.data.runs[r].trials[t].steps[3];
            step.message = format!("{q} zebra").into();
            "zebra"
        };
        type_in(&mut rt, word);
        assert!(searches(&mut reqs).is_empty());
        assert!(is_local(&rt.state));
        assert_eq!(rt.state.traj.find.rows.len(), 1);
        assert!(status(&rt.state).0.contains("loaded only"));
        // Back online, the question that was being asked goes to the index.
        rt.state.conn = Conn::Online {
            version: "2.0.0".into(),
        };
        rt.update(|s, _| sync(s));
        assert_eq!(searches(&mut reqs)[0].q, word);
    }

    #[test]
    fn a_result_opens_its_attempt_at_its_step() {
        let mut app = App::demo();
        let (r, t) = other(&app);
        app.data.runs[r].trials[t].steps[3].message = "a zebra".into();
        app.data.runs[r].trials[t].diff.push_str("\n+zebra zebra");
        let mut rt = runtime(app);
        type_in(&mut rt, "zebra");
        assert_eq!(rt.state.traj.find.rows.len(), 2);
        key(&mut rt, Key::Tab);
        assert!(rt.state.traj.find.focus && !rt.state.traj.search.open);
        rt.update(|_, tx| assert!(!tx.text_focused()));
        press(&mut rt, Press::Down);
        press(&mut rt, Press::Enter);
        assert_eq!(rt.state.traj.trial, Some((r, t)));
        assert_eq!((selected(&rt.state), rt.state.traj.tab), (3, Tab::Timeline));
        assert_eq!(rt.state.traj.query(), "zebra", "still searching");
        assert_eq!(rt.state.traj.matches, [3]);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("step-3"))
        );
        // The attempt's own diff is not in its trace, so it is still a result.
        assert_eq!(rt.state.traj.find.rows.len(), 1);
        press(&mut rt, Press::Char('o'));
        press(&mut rt, Press::Enter);
        assert_eq!(rt.state.traj.tab, Tab::Diff);
        rt.update(clear_search);
        assert!(rt.state.traj.find.rows.is_empty());
    }

    #[test]
    fn enter_with_nothing_here_opens_the_best_elsewhere() {
        let mut app = App::demo();
        let (r, t) = other(&app);
        app.data.runs[r].trials[t].steps[2].message = "a zebra".into();
        let mut rt = runtime(app);
        type_in(&mut rt, "zebra");
        key(&mut rt, Key::Enter);
        assert_eq!(rt.state.traj.trial, Some((r, t)));
        assert_eq!(selected(&rt.state), 2);
    }

    #[test]
    fn a_result_waits_for_steps_still_being_fetched() {
        let (mut rt, mut reqs) = online();
        let (r, t) = other(&rt.state);
        let rec = rt.state.data.runs[r].trials[t].rec.clone();
        let steps = std::mem::take(&mut rt.state.data.runs[r].trials[t].steps);
        rt.state.data.runs[r].trials[t].steps_loaded = false;
        type_in(&mut rt, "z");
        let ask = searches(&mut reqs).remove(0);
        let run = open_run(&rt.state);
        reply(&mut rt, &ask, Ok(vec![hit(&run, &rec, Some(4), STEPS)]));
        rt.update(|s, tx| open(s, 0, tx));
        assert_eq!(rt.state.traj.trial, Some((r, t)));
        let sent: Vec<Req> = std::iter::from_fn(|| reqs.try_recv().ok()).collect();
        assert!(matches!(&sent[..], [Req::LoadTrial(id)] if *id == rec.trial_id));
        rt.update(|s, tx| {
            let trial = &mut s.data.runs[r].trials[t];
            trial.steps = steps;
            trial.steps_loaded = true;
            arrived(s, tx);
        });
        assert_eq!(selected(&rt.state), 3);
        assert!(rt.state.traj.find.goal.is_none());
    }

    #[test]
    fn this_attempt_leads_then_its_task_then_the_rest() {
        let mut app = App::demo();
        let (r, t) = app.traj.trial.unwrap();
        let task = app.data.runs[r].trials[t].rec.task_id.clone();
        let trials = &mut app.data.runs[r].trials;
        for (i, x) in trials.iter_mut().enumerate() {
            // The farther the attempt, the better its rank.
            let n = match (i == t, x.rec.task_id == task) {
                (true, _) => 1,
                (_, true) => 2,
                _ => 3,
            };
            x.diff = "+zebra ".repeat(n);
        }
        let listed = trials.len();
        let mut rt = runtime(app);
        type_in(&mut rt, "zebra");
        let f = &rt.state.traj.find;
        assert_eq!((f.here(), f.rows.len()), (1, listed));
        assert!(f.rows.is_sorted_by_key(|r| r.whose));
        assert_eq!(f.rows[1].hit.task_id.as_ref(), Some(&task));
        assert!(
            status(&rt.state)
                .0
                .starts_with(&format!("{} results", listed - 1))
        );
    }

    #[test]
    fn the_strip_ends_on_a_whole_row_folded_or_not() {
        for size in [WINDOW, (960.0, 640.0)] {
            let mut app = App::demo();
            app.view = View::Trajectory;
            scene_search(&mut app, "e");
            let here = app.traj.find.here();
            let mut rt = Runtime::new(app, app::view, size, Env::new(true, 2.0));
            rt.frame(0.0);
            let rows = |rt: &Runtime<App>| {
                let all = rt.elements();
                let list = all.iter().find(|e| e.key.as_deref() == Some(LIST));
                list.expect("the list is drawn").rect[3] / ui::ROW_H
            };
            assert_eq!(rows(&rt), REST_ROWS.saturating_sub(here).max(1) as f32);
            rt.update(|s, tx| assert!(on_key(s, Press::Char('o'), tx)));
            rt.frame(1.0 / 60.0);
            let open = rows(&rt);
            assert!(open > REST_ROWS as f32 && open.fract() == 0.0, "{open}");
            rt.update(|s, tx| assert!(on_key(s, Press::Tab, tx)));
            rt.frame(2.0 / 60.0);
            assert!(rows(&rt) <= REST_ROWS as f32);
        }
    }

    #[test]
    fn the_strip_draws_at_every_size() {
        for size in [WINDOW, (960.0, 640.0), app::MIN] {
            for everywhere in [false, true] {
                let mut app = App::demo();
                app.view = View::Trajectory;
                scene_search(&mut app, "e");
                set_scope(&mut app, everywhere);
                let mut rt = Runtime::new(app, app::view, size, Env::new(true, 2.0));
                rt.frame(0.0);
                let all = rt.elements();
                let row = all.iter().find(|e| e.key.as_deref() == Some("found-0"));
                let rect = row.expect("a result is drawn").rect;
                assert!(
                    rect[0] >= 0.0 && rect[0] + rect[2] <= size.0 + 0.5,
                    "{rect:?}"
                );
            }
        }
    }
}
