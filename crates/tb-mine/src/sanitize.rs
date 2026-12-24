//! Best-effort redaction of credentials and personal identifiers from mined text.
//!
//! Always sanitize before truncating: a cut token no longer matches its pattern.

use regex::{Captures, Regex};
use std::net::Ipv4Addr;
use std::sync::LazyLock;

const REDACTED: &str = "<redacted>";

/// Ordered fixed replacements. Structured secrets go first so the later, broader
/// rules never see half of one.
static RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        // ANSI escapes can split a token in two.
        (r"\x1b\[[0-9;?]*[ -/]*[@-~]", ""),
        (
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|\z)",
            "<redacted-private-key>",
        ),
        (
            r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/@]+@",
            "${1}<redacted>@",
        ),
        (r#"\bop://[^\s"'`)]+"#, REDACTED),
        (
            r#"(?i)\b(authorization\\*["']?\s*[:=]\s*\\*["']?)(?:(?:bearer|basic|token|digest)\s+)?[^\s"'\\,;]+"#,
            "${1}<redacted>",
        ),
        (r#"(?i)\b((?:set-)?cookie\s*:\s*)[^\n"']+"#, "${1}<redacted>"),
        (r"\beyJ[\w-]{8,}\.[\w-]+(?:\.[\w-]*)*", REDACTED),
        (
            r"\b(?:sk|pk|rk)[-_][\w-]{16,}|\b(?:gh[pousr]_|github_pat_|glpat-|hf_|npm_|pypi-|lin_api_|lin_oauth_|ntn_|tskey-|dop_v1_|whsec_|r8_|xai-|gsk_|tvly-|fc-|ops_|tid_|tsec_)[\w-]{12,}|\bxox[a-z]-[\w-]{8,}|\b(?:AKIA|ASIA)[A-Z0-9]{16}\b|\bAIza[\w-]{30,}|\bya29\.[\w.-]+|\bSG\.[\w-]{16,}\.[\w-]+|\ba[ks]-[A-Za-z0-9]{20,}",
            REDACTED,
        ),
        (
            r#"(?i)([\w.-]*(?:api[_-]?key|access[_-]?key|private[_-]?key|secret|token|password|passwd|passphrase|credential)[\w.-]*\\*["']?\s*(?::=|=>|[:=])\s*)(?:\\"[^"\n]*"|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|[^\s,;)}\]]+)"#,
            "${1}<redacted>",
        ),
        (
            r#"(?i)(--?[\w-]*(?:api-?key|secret|token|password|passphrase)\s+)(?:"[^"\n]*"|'[^'\n]*'|[^\s"'-]\S*)"#,
            "${1}<redacted>",
        ),
        (
            r"(?i)\b((?:password|passwd|passphrase)\s+is\s+)\S+",
            "${1}<redacted>",
        ),
        (
            r"(?i)\b[\w.+%-]+@(?:[a-z0-9-]+\.)+[a-z]{2,}\b",
            "<redacted-email>",
        ),
        (r"(?i)\b[a-z0-9.-]+\.ts\.net\b", "<redacted-host>"),
        (
            r#"(?i)\b[a-z]:(?:\\+|/)users(?:\\+|/)[^\\/\s"'`:;,<>()]+"#,
            "~",
        ),
        (r#"/(?:var/)?(?:home|Users)/[^/\\\s"'`:;,<>()\[\]]+"#, "~"),
        (r"(^|[\s:=(`'\x22])/root\b", "${1}~"),
        // Agent project directories encode the home path with dashes.
        (r"(?m)(^|[/\s])-(?:home|Users)-[A-Za-z0-9_]+", "${1}-home"),
    ]
    .into_iter()
    .map(|(pattern, replacement)| {
        (
            Regex::new(pattern).expect("static redaction pattern"),
            replacement,
        )
    })
    .collect()
});

static BEARER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(bearer\s+)([A-Za-z0-9._~+/=-]{8,})").expect("static pattern")
});
static IPV4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{1,3}(?:\.\d{1,3}){3}\b").expect("static pattern"));
static OPAQUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9_+=-]{32,}").expect("static pattern"));

