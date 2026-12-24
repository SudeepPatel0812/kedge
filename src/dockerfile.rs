//! Dockerfile parsing: instructions, variable expansion and .dockerignore.
//!
//! Follows the Dockerfile reference: parser directives (`# escape=`), line
//! continuations, comments, heredocs (`RUN <<EOF`), JSON ("exec") and shell
//! forms, instruction flags, and the shell-like word processing used by ENV,
//! ARG, LABEL, COPY, WORKDIR, … (`$VAR`, `${VAR:-default}`, quotes, escapes).

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// `["prog", "arg"]`, run directly.
    Exec(Vec<String>),
    /// `prog arg`, run through the stage's SHELL (default `/bin/sh -c`).
    Shell(String),
}

#[derive(Debug, Clone)]
pub struct Instruction {
    pub line: usize,
    /// Upper-case instruction name, e.g. `RUN`.
    pub keyword: String,
    /// `--name=value` flags given before the arguments.
    pub flags: Vec<(String, String)>,
    /// The arguments as written, after continuation lines are joined.
    pub args: String,
    /// Heredoc bodies attached to this instruction (`<<EOF`), in order.
    pub heredocs: Vec<Heredoc>,
}

#[derive(Debug, Clone)]
pub struct Heredoc {
    pub name: String,
    pub body: String,
    /// `<<"EOF"` / `<<'EOF'`: the body is not variable-expanded.
    pub quoted: bool,
}

impl Instruction {
    pub fn flag(&self, name: &str) -> Option<&str> {
        self.flags.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// The command of RUN / CMD / ENTRYPOINT / HEALTHCHECK CMD.
    pub fn command(&self) -> Command {
        command_of(&self.args)
    }

    /// For display: the instruction roughly as written.
    pub fn display(&self) -> String {
        let mut s = self.keyword.clone();
        for (k, v) in &self.flags {
            s.push_str(&format!(" --{k}={v}"));
        }
        if !self.args.is_empty() {
            s.push(' ');
            s.push_str(&self.args);
        }
        s
    }
}

pub fn command_of(args: &str) -> Command {
    let t = args.trim();
    if t.starts_with('[')
        && let Ok(v) = serde_json::from_str::<Vec<String>>(t)
    {
        return Command::Exec(v);
    }
    Command::Shell(t.to_string())
}

const KEYWORDS: &[&str] = &[
    "FROM", "RUN", "CMD", "LABEL", "MAINTAINER", "EXPOSE", "ENV", "ADD", "COPY", "ENTRYPOINT", "VOLUME",
    "USER", "WORKDIR", "ARG", "ONBUILD", "STOPSIGNAL", "HEALTHCHECK", "SHELL",
];

/// Parse a Dockerfile into instructions.
pub fn parse(text: &str) -> Result<Vec<Instruction>> {
    let lines: Vec<&str> = text.lines().collect();
    // Parser directives: only at the very top, before any other line.
    let mut escape = '\\';
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i].trim();
        let Some(d) = l.strip_prefix('#') else { break };
        let Some((k, v)) = d.split_once('=') else { break };
        match k.trim().to_ascii_lowercase().as_str() {
            "escape" => {
                escape = match v.trim() {
                    "\\" => '\\',
                    "`" => '`',
                    other => bail!("line {}: invalid escape character {other:?}", i + 1),
                }
            }
            "syntax" | "check" => {}
            _ => break,
        }
        i += 1;
    }

    let mut out = Vec::new();
    while i < lines.len() {
        let start = i;
        let first = lines[i];
        i += 1;
        let trimmed = first.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Join continuation lines. Comment and blank lines inside are skipped.
        let mut text = String::new();
        let mut cur = first.to_string();
        loop {
            let t = cur.trim_end();
            if let Some(body) = t.strip_suffix(escape) {
                text.push_str(body);
                // The next non-comment, non-blank line continues this one.
                loop {
                    if i >= lines.len() {
                        cur = String::new();
                        break;
                    }
                    let l = lines[i];
                    i += 1;
                    let lt = l.trim_start();
                    if lt.starts_with('#') || lt.is_empty() {
                        continue;
                    }
                    cur = l.to_string();
                    break;
                }
                if cur.is_empty() {
                    break;
                }
            } else {
                text.push_str(t);
                break;
            }
        }
        let text = text.trim();
        let (kw, rest) = match text.find(char::is_whitespace) {
            Some(p) => (&text[..p], text[p..].trim_start()),
            None => (text, ""),
        };
        let keyword = kw.to_ascii_uppercase();
        if !KEYWORDS.contains(&keyword.as_str()) {
            bail!("line {}: unknown instruction: {kw}", start + 1);
        }
        let (flags, args) = split_flags(&keyword, rest);

        // Heredocs: `<<EOF`, `<<-EOF`, `<<"EOF"` in RUN / COPY / ADD.
        let mut heredocs = Vec::new();
        if matches!(keyword.as_str(), "RUN" | "COPY" | "ADD") && !args.trim_start().starts_with('[') {
            for (name, strip_tabs, quoted) in heredoc_markers(&args) {
                let mut body = String::new();
                let mut closed = false;
                while i < lines.len() {
                    let l = lines[i];
                    i += 1;
                    let cmp = if strip_tabs { l.trim_start_matches('\t') } else { l };
                    if cmp == name {
                        closed = true;
                        break;
                    }
                    body.push_str(if strip_tabs { cmp } else { l });
                    body.push('\n');
                }
                if !closed {
                    bail!("line {}: heredoc <<{name} is never closed", start + 1);
                }
                heredocs.push(Heredoc { name, body, quoted });
            }
        }
        out.push(Instruction { line: start + 1, keyword, flags, args, heredocs });
    }
    if out.is_empty() {
        bail!("the Dockerfile has no instructions");
    }
    Ok(out)
}

