use anyhow::{Context, Error as AppError, Result as AppResult};
use clap::{Parser, Subcommand};
use herdr_capsule::format as fmt;
use herdr_capsule::{
    Capsule, CapsuleConfig, SKINS, STATUSES, SendSpec, Store, callsign, card, fail, line,
    queue_name, reply_spec,
};
use serde_json::{Value, json};
use std::{collections::HashSet, fs, io::Write, path::Path, thread, time::Duration};
#[derive(Parser)]
#[command(name = "capsule", about = "short messages that point at work")]
struct Cli {
    #[command(subcommand)]
    cmd: Commands,
}
#[derive(Subcommand)]
enum Commands {
    Send(#[command(flatten)] Box<SendArgs>),
    /// Answer a delivered task: `capsule reply <id>@<delivery> done "summary"`.
    /// Recipient, task and report artifact come from the task itself.
    Reply {
        /// `<capsule id>@<delivery>` exactly as the delivery text gives it.
        #[arg(value_name = "id@delivery")]
        token: String,
        #[arg(value_parser = ["done", "fail", "block"], ignore_case = true)]
        status: String,
        /// At most 120 chars; the words may be unquoted.
        #[arg(required = true, num_args = 1..)]
        summary: Vec<String>,
        /// Extra artifacts (KIND=REF); the report file is added when it exists.
        #[arg(long)]
        artifact: Vec<String>,
        #[arg(long, value_parser = SKINS)]
        skin: Option<String>,
    },
    Brief {
        #[arg(long, default_value = "lead")]
        to: String,
        #[arg(long)]
        task: String,
        #[arg(long)]
        check: Option<String>,
        #[arg(long)]
        short: bool,
    },
    Howto,
    Whoami,
    Legend,
    Line {
        #[arg(value_name = "ref")]
        reference: String,
        #[arg(long, default_value = "lead")]
        to: String,
        #[arg(long, value_parser = SKINS)]
        skin: Option<String>,
    },
    Card {
        #[arg(value_name = "ref")]
        reference: String,
        #[arg(long, default_value = "lead")]
        to: String,
        #[arg(long, value_parser = SKINS)]
        skin: Option<String>,
    },
    Json {
        #[arg(value_name = "ref")]
        reference: String,
        #[arg(long, default_value = "lead")]
        to: String,
    },
    List {
        #[arg(long, default_value = "lead")]
        to: String,
        #[arg(long)]
        all: bool,
        #[arg(long, value_parser = SKINS)]
        skin: Option<String>,
    },
    Wait {
        #[arg(long, default_value = "lead")]
        to: String,
        #[arg(long, default_value_t = 1800)]
        timeout: i64,
        #[arg(long, value_parser = SKINS)]
        skin: Option<String>,
    },
    Watch {
        #[arg(long, default_value = "lead")]
        to: String,
        #[arg(long)]
        max: Option<usize>,
        #[arg(long, value_parser = SKINS)]
        skin: Option<String>,
    },
    Rollup {
        #[arg(long, default_value = "lead")]
        to: String,
        #[arg(long)]
        task: String,
        #[arg(long)]
        send: bool,
    },
    /// Run a reply check against a report, as a reply would: prints its
    /// output and exits 0 passed, 1 findings, 2 did not run.
    Check {
        /// A shell command or a built-in `capsule:check <kind> --flag value ...`.
        check: String,
        #[arg(long)]
        report: Option<std::path::PathBuf>,
    },
    Verify {
        #[arg(value_name = "ref")]
        reference: String,
        #[arg(long, default_value = "lead")]
        to: String,
    },
}
#[derive(Default, clap::Args)]
struct SendArgs {
    #[arg(long, default_value = "lead")]
    to: String,
    #[arg(long)]
    task: String,
    #[arg(long, value_parser = STATUSES)]
    status: String,
    #[arg(long)]
    summary: String,
    #[arg(long)]
    artifact: Vec<String>,
    #[arg(long)]
    check: Option<String>,
    #[arg(long)]
    re: Option<String>,
    /// The delivery this reply answers (from the delivery text).
    #[arg(long, requires = "re")]
    delivery: Option<String>,
    #[arg(long)]
    rollup: Option<String>,
    #[arg(long)]
    reply_to: Option<String>,
    #[arg(long)]
    reply_check: Option<String>,
    #[arg(long, value_parser = SKINS)]
    skin: Option<String>,
}
impl SendArgs {
    fn into_spec(self) -> SendSpec {
        SendSpec {
            to: self.to,
            task: self.task,
            status: self.status,
            summary: self.summary,
            artifact: self.artifact,
            check: self.check,
            re: self.re,
            delivery: self.delivery,
            rollup: self.rollup,
            reply_to: self.reply_to,
            reply_check: self.reply_check,
            ..SendSpec::default()
        }
    }
}
fn err(message: impl Into<String>) -> AppError {
    AppError::from(fail(message))
}
fn skin_of(cli_skin: Option<&str>, cfg: &CapsuleConfig) -> AppResult<String> {
    let skin = cli_skin
        .or(cfg.skin.as_deref())
        .unwrap_or("cap")
        .to_string();
    if !SKINS.contains(&skin.as_str()) {
        return Err(err(format!(
            "skin {} unknown; want {}",
            herdr_capsule::py_repr(&skin),
            SKINS.join(" ")
        )));
    }
    Ok(skin)
}
/// Send `spec` and return its line; a failed check's lines go to stderr first.
fn send_impl(
    spec: SendSpec,
    cfg: &CapsuleConfig,
    skin: &str,
    g: &fmt::Glyphs,
) -> AppResult<String> {
    match herdr_capsule::send(spec, cfg) {
        Ok(sent) => {
            for warn in &sent.warnings {
                eprintln!("capsule: {warn}");
            }
            Ok(line(&sent.capsule, skin, g))
        }
        Err(e) => {
            if let herdr_capsule::Error::CheckFailed { why, .. }
            | herdr_capsule::Error::CheckInvalid { why, .. } = &e
            {
                for w in why {
                    eprintln!("{w}");
                }
            }
            Err(e.into())
        }
    }
}
fn item_capsule(item: &herdr_queue::Item) -> Option<Capsule> {
    Capsule::from_value(&Value::Object(item.payload.clone())).ok()
}
fn view(
    store: &mut Store,
    to: &str,
    reference: &str,
    skin: &str,
    mode: &str,
    g: &fmt::Glyphs,
) -> AppResult<()> {
    let queue = queue_name(to)?;
    let item = store.find_q(&queue, reference)?;
    let cap = item_capsule(&item)
        .ok_or_else(|| err(format!("item {reference} in {queue} has no payload")))?;
    match mode {
        "line" => println!("{}", line(&cap, skin, g)),
        "card" => println!("{}", card(&cap, skin, g)),
        _ => println!(
            "{}",
            herdr_capsule::capsule::json_pretty(&Value::Object(item.payload.clone()))?
        ),
    }
    Ok(())
}
/// Print one claimed item, then mark it read. An item that is not a capsule
/// is named on stdout (where the reader is looking), never dropped silently.
fn read_one(
    store: &mut Store,
    item: &herdr_queue::Item,
    lease: &herdr_queue::Lease,
    skin: &str,
    g: &fmt::Glyphs,
) -> AppResult<()> {
    // Every capsule field has a default, so a payload without an id decodes.
    match Capsule::from_value(&Value::Object(item.payload.clone())) {
        Ok(cap) if !cap.id.is_empty() => println!("{}", line(&cap, skin, g)),
        Ok(_) => println!("BAD {} in {}: not a capsule: no id", item.id, item.queue),
        Err(e) => println!("BAD {} in {}: not a capsule: {e}", item.id, item.queue),
    }
    std::io::stdout().flush()?;
    consume(store, item, lease)
}
fn consume(
    store: &mut Store,
    item: &herdr_queue::Item,
    lease: &herdr_queue::Lease,
) -> AppResult<()> {
    if !store.finish(lease)? {
        eprintln!("capsule: could not mark {} read", item.id);
    }
    Ok(())
}
fn list_cmd(store: &mut Store, to: &str, all: bool, skin: &str, g: &fmt::Glyphs) -> AppResult<()> {
    let queue = queue_name(to)?;
    let status = if all {
        None
    } else {
        Some(herdr_queue::ItemStatus::Queued)
    };
    let mut items = store.list(Some(&queue), status, u32::MAX)?;
    items.sort_by(|a, b| a.id.cmp(&b.id));
    for item in items {
        if let Some(cap) = item_capsule(&item) {
            println!("{}", line(&cap, skin, g));
        }
    }
    Ok(())
}
fn wait_cmd(
    store: &mut Store,
    to: &str,
    timeout: i64,
    skin: &str,
    g: &fmt::Glyphs,
) -> AppResult<()> {
    let queue = queue_name(to)?;
    let end = std::time::Instant::now() + Duration::from_secs(timeout.max(0) as u64);
    while std::time::Instant::now() < end {
        if let Some((item, lease)) = store.claim(&queue, 60_000)? {
            return read_one(store, &item, &lease, skin, g);
        }
        thread::sleep(Duration::from_secs(1));
    }
    Err(err(format!("nothing in {queue} after {timeout}s")))
}
fn watch_cmd(
    store: &mut Store,
    to: &str,
    max: Option<usize>,
    skin: &str,
    g: &fmt::Glyphs,
) -> AppResult<()> {
    let queue = queue_name(to)?;
    let mut seen = 0usize;
    while max.is_none_or(|n| seen < n) {
        if let Some((item, lease)) = store.claim(&queue, 60_000)? {
            read_one(store, &item, &lease, skin, g)?;
            seen += 1;
        } else {
            thread::sleep(Duration::from_secs(1));
        }
    }
    Ok(())
}
fn rollup_cmd(
    store: &mut Store,
    cfg: &CapsuleConfig,
    to: &str,
    task: &str,
    send: bool,
) -> AppResult<()> {
    let queue = queue_name(to)?;
    let mut term: Vec<_> = store
        .list(Some(&queue), Some(herdr_queue::ItemStatus::Done), u32::MAX)?
        .into_iter()
        .filter(|it| it.payload.get("task").and_then(Value::as_str) == Some(task))
        .collect();
    if term.len() < 2 {
        return Err(err(format!(
            "rollup {task}: {} terminal capsule(s) in {queue}, gate is 2; unread items stay live",
            term.len()
        )));
    }
    if !send {
        println!(
            "would archive {}: {}",
            term.len(),
            term.iter()
                .filter_map(|it| it.payload.get("id").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Ok(());
    }
    let arc = cfg.home.join("archive");
    fs::create_dir_all(&arc)?;
    let seq = fs::read_dir(&arc)?
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&format!("{task}-"))
        })
        .count()
        + 1;
    let idx = arc
        .join(format!("{task}-{seq:03}.jsonl"))
        .canonicalize()
        .unwrap_or_else(|_| arc.join(format!("{task}-{seq:03}.jsonl")));
    term.sort_by(|a, b| a.id.cmp(&b.id));
    let mut entries = Vec::new();
    for it in &term {
        let hash = payload_sha(&it.payload)?;
        entries.push(json!({
            "id": it.payload.get("id").and_then(Value::as_str).unwrap_or(""),
            "status": it.payload.get("status").and_then(Value::as_str).unwrap_or(""),
            "at": it.payload.get("at").and_then(Value::as_str).unwrap_or(""),
            "summary": it.payload.get("summary").and_then(Value::as_str).unwrap_or(""),
            "sha": hash,
        }));
    }
    let tmp = cfg
        .home
        .join("tmp")
        .join(idx.file_name().unwrap_or_default());
    fs::create_dir_all(cfg.home.join("tmp"))?;
    let mut lines = String::new();
    for entry in &entries {
        lines.push_str(&serde_json::to_string(entry)?);
        lines.push('\n');
    }
    fs::write(&tmp, lines)?;
    fs::rename(&tmp, &idx)?;
    let lessons = entries[..entries.len() - 1]
        .iter()
        .filter(|e| {
            matches!(
                e.get("status").and_then(Value::as_str),
                Some("fail" | "block")
            )
        })
        .count();
    println!(
        "archived {} -> {}",
        entries.len(),
        idx.file_name().and_then(|n| n.to_str()).unwrap_or("")
    );
    let closer = entries[entries.len() - 1]
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("");
    let summary = fmt::pack_summary(
        closer,
        entries.len(),
        lessons,
        idx.file_name().and_then(|n| n.to_str()).unwrap_or(""),
    );
    let spec = SendSpec {
        to: to.to_string(),
        task: task.to_string(),
        status: "done".to_string(),
        summary,
        artifact: vec![format!("capsules={}::rollup-index-{seq:03}", idx.display())],
        check: Some(format!("test -s {}", idx.display())),
        re: entries[entries.len() - 1]
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string),
        rollup: Some(idx.display().to_string()),
        ..SendSpec::default()
    };
    println!("{}", send_impl(spec, cfg, "cap", &fmt::Glyphs::defaults())?);
    Ok(())
}
/// The 8-hex digest a rollup index records for each original's payload.
fn payload_sha(payload: &serde_json::Map<String, Value>) -> AppResult<String> {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(serde_json::to_string(payload)?.as_bytes());
    Ok(format!("{digest:x}")[..8].to_string())
}
fn verify_cmd(store: &mut Store, to: &str, reference: &str) -> AppResult<()> {
    let queue = queue_name(to)?;
    let item = store.find_q(&queue, reference)?;
    let cap =
        item_capsule(&item).ok_or_else(|| err("verify: not a rollup capsule (no payload)"))?;
    let index = cap.artifacts.iter().find(|a| a.kind == "capsules");
    if cap.rollup.is_none() || index.is_none() {
        return Err(err(
            "verify: not a rollup capsule (no rollup field / no capsules artifact)",
        ));
    }
    let index = index.expect("checked above");
    let path = Path::new(&index.reference);
    let mut bad = Vec::new();
    let mut entries: Vec<Value> = Vec::new();
    if !path.is_file() || fs::metadata(path).map(|m| m.len() == 0).unwrap_or(true) {
        bad.push(format!("index missing or empty: {}", path.display()));
    } else {
        if index.sha.as_deref() != Some(&herdr_capsule::capsule::sha8(path)?) {
            bad.push(format!("index sha != artifact sha: {}", path.display()));
        }
        let text = fs::read_to_string(path)?;
        for (n, l) in text
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
        {
            match serde_json::from_str(l) {
                Ok(entry) => entries.push(entry),
                Err(e) => bad.push(format!("index line {} is not JSON: {e}", n + 1)),
            }
        }
        if entries.len() != cap.rollup.as_ref().map(|r| r.count).unwrap_or(0) {
            bad.push(format!(
                "index has {} entries, rollup.count says {}",
                entries.len(),
                cap.rollup.as_ref().map(|r| r.count).unwrap_or(0)
            ));
        }
        for entry in &entries {
            let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
            match store.items_with_id(&queue, id)?.as_slice() {
                [original] => {
                    if entry.get("sha").and_then(Value::as_str)
                        != Some(payload_sha(&original.payload)?.as_str())
                    {
                        bad.push(format!("original changed since the rollup: {id}"));
                    }
                }
                [] => bad.push(format!("original not found: {id}")),
                _ => bad.push(format!("original ambiguous: {id}")),
            }
        }
    }
    if !bad.is_empty() {
        for b in &bad {
            eprintln!("{b}");
        }
        std::process::exit(1);
    }
    println!(
        "ok {}: {} originals verified (presence+sha), count {} matches, index sha8 {:?}",
        cap.id,
        entries.len(),
        cap.rollup.as_ref().map(|r| r.count).unwrap_or(0),
        index.sha
    );
    Ok(())
}
fn real_main() -> AppResult<()> {
    let cli = Cli::parse();
    let cfg = CapsuleConfig::from_env()?;
    let g = fmt::Glyphs::load(&cfg.home);
    match cli.cmd {
        Commands::Send(spec) => {
            let skin = skin_of(spec.skin.as_deref(), &cfg)?;
            println!("{}", send_impl(spec.into_spec(), &cfg, &skin, &g)?);
        }
        Commands::Reply {
            token,
            status,
            summary,
            artifact,
            skin,
        } => {
            let skin = skin_of(skin.as_deref(), &cfg)?;
            let status = status.to_ascii_lowercase();
            let spec = reply_spec(&token, status, summary.join(" "), artifact, &cfg)?;
            println!("{}", send_impl(spec, &cfg, &skin, &g)?);
        }
        Commands::Brief {
            to,
            task,
            check,
            short,
        } => {
            let chk = check.as_deref().unwrap_or_default();
            let arg = if chk.is_empty() {
                String::new()
            } else {
                format!(" --check \"{chk}\"")
            };
            if short {
                print!("{}", fmt::short_brief(&cfg.exe, &to, &task, &arg));
            } else {
                let note = if chk.is_empty() {
                    ""
                } else {
                    "\n- --check runs first; done refused if it fails -> fix, or send fail."
                };
                let wk = cfg.work.display().to_string();
                print!("{}", fmt::brief(&cfg.exe, &wk, &to, &task, &arg, note));
            }
        }
        Commands::Howto => print!("{}", fmt::howto(&cfg.exe)),
        Commands::Whoami => println!("{}", callsign(&cfg)?),
        Commands::Legend => println!("{}", fmt::legend(&cfg.home, &g)),
        Commands::Line {
            reference,
            to,
            skin,
        } => {
            let skin = skin_of(skin.as_deref(), &cfg)?;
            let mut store = Store::open(&cfg.queue_db).context("open queue store")?;
            view(&mut store, &to, &reference, &skin, "line", &g)?;
        }
        Commands::Card {
            reference,
            to,
            skin,
        } => {
            let skin = skin_of(skin.as_deref(), &cfg)?;
            let mut store = Store::open(&cfg.queue_db).context("open queue store")?;
            view(&mut store, &to, &reference, &skin, "card", &g)?;
        }
        Commands::Json { reference, to } => {
            let mut store = Store::open(&cfg.queue_db).context("open queue store")?;
            view(&mut store, &to, &reference, "cap", "json", &g)?;
        }
        Commands::List { to, all, skin } => {
            let skin = skin_of(skin.as_deref(), &cfg)?;
            let mut store = Store::open(&cfg.queue_db).context("open queue store")?;
            list_cmd(&mut store, &to, all, &skin, &g)?;
        }
        Commands::Wait { to, timeout, skin } => {
            let skin = skin_of(skin.as_deref(), &cfg)?;
            let mut store = Store::open(&cfg.queue_db).context("open queue store")?;
            wait_cmd(&mut store, &to, timeout, &skin, &g)?;
        }
        Commands::Watch { to, max, skin } => {
            let skin = skin_of(skin.as_deref(), &cfg)?;
            let mut store = Store::open(&cfg.queue_db).context("open queue store")?;
            watch_cmd(&mut store, &to, max, &skin, &g)?;
        }
        Commands::Rollup { to, task, send } => {
            let mut store = Store::open(&cfg.queue_db).context("open queue store")?;
            rollup_cmd(&mut store, &cfg, &to, &task, send)?;
        }
        Commands::Check { check, report } => {
            let (exit, output) =
                herdr_capsule::run_any(&check, report.as_deref(), cfg.check_timeout)?;
            print!("{output}");
            let outcome = herdr_capsule::Outcome::of_exit(exit);
            std::process::exit(match outcome {
                herdr_capsule::Outcome::Passed => 0,
                herdr_capsule::Outcome::Findings => 1,
                herdr_capsule::Outcome::Invalid => 2,
            });
        }
        Commands::Verify { reference, to } => {
            let mut store = Store::open(&cfg.queue_db).context("open queue store")?;
            verify_cmd(&mut store, &to, &reference)?;
        }
    }
    Ok(())
}
fn main() {
    if let Err(e) = real_main() {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}
