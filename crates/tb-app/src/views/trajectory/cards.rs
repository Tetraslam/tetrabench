//! Tool calls as cards, each in the idiom of what it did: a shell command over its terminal
//! output, a file read as numbered code, an edit as a diff, a search as match rows. One header
//! bar, one hairline, one recessed well, so thirty steps parse at a glance.

use rune::{Icon, Span, rich};
use serde_json::Value;
use tb_core::ObservationResult;

use super::syntax::{self, Carry, Inks, Lang};
use super::*;

const COMMAND: [&str; 4] = ["command", "cmd", "script", "code"];
const PATH: [&str; 6] = [
    "path",
    "file_path",
    "filePath",
    "filename",
    "file",
    "target_file",
];
const OLD: [&str; 4] = ["oldString", "old_string", "old_str", "old"];
const NEW: [&str; 4] = ["newString", "new_string", "new_str", "new"];
const PATCH: [&str; 3] = ["patch", "diff", "input"];
const CONTENT: [&str; 3] = ["content", "contents", "file_text"];
const PATTERN: [&str; 5] = ["pattern", "query", "regex", "glob", "name"];
/// Width of one mono cell at the code size, for gutters that hold figures.
const CELL: f32 = 7.3;
/// Longest diff the line matcher takes on; past it the old text is shown, then the new.
const DIFF_CELLS: usize = 1_500_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Shell,
    Read,
    Write,
    Edit,
    Search,
    Other,
}

/// The surfaces a card is cut from, one step either side of the page it lies on.
#[derive(Clone, Copy)]
pub(super) struct Surf {
    pub head: Color,
    pub well: Color,
    pub line: Color,
}

pub(super) fn surf(p: Paint) -> Surf {
    if p.dark() {
        Surf {
            head: p.spec.bg_panel,
            well: rune_ui::color::mix_srgb(p.spec.bg_window, Color::BLACK, 0.3),
            line: p.spec.border,
        }
    } else {
        Surf {
            head: p.spec.bg_sidebar,
            well: p.spec.bg_card,
            line: p.spec.border,
        }
    }
}

fn code_font(p: Paint) -> rune::tok::TextStyle {
    let mut f = ui::fig(p, 12.5);
    f.line_height = 19.0;
    f
}

/// The last word of a tool's name: `mcp__fs__read_file` and `functions.read_file` are a read.
fn leaf(name: &str) -> String {
    let name = name.rsplit("__").next().unwrap_or(name);
    let name = name.rsplit(['.', '/', ':']).next().unwrap_or(name);
    name.to_ascii_lowercase()
}

fn arg<'a>(args: &'a Value, keys: &[&'static str]) -> Option<(&'static str, &'a Value)> {
    keys.iter().find_map(|k| Some((*k, args.get(*k)?)))
}

