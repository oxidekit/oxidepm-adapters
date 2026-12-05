use std::io;
use std::time::Duration;

use tokio::time::{sleep_until, timeout_at, Instant};

use super::plan::{LivePlan, BODY_LIMIT};
use super::process::{CurlOutput, PublishRunner};

const POLL: Duration = Duration::from_secs(5);

pub(super) async fn check_site(
    tools: &dyn PublishRunner,
    checks: &[LivePlan<'_>],
    wait_secs: u64,
    work_deadline: Instant,
) -> io::Result<()> {
    let started = Instant::now();
    let until = (started + Duration::from_secs(wait_secs)).min(work_deadline);
    let mut next = (started + POLL).min(until);
    let mut pending = (0..checks.len()).collect::<Vec<_>>();

    loop {
        sleep_until(next).await;
        let mut failure = None;
        let mut failed = Vec::new();
        for index in pending {
            let check = &checks[index];
            if let Some(reason) = probe(tools, check, work_deadline).await? {
                failure = Some(format!(
                    "Live check {} ({}) failed: {reason}",
                    index + 1,
                    check.url
                ));
                failed.push(index);
            }
        }
        if let Some(reason) = failure {
            if Instant::now() >= until {
                return Err(io::Error::other(reason));
            }
        } else {
            return Ok(());
        }
        pending = failed;
        next = (next + POLL).min(until);
    }
}

async fn probe(
    tools: &dyn PublishRunner,
    check: &LivePlan<'_>,
    deadline: Instant,
) -> io::Result<Option<String>> {
    let fetch = |argv| async move {
        timeout_at(deadline, tools.curl(argv))
            .await
            .map_err(|_| io::Error::other("curl timed out"))?
            .map_err(|error| io::Error::other(format!("Could not run curl: {error}")))
    };
    let mut output = fetch(&check.curl.args).await?;
    // A declared oversized Content-Length makes curl stop before streaming. Ask
    // curl to stream the same URL with the same byte cap so we can judge the prefix.
    let prefix_only = output.exit_code == Some(63) && output.stdout.len() == 3;
    if prefix_only {
        output = fetch(&check.curl_prefix.args).await?;
    }
    Ok(judge(check, &output, prefix_only))
}

fn judge(check: &LivePlan<'_>, output: &CurlOutput, prefix_only: bool) -> Option<String> {
    let Some((body, digits)) = output.stdout.split_last_chunk::<3>() else {
        return Some("curl did not report an HTTP status".into());
    };
    let status = std::str::from_utf8(digits)
        .ok()
        .and_then(|value| value.parse::<u16>().ok());
    if status != Some(check.status) {
        return Some(format!(
            "expected HTTP {}, received {}",
            check.status,
            status
                .filter(|code| *code != 0)
                .map_or_else(|| "no status".into(), |code| code.to_string())
        ));
    }
    let capped = output.exit_code == Some(63) && body.len() == BODY_LIMIT;
    let complete =
        output.exit_code == Some(0) || (output.exit_code == Some(22) && check.status >= 400);
    if !(capped || (complete && (!prefix_only || body.len() == BODY_LIMIT))) {
        return Some(format!(
            "curl did not deliver the body (exit {:?})",
            output.exit_code
        ));
    }
    let marker = check.expect.as_bytes();
    if body[..body.len().min(BODY_LIMIT)]
        .windows(marker.len())
        .any(|bytes| bytes == marker)
    {
        None
    } else {
        Some("expected text was absent from the first MiB".into())
    }
}
