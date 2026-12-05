//! Format campaign progress and publish summaries of finished campaigns.

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::Path;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::caps::Caps;
use crate::files::{check_private_dir, invalid, open_private};
use crate::line_judge::FailureCode;
use crate::record::{now_ms, Identity, Store};
use crate::skeleton;
use crate::spec::Spec;
use crate::summary::{clean_text, write_summary_file, Summary, SummaryVerdict};
use crate::verbs::Reply;

use super::state::{Campaign, CampaignFiles, RowStatus, Status, SummaryArtifact};
use super::CAMPAIGN_VERB;

pub(super) fn report(state_dir: &Path, campaign: &Campaign) -> io::Result<Reply> {
    let legacy = if campaign.artifact.is_none() && campaign.status == Status::Passed {
        Some(legacy_summary(state_dir, campaign)?)
    } else {
        None
    };
    reply(
        campaign,
        campaign.artifact.as_ref().or(legacy.as_ref()),
        true,
    )
}

fn legacy_summary(state_dir: &Path, campaign: &Campaign) -> io::Result<SummaryArtifact> {
    let id = campaign
        .rows
        .iter()
        .rev()
        .find_map(|row| row.run_id.as_deref())
        .filter(|id| skeleton::valid_campaign(id))
        .ok_or_else(|| invalid("campaign is missing a valid final run id"))?;
    let dir = Path::new("runs/summaries");
    check_private_dir(&state_dir.join(dir))?;
    let path = dir.join(format!("{id}.json"));
    let mut file = open_private(&state_dir.join(&path), OpenOptions::new().read(true))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let summary: Summary = serde_json::from_slice(&bytes)?;
    if summary.campaign != campaign.name || summary.run_id != id {
        return Err(invalid(
            "saved campaign summary does not match the campaign",
        ));
    }
    Ok(SummaryArtifact {
        path,
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        verdict: summary.verdict,
    })
}