fn arg_text(args: &Value, keys: &[&'static str]) -> Option<(&'static str, String)> {
    let (key, v) = arg(args, keys)?;
    match v {
        Value::String(s) => Some((key, s.clone())),
        // An argv: `["bash", "-lc", "make test"]` is the script it runs.
        Value::Array(parts) => {
            let words: Vec<&str> = parts.iter().filter_map(|p| p.as_str()).collect();
            if words.len() != parts.len() || words.is_empty() {
                return None;
            }
            let script = match words.as_slice() {
                [sh, flag, script] if sh.ends_with("sh") && flag.starts_with('-') => {
                    (*script).to_owned()
                }
                _ => words.join(" "),
            };
            Some((key, script))
        }
        _ => None,
    }
}

fn classify(call: &ToolCall) -> Tool {
    let a = &call.arguments;
    let has = |keys: &[&'static str]| arg_text(a, keys).is_some();
    match leaf(&call.function_name).as_str() {
        "shell" | "bash" | "sh" | "exec" | "exec_command" | "run" | "run_command" | "terminal"
        | "local_shell" | "execute_command" | "run_terminal_cmd"
            if has(&COMMAND) =>
        {
            Tool::Shell
        }
        "read" | "read_file" | "view" | "cat" | "open" | "view_file" if has(&PATH) => Tool::Read,
        "write" | "write_file" | "create" | "create_file" if has(&PATH) && has(&CONTENT) => {
            Tool::Write
        }
        "edit"
        | "multiedit"
        | "str_replace"
        | "str_replace_editor"
        | "str_replace_based_edit_tool"
        | "apply_patch"
        | "patch"
        | "edit_file"
        | "replace"
        | "search_replace"
            if has(&PATCH) || has(&OLD) || has(&NEW) =>
        {
            Tool::Edit
        }
        "grep" | "glob" | "find" | "search" | "rg" | "ls" | "list" | "list_files"
        | "codesearch" | "search_files" | "list_dir" => Tool::Search,
        _ => Tool::Other,
    }
}

/// What a result says about how its call ended, where the harness recorded it.
fn outcome(res: &ObservationResult) -> (Option<i64>, bool) {
    let extra = res.fields.get("extra");
    let meta = res.fields.get("metadata");
    let find = |key: &str| {
        res.fields
            .get(key)
            .or_else(|| extra?.get(key))
            .or_else(|| meta?.get(key))
    };
    let exit = ["exit_code", "exitCode", "exit", "returncode"]
        .iter()
        .find_map(|k| find(k)?.as_i64());
    let failed = find("is_error").and_then(Value::as_bool) == Some(true);
    (exit, failed || exit.is_some_and(|code| code != 0))
}

fn result_ms(res: &ObservationResult) -> Option<u64> {
    res.fields
        .get("extra")
        .and_then(|e| e.get("duration_ms"))
        .or_else(|| res.fields.get("duration_ms"))
        .and_then(Value::as_u64)
}

fn result_text(res: &ObservationResult) -> String {
    data::value_text(&res.content)
}

// The frame.

struct Card {
    glyph: &'static Icon,
    title: El,
    meta: Vec<El>,
    /// Arguments the title does not already say.
    extras: Option<String>,
    sections: Vec<El>,
    failed: bool,
}

fn frame(p: Paint, n: usize, card: Card) -> El {
    let s = surf(p);
    let radius = p.round(p.m.radii.md);
    let mut top = row()
        .w_full()
        .gap(10.0)
        .items_start()
        .child(
            row().h(19.0).center_y().child(
                icon(card.glyph, 13.0)
                    .color(if card.failed { p.danger() } else { p.muted() })
                    .a11y_hidden(),
            ),
        )
        .child(card.title.grow(1.0).shrink().min_w(0.0));
    if !card.meta.is_empty() {
        let mut meta = row().h(19.0).gap(7.0).center_y();
        for (at, m) in card.meta.into_iter().enumerate() {
            if at > 0 {
                meta = meta.child(ui::word(p, "\u{b7}", p.faint()));
            }
            meta = meta.child(m);
        }
        top = top.child(meta);
    }
    let mut head = col()
        .key(format!("args-{n}"))
        .w_full()
        .px(12.0)
        .py(7.0)
        .gap(3.0)
        .fill(s.head)
        .child(top);
    if let Some(extras) = card.extras.filter(|e| !e.is_empty()) {
        head = head.child(
            text(extras)
                .font(ui::fig(p, 11.5))
                .color(p.muted())
                .wrap()
                .w_full()
                .pl(23.0)
                .selectable(true),
        );
    }
    let mut body = col().w_full().child(head);
    for section in card.sections {
        body = body
            .child(el().w_full().h(p.hair.max(0.5)).fill(s.line).a11y_hidden())
            .child(section);
    }
    body.key(format!("call-{n}"))
        .radius(radius)
        .clip_rounded(radius)
        .border(
            p.hair.max(0.5),
            if card.failed {
                rune_ui::color::mix_srgb(s.line, p.danger(), 0.55)
            } else {
                s.line
            },
        )
}

fn meta(p: Paint, copy: &str) -> El {
    ui::word(p, copy, p.muted())
}

fn title(p: Paint, copy: String, spans: Vec<Span>) -> El {
    let mut f = ui::fig(p, 12.5);
    f.line_height = 19.0;
    f.weight = 500.0;
    rich(copy, spans)
        .font(f)
        .color(p.text())
        .w_full()
        .selectable(true)
}

/// A path with its directories receding, so the file is what the eye lands on.
fn path_title(p: Paint, path: &str) -> El {
    let cut = path.rfind('/').map_or(0, |at| at + 1);
    title(
        p,
        path.to_owned(),
        vec![Span::new(0, cut).color(p.muted()).weight(400.0)],
    )
}

/// Every argument the card has not drawn, as `key value` phrases.
fn extras(args: &Value, drawn: &[&str]) -> Option<String> {
    let map = args.as_object()?;
    let rest: Vec<String> = map
        .iter()
        .filter(|(k, v)| !drawn.contains(&k.as_str()) && !v.is_null())
        .map(|(k, v)| {
            let v = match v {
                Value::String(s) => s.replace('\n', " "),
                other => other.to_string(),
            };
            let v: String = if v.chars().count() > 160 {
                v.chars().take(160).chain(['\u{2026}']).collect()
            } else {
                v
            };
            format!("{k} {v}")
        })
        .collect();
    (!rest.is_empty()).then(|| rest.join("  \u{b7}  "))
}

// What is shown of a long block.

struct Window {
    skip: usize,
    take: usize,
    total: usize,
    folded: bool,
}

fn window(src: &str, i: usize, state: &State, terms: &Terms) -> Window {
    let total = src.lines().count();
    let max = limit(state);
    let folded = total > max && !state.display(i).unwrap_or(false);
    if !folded {
        return Window {
            skip: 0,
            take: total,
            total,
            folded,
        };
    }
    // Open on the first match rather than hiding it below the cut.
    let skip = (!terms.is_empty())
        .then(|| src.lines().position(|l| terms.any_in(l)))
        .flatten()
        .filter(|&at| at >= max)
        .map_or(0, |at| if max == 1 { at } else { at - 1 });
    Window {
        skip,
        take: max,
        total,
        folded,
    }
}

pub(super) fn limit(state: &State) -> usize {
    state.preview_lines.clamp(40, 200)
}

fn above(p: Paint, skip: usize) -> Option<El> {
    (skip > 0).then(|| {
        row().w_full().px(12.0).pt(8.0).child(ui::word(
            p,
            &format!("\u{2026} {skip} lines above"),
            p.muted(),
        ))
    })
}

/// The foot of a card whose block is cut: how much there is, and the way to all of it.
fn fold_foot(p: Paint, i: usize, r: &str, w: &Window) -> Option<El> {
    if !w.folded {
        return None;
    }
    let label = format!("Show all {} lines", w.total);
    Some(
        ui::tactile(
            row()
                .key(format!("show-all-{i}-{r}"))
                .role("button")
                .label(label.clone())
                .help("Show all lines  Enter")
                .w_full()
                .h(30.0)
                .px(12.0)
                .gap(10.0)
                .center_y()
                .fill(surf(p).head),
            p,
        )
        .child(
            text(label)
                .font(ui::sans(p, 12.5, 550.0))
                .color(p.text())
                .nowrap(),
        )
        .child(ui::word(p, "\u{21b5}", p.muted()))
        .child(el().grow(1.0))
        .child(ui::word(
            p,
            &format!("{} shown", w.take.min(w.total)),
            p.muted(),
        ))
        .on_press(move |s: &mut App, tx: &mut Tx| {
            select(s, i, tx);
            toggle_output(s, tx);
        }),
    )
}

/// A block of terminal text: one selectable run in the recessed well.
fn plain_well(p: Paint, key: &str, src: &str, w: &Window, state: &State, ink: Color) -> El {
    let shown = if w.folded {
        let mut out = String::new();
        if w.skip > 0 {
            out.push_str(&format!("\u{2026} {} lines above\n", w.skip));
        }
        let lines: Vec<&str> = src.lines().skip(w.skip).take(w.take).collect();
        out.push_str(&lines.join("\n"));
        out
    } else {
        src.trim_end_matches('\n').to_owned()
    };
    let body = text(shown).font(code_font(p)).color(ink).selectable(true);
    let well = col()
        .key(key.to_owned())
        .w_full()
        .px(12.0)
        .py(9.0)
        .fill(surf(p).well);
    if state.wrap {
        well.child(body.wrap().w_full())
    } else {
        well.child(
            col()
                .key("output-x")
                .w_full()
                .scroll_x()
                .child(body.nowrap()),
        )
    }
}

fn quiet_well(p: Paint, key: &str, copy: &str) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .px(12.0)
        .h(28.0)
        .center_y()
        .fill(surf(p).well)
        .child(ui::word(p, copy, p.muted()))
}

/// A one-line receipt under a card: what the tool answered when that is all it answered.
fn receipt(p: Paint, key: &str, copy: &str, failed: bool) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .px(12.0)
        .py(6.0)
        .fill(surf(p).well)
        .child(
            text(copy.trim().to_owned())
                .font(ui::fig(p, 11.5))
                .color(if failed { p.danger() } else { p.muted() })
                .wrap()
                .w_full()
                .selectable(true),
        )
}

