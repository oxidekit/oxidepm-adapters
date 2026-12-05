use std::io;

use oxidepm_adapter_proto::{messages::OutputStream, Limits};
use oxidepm_adapter_runs_kit::plan::Plan;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::process::LOG_BYTES;
use super::spec::{Package, Spec};
use crate::legacy::{service::Emit, shell::shell_quote, ssh::Step};
use crate::remote::invalid;

const SSH_TRANSPORT: &str =
    "ssh -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=yes -a";
pub(super) const PROOF: &str = "integration-tested (fake device)";

pub(super) struct Commands {
    pub dry_run: Vec<String>,
    pub transfer: Vec<String>,
    pub guard: Step,
    pub stop: Option<Step>,
    pub chown: Option<Step>,
    pub launch: Step,
    pub display: Step,
    pub restart: Option<Step>,
}

impl Commands {
    pub fn new(spec: &Spec, package: &Package, dest: &str) -> Self {
        let source = format!(
            "{}/",
            package.path.display().to_string().trim_end_matches('/')
        );
        let target = format!("{}:{dest}/", spec.host);
        let mut transfer = strings(&[
            "-rtp",
            "--checksum",
            "--protect-args",
            "--delete",
            "-e",
            SSH_TRANSPORT,
        ]);
        transfer.extend(
            spec.exclude
                .iter()
                .map(|pattern| format!("--exclude={pattern}")),
        );
        transfer.extend(strings(&["--", &source, &target]));
        let mut dry_run = strings(&["--dry-run", "--itemize-changes", "--out-format=%i %n"]);
        dry_run.extend(transfer.iter().cloned());

        let ssh = |name, command| Step::strict(name, &spec.host, command);
        let qdest = shell_quote(dest);
        let launch = format!(
            "before=$(dmesg && printf .) || exit 1\n\
             lines=$(printf '%s' \"${{before%.}}\" | wc -l) || exit 1\n\
             unset before\n\
             sleep {} & timer=$!\n\
             printf 'capture_started\\n'\n\
             launcher_status=0\n\
             {} {qdest} </dev/null >/dev/null 2>&1 || launcher_status=$?\n\
             printf 'launcher:%s\\n' \"$launcher_status\"\n\
             wait \"$timer\" || exit 1\n\
             printf 'waited\\n'\n\
             after=$(dmesg && printf .) || exit 1\n\
             new=$(printf '%s' \"${{after%.}}\" | tail -n \"+$((lines + 1))\" && printf .) || exit 1\n\
             unset after\n\
             printf 'capture_ready\\n'\n\
             printf '%s' \"${{new%.}}\" | head -c {}",
            shell_quote(&spec.log_seconds.to_string()),
            quote_argv(&spec.launcher),
            shell_quote(&LOG_BYTES.to_string()),
        );
        Self {
            dry_run,
            transfer,
            guard: ssh("path_guard", format!("realpath -m -- {qdest}")),
            stop: None,
            chown: spec.owner.as_ref().map(|owner| {
                ssh(
                    "chown",
                    format!("chown -R -- {} {qdest}", shell_quote(owner)),
                )
            }),
            launch: ssh("launch_and_capture", launch),
            display: ssh("display_check", quote_argv(&spec.display_check)),
            restart: spec
                .display_restart
                .as_ref()
                .map(|argv| ssh("display_restart", quote_argv(argv))),
        }
    }

    pub fn stop_at(&mut self, spec: &Spec, resolved: &str) {
        let record = shell_quote(&format!("{resolved}/{}", spec.pid_file));
        self.stop = Some(Step::strict(
            "stop_previous",
            &spec.host,
            format!("record={record}\n{}", include_str!("stop.sh")),
        ));
    }

    fn plan_commands(&self) -> Value {
        let command = |program: &str, argv: &[String]| {
            json!(std::iter::once(program)
                .chain(argv.iter().map(String::as_str))
                .collect::<Vec<_>>())
        };
        let ssh = |step: &Step| command("ssh", &step.argv);
        json!({
            "dry_run": command("rsync", &self.dry_run),
            "path_guard": ssh(&self.guard),
            "stop_previous": self.stop.as_ref().map(ssh),
            "rsync": command("rsync", &self.transfer),
            "chown": self.chown.as_ref().map(ssh),
            "launch_and_capture": ssh(&self.launch),
            "display_check": ssh(&self.display),
            "display_restart": self.restart.as_ref().map(ssh),
        })
    }
}

