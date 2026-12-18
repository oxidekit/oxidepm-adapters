//! `oxidepm-adapter-bundle --out DIR --target TRIPLE --url-base https://... --sequence N
//! ADAPTER_DIR:EXECUTABLE...`
//!
//! Writes the archives, `index.json` and `SHA256SUMS` for a release bundle.
//! Prints a signing command for publishing the catalog over the network.

use std::path::PathBuf;

use oxidepm_adapter_bundle::{build, Input, Options};

const USAGE: &str = "usage: oxidepm-adapter-bundle --out DIR --target TRIPLE --url-base https://... --sequence N [--valid-days 90] ADAPTER_DIR:EXECUTABLE...";
const MIN_VALID_DAYS: i64 = 1;
const MAX_VALID_DAYS: i64 = 3650;

fn main() {
    if let Err(why) = run(std::env::args().skip(1)) {
        eprintln!("oxidepm-adapter-bundle: {why}");
        std::process::exit(2);
    }
}

fn run(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let (mut out, mut target, mut url_base, mut sequence, mut days) =
        (None, None, None, None, 90i64);
    let mut inputs = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| format!("{name} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "--out" => out = Some(PathBuf::from(value("--out")?)),
            "--target" => target = Some(value("--target")?),
            "--url-base" => url_base = Some(value("--url-base")?),
            "--sequence" => {
                sequence = Some(
                    value("--sequence")?
                        .parse::<u64>()
                        .map_err(|e| format!("--sequence: {e}"))?,
                )
            }
            "--valid-days" => {
                days = value("--valid-days")?
                    .parse::<i64>()
                    .ok()
                    .filter(|days| (MIN_VALID_DAYS..=MAX_VALID_DAYS).contains(days))
                    .ok_or_else(|| {
                        format!(
                            "--valid-days must be an integer from {MIN_VALID_DAYS} to {MAX_VALID_DAYS}"
                        )
                    })?;
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other if other.starts_with("--") => {
                return Err(format!("unknown option {other}\n{USAGE}"))
            }
            pair => {
                let (dir, exe) = pair
                    .split_once(':')
                    .ok_or_else(|| format!("{pair:?} is not ADAPTER_DIR:EXECUTABLE\n{USAGE}"))?;
                inputs.push(Input {
                    manifest_dir: dir.into(),
                    exe: exe.into(),
                });
            }
        }
    }
    let need =
        |v: Option<String>, name: &str| v.ok_or_else(|| format!("{name} is required\n{USAGE}"));
    let out = out.ok_or_else(|| format!("--out is required\n{USAGE}"))?;
    let opts = Options {
        target: need(target, "--target")?,
        url_base: need(url_base, "--url-base")?,
        sequence: sequence.ok_or_else(|| format!("--sequence is required\n{USAGE}"))?,
        generated: oxidepm_time::Timestamp::now(),
        valid_for: oxidepm_time::SignedDuration::from_hours(days * 24),
    };
    let built = build(&out, &inputs, &opts)?;
    println!(
        "wrote {} archives, {} and SHA256SUMS",
        built.archives.len(),
        built.index_path.display()
    );
    println!(
        "for a network catalog, sign the index with the release key using this trusted comment:"
    );
    println!(
        "  minisign -S -s <secret key> -m {} -x {}.minisig -t '{}'",
        built.index_path.display(),
        built.index_path.display(),
        built.trusted_comment
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn valid_days_rejects_values_outside_the_range_and_non_integers() {
        for days in [
            "0",
            "-1",
            "3651",
            "9223372036854775807",
            "99999999999999999999",
            "abc",
        ] {
            let error = run(["--valid-days", days].into_iter().map(str::to_owned)).unwrap_err();
            assert_eq!(
                error, "--valid-days must be an integer from 1 to 3650",
                "input {days:?}"
            );
        }
    }

    #[test]
    fn valid_days_accepts_both_endpoints() {
        for days in ["1", "3650"] {
            run(["--valid-days", days, "--help"]
                .into_iter()
                .map(str::to_owned))
            .unwrap();
        }
    }
}