// Lines with a gutter.

struct Line<'a> {
    /// The line's own number in its file, when the tool gave one.
    no: Option<u32>,
    /// `+`, `-`, a space, or `@` for a hunk heading.
    sign: u8,
    code: std::borrow::Cow<'a, str>,
}

struct Gutter {
    /// Figures in the widest line number; zero for no number column.
    digits: usize,
    signs: bool,
}

/// Rows of code, each with its number hung left of a hairline. A wrapped line stays beside its
/// own number, which a single block of text could not promise.
fn code_rows(
    p: Paint,
    key: &str,
    lines: &[Line],
    lang: Lang,
    gutter: Gutter,
    wrap: bool,
    lead: Option<El>,
) -> El {
    let s = surf(p);
    let inks = Inks::of(p);
    let font = code_font(p);
    let mut small = ui::fig(p, 11.5);
    small.line_height = 19.0;
    let gw = if gutter.digits > 0 {
        gutter.digits as f32 * CELL + 22.0
    } else {
        0.0
    };
    let pad = || {
        let mut r = row().w_full().h(8.0);
        if gw > 0.0 {
            r = r
                .child(el().w(gw).h_full())
                .child(el().h_full().w(p.hair.max(0.5)).fill(s.line).a11y_hidden());
        }
        r
    };
    // A hunk heading is its own top edge; anything else gets a little air first.
    let mut rows = col().w_full().children(lead);
    if lines.first().is_none_or(|line| line.sign != b'@') {
        rows = rows.child(pad());
    }
    let mut carry = Carry::default();
    for line in lines {
        let (tint, mark, ink) = match line.sign {
            b'+' => (Some(p.accent().alpha(0.11)), "+", p.accent()),
            b'-' => (Some(p.danger().alpha(0.11)), "\u{2212}", p.danger()),
            _ => (None, " ", p.faint()),
        };
        if line.sign == b'@' {
            carry = Carry::default();
            rows = rows.child(
                row().w_full().px(12.0).py(3.0).fill(s.head).child(
                    text(line.code.to_string())
                        .font(small)
                        .color(p.muted())
                        .truncate()
                        .w_full(),
                ),
            );
            continue;
        }
        let mut r = row().w_full().items_stretch();
        if let Some(tint) = tint {
            r = r.fill(tint);
        }
        if gw > 0.0 {
            r = r
                .child(
                    row().w(gw).pr(10.0).justify_end().child(
                        text(line.no.map(|n| n.to_string()).unwrap_or_default())
                            .font(small)
                            .color(p.faint())
                            .nowrap(),
                    ),
                )
                .child(el().w(p.hair.max(0.5)).fill(s.line).a11y_hidden());
        }
        if gutter.signs {
            r = r.child(
                row()
                    .w(26.0)
                    .pl(10.0)
                    .child(text(mark).font(font).color(ink).nowrap()),
            );
        }
        // A removed line is not this file any more: keep its carry out of what follows.
        let spans = if line.sign == b'-' {
            syntax::line(lang, &line.code, &inks, &mut Carry::default())
        } else {
            syntax::line(lang, &line.code, &inks, &mut carry)
        };
        let shown = if line.code.is_empty() {
            " ".to_owned()
        } else {
            line.code.replace('\t', "    ")
        };
        // Tabs widen the text; spans were measured before that, so only keep them when exact.
        let spans = if shown.len() == line.code.len() {
            spans
        } else {
            Vec::new()
        };
        let code = rich(shown, spans)
            .font(font)
            .color(if line.sign == b'-' {
                p.muted()
            } else {
                inks.base
            })
            .selectable(true);
        let cell = col()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .pl(if gutter.signs { 0.0 } else { 12.0 })
            .pr(12.0);
        r = r.child(if wrap {
            cell.child(code.w_full())
        } else {
            cell.child(code.nowrap())
        });
        rows = rows.child(r);
    }
    rows = rows.child(pad());
    let well = col().key(key.to_owned()).w_full().fill(s.well);
    if wrap {
        well.child(rows)
    } else {
        well.child(col().key("output-x").w_full().scroll_x().child(rows))
    }
}

