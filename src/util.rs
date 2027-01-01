//! Small helpers shared by the rest of the crate: logging, `$VAR` expansion,
//! glob matching, version ordering and file utilities.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// `log.Printf`-style progress output on stderr, with a timestamp.
#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = writeln!(::std::io::stderr().lock(), "{} {}", $crate::__private::timestamp(), format_args!($($arg)*));
    }};
}

/// Write a report, allowing a downstream consumer to finish early. Flush
/// explicitly so a full filesystem is reported even for a small report.
pub fn stdout(write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>) -> Result<(), String> {
    use io::Write;
    let mut out = io::BufWriter::with_capacity(64 << 10, io::stdout().lock());
    match write(&mut out).and_then(|()| out.flush()) {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(format!("stdout: {e}")),
        _ => Ok(()),
    }
}

pub fn json_stdout(value: &impl serde::Serialize, pretty: bool) -> Result<(), String> {
    stdout(|out| {
        if pretty {
            serde_json::to_writer_pretty(&mut *out, value)?;
        } else {
            serde_json::to_writer(&mut *out, value)?;
        }
        writeln!(out)
    })
}

/// The current UTC time as `YYYY/MM/DD HH:MM:SS`.
pub fn timestamp() -> String {
    let (y, mo, d, h, mi, s) = civil_now();
    format!("{y:04}/{mo:02}/{d:02} {h:02}:{mi:02}:{s:02}")
}

/// The current UTC time as RFC 3339 (`2024-01-02T03:04:05Z`).
pub fn rfc3339_now() -> String {
    let (y, mo, d, h, mi, s) = civil_now();
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

fn civil_now() -> (i64, u32, u32, u32, u32, u32) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400) as u32;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rem / 3600, rem / 60 % 60, rem % 60)
}

