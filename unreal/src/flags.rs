//! The standard flags of each kind of Unreal program, per engine version.
//!
//! The table is data (`flags.json`, compiled in). An engine version that is not in it gets the
//! conservative set and a warning, so a new engine never runs with flags nobody has checked.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

const TABLE: &str = include_str!("flags.json");

/// What a program is run as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// UnrealBuildTool (`Build.sh`).
    Ubt,
    /// The automation tool (`RunUAT.sh BuildCookRun ...`).
    Uat,
    /// The editor's command-line program, for commandlets.
    EditorCmd,
    /// A packaged game.
    Game,
}

impl Kind {
    pub fn parse(name: &str) -> Option<Kind> {
        match name {
            "ubt" => Some(Kind::Ubt),
            "uat" => Some(Kind::Uat),
            "editor-cmd" => Some(Kind::EditorCmd),
            "game" => Some(Kind::Game),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Ubt => "ubt",
            Kind::Uat => "uat",
            Kind::EditorCmd => "editor-cmd",
            Kind::Game => "game",
        }
    }
}

#[derive(Debug, Deserialize)]
struct Set {
    package_phases: PackagePhases,
    #[serde(flatten)]
    kinds: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PackagePhases {
    pub note: String,
    pub build: Vec<String>,
    pub cook: Vec<String>,
    pub package: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PackageFlags {
    pub row: String,
    pub warnings: Vec<String>,
    pub package_phases: PackagePhases,
}

#[derive(Debug, Deserialize)]
struct Table {
    default: Set,
    versions: BTreeMap<String, Set>,
}

/// The values the templates are filled with.
#[derive(Debug, Clone, Default)]
pub struct Values {
    pub project: String,
    pub log: String,
    pub work: String,
    pub platform: String,
    pub config: String,
}

/// The flags for one kind and what was decided on the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flags {
    pub args: Vec<String>,
    /// `major.minor` of the table row used, or `None` for the conservative set.
    pub row: Option<String>,
    /// Said once to the person: the engine version is not in the table.
    pub warning: Option<String>,
}

fn table() -> Table {
    serde_json::from_str(TABLE).expect("the flag table is valid JSON")
}

/// The engine versions the table knows, as `major.minor`.
#[cfg(test)]
pub fn known_versions() -> Vec<String> {
    table().versions.into_keys().collect()
}

/// `5.5.2` and `5.5` both give `5.5`; anything that is not `major.minor[.patch]` gives `None`.
pub fn major_minor(version: &str) -> Option<String> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let digits = |s: &str| !s.is_empty() && s.len() <= 3 && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(major) || !digits(minor) {
        return None;
    }
    if parts.any(|p| !digits(p)) {
        return None;
    }
    Some(format!("{major}.{minor}"))
}

fn fill(template: &str, values: &Values) -> String {
    template
        .replace("{project}", &values.project)
        .replace("{log}", &values.log)
        .replace("{work}", &values.work)
        .replace("{platform}", &values.platform)
        .replace("{config}", &values.config)
}

fn select(table: Table, engine_version: Option<&str>) -> (Set, Option<String>, Option<String>) {
    let key = engine_version.and_then(major_minor);
    let Table {
        default,
        mut versions,
    } = table;
    if let Some(key) = key {
        if let Some(set) = versions.remove(&key) {
            return (set, Some(key), None);
        }
    }
    let warning = match engine_version {
        Some(v) => {
            format!("engine version {v:?} is not in the flag table; using the conservative flags")
        }
        None => "the engine version is not known; using the conservative flags".to_string(),
    };
    (default, None, Some(warning))
}

pub fn package_flags_for(engine_version: Option<&str>) -> PackageFlags {
    let (set, row, warning) = select(table(), engine_version);
    let mut warnings = vec![set.package_phases.note.clone()];
    warnings.extend(warning);
    PackageFlags {
        row: row.unwrap_or_else(|| "default".to_string()),
        warnings,
        package_phases: set.package_phases,
    }
}

/// The standard flags of `kind` for `engine_version` (which may be unknown).
pub fn flags_for(kind: Kind, engine_version: Option<&str>, values: &Values) -> Flags {
    let (set, row, warning) = select(table(), engine_version);
    let args = set
        .kinds
        .get(kind.name())
        .map(|list| list.iter().map(|t| fill(t, values)).collect())
        .unwrap_or_default();
    Flags { args, row, warning }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values() -> Values {
        Values {
            project: "/p/Game.uproject".into(),
            log: "/w/logs/x.log".into(),
            work: "/w".into(),
            platform: "Linux".into(),
            config: "Development".into(),
        }
    }

    #[test]
    fn every_known_version_has_all_four_kinds() {
        let table = table();
        for (version, set) in table
            .versions
            .iter()
            .chain([(&"default".to_string(), &table.default)])
        {
            for kind in ["ubt", "uat", "editor-cmd", "game"] {
                assert!(
                    set.kinds.get(kind).is_some_and(|l| !l.is_empty()),
                    "{version} has no flags for {kind}"
                );
            }
        }
    }

    #[test]
    fn every_template_is_filled_and_every_version_has_a_log() {
        let table = table();
        let all = table.versions.keys().map(String::as_str).chain(["unknown"]);
        for version in all {
            for kind in [Kind::Ubt, Kind::Uat, Kind::EditorCmd, Kind::Game] {
                let flags = flags_for(kind, Some(version), &values());
                assert!(
                    flags.args.iter().all(|a| !a.contains('{')),
                    "{version} {kind:?}: {:?}",
                    flags.args
                );
                assert!(flags.args.contains(&"-abslog=/w/logs/x.log".to_string()));
            }
        }
    }

    #[test]
    fn a_known_version_bakes_the_standard_flags() {
        let ubt = flags_for(Kind::Ubt, Some("5.5.0"), &values());
        assert_eq!(ubt.row.as_deref(), Some("5.5"));
        assert_eq!(ubt.warning, None);
        for flag in [
            "-NoEngineChanges",
            "-MaxParallelActions=8",
            "-Project=/p/Game.uproject",
        ] {
            assert!(ubt.args.contains(&flag.to_string()), "{:?}", ubt.args);
        }
        let uat = flags_for(Kind::Uat, Some("5.5.1"), &values());
        for flag in [
            "-SkipZenStore",
            "-LocalDataCachePath=/w/ddc",
            "-project=/p/Game.uproject",
        ] {
            assert!(uat.args.contains(&flag.to_string()), "{:?}", uat.args);
        }
        assert_eq!(uat.args[0], "BuildCookRun");
    }

    #[test]
    fn an_unknown_version_gets_the_conservative_set_and_a_warning() {
        for version in [Some("9.9.0"), Some("not a version"), None] {
            let flags = flags_for(Kind::Uat, version, &values());
            assert_eq!(flags.row, None);
            assert!(flags.warning.is_some());
            assert!(!flags.args.iter().any(|a| a.contains("SkipZenStore")));
            assert!(!flags.args.iter().any(|a| a.contains("MaxParallelActions")));
        }
    }

    #[test]
    fn versions_are_matched_on_major_and_minor() {
        assert_eq!(major_minor("5.5.0").as_deref(), Some("5.5"));
        assert_eq!(major_minor("5.5").as_deref(), Some("5.5"));
        assert_eq!(major_minor("5").as_deref(), None);
        assert_eq!(major_minor("5.x").as_deref(), None);
        assert_eq!(major_minor("5.5.0-rc1").as_deref(), None);
        assert_eq!(known_versions(), ["5.4", "5.5", "5.6"]);
    }
}
