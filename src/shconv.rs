//! A `{name}-{version}.sh` script as a `[[build]]` entry.
//!
//! Scripts of the usual shape (download, patches, imports, one engine call
//! such as `doconf`/`docmake`/`domeson`/`perlsetup`/
//! `python_do_standard_package` or plain `make`, then `finalize`) become
//! declarative entries, the commands around the engine call kept as
//! hooks. Anything else is kept whole: engine `none`, the leading
//! downloads as `source`, and the rest of the script, as it is, as the
//! `script` hook. Review generated recipes before relying on them, especially
//! scripts that compute their configuration or finalization flags at runtime.

use std::collections::HashMap;

use crate::recipe::Instructions;

/// How a script was converted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// To an engine and its settings.
    Declarative,
    /// As a `script` hook.
    Script,
}

/// Where a script is when it runs a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cwd {
    Work,
    S,
    T,
}

/// A logical line: continuation lines joined, with the raw text it came
/// from. `block` is set for a compound command (if/for/case/while, a
/// function, a here-document), taken whole.
#[derive(Debug)]
struct Line {
    text: String,
    raw: String,
    block: bool,
    /// The comments and blank lines before it.
    lead: String,
}

/// Split a script into logical lines; comments and blank lines dropped.
fn logical_lines(text: &str) -> Vec<Line> {
    let raw: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut lead = String::new();
    let mut i = 0;
    while i < raw.len() {
        let mut text = String::new();
        let mut rawtext = String::new();
        // continuations
        loop {
            let l = raw[i];
            rawtext.push_str(l);
            rawtext.push('\n');
            i += 1;
            match l.trim_end().strip_suffix('\\') {
                Some(head)
                    if i < raw.len()
                        && !split_args(head)
                            .is_some_and(|(cmd, _)| cmd.len() < head.trim().len()) =>
                {
                    text.push_str(head);
                    text.push(' ');
                }
                _ => {
                    text.push_str(l);
                    break;
                }
            }
        }
        let t = text.trim();
        if t.is_empty() || t.starts_with('#') {
            lead.push_str(&rawtext);
            continue;
        }
        let mut depth = nesting(t);
        let mut block = depth > 0;
        let mut heredoc = heredoc_end(t);
        // the rest of a compound command or here-document
        while (depth > 0 || heredoc.is_some()) && i < raw.len() {
            let l = raw[i];
            rawtext.push_str(l);
            rawtext.push('\n');
            i += 1;
            if let Some(end) = &heredoc {
                if l.trim() == end {
                    heredoc = None;
                }
                continue;
            }
            let t = l.trim();
            if !t.starts_with('#') {
                depth += nesting(t);
                heredoc = heredoc_end(t);
            }
        }
        block |= heredoc_end(t).is_some();
        out.push(Line {
            text: t.to_string(),
            raw: rawtext,
            block,
            lead: std::mem::take(&mut lead),
        });
    }
    out
}

/// How much a line opens (positive) or closes compound commands.
fn nesting(line: &str) -> i32 {
    let words: Vec<&str> = line
        .split(|c: char| c.is_whitespace() || c == ';')
        .filter(|w| !w.is_empty())
        .collect();
    let mut d = 0;
    for (n, w) in words.iter().enumerate() {
        // keywords count as commands: first word, or after ; && || then do
        let at_cmd = n == 0
            || matches!(
                words[n - 1],
                "&&" | "||" | "then" | "do" | "else" | "{" | "(" | "!"
            )
            || line.contains(&format!("; {w}"));
        match *w {
            "if" | "case" | "for" | "while" | "until" if at_cmd => d += 1,
            "fi" | "esac" | "done" if at_cmd => d -= 1,
            "{" => d += 1,
            "}" => d -= 1,
            _ => {}
        }
    }
    // name() { on one line: the { above; a `( … )` subshell array start
    if line.ends_with("=(") || line.ends_with("=( ") {
        d += 1;
    }
    if line == ")" {
        d -= 1;
    }
    d
}

/// The delimiter of a here-document the line starts.
fn heredoc_end(line: &str) -> Option<String> {
    let p = line.find("<<")?;
    let rest = line[p + 2..].trim_start_matches(['-', '~']).trim_start();
    if rest.starts_with('<') {
        return None; // <<< here-string
    }
    let word: String = rest
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!word.is_empty()).then_some(word)
}