/// Expand `$VAR`, `${VAR}`, `${VAR:-default}`, `${VAR-default}`,
/// `${VAR:+alt}` and `${VAR+alt}` in `s` from `vars` (unset is empty), the
/// subset of shell parameter expansion recipes use. `\$` is a literal `$`;
/// quotes are kept as they are (the result is a value, not shell words).
pub fn expand(s: &str, vars: &HashMap<String, String>) -> String {
    if !s.contains('$') {
        return s.to_owned();
    }
    let get = |k: &str| vars.get(k).map(String::as_str);
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && chars.get(i + 1) == Some(&'$') {
            out.push('$');
            i += 2;
            continue;
        }
        if c != '$' {
            out.push(c);
            i += 1;
            continue;
        }
        match chars.get(i + 1) {
            Some('{') => {
                // find the matching brace, allowing nested ${...} in defaults
                let mut depth = 1;
                let mut j = i + 2;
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
                    // unterminated: keep literally
                    out.extend(&chars[i..]);
                    break;
                }
                let inner: String = chars[i + 2..j].iter().collect();
                out.push_str(&expand_braced(&inner, vars, &get));
                i = j + 1;
            }
            Some(&n) if n == '_' || n.is_ascii_alphabetic() => {
                let mut j = i + 1;
                while j < chars.len() && (chars[j] == '_' || chars[j].is_ascii_alphanumeric()) {
                    j += 1;
                }
                let name: String = chars[i + 1..j].iter().collect();
                out.push_str(get(&name).unwrap_or(""));
                i = j;
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    out
}

// Accept literal decimal offsets and nonnegative lengths. Bash treats
// leading zeroes as octal and evaluates expressions in either position.
// Leave those forms to the shell.
fn substring(op: &str) -> Option<(isize, usize)> {
    let args = op.strip_prefix(':')?;
    let number = |s: &str| {
        let s = s.trim();
        let digits = s.strip_prefix('-').unwrap_or(s);
        if digits != "0" && digits.starts_with('0') || s.starts_with('+') {
            return None;
        }
        s.parse::<isize>().ok()
    };
    match args.split_once(':') {
        Some((start, len)) => Some((number(start)?, number(len)?.try_into().ok()?)),
        None => Some((number(args)?, usize::MAX)),
    }
}

/// Check braced operators in declarative values, including nested defaults.
/// Shell hooks use their interpreter's own syntax instead.
pub(crate) fn validate_expansions(s: &str) -> Result<(), String> {
    for (pos, _) in s.match_indices("${") {
        if s[..pos].ends_with('\\') {
            continue;
        }
        let rest = &s[pos + 2..];
        let Some((inner, _)) = rest.split_once('}') else {
            return Err(format!("unterminated parameter expansion in {s:?}"));
        };
        let body = inner.strip_prefix('#').unwrap_or(inner);
        let name_len = body
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        let op = &body[name_len..];
        let valid = name_len > 0
            && !body.as_bytes()[0].is_ascii_digit()
            && (op.is_empty()
                || (body == inner
                    && (op.starts_with(['-', '+', '#', '%', '/'])
                        || op.starts_with(":-")
                        || op.starts_with(":+")
                        || substring(op).is_some())));
        if !valid {
            return Err(format!("unsupported parameter expansion in {s:?}"));
        }
    }
    Ok(())
}

fn expand_braced<'a>(
    inner: &str,
    vars: &HashMap<String, String>,
    get: &dyn Fn(&str) -> Option<&'a str>,
) -> String {
    if let Some(n) = inner.strip_prefix('#')
        && !n.is_empty()
        && n.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
    {
        return get(n).map_or(0, |v| v.chars().count()).to_string();
    }
    let name_end = inner
        .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
        .unwrap_or(inner.len());
    let (name, op) = inner.split_at(name_end);
    let val = get(name);
    let set_nonempty = val.is_some_and(|v| !v.is_empty());
    if let Some(word) = op.strip_prefix(":-") {
        return if set_nonempty {
            val.unwrap().to_string()
        } else {
            expand(word, vars)
        };
    }
    if let Some(word) = op.strip_prefix('-') {
        return val.map_or_else(|| expand(word, vars), str::to_string);
    }
    if let Some(word) = op.strip_prefix(":+") {
        return if set_nonempty {
            expand(word, vars)
        } else {
            String::new()
        };
    }
    if let Some(word) = op.strip_prefix('+') {
        return if val.is_some() {
            expand(word, vars)
        } else {
            String::new()
        };
    }
    let val = val.unwrap_or("");
    if let Some((start, len)) = substring(op) {
        let Some(offset) = (if start < 0 {
            val.chars().count().checked_add_signed(start)
        } else {
            Some(start as usize)
        }) else {
            return String::new();
        };
        return val.chars().skip(offset).take(len).collect();
    }
    if let Some(pat) = op.strip_prefix("##") {
        return strip_prefix_glob(val, &expand(pat, vars), true);
    }
    if let Some(pat) = op.strip_prefix('#') {
        return strip_prefix_glob(val, &expand(pat, vars), false);
    }
    if let Some(pat) = op.strip_prefix("%%") {
        return strip_suffix_glob(val, &expand(pat, vars), true);
    }
    if let Some(pat) = op.strip_prefix('%') {
        return strip_suffix_glob(val, &expand(pat, vars), false);
    }
    if let Some(rest) = op.strip_prefix('/') {
        let (all, rest) = match rest.strip_prefix('/') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        let (pat, rep) = rest.split_once('/').unwrap_or((rest, ""));
        return replace_glob(val, &expand(pat, vars), &expand(rep, vars), all);
    }
    if op.is_empty() {
        val.to_string()
    } else {
        format!("${{{inner}}}")
    }
}

/// `${v#pat}` / `${v##pat}`: `v` without its shortest / longest prefix
/// matching `pat`.
fn strip_prefix_glob(v: &str, pat: &str, longest: bool) -> String {
    let idx: Vec<usize> = v.char_indices().map(|(i, _)| i).chain([v.len()]).collect();
    let mut order: Vec<usize> = idx.clone();
    if longest {
        order.reverse();
    }
    order
        .into_iter()
        .find(|&k| glob_match(pat, &v[..k]))
        .map_or_else(|| v.to_string(), |k| v[k..].to_string())
}

/// `${v%pat}` / `${v%%pat}`: `v` without its shortest / longest suffix
/// matching `pat`.
fn strip_suffix_glob(v: &str, pat: &str, longest: bool) -> String {
    let mut order: Vec<usize> = v.char_indices().map(|(i, _)| i).chain([v.len()]).collect();
    if !longest {
        order.reverse();
    }
    order
        .into_iter()
        .find(|&k| glob_match(pat, &v[k..]))
        .map_or_else(|| v.to_string(), |k| v[..k].to_string())
}

