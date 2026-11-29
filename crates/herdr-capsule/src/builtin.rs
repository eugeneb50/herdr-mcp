//! Checks built into capsule: `capsule:check <kind> --flag value ...`.
//!
//! A built-in check is code in this binary, so a worker cannot edit it, and
//! its arguments are pinned with the task like any reply check (a path given
//! as a flag value is its own word, so [`crate::check_files`] hashes it too).
//! It reads the reply's report, never a file the worker names in its reply.
//!
//! Exit codes follow [`crate::Outcome`]: 0 passed, 1 findings about the
//! report, 2 the check could not measure it (bad arguments, no report, the
//! network failed).

use crate::check::shlex_split;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub const PREFIX: &str = "capsule:check";
const MIN_QUOTE: usize = 12;

/// True when `cmd` names a built-in check instead of a shell command.
pub fn is_builtin(cmd: &str) -> bool {
    cmd.trim_start()
        .strip_prefix(PREFIX)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// Run built-in `cmd` against `report`: `(exit, output)`.
pub fn run(cmd: &str, report: Option<&Path>, timeout: Duration) -> (i32, String) {
    let mut out = Out::default();
    let exit = match parse(cmd) {
        Err(e) => out.invalid(e),
        Ok((kind, flags)) => match report {
            None => out.invalid("no report to check: reply with your report written"),
            Some(path) => match fs::read_to_string(path) {
                Err(e) => out.invalid(format!("cannot read report {}: {e}", path.display())),
                Ok(text) => {
                    let ctx = Ctx {
                        text: &text,
                        report: path,
                        flags: &flags,
                        timeout,
                    };
                    match kind.as_str() {
                        "evidence" => evidence(&ctx, &mut out),
                        "github" => github(&ctx, &mut out),
                        "plan" => plan(&ctx, &mut out),
                        "cites" => cites(&ctx, &mut out),
                        other => out.invalid(format!(
                            "unknown check kind {other:?}; want evidence, github, plan or cites"
                        )),
                    }
                }
            },
        },
    };
    (exit, out.text)
}

/// `(kind, {flag: value})` from `capsule:check kind --a 1 --b x`.
fn parse(cmd: &str) -> Result<(String, HashMap<String, String>), String> {
    let words = shlex_split(cmd.trim_start().strip_prefix(PREFIX).unwrap_or(cmd));
    let mut words = words.into_iter();
    let kind = words
        .next()
        .ok_or("capsule:check needs a kind: evidence, github, plan or cites")?;
    let mut flags = HashMap::new();
    while let Some(word) = words.next() {
        let key = word
            .strip_prefix("--")
            .ok_or_else(|| format!("capsule:check {kind}: expected --flag, got {word:?}"))?;
        let value = words
            .next()
            .ok_or_else(|| format!("capsule:check {kind}: --{key} needs a value"))?;
        flags.insert(key.to_string(), value);
    }
    Ok((kind, flags))
}

struct Ctx<'a> {
    text: &'a str,
    report: &'a Path,
    flags: &'a HashMap<String, String>,
    timeout: Duration,
}

impl Ctx<'_> {
    fn number(&self, key: &str, default: Option<usize>) -> Result<usize, String> {
        match self.flags.get(key) {
            Some(v) => v
                .parse()
                .map_err(|_| format!("--{key} {v:?} is not a number")),
            None => default.ok_or_else(|| format!("--{key} is required")),
        }
    }
    fn path(&self, key: &str) -> Result<PathBuf, String> {
        self.flags
            .get(key)
            .map(|v| crate::capsule::expanduser(v))
            .ok_or_else(|| format!("--{key} is required"))
    }
    /// Lines starting with `tag `, trimmed.
    fn lines<'s>(&'s self, tag: &'s str) -> impl Iterator<Item = &'s str> + 's {
        self.text
            .lines()
            .map(str::trim)
            .filter(move |l| l.strip_prefix(tag).is_some_and(|r| r.starts_with(' ')))
    }
}

#[derive(Default)]
struct Out {
    text: String,
    findings: usize,
}

impl Out {
    fn say(&mut self, line: impl AsRef<str>) {
        self.text.push_str(line.as_ref());
        self.text.push('\n');
    }
    fn finding(&mut self, line: impl AsRef<str>) {
        self.findings += 1;
        self.say(format!("FAIL {}", line.as_ref()));
    }
    fn invalid(&mut self, why: impl AsRef<str>) -> i32 {
        self.say(format!("INVALID {}", why.as_ref()));
        2
    }
    fn verdict(&mut self, pass: impl AsRef<str>) -> i32 {
        if self.findings == 0 {
            self.say(format!("PASS {}", pass.as_ref()));
            0
        } else {
            1
        }
    }
}