fn split_flags(keyword: &str, rest: &str) -> (Vec<(String, String)>, String) {
    let takes_flags = matches!(keyword, "FROM" | "RUN" | "COPY" | "ADD" | "HEALTHCHECK");
    let mut flags = Vec::new();
    let mut rest = rest.trim_start();
    if takes_flags {
        while let Some(f) = rest.strip_prefix("--") {
            let end = f.find(char::is_whitespace).unwrap_or(f.len());
            let tok = &f[..end];
            if tok.is_empty() {
                break;
            }
            let (k, v) = tok.split_once('=').unwrap_or((tok, "true"));
            flags.push((k.to_ascii_lowercase(), v.to_string()));
            rest = f[end..].trim_start();
        }
    }
    (flags, rest.to_string())
}

fn heredoc_markers(args: &str) -> Vec<(String, bool, bool)> {
    let mut out = Vec::new();
    let mut rest = args;
    while let Some(p) = rest.find("<<") {
        let mut after = &rest[p + 2..];
        let strip = after.starts_with('-');
        if strip {
            after = &after[1..];
        }
        let quoted = after.starts_with('"') || after.starts_with('\'');
        let name: String = if quoted {
            let q = after.chars().next().unwrap();
            after[1..].split(q).next().unwrap_or("").to_string()
        } else {
            after.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect()
        };
        if !name.is_empty() {
            out.push((name.clone(), strip, quoted));
        }
        rest = &after[name.len().min(after.len())..];
    }
    out
}

// ---------------------------------------------------------------------------
// Word processing: quotes, escapes and $VAR expansion
// ---------------------------------------------------------------------------

pub type Vars = HashMap<String, String>;

/// Expand variables and remove quotes, splitting on unquoted whitespace.
pub fn words(s: &str, vars: &Vars) -> Result<Vec<String>> {
    lex(s, vars, true)
}

/// Expand variables and remove quotes, keeping the text as one word.
pub fn word(s: &str, vars: &Vars) -> Result<String> {
    Ok(lex(s, vars, false)?.into_iter().next().unwrap_or_default())
}