fn digits(lines: &[Line]) -> usize {
    lines
        .iter()
        .filter_map(|l| l.no)
        .max()
        .map_or(0, |n| n.to_string().len().max(2))
}

// Reads.

/// A read's answer as numbered lines. Harnesses that number their output (`12: code`,
/// `    12→code`, `    12\tcode`) keep their numbers; a bare file counts from `offset`.
fn read_lines(src: &str, offset: u32) -> Vec<Line<'_>> {
    let body = match src.split_once('\n') {
        Some((first, rest)) if first.starts_with("Read file ") => rest,
        _ => src,
    };
    let numbered = |l: &str| -> Option<(u32, usize)> {
        let t = l.trim_start();
        let lead = l.len() - t.len();
        let n = t.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 || n > 7 {
            return None;
        }
        let no = t[..n].parse().ok()?;
        let rest = &t[n..];
        let skip = if rest.starts_with(": ") {
            2
        } else if rest == ":" || rest.starts_with('\t') {
            1
        } else if rest.starts_with('\u{2192}') {
            '\u{2192}'.len_utf8()
        } else {
            return None;
        };
        Some((no, lead + n + skip))
    };
    let hits = body.lines().filter(|l| numbered(l).is_some()).count();
    let all = body.lines().count();
    if all > 0 && hits * 10 >= all * 9 {
        return body
            .lines()
            .map(|l| match numbered(l) {
                Some((no, at)) => Line {
                    no: Some(no),
                    sign: b' ',
                    code: l[at..].into(),
                },
                None => Line {
                    no: None,
                    sign: b' ',
                    code: l.into(),
                },
            })
            .collect();
    }
    body.lines()
        .zip(offset.max(1)..)
        .map(|(l, no)| Line {
            no: Some(no),
            sign: b' ',
            code: l.into(),
        })
        .collect()
}

fn span_label(lines: &[Line]) -> Option<String> {
    let mut numbers = lines.iter().filter_map(|l| l.no);
    let first = numbers.next()?;
    let last = numbers.next_back().unwrap_or(first);
    Some(if first == last {
        format!("line {first}")
    } else {
        format!("lines {first}\u{2013}{last}")
    })
}

// Diffs.

/// The rows of a unified patch, numbered from its hunk headings.
fn patch_lines(patch: &str) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let (mut old, mut new) = (None::<u32>, None::<u32>);
    for l in patch.lines() {
        if l.starts_with("diff --git ")
            || l.starts_with("index ")
            || l.starts_with("--- ")
            || l.starts_with("+++ ")
            || l.starts_with("*** Begin Patch")
            || l.starts_with("*** End Patch")
        {
            continue;
        }
        if let Some(head) = l.strip_prefix("@@") {
            let mut parts = head.split("@@");
            let ranges = parts.next().unwrap_or_default();
            let start = |sign: char| {
                ranges
                    .split_whitespace()
                    .find_map(|w| w.strip_prefix(sign))
                    .and_then(|w| w.split(',').next()?.parse().ok())
            };
            old = start('-');
            new = start('+');
            let context = parts.next().unwrap_or_default().trim();
            if !out.is_empty() || !context.is_empty() {
                out.push(Line {
                    no: None,
                    sign: b'@',
                    code: if context.is_empty() {
                        "\u{22ef}".into()
                    } else {
                        format!("\u{22ef} {context}").into()
                    },
                });
            }
            continue;
        }
        if let Some(file) = l.strip_prefix("*** ") {
            out.push(Line {
                no: None,
                sign: b'@',
                code: file.into(),
            });
            continue;
        }
        let (sign, code) = match l.as_bytes().first() {
            Some(b'+') => (b'+', &l[1..]),
            Some(b'-') => (b'-', &l[1..]),
            Some(b' ') => (b' ', &l[1..]),
            _ => (b' ', l),
        };
        let no = match sign {
            b'-' => old,
            _ => new,
        };
        if sign != b'+' {
            old = old.map(|n| n + 1);
        }
        if sign != b'-' {
            new = new.map(|n| n + 1);
        }
        out.push(Line {
            no,
            sign,
            code: code.into(),
        });
    }
    out
}

/// A line diff of a replacement, by longest common subsequence. Unnumbered: a replacement does
/// not say where in its file it landed.
fn replace_lines<'a>(old: &'a str, new: &'a str) -> Vec<Line<'a>> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let line = |sign, code: &'a str| Line {
        no: None,
        sign,
        code: code.into(),
    };
    if a.len().saturating_mul(b.len()) > DIFF_CELLS {
        return a
            .iter()
            .map(|l| line(b'-', l))
            .chain(b.iter().map(|l| line(b'+', l)))
            .collect();
    }
    let w = b.len() + 1;
    let mut lcs = vec![0u32; (a.len() + 1) * w];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i * w + j] = if a[i] == b[j] {
                lcs[(i + 1) * w + j + 1] + 1
            } else {
                lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
            };
        }
    }
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            out.push(line(b' ', a[i]));
            i += 1;
            j += 1;
        } else if j == b.len() || i < a.len() && lcs[(i + 1) * w + j] >= lcs[i * w + j + 1] {
            out.push(line(b'-', a[i]));
            i += 1;
        } else {
            out.push(line(b'+', b[j]));
            j += 1;
        }
    }
    out
}

fn patch_path(patch: &str) -> Option<&str> {
    patch.lines().find_map(|l| {
        l.strip_prefix("+++ b/")
            .or_else(|| l.strip_prefix("+++ "))
            .or_else(|| l.strip_prefix("*** Update File: "))
            .or_else(|| l.strip_prefix("*** Add File: "))
            .filter(|p| *p != "/dev/null")
    })
}

// Searches.

