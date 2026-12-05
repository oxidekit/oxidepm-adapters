use std::io;
use std::path::Path;

use oxidepm_adapter_proto::messages::OutputStream;
use oxidepm_adapter_proto::Limits;
use oxidepm_adapter_runs_kit::plan::Plan;
use serde::Serialize;
use serde_json::{json, Value};

use super::site::Site;
use super::spec::{problem, Live, Spec};
use crate::legacy::service::Emit;
use crate::legacy::shell::shell_quote;
use crate::legacy::ssh::Step;

pub(super) const BODY_LIMIT: usize = 1024 * 1024;
const SSH_TRANSPORT: &str =
    "ssh -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=yes -a";
const ROLLBACK_NOTE: &str =
    "On a failed live check the previous folder is swapped back once when one was present.";

pub(super) struct Prepared<'a> {
    pub plan: Plan,
    pub digest: String,
    pub commands: Commands,
    pub live: Vec<LivePlan<'a>>,
}

impl<'a> Prepared<'a> {
    pub fn new(spec: &'a Spec, site: &Site, tree: &str) -> io::Result<Self> {
        let live = spec.live.iter().map(LivePlan::new).collect::<Vec<_>>();
        let commands = Commands::new(spec, site)?;
        let plan = Plan::new(
            "runs.docs-publish",
            format!("Publish {} to {}:{}", spec.name, spec.host, spec.remote_dir),
            json!({
                "name": spec.name,
                "host": spec.host,
                "remote_dir": spec.remote_dir,
                "remote_base": spec.remote_base,
                "site": site,
                "gates": spec.gates,
                "tree_hash": tree,
                "commands": commands,
                "live": live,
                "live_wait_secs": spec.live_wait_secs,
                "rollback": ROLLBACK_NOTE,
            }),
        )?;
        let limit = Limits::PROTOCOL_1;
        if plan.fields.to_string().len() > limit.max_line / 2
            || live
                .iter()
                .any(|check| json!(check).to_string().len() > limit.invoke_output_frame)
        {
            return Err(problem(
                "plan",
                "the commands or live checks are too long to report",
            ));
        }
        let digest = plan.digest();
        Ok(Self {
            plan,
            digest,
            commands,
            live,
        })
    }

    pub fn fields(&self, dry_run: bool) -> Value {
        let mut fields = self.plan.fields.clone();
        fields["dry_run"] = json!(dry_run);
        fields["plan_digest"] = json!(self.digest);
        fields
    }

    pub fn print(&self, emit: &mut Emit<'_>) {
        let fields = &self.plan.fields;
        emit(OutputStream::Stdout, &self.plan.subject);
        emit(
            OutputStream::Stdout,
            &format!("Source tree: {}", fields["tree_hash"]),
        );
        emit(OutputStream::Stdout, &format!("Site: {}", fields["site"]));
        let commands = fields["commands"].as_object().expect("planned commands");
        for key in [
            "preflight",
            "transfer",
            "clear_previous",
            "keep_previous",
            "activate",
        ] {
            print(emit, key, &commands[key]);
        }
        print(emit, "Live wait (seconds)", &fields["live_wait_secs"]);
        for check in fields["live"].as_array().expect("planned live checks") {
            emit(OutputStream::Stdout, &check.to_string());
        }
        emit(OutputStream::Stdout, ROLLBACK_NOTE);
        for key in ["quarantine", "restore"] {
            print(emit, key, &commands[key]);
        }
        emit(
            OutputStream::Stdout,
            &format!("Plan digest: {}", self.digest),
        );
    }
}

fn print(emit: &mut Emit<'_>, key: &str, value: &Value) {
    emit(OutputStream::Stdout, &format!("{key}: {value}"));
}

#[derive(Serialize)]
pub(super) struct Command {
    pub program: &'static str,
    pub args: Vec<String>,
}

impl Command {
    fn ssh(host: &str, script: String) -> Self {
        Self {
            program: "ssh",
            args: Step::strict("publish", host, script).argv,
        }
    }
}