fn quote_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

#[derive(Default)]
pub(super) struct Listing {
    hash: Sha256,
    counts: Counts,
}

#[derive(Default, Serialize)]
struct Counts {
    created: u64,
    updated: u64,
    deleted: u64,
    deleted_directories: u64,
    deleted_names: Vec<String>,
}

impl Listing {
    pub fn item(&mut self, line: &[u8]) -> io::Result<()> {
        self.hash.update(line);
        let invalid_line = || io::Error::other("rsync returned an invalid itemized line");
        let line = line.strip_suffix(b"\n").ok_or_else(invalid_line)?;
        if let Some(name) = line
            .strip_prefix(b"*deleting   ")
            .filter(|name| !name.is_empty())
        {
            if name.ends_with(b"/") {
                self.counts.deleted_directories += 1;
            } else {
                self.counts.deleted += 1;
            }
            if self.counts.deleted_names.len() < 50 {
                self.counts.deleted_names.push(clean_name(name));
            }
            return Ok(());
        }
        let [direction, kind, flags @ .., b' '] = line.get(..12).ok_or_else(invalid_line)? else {
            return Err(invalid_line());
        };
        if line.len() < 13
            || !b"<>ch.".contains(direction)
            || !b"fdLDS".contains(kind)
            || !flags.iter().all(|flag| b".+ ?cstTpogunbax".contains(flag))
        {
            return Err(invalid_line());
        }
        if *kind == b'f' {
            if flags == b"+++++++++" {
                self.counts.created += 1;
            } else {
                self.counts.updated += 1;
            }
        }
        Ok(())
    }

    pub fn plan(
        self,
        spec: &Spec,
        dest: &str,
        resolved: &str,
        package: &Package,
        commands: &Commands,
    ) -> io::Result<Plan> {
        let mut fields = serde_json::to_value(self.counts)?;
        fields["name"] = json!(spec.name);
        fields["host"] = json!(spec.host);
        fields["base"] = json!(spec.base);
        fields["dest"] = json!(dest);
        fields["resolved_dest"] = json!(resolved);
        fields["package"] = json!(package);
        let commands_json = commands.plan_commands();
        if commands_json.to_string().len() > Limits::PROTOCOL_1.invoke_output_frame {
            return Err(invalid("device commands are too long to print"));
        }
        fields["commands"] = commands_json;
        fields["pid_file"] = json!(spec.pid_file);
        fields["stop_previous"] = json!(commands.stop.is_some());
        fields["log_seconds"] = json!(spec.log_seconds);
        fields["itemized_sha256"] = json!(format!("{:x}", self.hash.finalize()));
        Plan::new(
            "runs.device",
            format!("deploy {} to {}:{dest}", spec.name, spec.host),
            fields,
        )
    }
}

fn clean_name(name: &[u8]) -> String {
    String::from_utf8_lossy(name).chars().filter(|ch| {
        !ch.is_control() && !matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }).take(200).collect()
}

pub(super) fn fields(plan: &Plan) -> Value {
    let mut fields = plan.fields.clone();
    fields["plan_digest"] = json!(plan.digest());
    fields["proof_level"] = json!(PROOF);
    fields["kernel_log"] = Value::Null;
    fields["previous"] = json!(if plan.fields["stop_previous"] == true {
        "not attempted"
    } else {
        "not requested"
    });
    fields["display"] = json!("not checked");
    fields
}

pub(super) fn print(plan: &Plan, emit: &mut Emit<'_>) {
    emit(OutputStream::Stdout, &plan.subject);
    for (name, argv) in plan.fields["commands"].as_object().expect("command object") {
        if !argv.is_null() {
            emit(OutputStream::Stdout, &format!("{name} {argv}"));
        }
    }
    emit(
        OutputStream::Stdout,
        &format!(
            "Files: {} created, {} updated, {} deleted; {} directories deleted",
            plan.fields["created"],
            plan.fields["updated"],
            plan.fields["deleted"],
            plan.fields["deleted_directories"],
        ),
    );
    emit(
        OutputStream::Stdout,
        &format!("Deleted entries: {}", plan.fields["deleted_names"]),
    );
    emit(
        OutputStream::Stdout,
        &format!("Plan digest: {}", plan.digest()),
    );
}