/// `${v/pat/rep}` (first match) / `${v//pat/rep}` (all), longest matches.
fn replace_glob(v: &str, pat: &str, rep: &str, all: bool) -> String {
    if pat.is_empty() {
        return v.to_string();
    }
    let idx: Vec<usize> = v.char_indices().map(|(i, _)| i).chain([v.len()]).collect();
    let mut out = String::new();
    let mut i = 0; // index into idx
    let mut done = false;
    while i < idx.len() - 1 {
        let start = idx[i];
        let m = if done {
            None
        } else {
            (i + 1..idx.len())
                .rev()
                .find(|&j| glob_match(pat, &v[start..idx[j]]))
        };
        match m {
            Some(j) => {
                out.push_str(rep);
                i = j;
                done = !all;
            }
            None => {
                out.push_str(&v[start..idx[i + 1]]);
                i += 1;
            }
        }
    }
    out
}

/// Keep the entries of `items` that apply. `VAR:pattern?content` is
/// `content` when `vars[VAR]` matches `pattern` and dropped otherwise;
/// `VAR!pattern?content` is the opposite. A pattern is one or more
/// alternatives separated by `|`, each a glob (`*`, `[...]`): `ARCH:amd64`,
/// `ARCH!arm64|386`, `PV:1.*`. Anything else is kept as it is.
pub fn filter_conditionals(items: &[String], vars: &HashMap<String, String>) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match conditional(item) {
            None => Some(item.clone()),
            Some((name, negate, pattern, content)) => {
                let v = vars.get(name).map_or("", String::as_str);
                let hit = pattern.split('|').any(|p| glob_match(p, v));
                (hit != negate).then(|| content.to_string())
            }
        })
        .collect()
}

/// `VAR:pattern?content` / `VAR!pattern?content` split as (name, negated,
/// pattern, content); `None` when `item` isn't a conditional.
fn conditional(item: &str) -> Option<(&str, bool, &str, &str)> {
    let (cond, content) = item.split_once('?')?;
    let at = cond.find([':', '!'])?;
    let (name, pattern) = (&cond[..at], &cond[at + 1..]);
    // a name must look like a variable and the pattern like words, or this
    // is no conditional (`https://host/x?a=b` has a ':' before its '?')
    let token = |s: &str, extra: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    if name.is_empty() || !token(name, "_") || !token(pattern, "_.-+|*[]") {
        return None;
    }
    Some((name, cond.as_bytes()[at] == b'!', pattern, content))
}

/// Shell-style glob match of a whole string (`*`, `?`, `[...]`, `[!...]`),
/// as Go's `path.Match` without the special meaning of `/`.
pub fn glob_match(mut pattern: &str, mut s: &str) -> bool {
    // Return the pattern remaining after this bracket expression, or
    // None when the opening bracket should be interpreted literally.
    fn class(mut p: &str, c: char) -> Option<(bool, &str)> {
        let negate = p.starts_with(['!', '^']);
        if negate {
            p = &p[1..];
        }
        let mut matched = false;
        let mut first = true;
        while let Some(ch) = p.chars().next() {
            p = &p[ch.len_utf8()..];
            if ch == ']' && !first {
                return Some((matched != negate, p));
            }
            first = false;
            if let Some(end) = p.strip_prefix('-').and_then(|r| r.chars().next())
                && end != ']'
            {
                matched |= (ch..=end).contains(&c);
                p = &p[1 + end.len_utf8()..];
            } else {
                matched |= ch == c;
            }
        }
        None
    }

    if pattern == "*" {
        return true;
    }
    if !pattern.contains(['*', '?', '[', '\\']) {
        return pattern == s;
    }
    // Only the most recent star needs a retry point. Any earlier star
    // already matched the shortest prefix reaching this one.
    let mut retry = None;
    while let Some(c) = s.chars().next() {
        let next = match pattern.as_bytes().first() {
            Some(b'*') => {
                pattern = pattern.trim_start_matches('*');
                if pattern.is_empty() {
                    return true;
                }
                retry = Some((pattern, s));
                continue;
            }
            Some(b'?') => Some(&pattern[1..]),
            Some(b'[') => match class(&pattern[1..], c) {
                Some((hit, tail)) => hit.then_some(tail),
                None => pattern.strip_prefix(c),
            },
            Some(b'\\') if pattern.len() > 1 => pattern[1..].strip_prefix(c),
            _ => pattern.strip_prefix(c),
        };
        if let Some(tail) = next {
            pattern = tail;
            s = &s[c.len_utf8()..];
        } else if let Some((after, text)) = retry {
            let Some(first) = text.chars().next() else {
                return false;
            };
            s = &text[first.len_utf8()..];
            pattern = after;
            retry = Some((after, s));
        } else {
            return false;
        }
    }
    pattern.trim_start_matches('*').is_empty()
}

