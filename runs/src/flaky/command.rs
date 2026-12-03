//! Run the test command in a clean environment with an ephemeral output file.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Seek};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::scan::{Run, Runner};
use super::Parser;
use crate::caps::Caps;
use crate::exec::{self, Env};
use crate::files::private_dir;
use crate::line_judge::MAX_SCAN_BYTES;
use crate::verbs::usage;

pub(super) struct CommandRunner {
    cwd: PathBuf,
    argv: Vec<OsString>,
    parser: Parser,
    env: Env,
    work: tempfile::TempDir,
}

impl CommandRunner {
    pub(super) fn new(
        state: &Path,
        cwd: &Path,
        argv: &[String],
        parser: Parser,
    ) -> io::Result<Self> {
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(usage("the working directory is not an absolute directory"));
        }
        let cwd = cwd.canonicalize()?;
        let program = exec::resolve(&argv[0], &cwd).map_err(|error| usage(&error))?;
        let argv = std::iter::once(program.into_os_string())
            .chain(argv[1..].iter().map(OsString::from))
            .collect();
        let private = state.join("flaky");
        private_dir(&private)?;
        let work = tempfile::tempdir_in(private)?;
        let home = work.path().join("home");
        let tmp = work.path().join("tmp");
        private_dir(&home)?;
        private_dir(&tmp)?;
        let env = Env::clean(&BTreeMap::new(), &home, &tmp).map_err(|error| usage(&error))?;
        Ok(Self {
            cwd,
            argv,
            parser,
            env,
            work,
        })
    }
}

impl Runner for CommandRunner {
    fn run(&self, timeout: Duration, deadline: Instant) -> io::Result<Run> {
        let mut log = tempfile::tempfile_in(self.work.path())?;
        let mut limited = false;
        let caps = Caps::new(Some(timeout.as_secs()), None).map_err(|error| usage(&error))?;
        let result = exec::run_row_with_stop(
            &self.argv,
            &self.cwd,
            &self.env,
            &caps,
            &log,
            |_| Ok(()),
            || {
                limited = log.metadata()?.len() > MAX_SCAN_BYTES;
                Ok(limited || Instant::now() >= deadline)
            },
        )?;
        log.rewind()?;
        let mut output = self.parser.read(log)?;
        output.limited |= limited;
        Ok(Run {
            output,
            ended: result.ended,
        })
    }
}
