use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use oxidepm_adapter_explainer::advisor::{Evidence, KnowledgeBase, MAX_INPUT_BYTES};
use oxidepm_adapter_explainer::{
    api_key_is_set, build_request, bundle_token, explain, is_bundle_id, is_explanation_id,
    is_sentinel_item_id, sent_records, AnthropicClient, Budget, Builder, Bundle, BundleStore,
    ChatClient, Config, ConfigError, Error, Explanation, ExplanationStore, Kind, Machine, Outcome,
    RawItem, ScriptedProvider, Severity, SkipReason, Stats, API_KEY_VAR, DEFAULT_ENDPOINT,
};
use oxidepm_adapter_sentinel::delta::{Feedback, Item};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::daily::{self, Digest};

const MAX_ARGS: usize = 200 * 1024;

const HELP: &str = "Usage: oxidepm explain COMMAND [ARGUMENTS]\n\
    status\n\
    bundle build --items ITEMS_JSON [--machine MACHINE_JSON]\n\
    bundle add BUNDLE_JSON\n\
    bundles [--after ID]\n\
    run BUNDLE_ID\n\
    item ITEM_ID --items ITEMS_JSON [--async]\n\
    for ITEM_ID\n\
    daily --items ITEMS_JSON [--sent SENT_JSON] [--since 24h]\n\
    wrong EXPLANATION_ID\n\
    list [--after ID]\n\
    show EXPLANATION_ID\n\
    verify\n";
const LABEL: &str = "Model suggestion, unverified.";
const MAX_BUILD_ARGS: usize = 100 * 1024;
const PAGE_SIZE: usize = 16;
const LOOKUP_LIMIT: usize = 128;

pub struct Reply {
    pub text: String,
    pub data: Value,
}

pub struct Refusal {
    pub code: i32,
    pub message: String,
}

impl Refusal {
    pub fn denied(message: impl ToString) -> Self {
        Self {
            code: 1,
            message: message.to_string(),
        }
    }

    fn usage(message: &str) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self::denied(error)
    }
}

impl From<ConfigError> for Refusal {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Parse(_) => Self::denied("explainer settings are not valid TOML"),
            error => Self::denied(error),
        }
    }
}

pub enum Invocation {
    Answer(Reply),
    Run(Run),
    Daily(DailyRun),
    Queue(PendingRun),
}

pub fn prepare(
    state: &Path,
    config: Config,
    argv: &[String],
    actor_class: &str,
    dry_run: bool,
) -> Result<Invocation, Refusal> {
    prepare_at(state, config, argv, actor_class, dry_run, now_ms())
}

fn prepare_at(
    state: &Path,
    config: Config,
    argv: &[String],
    actor_class: &str,
    dry_run: bool,
    now: u64,
) -> Result<Invocation, Refusal> {
    let args: Vec<_> = argv.iter().map(String::as_str).collect();
    let reply = match args.as_slice() {
        [] | ["help" | "-h" | "--help"] => Reply {
            text: HELP.into(),
            data: json!({"usage": HELP}),
        },
        ["status"] => status(state, &config)?,
        ["bundle", "build", "--items", items] => {
            require_human(actor_class)?;
            bundle_build(state, items, None, dry_run)?
        }
        ["bundle", "build", "--items", items, "--machine", machine] => {
            require_human(actor_class)?;
            bundle_build(state, items, Some(machine), dry_run)?
        }
        ["bundle", "add", bundle] => {
            require_human(actor_class)?;
            bundle_add(state, bundle, dry_run)?
        }
        ["bundles"] => bundles(state, None)?,
        ["bundles", "--after", id] => bundles(state, Some(id))?,
        ["run", id] => {
            require_bundle_id(id)?;
            require_human(actor_class)?;
            if dry_run {
                preview(state, &config, id)?
            } else {
                return Ok(Invocation::Run(Run {
                    state: state.into(),
                    config,
                    id: (*id).into(),
                }));
            }
        }
        ["item", id, "--items", items, mode @ ..] if mode.is_empty() || *mode == ["--async"] => {
            require_item_id(id)?;
            require_human(actor_class)?;
            let bundle = item_bundle(id, items, now)?;
            if dry_run {
                preview_bundle(state, &config, &bundle)?
            } else {
                if !config.provider.enabled {
                    return Err(Refusal::denied("explanations are off"));
                }
                let pending = PendingRun {
                    state: state.into(),
                    config,
                    bundle,
                    sentinel_ids: vec![(*id).into()],
                };
                return Ok(if mode.is_empty() {
                    Invocation::Run(pending.store()?)
                } else {
                    Invocation::Queue(pending)
                });
            }
        }
        ["daily", args @ ..] => {
            return prepare_daily(state, config, args, actor_class, dry_run, now)
        }
        ["wrong", id] => {
            if actor_class != "human" {
                return Err(Refusal::denied(
                    "only a human actor may mark a suggestion wrong",
                ));
            }
            wrong(state, id, dry_run, now)?
        }
        ["for", id] => for_item(state, id)?,
        ["list"] => list(state, None)?,
        ["list", "--after", id] => list(state, Some(id))?,
        ["show", id] => show(state, id)?,
        ["verify"] => verify(state)?,
        _ => return Err(Refusal::usage(HELP.trim_end())),
    };
    Ok(Invocation::Answer(reply))
}