/// Borrow components separated by punctuation or digit/letter transitions.
fn split_version(mut v: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        v = v.trim_start_matches(['.', '-', '_']);
        let numeric = v.as_bytes().first()?.is_ascii_digit();
        let end = v
            .bytes()
            .position(|b| matches!(b, b'.' | b'-' | b'_') || b.is_ascii_digit() != numeric)
            .unwrap_or(v.len());
        let (part, rest) = v.split_at(end);
        v = rest;
        Some(part)
    })
}

/// Separate the recipe's `-rN` revision from the upstream version. A
/// letter "r" in the upstream version (e.g. OpenSSL 1.1.1r) is ordinary.
pub(crate) fn split_revision(v: &str) -> (&str, Option<&str>) {
    if let Some((base, revision)) = v.rsplit_once("-r")
        && !revision.is_empty()
        && revision.bytes().all(|b| b.is_ascii_digit())
    {
        return (base, Some(revision));
    }
    (v, None)
}

/// Compare versions by component. Prerelease suffixes sort before the
/// corresponding release, revisions and other extra components after it.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Part<'a> {
        Dev,
        Alpha,
        Beta,
        Preview,
        Rc,
        End,
        Number(usize, &'a str),
        Other(&'a str),
    }
    fn number(n: &str) -> (usize, &str) {
        let n = n.trim_start_matches('0');
        (n.len(), n)
    }
    fn part(s: &str) -> Part<'_> {
        if s.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            let (len, n) = number(s);
            return Part::Number(len, n);
        }
        let label = s.trim_start_matches('~');
        if label.is_empty() {
            Part::End
        } else if label.eq_ignore_ascii_case("dev") || label.eq_ignore_ascii_case("snapshot") {
            Part::Dev
        } else if label.eq_ignore_ascii_case("alpha") {
            Part::Alpha
        } else if label.eq_ignore_ascii_case("beta") {
            Part::Beta
        } else if label.eq_ignore_ascii_case("pre") || label.eq_ignore_ascii_case("preview") {
            Part::Preview
        } else if label.eq_ignore_ascii_case("rc") {
            Part::Rc
        } else {
            Part::Other(s)
        }
    }
    if a == b {
        return Ordering::Equal;
    }
    let (a, ra) = split_revision(a);
    let (b, rb) = split_revision(b);
    let mut pa = split_version(a);
    let mut pb = split_version(b);
    loop {
        let (x, y) = (pa.next(), pb.next());
        if x.is_none() && y.is_none() {
            break;
        }
        if x == y {
            continue;
        }
        let ord = x.map_or(Part::End, part).cmp(&y.map_or(Part::End, part));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    ra.map(number).cmp(&rb.map(number))
}

/// Single-quote `s` for a POSIX shell.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Visit every entry under `dir` (not `dir` itself), depth first, without
/// following symlinks.
pub fn walk(dir: &Path, f: &mut dyn FnMut(&Path, fs::FileType)) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for e in entries {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        f(&p, ft);
        if ft.is_dir() {
            walk(&p, f);
        }
    }
}

/// Remove `path` and everything under it; missing is fine. Directories
/// without write permission (as some builds leave) are made writable first.
pub fn remove_all(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            use std::os::unix::fs::PermissionsExt;
            walk(path, &mut |p, ft| {
                if ft.is_dir() {
                    let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
                }
            });
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
            match fs::remove_dir_all(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        }
    }
}