/// `path:12:text` as its place and its text; a bare path as a place alone.
fn match_row(l: &str) -> (&str, Option<&str>) {
    for (first, _) in l.match_indices(':') {
        let rest = &l[first + 1..];
        let n = rest.bytes().take_while(u8::is_ascii_digit).count();
        if n > 0 && rest[n..].starts_with(':') {
            return (&l[..first + 1 + n], Some(&rest[n + 1..]));
        }
    }
    (l, None)
}

fn tally_line(l: &str) -> bool {
    let l = l.trim().to_ascii_lowercase();
    let figure = l.split_whitespace().find(|w| w.parse::<u64>().is_ok());
    (figure.is_some() || l.starts_with("no "))
        && l.len() < 80
        && ["match", "file", "result"].iter().any(|w| l.contains(w))
        && !l.contains(':')
        && !l.contains('/')
}

fn search_rows(p: Paint, key: &str, rows: &[&str]) -> El {
    let s = surf(p);
    let font = code_font(p);
    let parsed: Vec<(&str, Option<&str>)> = rows.iter().map(|l| match_row(l)).collect();
    let places = parsed.iter().filter(|(_, text)| text.is_some());
    let widest = places.map(|(place, _)| place.chars().count()).max();
    let mut list = col().key(key.to_owned()).w_full().py(8.0).fill(s.well);
    for (place, found) in parsed {
        let cut = place.rfind('/').map_or(0, |at| at + 1);
        let colon = place[cut..].find(':').map_or(place.len(), |at| at + cut);
        let spans = match found {
            // The file is the figure; its directory and line number recede.
            Some(_) => vec![
                Span::new(0, cut).color(p.muted()),
                Span::new(cut, colon).color(p.text()),
                Span::new(colon, place.len()).color(p.muted()),
            ],
            None => vec![Span::new(0, cut).color(p.muted())],
        };
        let where_ = rich(place.to_owned(), spans)
            .font(font)
            .color(p.text())
            .selectable(true);
        let mut r = row().w_full().px(12.0).gap(16.0).items_start();
        r = match (found, widest) {
            (Some(found), Some(widest)) => r
                .child(
                    where_
                        .truncate()
                        .w((widest.min(40) as f32 * CELL * 1.04).ceil() + 2.0),
                )
                .child(
                    text(found.trim().to_owned())
                        .font(font)
                        .color(Inks::of(p).base)
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .selectable(true),
                ),
            _ => r.child(where_.w_full()),
        };
        list = list.child(r);
    }
    list
}

// One card per call.

fn duration(p: Paint, step: &AtifStep, n: usize, res: Option<&ObservationResult>) -> Option<El> {
    let ms = res
        .and_then(result_ms)
        .or_else(|| (n == 0).then(|| data::step_duration_ms(step)).flatten())
        .filter(|&ms| ms > 0)?;
    Some(meta(p, &ui::dur(ms)))
}

fn exit(p: Paint, res: Option<&ObservationResult>) -> Option<El> {
    let (code, failed) = outcome(res?);
    match (code, failed) {
        (Some(code), _) => Some(
            text(format!("exit {code}"))
                .font(ui::fig_strong(p, 11.5))
                .color(if failed { p.danger() } else { p.muted() })
                .nowrap(),
        ),
        (None, true) => Some(
            text("failed")
                .font(ui::fig_strong(p, 11.5))
                .color(p.danger())
                .nowrap(),
        ),
        _ => None,
    }
}

pub(super) struct Ctx<'a> {
    pub s: &'a App,
    pub p: Paint,
    pub i: usize,
    pub step: &'a AtifStep,
    pub terms: &'a Terms,
}