/// Expand variables only (heredoc bodies): quotes are kept as text.
pub fn expand_only(s: &str, vars: &Vars) -> Result<String> {
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() && chars[i + 1] == '$' => {
                out.push('$');
                i += 2;
            }
            '$' => {
                let (v, n) = expand_at(&chars, i, vars)?;
                out.push_str(&v);
                i = n;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(out)
}

fn lex(s: &str, vars: &Vars, split: bool) -> Result<Vec<String>> {
    let chars: Vec<char> = s.trim().chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if split && c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
                i += 1;
            }
            '\'' => {
                started = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    cur.push(chars[i]);
                    i += 1;
                }
                if i >= chars.len() {
                    bail!("unterminated single quote in {s:?}");
                }
                i += 1;
            }
            '"' => {
                started = true;
                i += 1;
                loop {
                    if i >= chars.len() {
                        bail!("unterminated double quote in {s:?}");
                    }
                    match chars[i] {
                        '"' => {
                            i += 1;
                            break;
                        }
                        '\\' if i + 1 < chars.len() && matches!(chars[i + 1], '"' | '\\' | '$') => {
                            cur.push(chars[i + 1]);
                            i += 2;
                        }
                        '$' => {
                            let (v, n) = expand_at(&chars, i, vars)?;
                            cur.push_str(&v);
                            i = n;
                        }
                        ch => {
                            cur.push(ch);
                            i += 1;
                        }
                    }
                }
            }
            '\\' => {
                started = true;
                if i + 1 < chars.len() {
                    cur.push(chars[i + 1]);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '$' => {
                started = true;
                let (v, n) = expand_at(&chars, i, vars)?;
                cur.push_str(&v);
                i = n;
            }
            ch => {
                started = true;
                cur.push(ch);
                i += 1;
            }
        }
    }
    if started || !split {
        out.push(cur);
    }
    Ok(out)
}

/// Expand the variable reference starting at `chars[i] == '$'`. Returns the
/// value and the index just past the reference.
fn expand_at(chars: &[char], i: usize, vars: &Vars) -> Result<(String, usize)> {
    let mut j = i + 1;
    if j < chars.len() && chars[j] == '{' {
        j += 1;
        let start = j;
        while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
            j += 1;
        }
        let name: String = chars[start..j].iter().collect();
        if name.is_empty() {
            bail!("bad substitution: empty variable name");
        }
        // Modifier: :- :+ - +
        let mut modifier = String::new();
        if j < chars.len() && chars[j] == ':' {
            modifier.push(':');
            j += 1;
        }
        if j < chars.len() && (chars[j] == '-' || chars[j] == '+') {
            modifier.push(chars[j]);
            j += 1;
        } else if !modifier.is_empty() {
            bail!("unsupported substitution ${{{name}:...}}; kedge supports :- and :+");
        }
        // The word runs to the matching '}' (nesting allowed).
        let wstart = j;
        let mut depth = 1;
        while j < chars.len() {
            match chars[j] {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        if j >= chars.len() {
            bail!("missing closing }} in ${{{name}...");
        }
        let raw: String = chars[wstart..j].iter().collect();
        let value = vars.get(&name);
        let set = value.is_some();
        let nonempty = value.is_some_and(|v| !v.is_empty());
        let result = match modifier.as_str() {
            "" => {
                if !raw.is_empty() {
                    bail!("unsupported substitution in ${{{name}{raw}}}");
                }
                value.cloned().unwrap_or_default()
            }
            ":-" => if nonempty { value.cloned().unwrap() } else { word(&raw, vars)? },
            "-" => if set { value.cloned().unwrap() } else { word(&raw, vars)? },
            ":+" => if nonempty { word(&raw, vars)? } else { String::new() },
            "+" => if set { word(&raw, vars)? } else { String::new() },
            _ => unreachable!(),
        };
        Ok((result, j + 1))
    } else {
        let start = j;
        while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
            j += 1;
        }
        if j == start {
            return Ok(("$".into(), j)); // a lone '$'
        }
        let name: String = chars[start..j].iter().collect();
        Ok((vars.get(&name).cloned().unwrap_or_default(), j))
    }
}

