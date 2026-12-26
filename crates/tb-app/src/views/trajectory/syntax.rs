//! A small line tokenizer for code wells: comments, strings, numbers and keywords, in one hue.
//! It marks what helps the eye find structure and leaves everything else in the base ink.

use rune::{Color, Span};
use rune_ui::Paint;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lang {
    Plain,
    Python,
    /// Braces, `//` and `/* */`: Rust, C, Go, Java, JavaScript, TypeScript, Zig.
    Curly,
    Shell,
    /// `#` comments and quoted strings: TOML, YAML, Dockerfile, Makefile.
    Config,
    Json,
}

impl Lang {
    pub(super) fn of(path: &str) -> Self {
        let name = path.rsplit('/').next().unwrap_or(path);
        let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
        match ext.to_ascii_lowercase().as_str() {
            "py" | "pyi" => Self::Python,
            "rs" | "c" | "h" | "cc" | "cpp" | "hpp" | "go" | "java" | "js" | "jsx" | "ts"
            | "tsx" | "mjs" | "cjs" | "zig" | "swift" | "kt" | "cs" | "css" => Self::Curly,
            "sh" | "bash" | "zsh" | "fish" => Self::Shell,
            "toml" | "yaml" | "yml" | "ini" | "cfg" | "conf" | "mk" => Self::Config,
            "json" | "jsonl" => Self::Json,
            _ => match name {
                "Dockerfile" | "Makefile" | "Justfile" => Self::Config,
                _ => Self::Plain,
            },
        }
    }

    fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Python => &[
                "and", "as", "assert", "async", "await", "break", "class", "continue", "def",
                "del", "elif", "else", "except", "finally", "for", "from", "global", "if",
                "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return",
                "try", "while", "with", "yield", "None", "True", "False", "self",
            ],
            Self::Curly => &[
                "as",
                "async",
                "await",
                "break",
                "case",
                "catch",
                "class",
                "const",
                "continue",
                "default",
                "defer",
                "do",
                "else",
                "enum",
                "export",
                "extends",
                "extern",
                "false",
                "fn",
                "for",
                "from",
                "func",
                "function",
                "go",
                "if",
                "impl",
                "import",
                "in",
                "interface",
                "let",
                "loop",
                "match",
                "mod",
                "move",
                "mut",
                "new",
                "nil",
                "null",
                "package",
                "pub",
                "return",
                "self",
                "static",
                "struct",
                "super",
                "switch",
                "this",
                "throw",
                "trait",
                "true",
                "try",
                "type",
                "typeof",
                "unsafe",
                "use",
                "var",
                "void",
                "where",
                "while",
                "yield",
            ],
            Self::Shell => &[
                "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function",
                "if", "in", "local", "return", "set", "then", "until", "while",
            ],
            Self::Json | Self::Config => &["true", "false", "null"],
            Self::Plain => &[],
        }
    }

    fn hash_comments(self) -> bool {
        matches!(self, Self::Python | Self::Shell | Self::Config)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Inks {
    pub base: Color,
    keyword: Color,
    string: Color,
    comment: Color,
}

impl Inks {
    pub(super) fn of(p: Paint) -> Self {
        let mix = rune_ui::color::mix_srgb;
        Self {
            base: mix(p.text(), p.muted(), 0.22),
            keyword: p.text(),
            string: mix(p.muted(), p.accent(), 0.55),
            comment: mix(p.muted(), p.faint(), 0.35),
        }
    }
}

/// What a line ends inside of, carried into the next one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Carry {
    #[default]
    Code,
    /// A Python triple-quoted string, by its quote byte.
    Triple(u8),
    BlockComment,
}