/// The card for call `n` of a step and the results that answer it.
pub(super) fn call(
    cx: &Ctx,
    n: usize,
    call: &ToolCall,
    results: &[(usize, &ObservationResult)],
) -> El {
    let (p, state) = (cx.p, &cx.s.traj);
    let a = &call.arguments;
    let first = results.first().map(|(_, res)| *res);
    let failed = first.is_some_and(|res| outcome(res).1);
    let mut tail: Vec<El> = Vec::new();
    tail.extend(exit(p, first));
    tail.extend(duration(p, cx.step, n, first));
    let mut sections = Vec::new();
    let out_key = |r: usize| format!("out-{r}");
    // Whatever a specialised card does not consume is drawn as terminal text after it.
    let rest = |sections: &mut Vec<El>, from: usize| {
        for (r, res) in results.iter().skip(from) {
            let src = result_text(res);
            let w = window(&src, cx.i, state, cx.terms);
            sections.push(plain_well(p, &out_key(*r), &src, &w, state, p.text()));
            sections.extend(fold_foot(p, cx.i, &r.to_string(), &w));
        }
    };
    let card = match classify(call) {
        Tool::Shell => {
            let (key, script) = arg_text(a, &COMMAND).unwrap_or_default();
            let script = script.trim_end().to_owned();
            let lines = script.lines().count();
            let head = script.lines().next().unwrap_or_default().to_owned();
            let mut copy = format!("$ {head}");
            let mut spans = vec![Span::new(0, 1).color(p.accent()).weight(600.0)];
            if lines > 1 {
                let at = copy.len();
                copy.push_str(&format!("  +{} lines", lines - 1));
                spans.push(Span::new(at, copy.len()).color(p.muted()).weight(400.0));
                let w = window(&script, cx.i, state, cx.terms);
                sections.push(plain_well(p, "script", &script, &w, state, p.text()));
                if results.is_empty() {
                    sections.extend(fold_foot(p, cx.i, "cmd", &w));
                }
            }
            match first {
                Some(res) if result_text(res).trim().is_empty() => {
                    sections.push(quiet_well(p, &out_key(results[0].0), "no output"));
                    rest(&mut sections, 1);
                }
                _ => rest(&mut sections, 0),
            }
            Card {
                glyph: &icons::TERMINAL,
                title: title(p, copy, spans),
                meta: tail,
                extras: extras(a, &[key]),
                sections,
                failed,
            }
        }
        Tool::Read => {
            let (key, path) = arg_text(a, &PATH).unwrap_or_default();
            let offset = ["offset", "start_line", "line"]
                .iter()
                .find_map(|k| a.get(*k)?.as_u64())
                .unwrap_or(1) as u32;
            let mut metas = Vec::new();
            match first {
                Some(res) if !failed => {
                    let src = result_text(res);
                    let w = window(&src, cx.i, state, cx.terms);
                    let all = read_lines(&src, offset);
                    metas.extend(span_label(&all).map(|l| meta(p, &l)));
                    let shown: Vec<Line> = all
                        .into_iter()
                        .skip(w.skip)
                        .take(w.take.min(MAX_LINES))
                        .collect();
                    sections.push(code_rows(
                        p,
                        &out_key(results[0].0),
                        &shown,
                        Lang::of(&path),
                        Gutter {
                            digits: digits(&shown),
                            signs: false,
                        },
                        state.wrap,
                        above(p, w.skip),
                    ));
                    sections.extend(fold_foot(p, cx.i, &results[0].0.to_string(), &w));
                    rest(&mut sections, 1);
                }
                _ => rest(&mut sections, 0),
            }
            metas.extend(tail);
            Card {
                glyph: &icons::FILE,
                title: path_title(p, &path),
                meta: metas,
                extras: extras(a, &[key, "offset", "limit", "start_line", "line"]),
                sections,
                failed,
            }
        }
        Tool::Write => {
            let (key, path) = arg_text(a, &PATH).unwrap_or_default();
            let (content_key, src) = arg_text(a, &CONTENT).unwrap_or_default();
            let w = window(&src, cx.i, state, cx.terms);
            let shown: Vec<Line> = src
                .lines()
                .zip(1u32..)
                .skip(w.skip)
                .take(w.take.min(MAX_LINES))
                .map(|(l, no)| Line {
                    no: Some(no),
                    sign: b' ',
                    code: l.into(),
                })
                .collect();
            sections.push(code_rows(
                p,
                "script",
                &shown,
                Lang::of(&path),
                Gutter {
                    digits: digits(&shown),
                    signs: false,
                },
                state.wrap,
                above(p, w.skip),
            ));
            sections.extend(fold_foot(p, cx.i, "cmd", &w));
            receipts(cx, results, &mut sections);
            let mut metas = vec![
                text(format!("+{}", w.total))
                    .font(ui::fig_strong(p, 11.5))
                    .color(p.accent())
                    .nowrap(),
                meta(p, "written"),
            ];
            metas.extend(tail);
            Card {
                glyph: &icons::PENCIL,
                title: path_title(p, &path),
                meta: metas,
                extras: extras(a, &[key, content_key]),
                sections,
                failed,
            }
        }
        Tool::Edit => {
            let patch = arg_text(a, &PATCH);
            let old = arg_text(a, &OLD);
            let new = arg_text(a, &NEW);
            let path = arg_text(a, &PATH)
                .map(|(_, path)| path)
                .or_else(|| Some(patch_path(&patch.as_ref()?.1)?.to_owned()))
                .unwrap_or_else(|| call.function_name.clone());
            let empty = String::new();
            let all = match (&patch, &old, &new) {
                (Some((_, patch)), None, None) => patch_lines(patch),
                _ => replace_lines(
                    old.as_ref().map_or(&empty, |(_, old)| old),
                    new.as_ref().map_or(&empty, |(_, new)| new),
                ),
            };
            let count = |sign| all.iter().filter(|l| l.sign == sign).count();
            let (added, removed) = (count(b'+'), count(b'-'));
            let max = limit(state);
            let w = Window {
                skip: 0,
                take: max,
                total: all.len(),
                folded: all.len() > max && !state.display(cx.i).unwrap_or(false),
            };
            let shown = if w.folded { &all[..max] } else { &all[..] };
            let shown = &shown[..shown.len().min(MAX_LINES)];
            sections.push(code_rows(
                p,
                "script",
                shown,
                Lang::of(&path),
                Gutter {
                    digits: digits(shown),
                    signs: true,
                },
                state.wrap,
                None,
            ));
            sections.extend(fold_foot(p, cx.i, "cmd", &w));
            receipts(cx, results, &mut sections);
            let mut metas = vec![
                row()
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(format!("+{added}"))
                            .font(ui::fig_strong(p, 11.5))
                            .color(p.accent())
                            .nowrap(),
                    )
                    .child(
                        text(format!("\u{2212}{removed}"))
                            .font(ui::fig_strong(p, 11.5))
                            .color(if removed > 0 { p.danger() } else { p.muted() })
                            .nowrap(),
                    ),
            ];
            metas.extend(tail);
            let mut drawn: Vec<&str> = PATH.to_vec();
            drawn.extend(PATCH.iter().chain(&OLD).chain(&NEW));
            Card {
                glyph: &icons::PENCIL,
                title: path_title(p, &path),
                meta: metas,
                extras: extras(a, &drawn),
                sections,
                failed,
            }
        }
        Tool::Search => {
            let pattern = arg_text(a, &PATTERN);
            let place = arg_text(a, &PATH);
            let mut copy = pattern
                .as_ref()
                .map(|(_, pattern)| pattern.clone())
                .unwrap_or_default();
            let mut spans = Vec::new();
            if let Some((_, place)) = &place {
                let at = copy.len();
                copy.push_str(if copy.is_empty() { "" } else { "  in " });
                copy.push_str(place);
                spans.push(Span::new(at, copy.len()).color(p.muted()).weight(400.0));
            }
            if copy.is_empty() {
                copy = call.function_name.clone();
            }
            let mut metas = Vec::new();
            match first {
                Some(res) if !failed => {
                    let src = result_text(res);
                    let mut rows: Vec<&str> =
                        src.lines().filter(|l| !l.trim().is_empty()).collect();
                    let said = rows.pop_if(|l| tally_line(l));
                    let kind = if rows.iter().any(|l| match_row(l).1.is_some()) {
                        "match"
                    } else {
                        "result"
                    };
                    let n = rows.len();
                    metas.push(meta(
                        p,
                        &match said {
                            Some(said) => said.trim().to_owned(),
                            None if n == 1 => format!("1 {kind}"),
                            None => {
                                format!("{n} {kind}{}", if kind == "match" { "es" } else { "s" })
                            }
                        },
                    ));
                    let max = limit(state);
                    let w = Window {
                        skip: 0,
                        take: max,
                        total: n,
                        folded: n > max && !state.display(cx.i).unwrap_or(false),
                    };
                    let shown = if w.folded { &rows[..max] } else { &rows[..] };
                    if n == 0 {
                        sections.push(quiet_well(p, &out_key(results[0].0), "nothing found"));
                    } else {
                        sections.push(search_rows(p, &out_key(results[0].0), shown));
                    }
                    sections.extend(fold_foot(p, cx.i, &results[0].0.to_string(), &w));
                    rest(&mut sections, 1);
                }
                _ => rest(&mut sections, 0),
            }
            metas.extend(tail);
            let mut drawn: Vec<&str> = Vec::new();
            drawn.extend(pattern.map(|(key, _)| key));
            drawn.extend(place.map(|(key, _)| key));
            Card {
                glyph: &icons::SEARCH,
                title: title(p, copy, spans),
                meta: metas,
                extras: extras(a, &drawn),
                sections,
                failed,
            }
        }
        Tool::Other => {
            // Short arguments ride in the header; a long one gets a block of its own.
            let long = |v: &Value| match v {
                Value::String(s) => s.contains('\n') || s.len() > 120,
                Value::Object(_) | Value::Array(_) => v.to_string().len() > 120,
                _ => false,
            };
            let mut short: Vec<&str> = Vec::new();
            match a.as_object() {
                Some(map) => {
                    for (k, v) in map {
                        if long(v) {
                            short.push(k);
                            let src = data::value_text(v);
                            let w = window(&src, cx.i, state, cx.terms);
                            sections.push(
                                col()
                                    .w_full()
                                    .child(
                                        row()
                                            .w_full()
                                            .px(12.0)
                                            .pt(8.0)
                                            .fill(surf(p).well)
                                            .child(ui::eyebrow(p, k)),
                                    )
                                    .child(plain_well(p, "script", &src, &w, state, p.text())),
                            );
                        }
                    }
                }
                None if !a.is_null() => {
                    let src = data::value_text(a);
                    let w = window(&src, cx.i, state, cx.terms);
                    sections.push(plain_well(p, "script", &src, &w, state, p.text()));
                }
                None => {}
            }
            rest(&mut sections, 0);
            Card {
                glyph: &icons::SLIDERS,
                title: title(p, call.function_name.clone(), Vec::new()),
                meta: tail,
                extras: extras(a, &short),
                sections,
                failed,
            }
        }
    };
    frame(p, n, card)
}