pub(super) fn reply(
    campaign: &Campaign,
    evidence: Option<&SummaryArtifact>,
    status_only: bool,
) -> io::Result<Reply> {
    let verdict = match campaign.status {
        Status::Active | Status::Paused => "paused",
        Status::Failed => "FAIL",
        Status::Capped => "CAPPED",
        Status::Stopped => "STOPPED",
        Status::Passed
            if evidence.is_some_and(|item| item.verdict == SummaryVerdict::PartialPass) =>
        {
            "PARTIAL PASS"
        }
        Status::Passed => "PASS",
    };
    let mut data = serde_json::to_value(campaign)?;
    data.as_object_mut()
        .expect("a campaign is an object")
        .remove("artifact");
    data["verdict"] = json!(verdict);
    let mut text = format!(
        "{verdict}\ncampaign {} {}\n",
        campaign.name,
        data["status"].as_str().unwrap()
    );
    let mut warnings = Vec::new();
    for (row, saved) in data["rows"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(&campaign.rows)
    {
        let seconds = saved.spent_secs.unwrap_or_else(|| {
            let end = saved
                .ended_ms
                .or_else(|| (saved.status == RowStatus::Running).then(now_ms));
            match (saved.started_ms, end) {
                (Some(start), Some(end)) => end.saturating_sub(start).div_ceil(1000),
                _ => 0,
            }
        });
        let code = saved
            .summary
            .as_ref()
            .and_then(|row| row.code)
            .map(FailureCode::as_str)
            .or(match saved.status {
                RowStatus::Capped => Some("capped"),
                RowStatus::Aborted | RowStatus::Interrupted => Some("aborted"),
                RowStatus::Failed => Some("run_failed"),
                _ => None,
            });
        text.push_str(&format!(
            "{} {} {seconds}s {}",
            saved.id,
            row["status"].as_str().unwrap(),
            code.unwrap_or("-")
        ));
        row["seconds"] = json!(seconds);
        row["code"] = json!(code);
        if let Some(pgid) = saved.pgid {
            text.push_str(&format!(" (pgid {pgid})"));
        }
        text.push('\n');
        if saved.status == RowStatus::Interrupted {
            warnings.push(format!(
                "row {} may have left processes; check `oxidepm reap --all --list`",
                saved.id
            ));
        }
    }
    if campaign.rows.iter().any(|row| row.pgid.is_some()) {
        warnings.push(
            "Processes in a new session are not ended by the campaign. Check `oxidepm reap --all --list`."
                .into(),
        );
    }
    for warning in &warnings {
        text.push_str(warning);
        text.push('\n');
    }
    if !warnings.is_empty() {
        data["warnings"] = json!(warnings);
    }
    if let Some(reason) = &campaign.reason {
        text.push_str(reason);
        if let Some(row) = campaign
            .rows
            .iter()
            .find(|row| row.status == RowStatus::Capped && row.started_ms.is_none())
        {
            text.push_str(&format!(" before row {} could start", row.id));
        }
        text.push('\n');
    }
    text.push_str(&format!(
        "spent {}s and {} units\n",
        campaign.spent_secs, campaign.spent_units
    ));
    if let Some(evidence) = evidence {
        data["summary"] = json!(evidence.path);
        data["summary_sha256"] = json!(evidence.sha256);
        text.push_str(&format!(
            "summary {}\nsha256 {}\n",
            evidence.path.display(),
            evidence.sha256
        ));
        if campaign.status == Status::Passed && !status_only {
            text.push_str(&format!(
                "{{\"kind\":\"gate\",\"ref\":{},\"checksum\":{}}}\n",
                data["summary"], data["summary_sha256"]
            ));
        }
    }
    let exit_code = if status_only || matches!(campaign.status, Status::Paused | Status::Passed) {
        0
    } else {
        1
    };
    Ok(Reply {
        text,
        exit_code,
        data,
    })
}

pub(super) fn finalize(
    store: &Store,
    files: &CampaignFiles,
    spec: &Spec,
    campaign: &mut Campaign,
) -> io::Result<()> {
    if campaign.artifact.is_none() {
        campaign.artifact = Some(publish_summary(store, campaign, spec)?);
        files.save(campaign)?;
    }
    Ok(())
}

fn publish_summary(store: &Store, campaign: &Campaign, spec: &Spec) -> io::Result<SummaryArtifact> {
    let rows: Vec<_> = campaign
        .rows
        .iter()
        .filter_map(|row| row.summary.clone())
        .collect();
    let last = campaign.rows.iter().rfind(|row| row.run_id.is_some());
    let run_id = last.and_then(|row| row.run_id.clone()).unwrap_or_else(|| {
        let key = Sha256::digest(format!("{}:{}", campaign.scope_hash, campaign.created_ms));
        format!("campaign-{key:x}")[..41].to_owned()
    });
    if !skeleton::valid_campaign(&run_id) {
        return Err(invalid("campaign is missing a valid final run id"));
    }
    let covered: Vec<_> = campaign
        .rows
        .iter()
        .zip(&spec.rows)
        .filter(|(saved, _)| saved.started_ms.is_some())
        .filter_map(|(_, row)| row.area.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let declared = spec.areas.clone().unwrap_or_else(|| covered.clone());
    let mut summary = Summary::new(
        &Identity {
            run_id,
            verb: CAMPAIGN_VERB.into(),
            campaign: campaign.name.clone(),
            scope_hash: campaign.scope_hash.clone(),
            source_id: None,
            tree_hash: spec.tree.clone(),
            caps: Caps {
                wall_secs: spec.rows.last().unwrap().timeout_secs,
                money: None,
            },
        },
        rows,
        declared,
        covered,
        last.and_then(|row| row.ended_ms)
            .unwrap_or(campaign.updated_ms),
    );
    summary.verdict = match campaign.status {
        Status::Capped => SummaryVerdict::Capped,
        Status::Stopped => SummaryVerdict::Stopped,
        Status::Failed => SummaryVerdict::Fail,
        _ => summary.verdict,
    };
    for row in &mut summary.rows {
        row.text = clean_text(&row.text);
    }
    let existing = store
        .dir()
        .join("summaries")
        .join(format!("{}.json", summary.run_id));
    let (path, sha) = match write_summary_file(store.dir(), &summary) {
        Ok(evidence) => evidence,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let mut file = open_private(&existing, OpenOptions::new().read(true))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            let saved: Summary = serde_json::from_slice(&bytes)?;
            if saved != summary {
                return Err(invalid(
                    "saved campaign summary does not match the campaign",
                ));
            }
            (existing, format!("{:x}", Sha256::digest(&bytes)))
        }
        Err(error) => return Err(error),
    };
    let path = Path::new("runs").join(path.strip_prefix(store.dir()).map_err(io::Error::other)?);
    Ok(SummaryArtifact {
        path,
        sha256: sha,
        verdict: summary.verdict,
    })
}