#[derive(Serialize)]
pub(super) struct Commands {
    pub preflight: Command,
    pub transfer: Command,
    pub clear_previous: Command,
    pub keep_previous: Command,
    pub activate: Command,
    pub quarantine: Command,
    pub restore: Command,
}

impl Commands {
    pub fn new(spec: &Spec, site: &Site) -> io::Result<Self> {
        let host = &spec.host;
        let dir = shell_quote(&spec.remote_dir);
        let next = shell_quote(&format!("{}.next", spec.remote_dir));
        let prev = shell_quote(&format!("{}.prev", spec.remote_dir));
        let bad = shell_quote(&format!("{}.bad", spec.remote_dir));
        let parent = Path::new(&spec.remote_dir)
            .parent()
            .and_then(Path::to_str)
            .expect("normalised remote path with a parent");
        let parent = shell_quote(parent);
        let source = site
            .path
            .to_str()
            .ok_or_else(|| problem("site_dir", "path is not UTF-8"))?;
        let source = format!("{}/", source.trim_end_matches('/'));
        let destination = format!("{}:{}.next/", spec.rsync_host()?, spec.remote_dir);
        Ok(Self {
            preflight: Command::ssh(
                host,
                format!(
                    "test \"$(cd -P {parent} && pwd -P)\" = {parent} && {} && {} && {} && {}",
                    absent_or_directory(&dir),
                    absent_or_directory(&next),
                    absent_or_directory(&prev),
                    absent(&bad),
                ),
            ),
            transfer: Command {
                program: "rsync",
                args: [
                    "-a",
                    "--delete",
                    "--no-owner",
                    "--no-group",
                    "--checksum",
                    "--protect-args",
                    "-e",
                    SSH_TRANSPORT,
                    "--",
                    &source,
                    &destination,
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            },
            clear_previous: Command::ssh(
                host,
                format!(
                    "if {}; then rm -rf -- {prev}; else {}; fi",
                    directory(&prev),
                    absent(&prev)
                ),
            ),
            keep_previous: Command::ssh(
                host,
                format!(
                    "if {}; then {} && mv -- {dir} {prev} && printf '%s\\n' kept; else {}; fi",
                    directory(&dir),
                    absent(&prev),
                    absent(&dir),
                ),
            ),
            activate: Command::ssh(host, move_directory(&next, &dir)),
            quarantine: Command::ssh(host, move_directory(&dir, &bad)),
            restore: Command::ssh(host, move_directory(&prev, &dir)),
        })
    }
}

fn absent(path: &str) -> String {
    format!("test ! -e {path} && test ! -L {path}")
}

fn directory(path: &str) -> String {
    format!("test -d {path} && ! test -L {path}")
}

fn absent_or_directory(path: &str) -> String {
    format!("( {} || {} )", absent(path), directory(path))
}

fn move_directory(from: &str, to: &str) -> String {
    format!("{} && {} && mv -- {from} {to}", directory(from), absent(to))
}

#[derive(Serialize)]
pub(super) struct LivePlan<'a> {
    pub url: &'a str,
    pub expect: &'a str,
    pub status: u16,
    pub curl: Command,
    pub curl_prefix: Command,
}

impl<'a> LivePlan<'a> {
    fn new(check: &'a Live) -> Self {
        Self {
            url: &check.url,
            expect: &check.expect,
            status: check.status,
            curl: curl(&check.url, false),
            curl_prefix: curl(&check.url, true),
        }
    }
}

fn curl(url: &str, prefix: bool) -> Command {
    let limit = BODY_LIMIT.to_string();
    let mut args = vec![
        "--disable",
        "--globoff",
        "--fail-with-body",
        "--silent",
        "--show-error",
        "--max-time",
        "15",
        "--max-filesize",
        &limit,
        "--proto",
        "=http,https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "0",
        "-w",
        "%{http_code}",
    ];
    if prefix {
        args.extend(["--ignore-content-length", "--header", "Connection: close"]);
    }
    args.extend(["--", url]);
    Command {
        program: "curl",
        args: args.into_iter().map(str::to_owned).collect(),
    }
}