/// The text between the first and the last `"` of `line`.
fn quote(line: &str) -> Option<&str> {
    let start = line.find('"')?;
    let end = line.rfind('"')?;
    (end > start).then(|| &line[start + 1..end])
}

/// `evidence --root DIR --min-evidence N --min-ideas N`: at least N `IDEA`
/// lines, and at least N `EVIDENCE <path>:<line> "<quote>"` lines whose quote
/// is on that line of `<root>/<path>`.
fn evidence(ctx: &Ctx, out: &mut Out) -> i32 {
    let (root, min_ev, min_ideas) = match (
        ctx.path("root"),
        ctx.number("min-evidence", None),
        ctx.number("min-ideas", Some(0)),
    ) {
        (Ok(r), Ok(e), Ok(i)) => (r, e, i),
        (r, e, i) => {
            let why = [r.err(), e.err(), i.err()].into_iter().flatten();
            return out.invalid(format!("evidence: {}", why.collect::<Vec<_>>().join("; ")));
        }
    };
    if !root.is_dir() {
        return out.invalid(format!(
            "evidence: --root {} is not a directory",
            root.display()
        ));
    }
    let ideas = ctx.lines("IDEA").count();
    if ideas < min_ideas {
        out.finding(format!("{ideas} IDEA lines (need {min_ideas})"));
    }
    let mut ok = 0;
    for line in ctx.lines("EVIDENCE") {
        let reference = line.split_whitespace().nth(1).unwrap_or_default();
        match evidence_line(&root, reference, quote(line)) {
            Ok(()) => ok += 1,
            Err(why) => out.finding(format!("{reference}: {why}")),
        }
    }
    if ok < min_ev {
        out.finding(format!("{ok} verified EVIDENCE lines (need {min_ev})"));
    }
    out.verdict(format!(
        "{} ({ok} evidence, {ideas} ideas)",
        ctx.report.display()
    ))
}

fn evidence_line(root: &Path, reference: &str, quote: Option<&str>) -> Result<(), String> {
    let q = quote.ok_or("no \"quote\"")?;
    if q.chars().count() < MIN_QUOTE {
        return Err(format!("quote shorter than {MIN_QUOTE} chars"));
    }
    let (file, n) = reference.rsplit_once(':').ok_or("no :line")?;
    let n: usize = n.parse().map_err(|_| "no line number")?;
    if file.split('/').any(|part| part == "..") || file.starts_with('/') {
        return Err("path must stay under --root".into());
    }
    let text = fs::read_to_string(root.join(file)).map_err(|_| "no such file under --root")?;
    let at = n.checked_sub(1).and_then(|i| text.lines().nth(i));
    match at {
        Some(l) if l.contains(q) => Ok(()),
        Some(_) => Err(format!("line {n} does not contain: {q}")),
        None => Err(format!("file has no line {n}")),
    }
}