/// What an edit or a write answered: a line of receipt when it is short, a well when it is not.
fn receipts(cx: &Ctx, results: &[(usize, &ObservationResult)], sections: &mut Vec<El>) {
    let state = &cx.s.traj;
    for (r, res) in results {
        let src = result_text(res);
        let key = format!("out-{r}");
        if src.trim().is_empty() {
            continue;
        }
        if src.trim().lines().count() <= 3 {
            sections.push(receipt(cx.p, &key, &src, outcome(res).1));
        } else {
            let w = window(&src, cx.i, state, cx.terms);
            sections.push(plain_well(cx.p, &key, &src, &w, state, cx.p.text()));
            sections.extend(fold_foot(cx.p, cx.i, &r.to_string(), &w));
        }
    }
}

/// A unified patch as the diff cards draw one: numbered from its hunks, tinted by side.
pub(super) fn diff_block(p: Paint, key: &str, patch: &str, limit: usize) -> El {
    let all = patch_lines(patch);
    let shown = &all[..all.len().min(limit)];
    let s = surf(p);
    let radius = p.round(p.m.radii.md);
    let mut block = col()
        .w_full()
        .radius(radius)
        .clip_rounded(radius)
        .border(p.hair.max(0.5), s.line)
        .child(code_rows(
            p,
            key,
            shown,
            Lang::of(patch_path(patch).unwrap_or_default()),
            Gutter {
                digits: digits(shown),
                signs: true,
            },
            true,
            None,
        ));
    if all.len() > shown.len() {
        block = block.child(quiet_well(
            p,
            "more",
            &ui::more_lines(all.len() - shown.len()),
        ));
    }
    block
}

/// A result no call on this step asked for: its output, under a plain heading.
pub(super) fn orphan(cx: &Ctx, r: usize, res: &ObservationResult) -> El {
    let (p, state) = (cx.p, &cx.s.traj);
    let src = if res.content.is_null() || res.content.as_str() == Some("") {
        res.content.to_string()
    } else {
        result_text(res)
    };
    let w = window(&src, cx.i, state, cx.terms);
    let failed = outcome(res).1;
    let mut tail = Vec::new();
    tail.extend(exit(p, Some(res)));
    tail.extend(
        result_ms(res)
            .filter(|&ms| ms > 0)
            .map(|ms| meta(p, &ui::dur(ms))),
    );
    let mut sections = vec![plain_well(
        p,
        &format!("out-{r}"),
        &src,
        &w,
        state,
        p.text(),
    )];
    sections.extend(fold_foot(p, cx.i, &r.to_string(), &w));
    let card = Card {
        glyph: &icons::TERMINAL,
        title: title(p, "Result".to_owned(), Vec::new()),
        meta: tail,
        extras: None,
        sections,
        failed,
    };
    frame(p, 1000 + r, card)
}