/// A simple command without its trailing comment, and the words to pass
/// to the engine. Leave shell syntax we cannot reproduce in a script hook.
fn split_args(s: &str) -> Option<(&str, Vec<String>)> {
    let mut text = s.trim();
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for (n, c) in text.char_indices() {
        match (quote, c) {
            (None, '#') if !any => {
                text = text[..n].trim_end();
                break;
            }
            (None, '&' | '|' | ';' | '<' | '>' | '(' | ')') => return None,
            // Recipe expansion would also expand a single-quoted dollar.
            (Some('\''), '$') | (None | Some('"'), '\\' | '`') => return None,
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (Some(q), c) if c == q => quote = None,
            (None, ' ' | '\t') => {
                if any {
                    args.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            _ => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        args.push(cur);
    }
    quote.is_none().then_some((text, args))
}

/// `$FILESDIR/x`, `${FILESDIR}/x`, `"$FILESDIR"/x`, … as `x`.
fn filesdir_file(arg: &str) -> Option<String> {
    let rest = ["${FILESDIR}/", "$FILESDIR/"]
        .iter()
        .find_map(|p| arg.strip_prefix(p))?;
    (!rest.is_empty() && !rest.contains('$') && !rest.contains("..")).then(|| rest.to_string())
}

/// Words that a converted value must not hold: what `expand` can't do.
fn needs_shell(s: &str) -> bool {
    s.contains("$(")
        || s.contains('`')
        || s.contains("[@]")
        || s.contains("[*]")
        || crate::util::validate_expansions(s).is_err()
}

// Only convert dynamic imports whose values are available before importpkg.
// Variables supplied by the shell helpers must stay with the original call.
fn known_import(word: &str, env: &[String]) -> bool {
    !needs_shell(word)
        && word.match_indices('$').all(|(at, _)| {
            let rest = &word[at + 1..];
            let rest = rest.strip_prefix('{').unwrap_or(rest);
            let name = rest
                .split(|c: char| c != '_' && !c.is_ascii_alphanumeric())
                .next()
                .unwrap();
            matches!(name, "PV" | "PN" | "P" | "ARCH" | "OS")
                || env
                    .iter()
                    .rev()
                    .filter_map(|s| assignment(s))
                    .find(|(k, _)| *k == name)
                    .is_some_and(|(_, v)| !v.contains('$'))
        })
}

/// The `cd` target, as one of the known directories.
fn cd_target(arg: &str) -> Option<Cwd> {
    match arg {
        "${T}" | "$T" => Some(Cwd::T),
        "${S}" | "$S" | "${P}" | "$P" | "${CHPATH}/${P}" | "${WORKDIR}/${P}" => Some(Cwd::S),
        "${CHPATH}" | "$CHPATH" | "${WORKDIR}" | "$WORKDIR" => Some(Cwd::Work),
        _ => None,
    }
}

fn cd_line(c: Cwd) -> &'static str {
    match c {
        Cwd::Work => "cd \"${WORKDIR}\"",
        Cwd::S => "cd \"${S}\"",
        Cwd::T => "cd \"${T}\"",
    }
}

/// Commands the engines run themselves, or that don't matter in a
/// build.toml build.
fn is_noop(cmd: &str) -> bool {
    matches!(cmd, "acheck" | "envcheck" | "set -e" | "true" | ":")
}

/// Translate mirror shortcuts used by older scripts to the HTTPS bases
/// used by other recipes. Unknown schemes must stay with the script.
fn download_url(url: &str) -> Option<String> {
    if let Some(path) = url.strip_prefix("mirror://sourceforge/") {
        Some(format!("https://downloads.sourceforge.net/{path}"))
    } else if let Some(path) = url.strip_prefix("mirror://debian/") {
        Some(format!("https://deb.debian.org/debian/{path}"))
    } else {
        (!url.starts_with("mirror://")).then(|| url.to_string())
    }
}

/// The shell helper can reuse a previously downloaded file. Declarative
/// sources require a unique metadata record per filename. Keep repeated
/// calls in the shell instead of silently discarding either URL.
fn repeats_download(previous: &[String], source: &str) -> bool {
    let file = crate::build::split_source(source).1;
    previous
        .iter()
        .any(|s| crate::build::split_source(s).1 == file)
}

/// A script's source download, as a `source` entry.
fn source_entry(args: &[String]) -> Option<String> {
    if args.iter().any(|a| needs_shell(a)) {
        return None;
    }
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["get", url] => download_url(url),
        ["get", url, name] => Some(format!("{} -> {name}", download_url(url)?)),
        ["fetchgit", url, rev] => Some(format!("git+{url}#{rev}")),
        ["pythondownload", "$PN", "$PV"] | ["pythondownload", "${PN}", "${PV}"] => {
            Some("pypi".into())
        }
        _ => None,
    }
}

/// Convert a script; `None` when it has no shape the conversion knows
/// (then [`as_script`] keeps it whole).
fn declarative(lines: &[Line]) -> Option<Instructions> {
    let mut i = Instructions {
        version: "*".into(),
        ..Instructions::default()
    };
    let mut cwd = Cwd::Work;
    // hooks being written: before the engine (prepare) and after it
    let mut pre: Vec<String> = Vec::new();
    let mut pre_cwd = Cwd::S;
    let mut post: Vec<String> = Vec::new();
    let mut engine_cwd = Cwd::T;
    let mut engine_done = false;
    let mut finished = false;
    // NAME=( … ) arrays, for "${NAME[@]}" arguments
    let mut arrays: HashMap<String, Vec<String>> = HashMap::new();
    let mut make_pending: Option<Vec<String>> = None; // engine make: args of `make`
    let mut autoconf_stage = 0; // 1: configured, 2: made, 3: installed

    for l in lines {
        if finished {
            return None;
        }
        if let Some((name, elems)) = array(l) {
            if engine_done || autoconf_stage > 0 {
                post.push(l.raw.trim_end().to_string());
            } else {
                arrays.insert(name, elems);
            }
            continue;
        }
        if l.block {
            // An array changed by shell code cannot be expanded statically.
            if arrays.keys().any(|name| l.raw.contains(name)) {
                return None;
            }
            if [
                "doconf",
                "docmake",
                "domeson",
                "perlsetup",
                "pythonsetup",
                "dowaf",
                "get ",
                "fetchgit",
                "importpkg",
                "finalize",
            ]
            .iter()
            .any(|k| l.raw.contains(k))
            {
                return None;
            }
            if engine_done || autoconf_stage > 0 {
                post.push(l.raw.trim_end().to_string());
            } else {
                if cwd != pre_cwd {
                    pre.push(cd_line(cwd).into());
                    pre_cwd = cwd;
                }
                pre.push(l.raw.trim_end().to_string());
            }
            continue;
        }
        let (t, mut words) = split_args(&l.text)?;
        if is_noop(t) {
            continue;
        }
        // VAR=value engine-call: the variables go to env
        let mut assigns = words.iter().take_while(|w| assignment(w).is_some()).count();
        if assigns > 0
            && words.get(assigns).is_some_and(|c| {
                ["doconf", "doconflight", "doconf213", "docmake", "domeson"].contains(&c.as_str())
            })
        {
            for w in words.drain(..assigns) {
                if needs_shell(&w)
                    || assignment(&w)
                        .is_some_and(|(k, _)| i.import.iter().any(|dep| references(dep, k)))
                {
                    return None;
                }
                i.env.push(w);
            }
        } else {
            assigns = 0;
        }
        let cmd = words.first().map_or("", String::as_str);
        if matches!(cmd, "source" | ".") && t.contains("common/init.sh") {
            continue;
        }
        if cmd == "inherit" {
            // engines inherit what they need; hooks may call others
            if words[1..]
                .iter()
                .all(|w| matches!(w.as_str(), "python" | "perl" | "waf" | "cmake" | "meson"))
            {
                continue;
            }
            return None;
        }
        if t == "finalize" {
            finished = true;
            continue;
        }
        if matches!(t, "fixelf" | "organize" | "archive") {
            // the tail of finalize, piecewise
            if t == "archive" {
                finished = true;
                for (step, opt) in [("fixelf", "no_fixelf"), ("organize", "no_organize")] {
                    if !lines.iter().any(|x| x.text == step) {
                        i.options.push(opt.into());
                    }
                }
            }
            continue;
        }
        if let Some(src) = source_entry(&words) {
            // downloads extract where the script is: sources only go to
            // the work directory
            if engine_done || !pre.is_empty() || !i.import.is_empty() || cwd != Cwd::Work {
                return None;
            }
            if repeats_download(&i.source, &src) {
                return None;
            }
            i.source.push(src);
            continue;
        }
        if cmd == "cd" && words.len() == 2 {
            let c = cd_target(&words[1])?;
            if engine_done || autoconf_stage > 0 {
                post.push(t.to_string());
            }
            cwd = c;
            continue;
        }
        if cmd == "python_do_standard_package" {
            if engine_done || !i.source.is_empty() {
                return None;
            }
            i.source.push("pypi".into());
            for p in arrays.get("PATCHES").into_iter().flatten() {
                i.patches.push(filesdir_file(p)?);
            }
            i.engine = "python".into();
            engine_done = true;
            finished = true;
            continue;
        }
        // VAR=value assignments and exports: env
        if let Some(kvs) = assignments(&words).filter(|_| assigns == 0) {
            if engine_done || autoconf_stage > 0 {
                post.push(t.to_string());
                continue;
            }
            for (k, v) in kvs {
                // $PYTHON_LATEST is python.sh's, unknown to env
                if needs_shell(v)
                    || v.contains("PYTHON_LATEST")
                    || i.import.iter().any(|dep| references(dep, k))
                {
                    return None;
                }
                i.env.push(format!("{k}={v}"));
            }
            continue;
        }
        if cmd == "export" {
            return None;
        }
        if engine_done {
            post.push(t.to_string());
            continue;
        }
        match cmd {
            "importpkg" => {
                if words[1..].iter().any(|w| !known_import(w, &i.env)) {
                    return None;
                }
                i.import.extend(words[1..].iter().cloned());
            }
            "apatch" if cwd == Cwd::S => {
                let mut files = Vec::new();
                for a in &words[1..] {
                    if let Some(elems) = array_ref(a).and_then(|n| arrays.get(n)) {
                        for e in elems {
                            files.push(filesdir_file(e)?);
                        }
                    } else {
                        files.push(filesdir_file(a)?);
                    }
                }
                if pre.is_empty() {
                    i.patches.extend(files);
                } else {
                    // after other changes: in order, as a hook
                    if pre_cwd != Cwd::S {
                        pre.push(cd_line(Cwd::S).into());
                        pre_cwd = Cwd::S;
                    }
                    let quoted: Vec<String> =
                        files.iter().map(|f| format!("\"$FILESDIR/{f}\"")).collect();
                    pre.push(format!("apatch {}", quoted.join(" ")));
                }
            }
            "aautoreconf" if cwd == Cwd::S && autoconf_stage == 0 => {
                i.options.push("autoreconf".into());
            }
            "doconf" | "doconflight" | "doconf213" => {
                if !i.engine.is_empty() || cwd == Cwd::Work {
                    return None;
                }
                i.engine = "autoconf".into();
                match cmd {
                    "doconflight" => i.options.push("light".into()),
                    "doconf213" => i.options.push("213".into()),
                    _ => {}
                }
                if cwd == Cwd::S {
                    i.options.push("build_in_tree".into());
                }
                i.arguments = engine_args(&with_arrays(&words[1..], &arrays))?;
                engine_cwd = cwd;
                autoconf_stage = 1;
                // the compile and install that follow
            }
            "make" if autoconf_stage > 0 && cwd != engine_cwd => return None,
            "make" if autoconf_stage == 1 && !words.iter().any(|w| w == "install") => {
                i.compile_args = make_args(&with_arrays(&words[1..], &arrays), false)?;
                i.compile_pre = std::mem::take(&mut post);
                autoconf_stage = 2;
            }
            "make" if autoconf_stage >= 1 && words.iter().any(|w| w == "install") => {
                if autoconf_stage == 1 {
                    // installed without a separate make
                    i.compile_pre = std::mem::take(&mut post);
                } else {
                    i.compile_post = std::mem::take(&mut post);
                }
                i.install_args = make_args(&with_arrays(&words[1..], &arrays), true)?;
                autoconf_stage = 3;
                engine_done = true;
            }
            "docmake" | "domeson" | "perlsetup" | "pythonsetup" | "dowaf" => {
                if !i.engine.is_empty() {
                    return None;
                }
                i.engine = match cmd {
                    "docmake" => "cmake",
                    "domeson" => "meson",
                    "perlsetup" => "perl",
                    "pythonsetup" => "python",
                    _ => "waf",
                }
                .into();
                let needs_s = matches!(cmd, "perlsetup" | "pythonsetup");
                if needs_s && cwd != Cwd::S {
                    return None;
                }
                if !needs_s && cmd != "dowaf" && cwd != Cwd::T {
                    return None;
                }
                i.arguments = engine_args(&with_arrays(&words[1..], &arrays))?;
                engine_cwd = cwd;
                engine_done = true;
            }
            "make" if i.engine.is_empty() && cwd == Cwd::S => {
                // plain make: the compile, then the install
                if words.iter().any(|w| w == "install") {
                    let compile = make_pending.take().unwrap_or_default();
                    let install = make_args(&with_arrays(&words[1..], &arrays), true)?;
                    // what both have is the shared `arguments`
                    let (shared, compile_only): (Vec<String>, Vec<String>) =
                        compile.into_iter().partition(|a| install.contains(a));
                    i.install_args = install
                        .into_iter()
                        .filter(|a| !shared.contains(a))
                        .collect();
                    i.arguments = shared;
                    i.compile_args = compile_only;
                    i.engine = "make".into();
                    i.compile_post = std::mem::take(&mut post);
                    engine_cwd = Cwd::S;
                    engine_done = true;
                } else {
                    if make_pending.is_some() {
                        return None;
                    }
                    make_pending = Some(make_args(&with_arrays(&words[1..], &arrays), false)?);
                    engine_cwd = Cwd::S;
                }
            }
            _ if make_pending.is_some() || autoconf_stage > 0 => {
                // between the engine's own steps
                if cwd != engine_cwd {
                    return None;
                }
                post.push(t.to_string());
            }
            _ => {
                if matches!(
                    cmd,
                    "make" | "ninja" | "cmake" | "meson" | "callconf" | "get" | "download"
                ) || t.contains("./configure")
                {
                    return None;
                }
                if cwd != pre_cwd {
                    pre.push(cd_line(cwd).into());
                    pre_cwd = cwd;
                }
                pre.push(t.to_string());
            }
        }
    }

    if let Some(args) = make_pending {
        // make with no make install: install in the hooks
        i.engine = "make".into();
        i.compile_args = args;
        i.options.push("no_install".into());
        engine_done = true;
        engine_cwd = Cwd::S;
    }
    if !engine_done || !finished {
        return None;
    }
    // what a hook sets without exporting it is gone after it: nothing
    // after may use it
    let stages = [
        pre.join("\n"),
        i.compile_pre.join("\n"),
        i.compile_post.join("\n"),
        post.join("\n"),
    ];
    let args: Vec<&String> = [
        &i.arguments,
        &i.compile_args,
        &i.install_args,
        &i.env,
        &i.source,
        &i.import,
    ]
    .into_iter()
    .flatten()
    .collect();
    for (n, stage) in stages.iter().enumerate() {
        let locals = local_assignments(stage);
        if stages[n + 1..]
            .iter()
            .chain(args.iter().copied())
            .any(|s| locals.iter().any(|v| references(s, v)))
        {
            return None;
        }
    }
    if !pre.is_empty() {
        i.prepare = vec![pre.join("\n")];
    }
    if !post.is_empty() {
        // hooks start in the engine's directory
        let start = match i.engine.as_str() {
            "make" | "perl" | "python" | "waf" => Cwd::S,
            "autoconf" if i.has_option("build_in_tree") => Cwd::S,
            _ => Cwd::T,
        };
        if engine_cwd != start {
            post.insert(0, cd_line(engine_cwd).into());
        }
        i.install_post = vec![post.join("\n")];
    }
    Some(i)
}

fn assignment(word: &str) -> Option<(&str, &str)> {
    let (k, v) = word.split_once('=')?;
    let name_ok = !k.is_empty()
        && !k.starts_with(|c: char| c.is_ascii_digit())
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (name_ok && !v.starts_with('(')).then_some((k, v))
}

/// `NAME=value`, or `export NAME=value…`, as (name, value) pairs.
fn assignments(words: &[String]) -> Option<Vec<(&str, &str)>> {
    let body = match words {
        [cmd, tail @ ..] if cmd == "export" && !tail.is_empty() => tail,
        [_] => words,
        _ => return None, // NAME=x cmd
    };
    body.iter().map(|w| assignment(w)).collect()
}

/// `NAME=( … )` as (name, elements); comment lines in it dropped.
fn array(l: &Line) -> Option<(String, Vec<String>)> {
    let (name, _) = l.text.split_once("=(")?;
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let raw = l.raw.split_once("=(")?.1;
    let inner = raw.trim_end().strip_suffix(')')?;
    let mut elements = Vec::new();
    for line in inner.lines() {
        elements.extend(split_args(line)?.1);
    }
    Some((name.to_string(), elements))
}

/// `${NAME[@]}` as `NAME`.
fn array_ref(w: &str) -> Option<&str> {
    w.strip_prefix("${")?.strip_suffix("[@]}")
}

/// `words` with each `${NAME[@]}` replaced by the array's elements; an
/// unknown array is left for [`needs_shell`] to refuse.
fn with_arrays(words: &[String], arrays: &HashMap<String, Vec<String>>) -> Vec<String> {
    let mut out = Vec::new();
    for w in words {
        match array_ref(w).and_then(|n| arrays.get(n)) {
            Some(elems) => out.extend(elems.iter().cloned()),
            None => out.push(w.clone()),
        }
    }
    out
}

/// Names a shell text assigns without `export`ing them (`a=1`,
/// `case … in x) a=2 ;;`, `for a in …`, `read a`).
fn local_assignments(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ';' || c == ')' || c == '(')
        .filter(|w| !w.is_empty())
        .collect();
    for (n, w) in words.iter().enumerate() {
        let prev = n.checked_sub(1).map_or("", |p| words[p]);
        let name = match w.split_once('=') {
            Some((k, _)) if prev != "export" => k,
            _ if matches!(prev, "for" | "read") => w,
            _ => continue,
        };
        if !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !names.iter().any(|x| x == name)
        {
            names.push(name.to_string());
        }
    }
    names
}