/// `github --min-repos N [--min-sources 2]`: every `REPO <owner>/<name>
/// <SPDX>` matches the GitHub API's license, and every `SOURCE <owner>/<name>
/// <ref> <path> "<quote>"` is found in that raw file. A repo counts with at
/// least `min-sources` verified sources.
fn github(ctx: &Ctx, out: &mut Out) -> i32 {
    let (min_repos, min_sources) = match (
        ctx.number("min-repos", None),
        ctx.number("min-sources", Some(2)),
    ) {
        (Ok(r), Ok(s)) => (r, s),
        (r, s) => {
            let why = [r.err(), s.err()].into_iter().flatten();
            return out.invalid(format!("github: {}", why.collect::<Vec<_>>().join("; ")));
        }
    };
    let mut gh = match Github::new(ctx.timeout) {
        Ok(gh) => gh,
        Err(e) => return out.invalid(format!("github: {e}")),
    };
    let sources: Vec<&str> = ctx.lines("SOURCE").collect();
    let mut repos = 0;
    for line in ctx.lines("REPO") {
        let mut words = line.split_whitespace().skip(1);
        let (Some(slug), Some(license)) = (words.next(), words.next()) else {
            out.finding(format!("bad REPO line: {line}"));
            continue;
        };
        if !valid_slug(slug) {
            out.finding(format!("{slug}: not owner/name"));
            continue;
        }
        match gh.license(slug) {
            Fetch::Missing => {
                out.finding(format!("{slug}: not a GitHub repo"));
                continue;
            }
            Fetch::Failed(e) => return out.invalid(format!("github api {slug}: {e}")),
            Fetch::Got(got) if got != license => {
                out.finding(format!("{slug}: license is {got}, report says {license}"));
                continue;
            }
            Fetch::Got(_) => {}
        }
        let mut verified = 0;
        for src in sources
            .iter()
            .filter(|l| l.split_whitespace().nth(1) == Some(slug))
        {
            let words: Vec<&str> = src.split_whitespace().collect();
            let (Some(git_ref), Some(path), Some(q)) = (words.get(2), words.get(3), quote(src))
            else {
                out.finding(format!("bad SOURCE line: {src}"));
                continue;
            };
            if q.chars().count() < MIN_QUOTE {
                out.finding(format!(
                    "{slug} {path}: quote shorter than {MIN_QUOTE} chars"
                ));
                continue;
            }
            if git_ref.contains("..") || path.split('/').any(|p| p == "..") {
                out.finding(format!("{slug} {path}: bad ref or path"));
                continue;
            }
            match gh.raw(slug, git_ref, path) {
                Fetch::Missing => out.finding(format!("{slug} {git_ref} {path}: no such file")),
                Fetch::Failed(e) => {
                    return out.invalid(format!("raw fetch {slug} {path}: {e}"));
                }
                Fetch::Got(text) if text.contains(q) => verified += 1,
                Fetch::Got(_) => out.finding(format!("{slug} {path}: does not contain: {q}")),
            }
        }
        if verified >= min_sources {
            repos += 1;
        } else {
            out.finding(format!(
                "{slug}: {verified} verified SOURCE lines (need {min_sources})"
            ));
        }
    }
    if repos < min_repos {
        out.finding(format!("{repos} verified repos (need {min_repos})"));
    }
    out.verdict(format!("{} ({repos} repos verified)", ctx.report.display()))
}

fn valid_slug(slug: &str) -> bool {
    let ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    matches!(slug.split_once('/'), Some((owner, name)) if ok(owner) && ok(name))
}

enum Fetch {
    Got(String),
    /// 404: the report named something that is not there.
    Missing,
    /// Network, rate limit, server error: nothing was measured.
    Failed(String),
}

struct Github {
    http: reqwest::blocking::Client,
    token: Option<String>,
    raw: HashMap<String, Fetch>,
}

impl Github {
    fn new(timeout: Duration) -> Result<Self, String> {
        let http = reqwest::blocking::Client::builder()
            .user_agent("herdr-capsule-check")
            .timeout(timeout.min(Duration::from_secs(30)))
            .build()
            .map_err(|e| e.to_string())?;
        let token = ["GITHUB_TOKEN", "GH_TOKEN"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));
        Ok(Self {
            http,
            token,
            raw: HashMap::new(),
        })
    }

    fn get(&self, url: &str, api: bool) -> Fetch {
        let mut req = self.http.get(url);
        if api {
            req = req.header("Accept", "application/vnd.github+json");
            if let Some(t) = &self.token {
                req = req.bearer_auth(t);
            }
        }
        match req.send() {
            Err(e) => Fetch::Failed(e.to_string()),
            Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => Fetch::Missing,
            Ok(r) if !r.status().is_success() => Fetch::Failed(format!("HTTP {}", r.status())),
            Ok(r) => match r.text() {
                Ok(t) => Fetch::Got(t),
                Err(e) => Fetch::Failed(e.to_string()),
            },
        }
    }

    /// The repo's SPDX license id (`NONE` when it has none).
    fn license(&self, slug: &str) -> Fetch {
        match self.get(&format!("https://api.github.com/repos/{slug}"), true) {
            Fetch::Got(body) => match serde_json::from_str::<serde_json::Value>(&body) {
                Ok(v) => Fetch::Got(
                    v.pointer("/license/spdx_id")
                        .and_then(|s| s.as_str())
                        .unwrap_or("NONE")
                        .to_string(),
                ),
                Err(e) => Fetch::Failed(format!("bad API answer: {e}")),
            },
            other => other,
        }
    }

    fn raw(&mut self, slug: &str, git_ref: &str, path: &str) -> Fetch {
        let url = format!("https://raw.githubusercontent.com/{slug}/{git_ref}/{path}");
        if !self.raw.contains_key(&url) {
            let got = self.get(&url, false);
            self.raw.insert(url.clone(), got);
        }
        match self.raw.get(&url) {
            Some(Fetch::Got(t)) => Fetch::Got(t.clone()),
            Some(Fetch::Missing) => Fetch::Missing,
            Some(Fetch::Failed(e)) => Fetch::Failed(e.clone()),
            None => Fetch::Failed("not fetched".into()),
        }
    }
}

