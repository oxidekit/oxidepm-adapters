//! Campaign specifications and their validation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{de::DeserializeOwned, Deserialize};

use crate::caps::{Caps, MoneyCap};
use crate::exec::{inside, Env};
use crate::line_judge::{self, PassRule};
use crate::skeleton::valid_campaign;

pub(crate) const MAX_BYTES: u64 = 64 * 1024;
pub const MAX_ROW_SECS: u64 = 3300;
const MAX_WALL_SECS: u64 = 7 * 24 * 60 * 60;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    pub tree: Option<String>,
    pub total_wall_secs: Option<u64>,
    pub money: Option<Money>,
    #[serde(default)]
    pub protect: Vec<String>,
    pub areas: Option<Vec<String>>,
    pub rows: Vec<Row>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Money {
    pub cap: u64,
    pub unit_cost: u64,
    pub unit_secs: u64,
}

impl From<&Money> for MoneyCap {
    fn from(money: &Money) -> Self {
        Self {
            cap: money.cap,
            unit_cost: money.unit_cost,
            unit_secs: money.unit_secs,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub id: String,
    pub area: Option<String>,
    pub argv: Vec<String>,
    pub dir: Option<String>,
    pub timeout_secs: u64,
    pub pass_line: String,
    #[serde(default)]
    pub forbid: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

impl Spec {
    pub fn load(path: &str, cwd: &Path) -> io::Result<(Self, Vec<u8>)> {
        let cwd = cwd.canonicalize()?;
        let file = Self::open(path, &cwd)?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        let spec = Self::parse(&bytes, &cwd)?;
        Ok((spec, bytes))
    }

    pub(crate) fn open(path: &str, cwd: &Path) -> io::Result<File> {
        let path = inside(path, cwd).map_err(|e| invalid(format!("spec path: {e}")))?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("the spec must be a regular file"));
        }
        Ok(file)
    }

    pub(crate) fn decode(bytes: &[u8]) -> io::Result<Self> {
        let spec: Self = decode_spec(bytes)?;
        if spec.tree.as_deref().is_some_and(|tree| !valid_label(tree)) {
            return Err(invalid("tree must be 1 to 128 plain characters"));
        }
        Ok(spec)
    }

    pub fn parse(bytes: &[u8], cwd: &Path) -> io::Result<Self> {
        let spec = Self::decode(bytes)?;
        if !valid_campaign(&spec.name) {
            return Err(invalid("invalid campaign name"));
        }
        if spec
            .total_wall_secs
            .is_some_and(|n| !(1..=MAX_WALL_SECS).contains(&n))
        {
            return Err(invalid("total_wall_secs must be 1 to 604800 seconds"));
        }
        Caps::new(None, spec.money.as_ref().map(MoneyCap::from)).map_err(invalid)?;
        if spec.rows.is_empty() || spec.rows.len() > 200 {
            return Err(invalid("the spec must have 1 to 200 rows"));
        }
        let cwd = cwd.canonicalize()?;
        for path in &spec.protect {
            inside(path, &cwd).map_err(|e| invalid(format!("protect path: {e}")))?;
        }
        let mut ids = BTreeSet::new();
        for row in &spec.rows {
            if row.id.len() > 32 || !valid_campaign(&row.id) {
                return Err(invalid("invalid row id"));
            }
            if !ids.insert(&row.id) {
                return Err(invalid(format!("duplicate row id {}", row.id)));
            }
            row.validate(&cwd, spec.areas.as_deref())?;
        }
        Ok(spec)
    }
}

pub(crate) fn valid_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
}

impl Row {
    fn validate(&self, cwd: &Path, areas: Option<&[String]>) -> io::Result<()> {
        if let (Some(area), Some(areas)) = (&self.area, areas) {
            if !areas.contains(area) {
                return Err(self.invalid("area is not listed in the spec"));
            }
        }
        validate_argv(&self.argv).map_err(|error| self.invalid(error))?;
        if !(1..=MAX_ROW_SECS).contains(&self.timeout_secs) {
            return Err(self.invalid("timeout_secs must be 1 to 3300 seconds"));
        }
        self.work_dir(cwd)?;
        Env::clean(&self.env, cwd, cwd).map_err(|e| self.invalid(e))?;
        self.rules()?;
        Ok(())
    }

    pub fn work_dir(&self, cwd: &Path) -> io::Result<PathBuf> {
        work_dir(self.dir.as_deref(), cwd).map_err(|error| self.invalid(error))
    }

    pub fn rules(&self) -> io::Result<line_judge::Row> {
        let pass =
            PassRule::new(&self.pass_line).map_err(|e| self.invalid(format!("pass_line: {e}")))?;
        let forbid = self
            .forbid
            .iter()
            .map(|pattern| PassRule::new(pattern).map_err(|e| self.invalid(format!("forbid: {e}"))))
            .collect::<io::Result<_>>()?;
        Ok(line_judge::Row {
            pass: Some(pass),
            forbid,
            ..line_judge::Row::new(&self.id)
        })
    }

    fn invalid(&self, message: impl std::fmt::Display) -> io::Error {
        invalid(format!("row {}: {message}", self.id))
    }
}

pub(crate) fn decode_spec<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("the spec can have at most 64 KiB"));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("the spec must be UTF-8"))?;
    toml::from_str(text).map_err(|error| {
        // Use the parser message without printing a source excerpt.
        invalid(format!("invalid spec: {}", error.message()))
    })
}