/// `KEY=value KEY2="v 2"` (and the legacy `ENV KEY value with spaces`).
pub fn key_values(args: &str, vars: &Vars, legacy_allowed: bool) -> Result<Vec<(String, String)>> {
    let first = args.split_whitespace().next().unwrap_or("");
    if legacy_allowed && !first.contains('=') {
        let (k, v) = args.trim().split_once(char::is_whitespace).unwrap_or((args.trim(), ""));
        if k.is_empty() {
            bail!("missing key");
        }
        return Ok(vec![(k.to_string(), word(v.trim(), vars)?)]);
    }
    let mut out = Vec::new();
    for w in words(args, vars)? {
        let (k, v) = w.split_once('=').ok_or_else(|| anyhow!("{w:?} should be KEY=VALUE"))?;
        if k.is_empty() {
            bail!("{w:?} has an empty key");
        }
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

/// Docker duration syntax: `30s`, `1m30s`, `500ms`, `1h`. In nanoseconds.
pub fn duration_ns(s: &str) -> Result<u64> {
    let mut total: f64 = 0.0;
    let mut num = String::new();
    let mut chars = s.chars().peekable();
    if s.is_empty() {
        bail!("empty duration");
    }
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let mut unit = c.to_string();
        while let Some(&n) = chars.peek() {
            if n.is_ascii_alphabetic() {
                unit.push(n);
                chars.next();
            } else {
                break;
            }
        }
        let v: f64 = num.parse().with_context(|| format!("invalid duration {s:?}"))?;
        num.clear();
        total += v * match unit.as_str() {
            "ns" => 1.0,
            "us" | "µs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => bail!("invalid duration unit in {s:?}"),
        };
    }
    if !num.is_empty() {
        bail!("duration {s:?} needs a unit, like 30s");
    }
    Ok(total as u64)
}

// ---------------------------------------------------------------------------
// .dockerignore and COPY wildcards
// ---------------------------------------------------------------------------

pub struct Ignore {
    patterns: Vec<(Vec<String>, bool)>, // components, is exception (!)
}

impl Ignore {
    pub fn parse(text: &str) -> Self {
        let mut patterns = Vec::new();
        for line in text.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let (neg, p) = match l.strip_prefix('!') {
                Some(p) => (true, p.trim()),
                None => (false, l),
            };
            let comps: Vec<String> = p
                .trim_start_matches('/')
                .split('/')
                .filter(|c| !c.is_empty() && *c != ".")
                .map(str::to_string)
                .collect();
            if !comps.is_empty() {
                patterns.push((comps, neg));
            }
        }
        Self { patterns }
    }

    pub fn has_exceptions(&self) -> bool {
        self.patterns.iter().any(|(_, neg)| *neg)
    }

    /// Is `rel` (a context-relative path with '/' separators) excluded?
    pub fn excluded(&self, rel: &str) -> bool {
        let comps: Vec<&str> = rel.split('/').filter(|c| !c.is_empty()).collect();
        let mut excluded = false;
        for (pat, neg) in &self.patterns {
            // A pattern matches the path itself or any directory above it.
            let hit = (1..=comps.len()).any(|n| match_components(pat, &comps[..n]));
            if hit {
                excluded = !neg;
            }
        }
        excluded
    }
}

/// Match path components against pattern components; `**` matches any
/// number of components.
pub fn match_components(pat: &[String], path: &[&str]) -> bool {
    match pat.first() {
        None => path.is_empty(),
        Some(p) if p == "**" => (0..=path.len()).any(|k| match_components(&pat[1..], &path[k..])),
        Some(p) => !path.is_empty() && glob_match(p, path[0]) && match_components(&pat[1..], &path[1..]),
    }
}