/// `plan --allow a,b --min N --max N`: the report's `TASK <id> <label>
/// <brief>` lines are a fan-out plan. Every label is one the operator
/// allowed, every brief exists and is not empty, ids are unique task names,
/// and the plan has between `min` and `max` tasks.
fn plan(ctx: &Ctx, out: &mut Out) -> i32 {
    let allow: HashSet<&str> = match ctx.flags.get("allow") {
        Some(a) => a
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect(),
        None => return out.invalid("plan: --allow is required"),
    };
    let (min, max) = match (ctx.number("min", Some(1)), ctx.number("max", Some(8))) {
        (Ok(a), Ok(b)) => (a, b),
        (a, b) => {
            let why = [a.err(), b.err()].into_iter().flatten();
            return out.invalid(format!("plan: {}", why.collect::<Vec<_>>().join("; ")));
        }
    };
    let base = ctx.report.parent().unwrap_or(Path::new("."));
    let mut ids = HashSet::new();
    let rows: Vec<_> = plan_rows(ctx.text).collect();
    for row in &rows {
        let PlanRow { id, label, brief } = row;
        if crate::report_path_parts(&[("task", id)]).is_err() || !ids.insert(*id) {
            out.finding(format!("TASK {id}: not a unique task name"));
        }
        if !allow.contains(label) {
            out.finding(format!("TASK {id}: label {label} is not allowed"));
        }
        let path = brief_path(base, brief);
        match fs::metadata(&path) {
            Ok(m) if m.is_file() && m.len() > 0 => {}
            _ => out.finding(format!(
                "TASK {id}: brief {} missing or empty",
                path.display()
            )),
        }
    }
    if rows.len() < min || rows.len() > max {
        out.finding(format!("{} TASK lines (want {min}..={max})", rows.len()));
    }
    out.verdict(format!("{} ({} tasks)", ctx.report.display(), rows.len()))
}

/// One `TASK <id> <label> <brief>` line of a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRow<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub brief: &'a str,
}

/// The plan's rows, in order; malformed lines are skipped.
pub fn plan_rows(text: &str) -> impl Iterator<Item = PlanRow<'_>> {
    text.lines().filter_map(|l| {
        let mut w = l.split_whitespace();
        match (w.next(), w.next(), w.next(), w.next(), w.next()) {
            (Some("TASK"), Some(id), Some(label), Some(brief), None) => {
                Some(PlanRow { id, label, brief })
            }
            _ => None,
        }
    })
}

/// A plan's brief: absolute, `~/`, or relative to the plan's directory.
pub fn brief_path(base: &Path, brief: &str) -> PathBuf {
    let p = crate::capsule::expanduser(brief);
    if p.is_absolute() { p } else { base.join(p) }
}