/// A folded step in one line: what it was, and the way back in.
pub(super) fn folded(p: Paint, step: &AtifStep) -> El {
    let s = surf(p);
    let glyph: &'static Icon = match step.tool_calls.first().map(classify) {
        Some(Tool::Shell) => &icons::TERMINAL,
        Some(Tool::Read) => &icons::FILE,
        Some(Tool::Write | Tool::Edit) => &icons::PENCIL,
        Some(Tool::Search) => &icons::SEARCH,
        Some(Tool::Other) => &icons::SLIDERS,
        None => &icons::MORE,
    };
    let radius = p.round(p.m.radii.md);
    row()
        .w_full()
        .h(32.0)
        .px(12.0)
        .gap(10.0)
        .center_y()
        .fill(s.head)
        .radius(radius)
        .border(p.hair.max(0.5), s.line)
        .child(icon(glyph, 13.0).color(p.muted()).a11y_hidden())
        .child(
            text(log_line(step))
                .font(ui::fig(p, 12.5))
                .color(p.muted())
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
        .child(ui::word(p, "Show full step  \u{21b5}", p.muted()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, args: Value) -> Tool {
        classify(&ToolCall {
            function_name: name.into(),
            arguments: args,
            ..Default::default()
        })
    }

    #[test]
    fn tools_are_known_by_what_they_were_asked_not_only_by_name() {
        assert_eq!(tool("shell", json!({"command": "ls"})), Tool::Shell);
        assert_eq!(tool("Bash", json!({"command": "ls"})), Tool::Shell);
        assert_eq!(
            tool("shell", json!({"command": ["bash", "-lc", "ls"]})),
            Tool::Shell
        );
        assert_eq!(tool("mcp__fs__read_file", json!({"path": "a"})), Tool::Read);
        assert_eq!(tool("Read", json!({"file_path": "a"})), Tool::Read);
        assert_eq!(
            tool("write", json!({"path": "a", "content": "b"})),
            Tool::Write
        );
        assert_eq!(
            tool(
                "edit",
                json!({"path": "a", "oldString": "b", "newString": "c"})
            ),
            Tool::Edit
        );
        assert_eq!(tool("apply_patch", json!({"patch": "@@"})), Tool::Edit);
        assert_eq!(tool("Grep", json!({"pattern": "x"})), Tool::Search);
        // A shell with no command, or a name never seen, still gets a card.
        assert_eq!(tool("shell", json!({})), Tool::Other);
        assert_eq!(tool("todowrite", json!({"todos": []})), Tool::Other);
    }

    #[test]
    fn a_read_keeps_the_numbers_its_harness_gave_or_counts_from_the_offset() {
        let numbered = read_lines(
            "Read file /w/a.py, lines 4-6\n4: def f():\n5: \n6:     pass",
            1,
        );
        let got: Vec<_> = numbered.iter().map(|l| (l.no, l.code.as_ref())).collect();
        assert_eq!(
            got,
            [(Some(4), "def f():"), (Some(5), ""), (Some(6), "    pass")]
        );
        assert_eq!(span_label(&numbered).unwrap(), "lines 4\u{2013}6");
        let arrows = read_lines("     1\u{2192}a\n     2\u{2192}b", 1);
        assert_eq!(arrows[1].no, Some(2));
        assert_eq!(arrows[1].code, "b");
        let bare = read_lines("x = 1\ny = 2", 40);
        assert_eq!((bare[0].no, bare[1].no), (Some(40), Some(41)));
        assert_eq!(bare[0].code, "x = 1");
    }

    #[test]
    fn a_replacement_diffs_by_line_and_a_patch_is_numbered_from_its_hunks() {
        let rows = replace_lines("a\nb\nc", "a\nB\nc\nd");
        let got: String = rows.iter().map(|l| l.sign as char).collect();
        assert_eq!(got, " -+ +");
        let rows = patch_lines("--- a/x\n+++ b/x\n@@ -10,3 +10,3 @@ def f():\n keep\n-old\n+new\n");
        let got: Vec<_> = rows
            .iter()
            .map(|l| (l.sign as char, l.no, l.code.as_ref()))
            .collect();
        assert_eq!(
            got,
            [
                ('@', None, "\u{22ef} def f():"),
                (' ', Some(10), "keep"),
                ('-', Some(11), "old"),
                ('+', Some(11), "new"),
            ]
        );
        assert_eq!(patch_path("--- a/x\n+++ b/dir/x.py\n"), Some("dir/x.py"));
    }

    #[test]
    fn search_rows_split_place_from_text_and_tallies_leave_the_list() {
        assert_eq!(
            match_row("src/a.rs:12:fn main() {"),
            ("src/a.rs:12", Some("fn main() {"))
        );
        assert_eq!(match_row("src/a.rs"), ("src/a.rs", None));
        assert!(tally_line("1 match in 1 file"));
        assert!(tally_line("No files found"));
        assert!(!tally_line("src/a.rs:12:3 matches"));
    }

    #[test]
    fn results_report_exit_codes_and_errors_only_where_recorded() {
        let res = |fields: Value| ObservationResult {
            fields: serde_json::from_value(fields).unwrap(),
            ..Default::default()
        };
        assert_eq!(outcome(&res(json!({}))), (None, false));
        assert_eq!(
            outcome(&res(json!({"extra": {"exit_code": 2}}))),
            (Some(2), true)
        );
        assert_eq!(
            outcome(&res(json!({"extra": {"exit_code": 0}}))),
            (Some(0), false)
        );
        assert_eq!(
            outcome(&res(json!({"extra": {"is_error": true}}))),
            (None, true)
        );
    }
}
