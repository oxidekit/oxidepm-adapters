use std::fmt::Write;

use crate::{
    deny,
    rule::{self, Rule},
    Fault,
};

pub(crate) const INVALID: Fault = (
    "invalid_rule_file",
    "The proposed rule file must contain only supported fixed commands. Use root and at least one literal argument per command.",
);

const RULE_PREFIX: &str = "ALL=(root) NOPASSWD: NOEXEC: ";
const HEADER: &str = "# OxidePM privilege rules\n";

pub(crate) fn render(grantee: &str, rules: &[&Rule]) -> Result<String, Fault> {
    let mut draft = String::from(HEADER);
    writeln!(draft, "# Grantee: {grantee}").expect("write to string");
    for rule in rules {
        writeln!(
            draft,
            "# Rule {} expires {}",
            rule.command.id,
            rule.expires.rfc3339_plus00()
        )
        .expect("write to string");
        writeln!(
            draft,
            "{} ALL=({}) NOPASSWD: NOEXEC: {} {}",
            rule.grantee,
            rule.command.run_as,
            rule.command.program,
            rule.command.args.join(" "),
        )
        .expect("write to string");
    }
    validate(draft.as_bytes())?;
    Ok(draft)
}

pub(crate) fn validate(bytes: &[u8]) -> Result<(), Fault> {
    let text = std::str::from_utf8(bytes).map_err(|_| INVALID)?;
    if !text.is_ascii()
        || !text.ends_with('\n')
        || text
            .bytes()
            .any(|byte| byte != b'\n' && byte.is_ascii_control())
    {
        return Err(INVALID);
    }
    for line in text.lines() {
        // A continued comment or a sudoers include can change what the parser reads.
        if line.trim_matches(' ').is_empty() {
            continue;
        }
        if let Some(comment) = line.trim_start_matches(' ').strip_prefix('#') {
            if comment
                .trim_start_matches(' ')
                .to_ascii_lowercase()
                .starts_with("include")
                || comment.contains('\\')
            {
                return Err(INVALID);
            }
            continue;
        }
        let (grantee, rule) = line.split_once(' ').ok_or(INVALID)?;
        let command = rule.strip_prefix(RULE_PREFIX).ok_or(INVALID)?;
        let (program, args) = command.split_once(' ').ok_or(INVALID)?;
        if !rule::valid_identity(grantee)
            || !rule::valid_program(program)
            || program.ends_with("/ALL")
            || deny::family(program).is_some()
            || !rule::valid_args(args.split(' '))
            || command.contains("..")
        {
            return Err(INVALID);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_comments_blank_lines_and_fixed_root_commands() {
        let bytes = b"# Local rules\n \noperator ALL=(root) NOPASSWD: NOEXEC: /opt/fixture/report status daily\n";
        assert_eq!(validate(bytes), Ok(()));
        assert_eq!(validate(HEADER.as_bytes()), Ok(()));
    }

    #[test]
    fn rejects_command_metacharacters() {
        for ch in "*?[]\\,!;&|$`()<>'\"".chars() {
            for command in [
                format!("/opt/fixture/re{ch}port status"),
                format!("/opt/fixture/report st{ch}atus"),
            ] {
                let text = format!("operator {RULE_PREFIX}{command}\n");
                assert_eq!(validate(text.as_bytes()), Err(INVALID), "{ch:?}");
            }
        }
    }

    #[test]
    fn rejects_unrestricted_or_disallowed_commands() {
        for command in [
            "report status",
            "/opt/../fixture/report status",
            "/opt/fixture/report ../other",
            "/bin/bash status",
            "/usr/bin/vim status",
            "/usr/bin/python3 status",
            "/usr/bin/less status",
            "/usr/bin/sudoedit status",
            "ALL status",
            "/opt/fixture/ALL status",
            "/opt/fixture/report",
            "/opt/fixture/report  status",
        ] {
            let text = format!("operator {RULE_PREFIX}{command}\n");
            assert_eq!(validate(text.as_bytes()), Err(INVALID), "{command}");
        }
    }

    #[test]
    fn rejects_other_sudoers_directives_and_rule_forms() {
        for line in [
            "Defaults env_reset",
            "User_Alias PEOPLE = operator",
            "Host_Alias MACHINES = ALL",
            "Runas_Alias USERS = root",
            "Cmnd_Alias COMMANDS = /opt/fixture/report status",
            "#include /some/file",
            "#includedir /some/directory",
            "# include /some/file",
            "@include /some/file",
            "@includedir /some/directory",
            "# continued comment \\",
            "operator ALL=(operator) NOPASSWD: NOEXEC: /opt/fixture/report status",
            "operator ALL=(root) NOEXEC: /opt/fixture/report status",
            "operator ALL=(root) NOPASSWD: /opt/fixture/report status",
            "operator ALL=(root) NOPASSWD: NOEXEC: /opt/fixture/report status # trailing comment",
            "operator\tALL=(root) NOPASSWD: NOEXEC: /opt/fixture/report status",
        ] {
            assert_eq!(
                validate(format!("{line}\n").as_bytes()),
                Err(INVALID),
                "{line}"
            );
        }
        assert_eq!(validate(b"\xff\n"), Err(INVALID));
    }
}
