use oxidepm_adapter_ledger::{check_id, export::PublicExport};
use serde_json::{json, Value};

use super::{
    fs, read_strict_json, Dir, Errno, Mode, OwnedFd, Source, SourceResponse, Sources, Unavailable,
    OPEN,
};

const MAX_ROADMAPS: usize = 8;
const MAX_ROADMAP_BYTES: u64 = 192 * 1024;

impl Sources {
    pub fn roadmap_index(&self) -> Result<Option<Value>, Unavailable> {
        let Some((dir, names)) = self.roadmap_files()? else {
            return Ok(None);
        };
        let mut available = false;
        let entries: Vec<_> = names
            .iter()
            .map(|name| {
                match read_roadmap(
                    &dir,
                    name,
                    |export, _| json!({"name": name, "percent": export.percent()}),
                ) {
                    Ok(Some(summary)) => {
                        available = true;
                        summary
                    }
                    _ => json!({"name": name, "status": "unavailable", "reason": "bad_shape"}),
                }
            })
            .collect();
        if available {
            Ok(Some(json!({"status": "ok", "data": entries})))
        } else {
            Err(Unavailable)
        }
    }

    pub fn roadmap(&self, name: &str) -> Result<Option<Value>, Unavailable> {
        if check_id(name).is_err() {
            return Ok(None);
        }
        let Some((dir, names)) = self.roadmap_files()? else {
            return Ok(None);
        };
        if !names.iter().any(|entry| entry == name) {
            return Ok(None);
        }
        read_roadmap(&dir, name, |export, file| {
            json!(SourceResponse::new(
                true,
                self.stale_since(Source::Roadmap, file.modified),
                export
            ))
        })
    }

    fn roadmap_files(&self) -> Result<Option<(OwnedFd, Vec<String>)>, Unavailable> {
        let dir = match self.open_sources() {
            Ok(dir) => dir,
            Err(Errno::NOENT) => return Ok(None),
            Err(_) => return Err(Unavailable),
        };
        let mut names = Vec::new();
        for entry in Dir::read_from(&dir).map_err(|_| Unavailable)? {
            let entry = entry.map_err(|_| Unavailable)?;
            let Some(name) = entry
                .file_name()
                .to_str()
                .ok()
                .and_then(|filename| filename.strip_prefix("roadmap-"))
                .and_then(|filename| filename.strip_suffix(".json"))
                .filter(|name| check_id(name).is_ok())
            else {
                continue;
            };
            if names.len() == MAX_ROADMAPS {
                return Err(Unavailable);
            }
            names.push(name.to_owned());
        }
        names.sort_unstable();
        Ok((!names.is_empty()).then_some((dir, names)))
    }
}

fn read_roadmap<T>(
    dir: &OwnedFd,
    name: &str,
    project: impl FnOnce(PublicExport<'_>, &super::JsonFile) -> T,
) -> Result<Option<T>, Unavailable> {
    let fd = match fs::openat(
        dir,
        format!("roadmap-{name}.json").as_str(),
        OPEN,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(_) => return Err(Unavailable),
    };
    let (_, file) = read_strict_json(fd, MAX_ROADMAP_BYTES)?;
    let export = PublicExport::from_complete_json(&file.value)
        .filter(|export| export.name() == name)
        .ok_or(Unavailable)?;
    Ok(Some(project(export, &file)))
}
