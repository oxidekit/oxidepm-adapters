use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;

use crate::config::Config;
use crate::git::Git;
use crate::{frozen, size};

pub struct RepoCommands {
    state: PathBuf,
    git: Result<Git, String>,
    operation: Mutex<()>,
}

impl RepoCommands {
    pub fn new(state: &Path) -> Self {
        Self {
            state: state.into(),
            git: Git::new(state),
            operation: Mutex::new(()),
        }
    }

    pub fn gates(&self, args: &[&str]) -> Result<Value, String> {
        let _operation = self
            .operation
            .lock()
            .map_err(|_| "repository check interrupted")?;
        let args = args.strip_suffix(&["--json"]).unwrap_or(args);
        let (name, range) = match args {
            ["size" | "frozen", name] => (*name, None),
            ["frozen", name, "--range", range] => (*name, Some(*range)),
            _ => {
                return Err(
                    "usage: repo frozen NAME [--range A..B] [--json] | repo size NAME [--json]"
                        .into(),
                )
            }
        };
        let config = Config::load(&self.state)?;
        let config = config.repo(name)?;
        let git = self.git.as_ref().map_err(Clone::clone)?;
        let repository = git.open(&config.path)?;
        let value = if args[0] == "frozen" {
            let default_range = format!("{}..HEAD", config.base);
            let result = frozen::check(&repository, config, range.unwrap_or(&default_range))?;
            serde_json::to_value(result).map_err(|e| e.to_string())?
        } else {
            size::check(&repository, config, "HEAD")?
        };
        let report_size = serde_json::to_vec(&value).map_err(|e| e.to_string())?.len();
        if report_size > 96 * 1024 {
            return Err("repository verdict exceeds the report size limit".into());
        }
        Ok(value)
    }
}