/// `s` uses variable `name` (`$name`, `${name…}`).
fn references(s: &str, name: &str) -> bool {
    s.match_indices('$').any(|(p, _)| {
        let rest = &s[p + 1..];
        let rest = rest.strip_prefix('{').unwrap_or(rest);
        rest.strip_prefix(name).is_some_and(|after| {
            !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// An engine call's arguments, or `None` when they need the shell.
fn engine_args(words: &[String]) -> Option<Vec<String>> {
    words
        .iter()
        .map(|w| (!needs_shell(w)).then(|| w.clone()))
        .collect()
}

/// `DESTDIR=$D`, which the engines pass.
fn is_destdir(w: &str) -> bool {
    matches!(w, "DESTDIR=${D}" | "DESTDIR=$D" | "DESTDIR=${D}/")
}

/// Only the compile engine supplies `-j$NPROC`. Keep explicit job limits
/// and split options (`-j 2`) in a shell hook so 2 cannot become a target.
fn make_args(words: &[String], install: bool) -> Option<Vec<String>> {
    let mut args = Vec::new();
    for w in words {
        if is_destdir(w)
            || (install && w == "install")
            || (!install && matches!(w.as_str(), "-j$NPROC" | "-j${NPROC}"))
        {
            continue;
        }
        if w.starts_with("-j") || w.starts_with("--jobs") || needs_shell(w) {
            return None;
        }
        args.push(w.clone());
    }
    Some(args)
}

/// The script as it is: engine `none`, the downloads it starts with as
/// `source`, the rest as `script`.
fn as_script(lines: &[Line]) -> Instructions {
    let mut i = Instructions {
        version: "*".into(),
        engine: "none".into(),
        ..Instructions::default()
    };
    let mut body = String::new();
    let mut leading = true;
    // the build finalizes (or only archives) after the script
    let tail = lines
        .last()
        .filter(|l| !l.block)
        .and_then(|l| split_args(&l.text))
        .map(|(cmd, _)| cmd)
        .filter(|cmd| matches!(*cmd, "finalize" | "archive"));
    for (n, l) in lines.iter().enumerate() {
        if !l.block
            && let Some((t, words)) = split_args(&l.text)
        {
            if matches!(words.first().map(String::as_str), Some("source" | "."))
                && t.contains("common/init.sh")
            {
                continue;
            }
            if leading
                && let Some(src) = source_entry(&words).filter(|s| s != "pypi")
                && !repeats_download(&i.source, &src)
            {
                i.source.push(src);
                continue;
            }
            if leading && is_noop(t) {
                // acheck stays: it cuts the network, as in the script
                body.push_str(&l.lead);
                body.push_str(&l.raw);
                continue;
            }
        }
        leading = false;
        if tail.is_some() && n + 1 == lines.len() {
            continue;
        }
        body.push_str(&l.lead);
        body.push_str(&l.raw);
    }
    if tail != Some("finalize") {
        i.options.extend(["no_fixelf".into(), "no_organize".into()]);
    }
    // the script starts where the downloads are
    i.script = vec![format!("cd \"${{WORKDIR}}\"\n{}", body.trim_start())];
    i
}

/// init.sh tests these variables for nonempty values. Reflect literal
/// assignments in the recipe. If the shell computes them (e.g. inside an
/// if), leave the script together so the hook can report its final state.
fn finalization_options(lines: &[Line]) -> Option<Vec<String>> {
    let (mut skip, mut keep) = (false, false);
    for l in lines {
        if !["skipsymlinks", "SKIPSYMLINKS", "KEEP_LA_FILES"]
            .iter()
            .any(|name| l.raw.contains(name))
        {
            continue;
        }
        if l.block {
            return None;
        }
        let (cmd, words) = split_args(&l.text)?;
        if cmd == "skipsymlinks" {
            skip = true;
            continue;
        }
        for (name, value) in assignments(&words)? {
            let flag = match name {
                "SKIPSYMLINKS" => &mut skip,
                "KEEP_LA_FILES" => &mut keep,
                _ => continue,
            };
            if value.contains('$') {
                return None;
            }
            *flag = !value.is_empty();
        }
    }
    let mut options = Vec::new();
    if skip {
        options.push("skip_symlinks".into());
    }
    if keep {
        options.push("keep_la_files".into());
    }
    Some(options)
}

/// Convert a script.
pub fn convert(text: &str) -> (Instructions, Kind) {
    let lines = logical_lines(text);
    let Some(options) = finalization_options(&lines) else {
        return (as_script(&lines), Kind::Script);
    };
    let (mut i, kind) = match declarative(&lines) {
        Some(i) => (i, Kind::Declarative),
        None => (as_script(&lines), Kind::Script),
    };
    i.options.extend(options);
    (i, kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conv(s: &str) -> (Instructions, Kind) {
        convert(s)
    }

    #[test]
    fn legacy_mirrors_and_reused_download_names() {
        let (i, k) = conv(
            "get mirror://debian/pool/d/a.tar.gz\nget mirror://sourceforge/project/b.zip b-1.zip\ncd $T\ndoconf\nmake\nmake install DESTDIR=$D\nfinalize\n",
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(
            i.source,
            [
                "https://deb.debian.org/debian/pool/d/a.tar.gz",
                "https://downloads.sourceforge.net/project/b.zip -> b-1.zip"
            ]
        );
        let (i, k) = conv(
            "get https://one/data.bin\nget https://two/other.bin data.bin\ncd $T\ndoconf\nmake\nmake install DESTDIR=$D\nfinalize\n",
        );
        assert_eq!(k, Kind::Script);
        assert_eq!(i.source, ["https://one/data.bin"]);
        assert!(i.script[0].contains("get https://two/other.bin data.bin"));
        let (i, k) = conv(
            "get mirror://other/a.tar.gz\ncd $T\ndoconf\nmake\nmake install DESTDIR=$D\nfinalize\n",
        );
        assert_eq!(k, Kind::Script);
        assert!(i.script[0].contains("get mirror://other/a.tar.gz"));
    }

    #[test]
    fn unknown_expansions_stay_in_the_shell() {
        let (_, kind) = conv("V=1\nimportpkg test:$V\nV=2\ncd $T\ndocmake\nfinalize\n");
        assert_eq!(kind, Kind::Script);
        for line in [
            "get https://example.org/${PN^^}.tar.gz",
            "importpkg python-${PYTHON_LATEST%.*}",
        ] {
            let (i, kind) = conv(&format!("{line}\ncd $T\ndocmake\nfinalize\n"));
            assert_eq!(kind, Kind::Script);
            assert!(i.script[0].contains(line));
        }
    }

    #[test]
    fn autoconf_script() {
        let (i, k) = conv(
            r#"#!/bin/sh
source "../../common/init.sh"

get https://download.sourceforge.net/libwpd/${P}.tar.xz
acheck

cd "${S}"
apatch "$FILESDIR/fix-1.patch" "${FILESDIR}/fix-2.patch"
sed -i -e 's/-Werror//' configure.ac
aautoreconf

cd "${T}"

importpkg dev-libs/boost librevenge-0.0
# gcc 15 no longer pulls these in transitively
export CXXFLAGS="${CXXFLAGS} -O2 -include cstdint"

doconf --disable-static --with-docs "--with-x=a b"

make
make install DESTDIR="${D}"

ln -snf foo "${D}/pkg/main/${PKG}.core.${PVRF}/bin/bar"

finalize
"#,
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(
            i.source,
            ["https://download.sourceforge.net/libwpd/${P}.tar.xz"]
        );
        assert_eq!(i.patches, ["fix-1.patch", "fix-2.patch"]);
        assert_eq!(i.prepare, ["sed -i -e 's/-Werror//' configure.ac"]);
        assert_eq!(i.options, ["autoreconf"]);
        assert_eq!(i.import, ["dev-libs/boost", "librevenge-0.0"]);
        assert_eq!(i.env, ["CXXFLAGS=${CXXFLAGS} -O2 -include cstdint"]);
        assert_eq!(i.engine, "autoconf");
        assert_eq!(
            i.arguments,
            ["--disable-static", "--with-docs", "--with-x=a b"]
        );
        assert!(i.compile_args.is_empty() && i.install_args.is_empty());
        assert_eq!(
            i.install_post,
            ["ln -snf foo \"${D}/pkg/main/${PKG}.core.${PVRF}/bin/bar\""]
        );
    }

    #[test]
    fn cmake_meson_in_tree_autoconf() {
        let (i, k) = conv(
            "source ../../common/init.sh\nget https://x/${P}.tar.gz\nacheck\ncd \"${T}\"\ndocmake -DA=1 -DB=\"x y\"\nfinalize\n",
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(
            (i.engine.as_str(), i.arguments),
            ("cmake", vec!["-DA=1".into(), "-DB=x y".into()])
        );

        let (i, _) = conv("get https://x/a.tgz ${P}.tgz\ncd \"${T}\"\ndomeson\nfinalize\n");
        assert_eq!(i.engine, "meson");
        assert_eq!(i.source, ["https://x/a.tgz -> ${P}.tgz"]);

        let (i, k) = conv(
            "get https://x/a.tgz\ncd \"${S}\"\ndoconflight\nmake -j\"$NPROC\" all\nmake install DESTDIR=\"${D}\" install-strip\nfinalize\n",
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(i.options, ["light", "build_in_tree"]);
        assert_eq!(i.compile_args, ["all"]);
        assert_eq!(i.install_args, ["install-strip"]);
    }

    #[test]
    fn python_and_perl() {
        let (i, k) = conv(
            "#!/bin/sh\nsource ../../common/init.sh\ninherit python\n\nPATCHES=(\n\t\"${FILESDIR}\"/a.patch\n)\n\npython_do_standard_package\n",
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(i.engine, "python");
        assert_eq!(i.source, ["pypi"]);
        assert_eq!(i.patches, ["a.patch"]);

        let (i, k) = conv(
            "source \"../../common/init.sh\"\ninherit perl\nget https://cpan/${P}.tar.gz\nacheck\ncd \"${P}\"\nperlsetup\nfinalize\n",
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(i.engine, "perl");
    }

    #[test]
    fn plain_make() {
        let (i, k) = conv(
            "get https://x/${P}.tar.gz\nacheck\ncd \"${S}\"\nsed -i -e s/a/b/ Makefile\nmake lib PREFIX=/p CC=gcc\nmake install PREFIX=/p DESTDIR=\"${D}\"\nfinalize\n",
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(i.engine, "make");
        assert_eq!(i.arguments, ["PREFIX=/p"]);
        assert_eq!(i.compile_args, ["lib", "CC=gcc"]);
        assert!(i.install_args.is_empty());
        assert_eq!(i.prepare, ["sed -i -e s/a/b/ Makefile"]);

        // make, then a hand-made install
        let (i, k) = conv(
            "get https://x/${P}.tar.gz\ncd \"${P}\"\nmake lib\nmkdir -p \"${D}/x\"\ninstall -m644 a.h \"${D}/x\"\nfinalize\n",
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(
            (i.engine.as_str(), &i.options[..]),
            ("make", &["no_install".to_string()][..])
        );
        assert_eq!(
            i.install_post,
            ["mkdir -p \"${D}/x\"\ninstall -m644 a.h \"${D}/x\""]
        );
    }

    #[test]
    fn shell_comments_end_at_newline_and_quoted_hashes_survive() {
        let (i, k) = conv(
            r##"get https://x/a#part # archive
# ignored \
importpkg dev-libs/foo # dev-libs/bar \
cd "$T"
OPTS=(
    -DA=1 # -DB=2
    "-DC=a # b"
    -DD=1#ok
)
CC="cc -m32" docmake "${OPTS[@]}" '#literal' '||' #-DE=disabled
finalize # package
"##,
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(i.source, ["https://x/a#part"]);
        assert_eq!(i.import, ["dev-libs/foo"]);
        assert_eq!(i.env, ["CC=cc -m32"]);
        assert_eq!(
            i.arguments,
            ["-DA=1", "-DC=a # b", "-DD=1#ok", "#literal", "||"]
        );
    }

    #[test]
    fn unsupported_commands_stay_in_the_script() {
        for cmd in [
            "make || /bin/bash -i",
            "make&&echo done",
            "make >build.log",
            "make; echo done",
            r"make FOO=one\ two",
            "make -j1",
            "make -j 2 all",
            "make --jobs=3",
            "make install -j 2",
            "doconf --opt || exit",
        ] {
            let (i, k) = conv(&format!(
                "cd \"$S\"\n{cmd}\nmake install\nfinalize # finish\n"
            ));
            assert_eq!(k, Kind::Script, "{cmd}");
            assert!(i.script[0].contains(cmd));
            assert!(!i.script[0].contains("finalize"));
            assert!(i.options.is_empty());
        }
        let (i, k) = conv("get https://x/a >foo\ncd $T\ndocmake\nfinalize\n");
        assert_eq!(k, Kind::Script);
        assert!(i.source.is_empty());
        assert!(i.script[0].contains("get https://x/a >foo"));
    }

    #[test]
    fn finalization_flags_survive_both_conversion_paths() {
        for (build, kind) in [
            ("cd $S\nmake\nmake install", Kind::Declarative),
            ("custom_build", Kind::Script),
        ] {
            let (i, k) = conv(&format!(
                "{build}\nskipsymlinks # keep marker\nKEEP_LA_FILES=1\nfinalize\n"
            ));
            assert_eq!(k, kind);
            assert_eq!(i.options, ["skip_symlinks", "keep_la_files"]);
        }
        let (i, _) = conv("skipsymlinks\nSKIPSYMLINKS=''\nexport KEEP_LA_FILES=0\nfinalize\n");
        assert_eq!(i.options, ["keep_la_files"]);

        // The shell, not the converter, must evaluate conditionals.
        let (i, k) = conv(
            "cd $T\ndocmake\nif test -f foo; then\nskipsymlinks\nfi\nKEEP_LA_FILES=$KEEP\nfinalize\n",
        );
        assert_eq!(k, Kind::Script);
        assert!(i.options.is_empty());
        assert!(i.script[0].contains("skipsymlinks"));
        assert!(i.script[0].contains("KEEP_LA_FILES=$KEEP"));
    }

    #[test]
    fn variables_and_arrays() {
        let (i, k) = conv(
            r#"source "../../common/init.sh"
MY_P="CUnit-${PV}-3"
get https://x/${MY_P}.tar.bz2
acheck
cd "${T}"
export CC=gcc CXX="g++ -std=c++17"
CONFOPTS=(
	--enable-a
	# --enable-b
	--with-c="x y"
)
doconf "${CONFOPTS[@]}" --enable-d
make
make install DESTDIR="${D}"
finalize
"#,
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(
            i.env,
            ["MY_P=CUnit-${PV}-3", "CC=gcc", "CXX=g++ -std=c++17"]
        );
        assert_eq!(i.source, ["https://x/${MY_P}.tar.bz2"]);
        assert_eq!(i.arguments, ["--enable-a", "--with-c=x y", "--enable-d"]);

        // make with MAKEOPTS for both steps
        let (i, k) = conv(
            "get https://x/${P}.tgz\ncd \"${S}\"\nMAKEOPTS=(\n\tPREFIX=/p\n\tDESTDIR=\"${D}\"\n)\nmake \"${MAKEOPTS[@]}\"\nmake install \"${MAKEOPTS[@]}\"\nfinalize\n",
        );
        assert_eq!(k, Kind::Declarative);
        assert_eq!(i.engine, "make");
        assert_eq!(i.arguments, ["PREFIX=/p"]);
        assert!(i.compile_args.is_empty());
        // DESTDIR="${D}" is the engine's own; dropped from the shared ones
        assert!(i.install_args.is_empty());

        let (_, k) = conv(
            "cd $T\nFLAGS=(--a)\nif test -f x; then\nFLAGS+=(--b)\nfi\ndocmake \"${FLAGS[@]}\"\nfinalize\n",
        );
        assert_eq!(k, Kind::Script);

        // a variable set in a prepare step: lost there, so a script
        let (_, k) = conv(
            "get https://x/${P}.tgz\ncd \"${S}\"\ncase \"$ARCH\" in\n\tarm64) gnuarch=aarch64 ;;\n\tamd64) gnuarch=x86_64 ;;\nesac\nmake ARCH=\"$gnuarch\"\nmake install DESTDIR=\"${D}\" ARCH=\"$gnuarch\"\nfinalize\n",
        );
        assert_eq!(k, Kind::Script);
        assert_eq!(
            local_assignments("x=1; export Y=2\nfor f in a; do :; done"),
            ["x", "f"]
        );
        assert!(references("a ${x}/$x", "x") && !references("$xy", "x"));

        // a download into the sources: kept as a script
        let (_, k) = conv(
            "get https://x/${P}.tgz\ncd \"${S}\"\nget https://x/extra.tgz\ncd \"${T}\"\ndocmake\nfinalize\n",
        );
        assert_eq!(k, Kind::Script);

        // command substitution: kept as a script
        let (_, k) = conv("X=$(date)\nget https://x/${X}.tgz\nfinalize\n");
        assert_eq!(k, Kind::Script);
    }

    #[test]
    fn the_rest_is_kept_as_a_script() {
        let text = r#"#!/bin/sh
source "../../common/init.sh"

get https://x/${P}.tar.gz
acheck

cd "${S}"
MAKEOPTS=(
	PREFIX="/pkg/main/${PKG}.core.${PVRF}"
	DESTDIR="${D}"
)
case "$ARCH" in
	amd64) a=x86_64 ;;
esac
make "${MAKEOPTS[@]}" ARCH=$a
cat >foo <<EOF
finalize
EOF
make install "${MAKEOPTS[@]}"

finalize
"#;
        let (i, k) = conv(text);
        assert_eq!(k, Kind::Script);
        assert_eq!(i.engine, "none");
        assert_eq!(i.source, ["https://x/${P}.tar.gz"]);
        assert!(i.options.is_empty());
        let s = &i.script[0];
        assert!(s.starts_with("cd \"${WORKDIR}\"\nacheck\n"));
        assert!(s.contains("MAKEOPTS=(\n\tPREFIX="));
        assert!(s.contains("cat >foo <<EOF\nfinalize\nEOF\n"));
        assert!(s.trim_end().ends_with("make install \"${MAKEOPTS[@]}\""));

        // archived by the script itself
        let (i, k) = conv(
            "get https://x/a.tgz\nmkdir -p \"${D}/pkg/main\"\nmv -v \"${S}\" \"${D}/pkg/main/${PKG}.dev.${PVRF}\"\narchive\n",
        );
        assert_eq!(k, Kind::Script);
        assert_eq!(i.options, ["no_fixelf", "no_organize"]);
        assert!(!i.script[0].contains("archive"));
    }

    #[test]
    fn lines() {
        let l = logical_lines("a \\\n  b\n# c\nif x; then\n  y\nfi\nfoo() {\n  bar\n}\nz\n");
        let t: Vec<(&str, bool)> = l.iter().map(|l| (l.text.as_str(), l.block)).collect();
        assert_eq!(
            t,
            [
                ("a    b", false),
                ("if x; then", true),
                ("foo() {", true),
                ("z", false)
            ]
        );
    }
}