/// `cites --reports FILE [--min N]`: every `EVIDENCE` / `SOURCE` line of the
/// report appears verbatim in one of the reports FILE lists (one path per
/// line): a synthesis may cite only accepted work.
fn cites(ctx: &Ctx, out: &mut Out) -> i32 {
    let list = match ctx.path("reports") {
        Ok(p) => p,
        Err(e) => return out.invalid(format!("cites: {e}")),
    };
    let min = match ctx.number("min", Some(1)) {
        Ok(n) => n,
        Err(e) => return out.invalid(format!("cites: {e}")),
    };
    let listed = match fs::read_to_string(&list) {
        Ok(t) => t,
        Err(e) => return out.invalid(format!("cites: cannot read {}: {e}", list.display())),
    };
    let mut known: BTreeMap<String, ()> = BTreeMap::new();
    for path in listed.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match fs::read_to_string(crate::capsule::expanduser(path)) {
            Ok(t) => {
                for l in t.lines().map(str::trim) {
                    if l.starts_with("EVIDENCE ") || l.starts_with("SOURCE ") {
                        known.insert(l.to_string(), ());
                    }
                }
            }
            Err(e) => return out.invalid(format!("cites: cannot read listed {path}: {e}")),
        }
    }
    let mut cited = 0;
    for line in ctx.lines("EVIDENCE").chain(ctx.lines("SOURCE")) {
        if known.contains_key(line) {
            cited += 1;
        } else {
            out.finding(format!("not in an accepted report: {line}"));
        }
    }
    if cited < min {
        out.finding(format!("{cited} cited lines (need {min})"));
    }
    out.verdict(format!("{} ({cited} cited lines)", ctx.report.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(dir: &Path, cmd: &str, report: &str) -> (i32, String) {
        let r = dir.join("r-report.md");
        fs::write(&r, report).unwrap();
        run(cmd, Some(&r), Duration::from_secs(5))
    }

    #[test]
    fn names_a_builtin_only_with_the_exact_prefix() {
        assert!(is_builtin("capsule:check evidence --root x"));
        assert!(is_builtin("  capsule:check plan"));
        assert!(!is_builtin("capsule:checker x"));
        assert!(!is_builtin("sh check.sh"));
    }

    #[test]
    fn evidence_passes_real_quotes_and_flags_invented_ones() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("repo/src")).unwrap();
        fs::write(
            d.path().join("repo/src/a.rs"),
            "fn one() {}\nfn checked_quote_here() {}\n",
        )
        .unwrap();
        let cmd = format!(
            "capsule:check evidence --root {} --min-evidence 1 --min-ideas 1",
            d.path().display()
        );
        let good = "IDEA x\nEVIDENCE repo/src/a.rs:2 \"fn checked_quote_here\"\n";
        assert_eq!(check(d.path(), &cmd, good).0, 0);
        for bad in [
            "IDEA x\nEVIDENCE repo/src/a.rs:1 \"fn checked_quote_here\"\n", // wrong line
            "IDEA x\nEVIDENCE repo/src/b.rs:2 \"fn checked_quote_here\"\n", // no file
            "IDEA x\nEVIDENCE repo/src/a.rs:2 \"fn invented_thing\"\n",     // invented
            "EVIDENCE repo/src/a.rs:2 \"fn checked_quote_here\"\n",         // no IDEA
            "IDEA x\nEVIDENCE ../etc/a.rs:2 \"fn checked_quote_here\"\n",   // escapes root
        ] {
            let (exit, text) = check(d.path(), &cmd, bad);
            assert_eq!(exit, 1, "{bad}: {text}");
        }
    }

    #[test]
    fn bad_arguments_and_no_report_are_invalid_not_findings() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(
            check(d.path(), "capsule:check evidence --min-evidence 1", "").0,
            2
        );
        assert_eq!(check(d.path(), "capsule:check nosuch", "").0, 2);
        assert_eq!(check(d.path(), "capsule:check", "").0, 2);
        let (exit, _) = run("capsule:check plan --allow a", None, Duration::from_secs(1));
        assert_eq!(exit, 2);
    }

    #[test]
    fn plan_allows_only_operator_labels_and_real_briefs() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("b1.md"), "brief").unwrap();
        fs::write(d.path().join("b2.md"), "brief").unwrap();
        let cmd = "capsule:check plan --allow pg-review,flow-sh --min 2 --max 3";
        let good = "intro\nTASK t-one pg-review b1.md\nTASK t-two flow-sh b2.md\n";
        assert_eq!(check(d.path(), cmd, good).0, 0);
        let rows: Vec<_> = plan_rows(good).map(|r| r.id).collect();
        assert_eq!(rows, ["t-one", "t-two"]);
        for bad in [
            "TASK t-one pg-review b1.md\nTASK t-two root-shell b2.md\n", // label not allowed
            "TASK t-one pg-review b1.md\nTASK t-one flow-sh b2.md\n",    // duplicate id
            "TASK t-one pg-review b1.md\nTASK t-two flow-sh nope.md\n",  // missing brief
            "TASK t-one pg-review b1.md\n",                              // too few
        ] {
            let (exit, text) = check(d.path(), cmd, bad);
            assert_eq!(exit, 1, "{bad}: {text}");
        }
    }

    #[test]
    fn cites_accepts_only_lines_from_listed_reports() {
        let d = tempfile::tempdir().unwrap();
        let accepted = d.path().join("a-report.md");
        fs::write(&accepted, "SOURCE o/r main x.rs \"real quoted line\"\n").unwrap();
        let rejected = d.path().join("z-report.md");
        fs::write(&rejected, "SOURCE o/r main y.rs \"rejected quoted line\"\n").unwrap();
        let list = d.path().join("accepted.txt");
        fs::write(&list, format!("{}\n", accepted.display())).unwrap();
        let cmd = format!("capsule:check cites --reports {}", list.display());
        let good = "IDEA a\nSOURCE o/r main x.rs \"real quoted line\"\n";
        assert_eq!(check(d.path(), &cmd, good).0, 0);
        let bad = "IDEA a\nSOURCE o/r main y.rs \"rejected quoted line\"\n";
        assert_eq!(check(d.path(), &cmd, bad).0, 1);
    }

    #[test]
    fn github_rejects_malformed_lines_before_any_fetch() {
        assert!(valid_slug("temporalio/sdk-python"));
        assert!(!valid_slug("../x"));
        assert!(!valid_slug("a/b/c"));
        assert!(!valid_slug("noslash"));
    }
}