pub fn prepare_advice(state: &Path, argv: &[String], actor_class: &str) -> Result<Reply, Refusal> {
    const USAGE: &str = "Usage: oxidepm advise [--audit TEXT] [--sent TEXT] | list-kb";

    if actor_class != "human" {
        return Err(Refusal::denied(
            "only a human actor may request adapter advice",
        ));
    }
    let kb = KnowledgeBase::compiled().map_err(Refusal::denied)?;
    if matches!(argv, [only] if only == "list-kb") {
        return Ok(Reply {
            text: kb.render(),
            data: json!(kb),
        });
    }
    let mut audit = None;
    let mut sent = None;
    let (flags, remainder) = argv.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(Refusal::usage(USAGE));
    }
    for [name, value] in flags {
        let input = match name.as_str() {
            "--audit" => &mut audit,
            "--sent" => &mut sent,
            _ => return Err(Refusal::usage(USAGE)),
        };
        if input.replace(value.as_str()).is_some() {
            return Err(Refusal::usage("advice options may only be given once"));
        }
    }

    if audit.map_or(0, str::len) + sent.map_or(0, str::len) > MAX_INPUT_BYTES {
        return Err(Refusal::usage("advice accepts at most 100 KiB of input"));
    }

    let mut evidence = Evidence::at(now_ms());
    if let Some(audit) = audit {
        evidence.add_audit(audit).map_err(Refusal::usage)?;
    }
    if let Some(sent) = sent {
        evidence.add_sent(sent).map_err(Refusal::usage)?;
    }
    evidence
        .add_retained(state)
        .map_err(|_| Refusal::denied("the retained bundle store is invalid or unreadable"))?;
    let answer = evidence.recommend(&kb);
    Ok(Reply {
        text: answer.render(),
        data: json!(answer),
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Millionths of a US dollar as dollars with six decimals.
fn usd(micro: u64) -> String {
    format!("{}.{:06}", micro / 1_000_000, micro % 1_000_000)
}

fn status(state: &Path, config: &Config) -> Result<Reply, Refusal> {
    let enabled = config.provider.enabled;
    let mode = if enabled { "enabled" } else { "off" };
    let endpoint = config.destination()?;
    let model = &config.provider.model;
    let (kind, remote) = match config.provider.kind {
        Kind::ChatCompletions => ("chat-completions", false),
        Kind::AnthropicMessages => ("anthropic-messages", true),
    };
    let key_set = api_key_is_set();
    let key_line = match (remote, key_set) {
        (false, _) => String::new(),
        (true, true) => format!("API key: set in {API_KEY_VAR}\n"),
        (true, false) => format!("API key: not set (start the daemon with {API_KEY_VAR} set)\n"),
    };
    let monthly = config.budget.monthly_micro_usd;
    let usage = Budget::open(state, config.budget.clone())?.usage(now_ms())?;
    let stats = Stats::load(state);
    let bundles = BundleStore::open(state)?.list()?.len();
    let store = ExplanationStore::open(state)?;
    let explanations = store.verify()?;
    let (daily_calls, daily_tokens) = (config.budget.daily_calls, config.budget.daily_tokens);
    let config_path = state.join("config.toml");
    let mut stats_json = json!(stats);
    stats_json["wrong"] = json!(store.marked_wrong()?.len());
    Ok(Reply {
        text: format!(
            "Provider: {mode}\nKind: {kind}\nEndpoint: {endpoint}\nModel: {model}\n{key_line}\
             Budget ({} UTC): {} / {daily_calls} calls, {} / {daily_tokens} tokens\n\
             Spend on remote calls ({} UTC): {} / {} USD\n\
             Counters: {stats_json}\nBundles: {bundles}\nExplanations: {explanations}\n\n\
             To enable the model, edit {}:\n\
             [provider]\nenabled = true\nendpoint = \"{DEFAULT_ENDPOINT}\"\n",
            usage.day,
            usage.calls,
            usage.tokens,
            usage.month,
            usd(usage.micro_usd),
            usd(monthly),
            plain(&config_path.to_string_lossy()),
        ),
        data: json!({
            "provider": {"enabled": enabled, "kind": kind, "endpoint": endpoint, "model": model,
                         "key_set": key_set},
            "budget": {"day": usage.day, "calls": usage.calls, "tokens": usage.tokens,
                       "daily_calls": daily_calls, "daily_tokens": daily_tokens,
                       "month": usage.month, "micro_usd": usage.micro_usd,
                       "monthly_micro_usd": monthly},
            "stats": stats_json, "bundles": bundles, "explanations": explanations,
        }),
    })
}

#[derive(Deserialize)]
pub(crate) struct SentinelItem {
    #[serde(flatten)]
    pub(crate) item: Item,
    pub(crate) feedback: Option<Feedback>,
}

impl SentinelItem {
    fn add(&self, builder: &mut Builder) {
        builder.item(RawItem::from_sentinel(&self.item, None));
        if let Some(feedback) = self.feedback {
            builder.verdict(&self.item.id, feedback, self.item.last_seen);
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ItemInput {
    Relayed {
        result: ItemSet,
        machine: Option<Machine>,
    },
    Direct(ItemSet),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ItemSet {
    List(Vec<SentinelItem>),
    WithMachine {
        items: Vec<SentinelItem>,
        machine: Option<Machine>,
    },
}

fn sentinel_items(input: &str) -> Result<(Vec<SentinelItem>, Option<Machine>), Refusal> {
    let (set, outer_machine) = match parse(input, "expected a JSON list of sentinel items")? {
        ItemInput::Relayed { result, machine } => (result, machine),
        ItemInput::Direct(set) => (set, None),
    };
    Ok(match set {
        ItemSet::List(items) => (items, outer_machine),
        ItemSet::WithMachine { items, machine } => (items, machine.or(outer_machine)),
    })
}

fn parse<T: DeserializeOwned>(input: &str, message: &str) -> Result<T, Refusal> {
    serde_json::from_str(input).map_err(|_| Refusal::usage(message))
}

fn bundle_build(
    state: &Path,
    items: &str,
    machine: Option<&str>,
    dry_run: bool,
) -> Result<Reply, Refusal> {
    if items.len() + machine.map_or(0, str::len) > MAX_BUILD_ARGS {
        return Err(Refusal::usage(
            "bundle build accepts at most 100 KiB of JSON",
        ));
    }
    let items: Vec<SentinelItem> = parse(items, "expected a JSON list of sentinel items")?;
    let mut builder = Builder::new();
    if let Some(machine) = machine {
        builder.machine(parse::<Machine>(
            machine,
            "expected a machine readings JSON object",
        )?);
    }
    for entry in &items {
        entry.add(&mut builder);
    }
    save_bundle(
        state,
        &builder.build(now_ms()),
        dry_run,
        sentinel_ids(&items),
    )
}

fn require_human(actor_class: &str) -> Result<(), Refusal> {
    if actor_class != "human" {
        return Err(Refusal::denied(
            "only a human actor may request an explanation",
        ));
    }
    Ok(())
}

fn require_item_id(id: &str) -> Result<(), Refusal> {
    if !is_sentinel_item_id(id) {
        return Err(Refusal::usage("expected a sentinel item id"));
    }
    Ok(())
}

fn check_args(bytes: usize) -> Result<(), Refusal> {
    if bytes > MAX_ARGS {
        return Err(Refusal::usage("the arguments exceed 200 KiB"));
    }
    Ok(())
}

fn item_bundle(id: &str, input: &str, now: u64) -> Result<Bundle, Refusal> {
    check_args(id.len() + input.len())?;
    let (items, _) = sentinel_items(input)?;
    let selected = items
        .into_iter()
        .find(|entry| entry.item.id == id && entry.item.key.id() == id)
        .ok_or_else(|| Refusal::denied("no such item in the items you passed"))?;
    let mut builder = Builder::new();
    selected.add(&mut builder);
    Ok(builder.build(now))
}

fn prepare_daily(
    state: &Path,
    config: Config,
    args: &[&str],
    actor_class: &str,
    dry_run: bool,
    now: u64,
) -> Result<Invocation, Refusal> {
    check_args(args.iter().map(|arg| arg.len()).sum())?;
    let mut items = None;
    let mut sent = None;
    let mut since = None;
    let (flags, remainder) = args.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(Refusal::usage(HELP.trim_end()));
    }
    for &[name, value] in flags {
        let target = match name {
            "--items" => &mut items,
            "--sent" => &mut sent,
            "--since" => &mut since,
            _ => return Err(Refusal::usage(HELP.trim_end())),
        };
        if target.replace(value).is_some() {
            return Err(Refusal::usage("daily options may only be given once"));
        }
    }
    let items = items.ok_or_else(|| Refusal::usage("daily needs --items ITEMS_JSON"))?;
    let since = daily::hours(since.unwrap_or("24h"))
        .ok_or_else(|| Refusal::usage("--since needs a duration from 1h to 30d"))?;
    let (items, machine) = sentinel_items(items)?;
    let sent = match sent {
        None => Vec::new(),
        Some(input) => sent_records(input)
            .map_err(|_| Refusal::usage("expected a JSON list of sent sentinel records"))?,
    };
    let digest = Digest::new(&items, &sent, machine.clone(), now, since);
    let reply = Reply {
        text: digest.render(),
        data: json!(digest),
    };
    if !config.provider.enabled || dry_run {
        return Ok(Invocation::Answer(reply));
    }
    require_human(actor_class)?;
    let mut builder = Builder::new();
    if let Some(machine) = machine {
        builder.machine(machine);
    }
    let open: Vec<_> = items
        .into_iter()
        .filter(|entry| entry.feedback.is_none())
        .collect();
    for entry in &open {
        entry.add(&mut builder);
    }
    let pending = PendingRun {
        state: state.into(),
        config,
        bundle: builder.build(now),
        sentinel_ids: sentinel_ids(&open),
    };
    match pending.store() {
        Ok(run) => Ok(Invocation::Daily(DailyRun { reply, run })),
        Err(error) => Ok(Invocation::Answer(without_suggestion(
            reply,
            "unavailable",
            &error.message,
        ))),
    }
}

pub struct DailyRun {
    reply: Reply,
    run: Run,
}

impl DailyRun {
    pub async fn execute(mut self) -> Reply {
        let result = match self.run.foreground_outcome().await {
            Ok(Outcome::Stored(record)) => Ok(record),
            Ok(Outcome::Skipped(SkipReason::AlreadyExplained, Some(id))) => {
                explanation_record(&self.run.state, &id)
                    .map_err(|error| ("unavailable", error.message))
            }
            Ok(Outcome::Skipped(reason, _)) => {
                let message = match reason {
                    SkipReason::Disabled => "explanations are off".into(),
                    SkipReason::EmptyBundle => "the evidence bundle has no items".into(),
                    SkipReason::AlreadyExplained => {
                        "the stored explanation id is unavailable".into()
                    }
                    SkipReason::Denied(error) => error.to_string(),
                };
                Err((reason.label(), message))
            }
            Ok(Outcome::Rejected(error)) => Err((error.code(), error.to_string())),
            Ok(Outcome::Failed(error)) => Err(("failed", error.to_string())),
            Err(error) => Err(("unavailable", error.message)),
        };
        match result {
            Ok(record) => {
                self.reply.text.push('\n');
                self.reply.text.push_str(&format_explanation(&record));
                self.reply.data["model_suggestion"] = json!({
                    "label": LABEL, "explanation_id": record.explanation_id,
                    "bundle_id": record.bundle_id, "answer": record.answer,
                });
                self.reply
            }
            Err((reason, message)) => without_suggestion(self.reply, reason, &message),
        }
    }
}

fn without_suggestion(mut reply: Reply, reason: &str, message: &str) -> Reply {
    writeln!(reply.text, "\nModel suggestion unavailable: {message}.").expect("write to string");
    reply.data["model_skip"] = json!({"reason": reason, "message": message});
    reply
}

fn sentinel_ids(items: &[SentinelItem]) -> Vec<String> {
    items
        .iter()
        .filter(|entry| entry.item.id == entry.item.key.id())
        .map(|entry| entry.item.id.clone())
        .collect()
}

fn bundle_add(state: &Path, input: &str, dry_run: bool) -> Result<Reply, Refusal> {
    if input.len() > MAX_BUILD_ARGS {
        return Err(Refusal::usage("bundle add accepts at most 100 KiB of JSON"));
    }
    let bundle = parse(input, "expected evidence bundle JSON")?;
    save_bundle(state, &bundle, dry_run, Vec::new())
}

fn save_bundle(
    state: &Path,
    bundle: &Bundle,
    dry_run: bool,
    sentinel_ids: Vec<String>,
) -> Result<Reply, Refusal> {
    if dry_run {
        bundle.validate()?;
    } else {
        BundleStore::open(state)?.write_with_sentinel_ids(bundle, &sentinel_ids)?;
    }
    let action = if dry_run { "Would store" } else { "Stored" };
    let id = &bundle.bundle_id;
    Ok(Reply {
        text: format!("{action} evidence bundle {id}.\n"),
        data: json!({"bundle_id": id, "dry_run": dry_run}),
    })
}

fn require_bundle_id(id: &str) -> Result<(), Refusal> {
    if !is_bundle_id(id) {
        return Err(Refusal::usage("expected a bundle id"));
    }
    Ok(())
}

fn require_explanation_id(id: &str) -> Result<(), Refusal> {
    if !is_explanation_id(id) {
        return Err(Refusal::usage("expected an explanation id"));
    }
    Ok(())
}

fn page<'a, T>(
    entries: &'a [T],
    after: Option<&str>,
    id: impl Fn(&T) -> &str,
) -> Result<(&'a [T], Option<&'a str>), Refusal> {
    let start = match after {
        Some(after) => entries
            .iter()
            .position(|entry| id(entry) == after)
            .map(|index| index + 1)
            .ok_or_else(|| Refusal::denied("the cursor id is not in this list"))?,
        None => 0,
    };
    let end = (start + PAGE_SIZE).min(entries.len());
    let next = (end < entries.len()).then(|| id(&entries[end - 1]));
    Ok((&entries[start..end], next))
}

fn next_page(text: &mut String, next: Option<&str>) {
    if let Some(next) = next {
        writeln!(text, "More entries available with --after {next}.").expect("write to string");
    }
}

fn bundles(state: &Path, after: Option<&str>) -> Result<Reply, Refusal> {
    if let Some(id) = after {
        require_bundle_id(id)?;
    }
    let entries = BundleStore::open(state)?.list()?;
    let (page, next) = page(&entries, after, String::as_str)?;
    let mut text = String::new();
    for id in page {
        writeln!(text, "{id}").expect("write to string");
    }
    if page.is_empty() {
        text.push_str("No evidence bundles.\n");
    }
    next_page(&mut text, next);
    Ok(Reply {
        text,
        data: json!({"bundles": page, "next_after": next}),
    })
}

fn preview(state: &Path, config: &Config, id: &str) -> Result<Reply, Refusal> {
    if !config.provider.enabled {
        return Err(Refusal::denied("explanations are off"));
    }
    let bundle = BundleStore::open(state)?.read(id)?;
    preview_bundle(state, config, &bundle)
}

fn preview_bundle(state: &Path, config: &Config, bundle: &Bundle) -> Result<Reply, Refusal> {
    if !config.provider.enabled {
        return Err(Refusal::denied("explanations are off"));
    }
    let id = &bundle.bundle_id;
    let endpoint = config.destination()?;
    let already_explained = ExplanationStore::open(state)?.find(id)?.is_some();
    let bytes = if bundle.items.is_empty() || already_explained {
        0
    } else {
        let request = build_request(bundle, config.provider.max_output_tokens, config.timeout());
        let body = match config.provider.kind {
            Kind::ChatCompletions => ChatClient::request_body(&config.provider.model, &request),
            Kind::AnthropicMessages => AnthropicClient::request_body(
                &config.provider.model,
                config.provider.effort,
                &request,
            ),
        };
        body.to_string().len()
    };
    Ok(Reply {
        text: format!("Would send {bytes} request body bytes to {endpoint}.\n"),
        data: json!({"bundle_id": id, "bytes": bytes, "endpoint": endpoint, "dry_run": true}),
    })
}

pub struct PendingRun {
    state: PathBuf,
    config: Config,
    bundle: Bundle,
    sentinel_ids: Vec<String>,
}

impl PendingRun {
    pub(crate) fn store(self) -> Result<Run, Refusal> {
        let id = BundleStore::open(&self.state)?
            .write_for_explanation(&self.bundle, &self.sentinel_ids)?;
        Ok(Run {
            state: self.state,
            config: self.config,
            id,
        })
    }
}

pub struct Run {
    pub(crate) state: PathBuf,
    pub(crate) config: Config,
    pub(crate) id: String,
}

static ACTIVE_BUNDLES: LazyLock<StdMutex<HashSet<String>>> =
    LazyLock::new(|| StdMutex::new(HashSet::new()));

struct InFlight<'a>(&'a str);

impl<'a> InFlight<'a> {
    fn enter(bundle: &'a str) -> Result<Self, Refusal> {
        if !ACTIVE_BUNDLES
            .lock()
            .expect("active bundle lock")
            .insert(bundle.into())
        {
            return Err(Refusal::denied("an explanation is already in progress"));
        }
        Ok(Self(bundle))
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        ACTIVE_BUNDLES
            .lock()
            .expect("active bundle lock")
            .remove(self.0);
    }
}

impl Run {
    pub async fn execute(self) -> Result<Reply, Refusal> {
        self.reply(self.foreground_outcome().await?)
    }

    async fn foreground_outcome(&self) -> Result<Outcome, Refusal> {
        // Keep two concurrent requests from both spending on the same bundle.
        static ACTIVE_RUN: Mutex<()> = Mutex::const_new(());
        let _guard = ACTIVE_RUN
            .try_lock()
            .map_err(|_| Refusal::denied("an explanation is already in progress"))?;
        self.outcome().await
    }

    pub(crate) async fn outcome(&self) -> Result<Outcome, Refusal> {
        let _guard = InFlight::enter(&self.id)?;
        let bundles = BundleStore::open(&self.state)?;
        let store = ExplanationStore::open(&self.state)?;
        let config = &self.config;
        let now = now_ms();
        Ok(if config.provider.enabled {
            match config.provider.kind {
                Kind::ChatCompletions => {
                    let client = ChatClient::new(
                        &config.endpoint()?,
                        &config.provider.model,
                        config.timeout(),
                    )
                    .map_err(Refusal::denied)?;
                    explain(config, &client, &bundles, &store, now, &self.id).await
                }
                Kind::AnthropicMessages => {
                    let client = AnthropicClient::new(
                        &config.remote_endpoint()?,
                        &config.provider.model,
                        config.provider.effort,
                        config.timeout(),
                    )
                    .map_err(Refusal::denied)?;
                    explain(config, &client, &bundles, &store, now, &self.id).await
                }
            }
        } else {
            explain(
                config,
                &ScriptedProvider::new(),
                &bundles,
                &store,
                now,
                &self.id,
            )
            .await
        })
    }

    fn reply(&self, outcome: Outcome) -> Result<Reply, Refusal> {
        match outcome {
            Outcome::Stored(record) => Ok(explanation_reply(&record)),
            Outcome::Skipped(SkipReason::AlreadyExplained, Some(id)) => show(&self.state, &id),
            Outcome::Skipped(SkipReason::EmptyBundle, _) => Ok(Reply {
                text: "The evidence bundle has no items.\n".into(),
                data: json!({"bundle_id": self.id, "skipped": "empty_bundle"}),
            }),
            Outcome::Skipped(SkipReason::Disabled, _) => {
                Err(Refusal::denied("explanations are off"))
            }
            Outcome::Skipped(SkipReason::Denied(denied), _) => Err(Refusal::denied(denied)),
            Outcome::Skipped(SkipReason::AlreadyExplained, None) => {
                Err(Refusal::denied("the stored explanation id is unavailable"))
            }
            Outcome::Rejected(rejection) => Err(Refusal::denied(rejection)),
            Outcome::Failed(error) => Err(Refusal::denied(error)),
        }
    }
}

fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn format_explanation(record: &Explanation) -> String {
    let answer = &record.answer;
    let severity = match answer.severity {
        Severity::Warning => "warning",
        Severity::Critical => "critical",
    };
    format!(
        "{LABEL}\nSeverity: {severity}\nConfidence: {}\nSummary: {}\nNext check: {}\n\
         Evidence ids: {}\nExplanation: {}\n",
        answer.confidence,
        plain(&answer.summary),
        plain(&answer.suggested_next_check),
        plain(&answer.evidence_ids.join(", ")),
        record.explanation_id,
    )
}

fn explanation_reply(record: &Explanation) -> Reply {
    Reply {
        text: format_explanation(record),
        data: json!(record),
    }
}

fn explanation_record(state: &Path, id: &str) -> Result<Explanation, Refusal> {
    require_explanation_id(id)?;
    ExplanationStore::open(state)?
        .list()?
        .into_iter()
        .find(|record| record.explanation_id == id)
        .ok_or_else(|| Refusal::denied("the explanation id is not in the journal"))
}

fn show(state: &Path, id: &str) -> Result<Reply, Refusal> {
    reply_with_feedback(state, &explanation_record(state, id)?)
}

fn reply_with_feedback(state: &Path, record: &Explanation) -> Result<Reply, Refusal> {
    let mut reply = explanation_reply(record);
    if ExplanationStore::open(state)?
        .marked_wrong()?
        .contains(&record.explanation_id)
    {
        reply
            .text
            .insert_str(LABEL.len() + 1, "marked wrong by a person\n");
        reply.data["marked_wrong"] = json!(true);
    }
    Ok(reply)
}

fn wrong(state: &Path, id: &str, dry_run: bool, now: u64) -> Result<Reply, Refusal> {
    let record = explanation_record(state, id)?;
    let bundles = BundleStore::open(state)?;
    let item_ids = bundles.sentinel_ids(&record.bundle_id, 5)?;
    let store = ExplanationStore::open(state)?;
    let already_marked = if dry_run {
        store.marked_wrong()?.contains(id)
    } else {
        !store.mark_wrong(id, now)?
    };
    let mut text = match (already_marked, dry_run) {
        (true, _) => format!("{id} is already marked wrong.\n"),
        (false, true) => format!("Would mark {id} wrong.\n"),
        (false, false) => format!("Marked {id} wrong.\n"),
    };
    let commands: Vec<_> = item_ids
        .into_iter()
        .map(|id| format!("oxidepm sentinel wrong {}", shell_arg(&id)))
        .collect();
    if commands.is_empty() {
        text.push_str("Sentinel item ids are unavailable for this bundle.\n");
    } else {
        text.push_str("Sentinel commands for these items\n");
        for command in &commands {
            writeln!(text, "{command}").expect("write to string");
        }
    }
    Ok(Reply {
        text,
        data: json!({
            "explanation_id": id, "already_marked": already_marked, "dry_run": dry_run,
            "sentinel_commands": commands,
        }),
    })
}

fn shell_arg(id: &str) -> String {
    if id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:/".contains(&byte))
    {
        id.into()
    } else {
        format!("'{}'", id.replace('\'', "'\\''"))
    }
}

fn for_item(state: &Path, id: &str) -> Result<Reply, Refusal> {
    require_item_id(id)?;
    let token = bundle_token(id);
    let bundles = BundleStore::open(state)?;
    let recent: HashSet<_> = bundles
        .list()?
        .into_iter()
        .rev()
        .take(LOOKUP_LIMIT)
        .collect();
    let mut entries = ExplanationStore::open(state)?.list()?;
    entries.sort_by_key(|record| record.created);
    for record in entries
        .iter()
        .rev()
        .filter(|record| recent.contains(&record.bundle_id))
    {
        if let Some(bundle) = bundles.read_if_kept(&record.bundle_id)? {
            if bundle.items.iter().any(|item| item.id == token) {
                let mut reply = reply_with_feedback(state, record)?;
                reply.data["found"] = json!(true);
                return Ok(reply);
            }
        }
    }
    Ok(Reply {
        text: format!("{LABEL}\nNo stored explanation for this item.\n"),
        data: json!({"found": false}),
    })
}

fn list(state: &Path, after: Option<&str>) -> Result<Reply, Refusal> {
    if let Some(id) = after {
        require_explanation_id(id)?;
    }
    let entries = ExplanationStore::open(state)?.list()?;
    let (page, next) = page(&entries, after, |record| &record.explanation_id)?;
    let bundles = BundleStore::open(state)?;
    let mut text = String::new();
    for record in page {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format_explanation(record));
        if let Some(bundle) = bundles.read_if_kept(&record.bundle_id)? {
            let ids = bundle
                .items
                .iter()
                .take(3)
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>();
            let rest = bundle.items.len().saturating_sub(ids.len());
            write!(text, "Items: {}", ids.join(", ")).expect("write to string");
            if rest > 0 {
                write!(text, " +{rest}").expect("write to string");
            }
            text.push('\n');
        } else {
            text.push_str("Items: bundle no longer retained\n");
        }
    }
    if page.is_empty() {
        text = format!("{LABEL}\nNo explanations.\n");
    }
    next_page(&mut text, next);
    Ok(Reply {
        text,
        data: json!({"explanations": page, "next_after": next}),
    })
}

fn verify(state: &Path) -> Result<Reply, Refusal> {
    let store = ExplanationStore::open(state)?;
    let explanations = store.verify()?;
    store.marked_wrong()?;
    let bundles = BundleStore::open(state)?.verify()?;
    Ok(Reply {
        text: format!("Verified {explanations} explanations and {bundles} evidence bundles.\n"),
        data: json!({"verified": true, "bundles": bundles, "explanations": explanations}),
    })
}

#[cfg(test)]
mod tests {
    use oxidepm_adapter_explainer::{Answer, Recipient, Tokens};

    use super::*;

    #[test]
    fn advice_requires_a_human_actor_even_to_list_rules() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        for class in ["ai", "adapter", ""] {
            for args in [vec![], vec!["list-kb".to_owned()]] {
                assert!(matches!(prepare_advice(&state, &args, class),
                    Err(Refusal { code: 1, message }) if message == "only a human actor may request adapter advice"));
            }
        }
        assert!(!state.exists());
    }

    #[test]
    fn only_humans_can_run_or_preview_explanations() {
        let argv = ["run".into(), "b-0123456789abcdef".into()];
        for class in ["ai", "adapter", "", "Human"] {
            for dry_run in [false, true] {
                let result = prepare(
                    Path::new("unused"),
                    Config::default(),
                    &argv,
                    class,
                    dry_run,
                );
                assert!(matches!(result, Err(Refusal { code: 1, message }) if
                    message == "only a human actor may request an explanation"));
            }
        }
    }

    #[test]
    fn the_terminal_removes_control_characters_from_model_fields() {
        let record = Explanation {
            explanation_id: "e-0123456789abcdef".into(),
            bundle_id: "b-0123456789abcdef".into(),
            created: 0,
            answer: Answer {
                severity: Severity::Warning,
                summary: "Low\u{1b} disk\r space".into(),
                evidence_ids: vec!["disk:\u{7f}1".into()],
                confidence: 0.75,
                suggested_next_check: "Check\t disk usage.".into(),
                recipient: Recipient::Operator,
            },
            label: oxidepm_adapter_explainer::LABEL.into(),
            tokens: Tokens::default(),
        };
        let text = format_explanation(&record);
        assert!(text.starts_with(LABEL));
        assert!(text.contains("Summary: Low disk space\n"));
        assert!(text.contains("Next check: Check disk usage.\n"));
        assert!(text.contains("Evidence ids: disk:1\n"));
    }

    #[test]
    fn daily_is_byte_stable_with_an_injected_clock_and_filters_the_window() {
        let args = [
            "daily",
            "--items",
            include_str!("../tests/fixtures/daily-items.json"),
            "--sent",
            include_str!("../tests/fixtures/daily-sent.json"),
            "--since",
            "24h",
        ]
        .map(str::to_owned);
        let clock = 200_000_000;
        let run = || match prepare_at(
            Path::new("unused"),
            Config::default(),
            &args,
            "human",
            false,
            clock,
        ) {
            Ok(Invocation::Answer(reply)) => reply,
            Err(error) => panic!("{}", error.message),
            _ => panic!("expected an immediate digest"),
        };
        let first = run();
        let second = run();
        let expected = include_str!("../tests/fixtures/daily-expected.json");
        let expected = serde_json::from_str::<Value>(expected).unwrap();
        assert_eq!(first.data, expected);
        assert_eq!(
            first.text,
            include_str!("../tests/fixtures/daily-expected.txt")
        );
        assert_eq!(
            serde_json::to_vec(&first.data).unwrap(),
            serde_json::to_vec(&second.data).unwrap()
        );
        assert_eq!(first.text.as_bytes(), second.text.as_bytes());
    }

    #[test]
    fn three_hundred_kib_of_arguments_are_refused() {
        let huge = " ".repeat(300 * 1024);
        for args in [
            &["item", "disk:1", "--items", &huge][..],
            &["daily", "--items", &huge][..],
        ] {
            let argv: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let result = prepare(
                Path::new("unused"),
                Config::default(),
                &argv,
                "human",
                false,
            );
            assert!(
                matches!(result, Err(Refusal { code: 2, message }) if message.contains("200 KiB"))
            );
        }
    }

    #[test]
    fn bundle_build_and_add_require_human_and_cap_add_size() {
        let dir = tempfile::tempdir().unwrap();
        let build_args = ["bundle", "build", "--items", "[]"].map(str::to_owned);
        let add_args = ["bundle", "add", "{}"].map(str::to_owned);
        for class in ["ai", "system", "adapter", ""] {
            for dry_run in [false, true] {
                for argv in [&build_args[..], &add_args[..]] {
                    let result = prepare(dir.path(), Config::default(), argv, class, dry_run);
                    assert!(
                        matches!(result, Err(Refusal { code: 1, message }) if message == "only a human actor may request an explanation"),
                        "class={class} dry_run={dry_run} argv={argv:?}"
                    );
                }
            }
        }
        let huge = " ".repeat(MAX_BUILD_ARGS + 1);
        let argv = ["bundle".into(), "add".into(), huge];
        let result = prepare(dir.path(), Config::default(), &argv, "human", false);
        assert!(matches!(result, Err(Refusal { code: 2, message }) if message.contains("100 KiB")));
    }

    #[test]
    fn disabled_item_refuses_without_storing_a_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let items = json!([{
            "id": "disk:1", "kind": "disk", "subject": 1, "value": 9,
            "first_seen": 1000, "last_seen": 2000, "label": "worker",
            "severity": "warning", "evidence_ids": ["disk:1"]
        }])
        .to_string();
        for extra in [&[][..], &["--async"][..]] {
            let mut argv = vec![
                "item".into(),
                "disk:1".into(),
                "--items".into(),
                items.clone(),
            ];
            argv.extend(extra.iter().map(|s| (*s).to_owned()));
            let result = prepare(dir.path(), Config::default(), &argv, "human", false);
            assert!(
                matches!(result, Err(Refusal { code: 1, message }) if message == "explanations are off"),
                "extra={extra:?}"
            );
        }
        assert!(BundleStore::open(dir.path())
            .unwrap()
            .list()
            .unwrap()
            .is_empty());
    }
}