pub(crate) fn validate_argv(argv: &[String]) -> Result<(), &'static str> {
    if argv.is_empty()
        || argv.len() > 64
        || argv[0].is_empty()
        || argv
            .iter()
            .any(|arg| arg.len() > 4096 || arg.contains('\0'))
    {
        return Err("argv must have 1 to 64 arguments of at most 4096 bytes and a program name");
    }
    Ok(())
}

pub(crate) fn work_dir(dir: Option<&str>, cwd: &Path) -> Result<PathBuf, String> {
    let Some(dir) = dir else {
        return Ok(cwd.to_path_buf());
    };
    let path = inside(dir, cwd).map_err(|error| format!("dir: {error}"))?;
    if !path.is_dir() {
        return Err("dir must be a directory".into());
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    const GOOD: &str = r#"
name = "nightly"
total_wall_secs = 3600
areas = ["core", "docs"]
protect = ["corpus/"]

[money]
cap = 10
unit_cost = 2
unit_secs = 60

[[rows]]
id = "check"
area = "core"
argv = ["sh", "-c", "echo OK"]
dir = "corpus/"
timeout_secs = 30
pass_line = "^OK$"
forbid = ["^ERROR"]

[rows.env]
FIXTURE_MODE = "success"
"#;

    #[test]
    fn reads_a_spec_and_checks_its_paths() {
        let project = tempfile::tempdir().unwrap();
        let cwd = project.path();
        fs::create_dir(cwd.join("corpus")).unwrap();
        fs::write(cwd.join("campaign.toml"), GOOD).unwrap();
        let (spec, bytes) = Spec::load("campaign.toml", cwd).unwrap();
        assert_eq!(bytes, GOOD.as_bytes());
        assert_eq!(spec.name, "nightly");
        assert_eq!(spec.total_wall_secs, Some(3600));
        assert_eq!(spec.money.unwrap().cap, 10);
        assert_eq!(spec.rows[0].id, "check");
        assert_eq!(spec.rows[0].work_dir(cwd).unwrap(), cwd.join("corpus"));
    }

    #[test]
    fn refuses_invalid_spec_rows_and_unknown_keys() {
        let project = tempfile::tempdir().unwrap();
        let cwd = project.path();
        fs::create_dir(cwd.join("corpus")).unwrap();
        for (text, expected) in [
            (GOOD.replace("pass_line = \"^OK$\"\n", ""), "pass_line"),
            (
                GOOD.replace("timeout_secs = 30", "timeout_secs = 3301"),
                "timeout_secs",
            ),
            (
                GOOD.replace("timeout_secs = 30", "timeout_secs = 0"),
                "timeout_secs",
            ),
            (
                GOOD.replace("name = \"nightly\"", "name = \"nightly\"\nextra = true"),
                "unknown field",
            ),
            (
                GOOD.replace("unit_secs = 60", "unit_secs = 60\nextra = true"),
                "unknown field",
            ),
            (
                GOOD.replace("id = \"check\"", "id = \"check\"\nextra = true"),
                "unknown field",
            ),
            (GOOD.replace("unit_secs = 60", ""), "unit_secs"),
            (
                GOOD.replace("total_wall_secs = 3600", "total_wall_secs = 604801"),
                "total_wall_secs",
            ),
            (GOOD.replace("area = \"core\"", "area = \"other\""), "area"),
            (
                GOOD.replace("forbid = [\"^ERROR\"]", "forbid = [\"[\"]"),
                "forbid",
            ),
            (GOOD.replace("FIXTURE_MODE", "LD_PRELOAD"), "LD_PRELOAD"),
            (GOOD.replace("FIXTURE_MODE", "PATH"), "PATH"),
            (
                format!("{GOOD}{}", &GOOD[GOOD.find("[[rows]]").unwrap()..]),
                "duplicate row id",
            ),
        ] {
            let error = Spec::parse(text.as_bytes(), cwd).unwrap_err().to_string();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[test]
    fn refuses_spec_and_row_paths_that_leave_the_working_directory() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let cwd = project.path();
        let outside_spec = outside.path().join("campaign.toml");
        fs::write(&outside_spec, GOOD).unwrap();
        symlink(&outside_spec, cwd.join("campaign.toml")).unwrap();
        symlink(outside.path(), cwd.join("corpus")).unwrap();
        let root = outside.path().to_str().unwrap();
        for path in ["campaign.toml", outside_spec.to_str().unwrap()] {
            assert!(Spec::load(path, cwd)
                .unwrap_err()
                .to_string()
                .contains("outside"));
        }
        for (text, expected) in [
            (GOOD.into(), "protect"),
            (GOOD.replace("protect = [\"corpus/\"]", ""), "dir"),
            (GOOD.replace("corpus/", root), "protect"),
        ] {
            let error = Spec::parse(text.as_bytes(), cwd).unwrap_err().to_string();
            assert!(
                error.contains(expected) && error.contains("outside"),
                "{error}"
            );
        }
    }

    #[test]
    fn refuses_large_specs() {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("large.toml"), vec![b' '; 65537]).unwrap();
        assert!(Spec::load("large.toml", project.path())
            .unwrap_err()
            .to_string()
            .contains("64 KiB"));
    }
}