/// Go's filepath.Match for one component: `*`, `?`, `[a-z]`, `[^a]`, `\x`.
pub fn glob_match(pattern: &str, name: &str) -> bool {
    fn m(p: &[char], n: &[char]) -> bool {
        if p.is_empty() {
            return n.is_empty();
        }
        match p[0] {
            '*' => (0..=n.len()).any(|k| m(&p[1..], &n[k..])),
            '?' => !n.is_empty() && m(&p[1..], &n[1..]),
            '[' => {
                if n.is_empty() {
                    return false;
                }
                let mut j = 1;
                let negate = j < p.len() && (p[j] == '^' || p[j] == '!');
                if negate {
                    j += 1;
                }
                let mut matched = false;
                let mut first = true;
                while j < p.len() && (first || p[j] != ']') {
                    first = false;
                    let lo = if p[j] == '\\' && j + 1 < p.len() { j += 1; p[j] } else { p[j] };
                    let hi = if j + 2 < p.len() && p[j + 1] == '-' && p[j + 2] != ']' {
                        j += 2;
                        p[j]
                    } else {
                        lo
                    };
                    if lo <= n[0] && n[0] <= hi {
                        matched = true;
                    }
                    j += 1;
                }
                if j >= p.len() {
                    return false; // unterminated class
                }
                matched != negate && m(&p[j + 1..], &n[1..])
            }
            '\\' if p.len() > 1 => !n.is_empty() && n[0] == p[1] && m(&p[2..], &n[1..]),
            c => !n.is_empty() && n[0] == c && m(&p[1..], &n[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    m(&p, &n)
}

pub fn has_wildcard(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Vars {
        [("A", "one"), ("EMPTY", ""), ("P", "/usr/local")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn expansion() {
        let v = vars();
        assert_eq!(word("$A", &v).unwrap(), "one");
        assert_eq!(word("${A}x", &v).unwrap(), "onex");
        assert_eq!(word("${NOPE:-dflt}", &v).unwrap(), "dflt");
        assert_eq!(word("${EMPTY:-dflt}", &v).unwrap(), "dflt");
        assert_eq!(word("${EMPTY-dflt}", &v).unwrap(), "");
        assert_eq!(word("${A:+yes}", &v).unwrap(), "yes");
        assert_eq!(word("${NOPE:+yes}", &v).unwrap(), "");
        assert_eq!(word("'$A'", &v).unwrap(), "$A");
        assert_eq!(word("\"$A b\"", &v).unwrap(), "one b");
        assert_eq!(word("\\$A", &v).unwrap(), "$A");
        assert_eq!(word("${P}/bin:$PATHX", &v).unwrap(), "/usr/local/bin:");
        assert_eq!(words("a \"b c\" d", &v).unwrap(), vec!["a", "b c", "d"]);
    }

    #[test]
    fn env_forms() {
        let v = vars();
        assert_eq!(key_values("A=1 B=\"two words\" C=$A", &v, true).unwrap(),
            vec![("A".into(), "1".into()), ("B".into(), "two words".into()), ("C".into(), "one".into())]);
        assert_eq!(key_values("NAME some value", &v, true).unwrap(), vec![("NAME".into(), "some value".into())]);
    }

    #[test]
    fn parsing() {
        let df = "# syntax=docker/dockerfile:1\nFROM alpine AS base\n# comment\nRUN echo a \\\n  # inner comment\n  && echo b\nCOPY --from=base --chown=1:1 /a /b\nRUN <<EOF\necho hi\nEOF\nCMD [\"sh\", \"-c\", \"x\"]\n";
        let ins = parse(df).unwrap();
        assert_eq!(ins.len(), 5);
        assert_eq!(ins[1].args, "echo a   && echo b");
        assert_eq!(ins[2].flag("from"), Some("base"));
        assert_eq!(ins[2].flag("chown"), Some("1:1"));
        assert_eq!(ins[3].heredocs[0].body, "echo hi\n");
        assert_eq!(ins[4].command(), Command::Exec(vec!["sh".into(), "-c".into(), "x".into()]));
    }

    #[test]
    fn ignore() {
        let ig = Ignore::parse("node_modules\n*.log\n!keep.log\n**/tmp\n/build/\n");
        assert!(ig.excluded("node_modules/x/y.js"));
        assert!(ig.excluded("a.log"));
        assert!(!ig.excluded("keep.log"));
        assert!(ig.excluded("src/deep/tmp/f"));
        assert!(ig.excluded("build/out"));
        assert!(!ig.excluded("src/main.rs"));
        assert!(glob_match("*.json", "package.json"));
        assert!(glob_match("[a-c]?", "b1"));
        assert!(!glob_match("[^a-c]?", "b1"));
    }

    #[test]
    fn durations() {
        assert_eq!(duration_ns("30s").unwrap(), 30_000_000_000);
        assert_eq!(duration_ns("1m30s").unwrap(), 90_000_000_000);
        assert_eq!(duration_ns("500ms").unwrap(), 500_000_000);
    }
}