/// Strip the trailing `.os.arch` of a package version (`3.10.2.linux.amd64`).
pub fn trim_os_arch(v: &str) -> &str {
    let v = v.rsplit_once('.').map_or(v, |p| p.0);
    v.rsplit_once('.').map_or(v, |p| p.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(kv: &[(&str, &str)]) -> HashMap<String, String> {
        kv.iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn expands_variables() {
        let v = vars(&[("PN", "zlib"), ("PV", "1.3"), ("E", "")]);
        assert_eq!(expand("${PN}-${PV}.tar.gz", &v), "zlib-1.3.tar.gz");
        assert_eq!(expand("$PN/$PV", &v), "zlib/1.3");
        assert_eq!(expand("${X:-a${PN}}", &v), "azlib");
        assert_eq!(expand("${E:-d}|${E-d}|${E:+y}|${E+y}", &v), "d|||y");
        assert_eq!(expand("\\$PN $ 5$", &v), "$PN $ 5$");
        assert_eq!(expand("$UNSET.", &v), ".");
        let v = vars(&[("PV", "2.36.1"), ("P", "foo-bar-1"), ("Q", "9.2.p3")]);
        assert_eq!(expand("${PV%.*}", &v), "2.36");
        assert_eq!(expand("${PV%%.*}", &v), "2");
        assert_eq!(expand("${PV#*.}", &v), "36.1");
        assert_eq!(expand("${PV##*.}", &v), "1");
        assert_eq!(expand("${Q##*.p}|${Q%%.p*}", &v), "3|9.2");
        assert_eq!(
            expand("${P/-/_}|${P//-/_}|${PV//./-}|${P/-}", &v),
            "foo_bar-1|foo_bar_1|2-36-1|foobar-1"
        );
        assert_eq!(expand("${#PV}", &v), "6");
        assert_eq!(expand("${PV:0:4}|${PV:2}|${PV: -1}", &v), "2.36|36.1|1");
        assert_eq!(expand("${PV:7}|${PV: -7}|${PV:1:0}", &v), "||");
        for bad in [
            "${PV^^}",
            "${PV:1+2}",
            "${PV:01}",
            "${PV:0:-1}",
            "${X:=1}",
            "${PV",
        ] {
            assert!(validate_expansions(bad).is_err(), "{bad}");
            assert_eq!(expand(bad, &v), bad);
        }
        assert!(validate_expansions("${X:-${PV:0:4}}").is_ok());
        assert!(validate_expansions("${X:-${PV^^}}").is_err());
    }

    #[test]
    fn conditionals() {
        let v = vars(&[("ARCH", "amd64")]);
        let items: Vec<String> = [
            "ARCH:amd64?yes",
            "ARCH:arm64?no",
            "plain",
            "https://x/y?a=b",
            "foo?bar",
            "ARCH!amd64?not-amd64",
            "ARCH!arm64|386?not-arm",
            "ARCH:arm64|amd64?either",
            "ARCH:amd*?glob",
            "UNSET:?empty",
            "UNSET!?set",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        assert_eq!(
            filter_conditionals(&items, &v),
            [
                "yes",
                "plain",
                "https://x/y?a=b",
                "foo?bar",
                "not-arm",
                "either",
                "glob",
                "empty"
            ]
        );
    }

    #[test]
    fn globs() {
        assert!(!glob_match(
            &format!("{}b", "*a".repeat(120)),
            &"a".repeat(300)
        ));
        assert!(glob_match("*[α-ω]**β?", "prefixαβx"));
        assert!(glob_match(r"*\*?[]]", "text*λ]"));
        assert!(glob_match("*ab*ab?", "aaaabaaabz"));
        assert!(!glob_match("*ab*ab?", "aaabaz"));
        assert!(glob_match("[x", "[x"));
        assert!(glob_match("*.tar.*", "a-1.tar.gz"));
        assert!(glob_match("1.*", "1.2.3"));
        assert!(!glob_match("1.*", "2.1"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("[0-9].x", "5.x"));
        assert!(!glob_match("[!0-9].x", "5.x"));
        assert!(glob_match("config.su?", "config.sub"));
    }

    #[test]
    fn versions() {
        assert_eq!(compare_versions("1.10", "1.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.2.13", "1.2.13"), Ordering::Equal);
        assert_eq!(compare_versions("3p9", "3p10"), Ordering::Less);
        assert_eq!(compare_versions("1.1.1q", "1.1.1r"), Ordering::Less);
        assert_eq!(compare_versions("1.1.1r", "1.1.1s"), Ordering::Less);
        assert_eq!(compare_versions("1.0-rc1", "1.0-RC2"), Ordering::Less);
        assert_eq!(compare_versions("1.0", "1.0.1"), Ordering::Less);
        for [a, b] in [
            "1.2-dev",
            "1.2_alpha1",
            "1.2-beta2",
            "1.2-pre",
            "1.2-rc1",
            "1.2-rc10",
            "1.2",
            "1.2-r1",
            "1.2-r10",
            "1.2.1",
        ]
        .array_windows()
        {
            assert_eq!(compare_versions(a, b), Ordering::Less, "{a} < {b}");
            assert_eq!(compare_versions(b, a), Ordering::Greater, "{b} > {a}");
        }
        assert_eq!(
            split_version("1.2-rc3").collect::<Vec<_>>(),
            ["1", "2", "rc", "3"]
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("abc"), "abc");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a b'c"), "'a b'\"'\"'c'");
    }

    #[test]
    fn os_arch() {
        assert_eq!(trim_os_arch("3.10.2.linux.amd64"), "3.10.2");
    }
}