/// Styled ranges for one line of `lang`.
pub(super) fn line(lang: Lang, src: &str, inks: &Inks, carry: &mut Carry) -> Vec<Span> {
    let mut out = Vec::new();
    if lang == Lang::Plain {
        return out;
    }
    let b = src.as_bytes();
    let mut i = 0;
    let comment = |a: usize, z: usize| Span::new(a, z).color(inks.comment);
    let string = |a: usize, z: usize| Span::new(a, z).color(inks.string);
    match *carry {
        Carry::Triple(q) => {
            let close = [q; 3];
            match find(b, 0, &close) {
                Some(end) => {
                    out.push(string(0, end + 3));
                    i = end + 3;
                    *carry = Carry::Code;
                }
                None => {
                    out.push(string(0, b.len()));
                    return out;
                }
            }
        }
        Carry::BlockComment => match find(b, 0, b"*/") {
            Some(end) => {
                out.push(comment(0, end + 2));
                i = end + 2;
                *carry = Carry::Code;
            }
            None => {
                out.push(comment(0, b.len()));
                return out;
            }
        },
        Carry::Code => {}
    }
    while i < b.len() {
        let c = b[i];
        if lang.hash_comments() && c == b'#' && (i == 0 || b[i - 1].is_ascii_whitespace()) {
            out.push(comment(i, b.len()));
            break;
        }
        if lang == Lang::Curly && b[i..].starts_with(b"//") {
            out.push(comment(i, b.len()));
            break;
        }
        if lang == Lang::Curly && b[i..].starts_with(b"/*") {
            match find(b, i + 2, b"*/") {
                Some(end) => {
                    out.push(comment(i, end + 2));
                    i = end + 2;
                    continue;
                }
                None => {
                    out.push(comment(i, b.len()));
                    *carry = Carry::BlockComment;
                    break;
                }
            }
        }
        if lang == Lang::Python && (b[i..].starts_with(b"\"\"\"") || b[i..].starts_with(b"'''")) {
            match find(b, i + 3, &[c; 3]) {
                Some(end) => {
                    out.push(string(i, end + 3));
                    i = end + 3;
                    continue;
                }
                None => {
                    out.push(string(i, b.len()));
                    *carry = Carry::Triple(c);
                    break;
                }
            }
        }
        if c == b'"' || c == b'`' && lang == Lang::Curly || c == b'\'' {
            // A lone quote is a lifetime or an apostrophe, not a string.
            if let Some(end) = quoted(b, i) {
                if c != b'\'' || lang != Lang::Curly || end - i <= 4 {
                    out.push(string(i, end));
                }
                i = end;
                continue;
            }
            i += 1;
            continue;
        }
        if c.is_ascii_digit() && (i == 0 || !word(b[i - 1])) {
            let end = i + b[i..]
                .iter()
                .position(|&d| !(d.is_ascii_alphanumeric() || d == b'.' || d == b'_'))
                .unwrap_or(b.len() - i);
            out.push(Span::new(i, end).color(inks.keyword));
            i = end;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let end = i + b[i..].iter().position(|&d| !word(d)).unwrap_or(b.len() - i);
            if lang.keywords().contains(&&src[i..end]) {
                out.push(Span::new(i, end).color(inks.keyword).weight(560.0));
            }
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

fn word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    b.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|at| at + from)
}

/// The end of the string opened at `at`, past its closing quote.
fn quoted(b: &[u8], at: usize) -> Option<usize> {
    let q = b[at];
    let mut i = at + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == q => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marks(lang: Lang, src: &str) -> Vec<&str> {
        let inks = Inks::of(crate::theme::instrument(
            true,
            rune_ui::Density::Compact,
            1.0,
        ));
        let mut carry = Carry::default();
        line(lang, src, &inks, &mut carry)
            .iter()
            .map(|s| &src[s.start as usize..s.end as usize])
            .collect()
    }

    #[test]
    fn languages_come_from_the_file_name() {
        assert_eq!(Lang::of("/workspace/marquee/app.py"), Lang::Python);
        assert_eq!(Lang::of("src/main.rs"), Lang::Curly);
        assert_eq!(Lang::of("Dockerfile"), Lang::Config);
        assert_eq!(Lang::of("README.md"), Lang::Plain);
    }

    #[test]
    fn keywords_strings_numbers_and_comments_are_marked_and_nothing_else() {
        assert_eq!(
            marks(Lang::Python, "def apply(path, ttl=30):  # why"),
            ["def", "30", "# why"]
        );
        assert_eq!(
            marks(Lang::Curly, "let s: &'a str = \"a // b\"; // c"),
            ["let", "\"a // b\"", "// c"]
        );
        assert_eq!(marks(Lang::Curly, "let c = '\\n';"), ["let", "'\\n'"]);
        assert_eq!(marks(Lang::Plain, "if 1 # x"), Vec::<&str>::new());
        assert_eq!(marks(Lang::Shell, "echo \"$#\" x#y"), ["\"$#\""]);
    }

    #[test]
    fn a_docstring_and_a_block_comment_carry_across_lines() {
        let inks = Inks::of(crate::theme::instrument(
            true,
            rune_ui::Density::Compact,
            1.0,
        ));
        let mut carry = Carry::default();
        line(Lang::Python, "x = \"\"\"open", &inks, &mut carry);
        assert_eq!(carry, Carry::Triple(b'"'));
        let spans = line(Lang::Python, "still\"\"\" + 1", &inks, &mut carry);
        assert_eq!(carry, Carry::Code);
        assert_eq!((spans[0].start, spans[0].end), (0, 8));
        line(Lang::Curly, "a /* b", &inks, &mut carry);
        assert_eq!(carry, Carry::BlockComment);
        line(Lang::Curly, "c */ d", &inks, &mut carry);
        assert_eq!(carry, Carry::Code);
    }
}