/// Redact tokens, keys, emails, home directories and network identifiers.
pub(crate) fn sanitize(text: &str) -> String {
    let mut out = text.to_owned();
    for (pattern, replacement) in RULES.iter() {
        if pattern.is_match(&out) {
            out = pattern.replace_all(&out, *replacement).into_owned();
        }
    }
    let out = BEARER.replace_all(&out, |c: &Captures<'_>| {
        // Leaves prose such as "bearer authentication" alone.
        if c[2].len() >= 20 || c[2].bytes().any(|b| b.is_ascii_digit()) {
            format!("{}{REDACTED}", &c[1])
        } else {
            c[0].to_owned()
        }
    });
    let out = IPV4.replace_all(&out, |c: &Captures<'_>| match c[0].parse::<Ipv4Addr>() {
        Ok(ip) if !ip.is_loopback() && !ip.is_unspecified() => "<redacted-ip>".to_owned(),
        _ => c[0].to_owned(),
    });
    OPAQUE
        .replace_all(&out, |c: &Captures<'_>| {
            if looks_random(&c[0]) {
                REDACTED.to_owned()
            } else {
                c[0].to_owned()
            }
        })
        .into_owned()
}

/// Mixed-case strings with several digits. Lowercase hex (commits, digests) is kept.
fn looks_random(text: &str) -> bool {
    let count = |f: fn(&u8) -> bool| text.as_bytes().iter().filter(|b| f(b)).count();
    count(u8::is_ascii_uppercase) >= 4
        && count(u8::is_ascii_lowercase) >= 4
        && count(u8::is_ascii_digit) >= 4
}

#[cfg(test)]
mod tests {
    use super::sanitize;

    #[test]
    fn removes_secrets() {
        // Assembled at runtime so secret scanners do not flag this file.
        let body = "abcdefghij0123456789ABCDEFGHIJ";
        let cases = [
            format!("sk-{body}"),
            format!("use ghp_{body} now"),
            format!("Authorization: Bearer {body}"),
            format!("curl -H 'authorization: Basic {body}'"),
            format!("bearer {body}"),
            format!("API_KEY={body}"),
            format!(r#"{{"password":"{body} with spaces"}}"#),
            format!(r#"{{\"client_secret\":\"{body}\"}}"#),
            format!("tool --token {body}"),
            format!("the password is {body}"),
            format!("postgres://admin:{body}@db.internal/x"),
            format!("Cookie: session={body}; other={body}"),
            format!("eyJhbGciOiJI.{body}.{body}"),
            format!(
                "-----BEGIN OPENSSH PRIVATE KEY-----\n{body}\n-----END OPENSSH PRIVATE KEY-----"
            ),
            format!("-----BEGIN PRIVATE KEY-----\n{body}"),
            format!("ghp_abc\x1b[0m{body}"),
            format!("unlabelled {body}{body}"),
        ];
        for case in cases {
            let clean = sanitize(&case);
            assert!(!clean.contains("0123456789"), "{case:?} -> {clean:?}");
            assert!(!clean.contains("with spaces"), "{clean:?}");
            assert_eq!(sanitize(&clean), clean, "not idempotent: {case:?}");
        }
    }

    #[test]
    fn removes_personal_identifiers() {
        assert_eq!(
            sanitize("mail a.b+c@example.co.uk"),
            "mail <redacted-email>"
        );
        assert_eq!(sanitize("/home/alice/src/x.rs:4"), "~/src/x.rs:4");
        assert_eq!(sanitize("file:///Users/alice/x"), "file://~/x");
        assert_eq!(sanitize(r"C:\Users\alice\x"), r"~\x");
        assert_eq!(sanitize("cat /root/x"), "cat ~/x");
        assert_eq!(
            sanitize("~/.claude/projects/-home-alice/memory"),
            "~/.claude/projects/-home/memory"
        );
        assert_eq!(sanitize("ssh 192.168.1.20"), "ssh <redacted-ip>");
        assert_eq!(sanitize("box.tail1234.ts.net"), "<redacted-host>");
    }

    #[test]
    fn keeps_ordinary_text() {
        for text in [
            "fix the token refresh in src/auth.rs:42",
            "bearer authentication is basic stuff",
            "listen on 127.0.0.1:4740 and 0.0.0.0",
            "bump tokio@1.52.3",
            "348f23d0a1b2c3d4e5f60718293a4b5c6d7e8f90",
            "crates/tb-mine/src/very_long_module_name_for_testing.rs",
            "naïve 日本語",
        ] {
            assert_eq!(sanitize(text), text);
        }
    }
}
