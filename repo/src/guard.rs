use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PushGuard<'a> {
    pub url: &'a str,
    pub instead_of: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GuardReport<'a> {
    Present,
    Missing(Vec<PushGuard<'a>>),
    Unverified,
}

/// Check exact entries in a supplied config snapshot. Includes and syntax outside the
/// supported subset yield an unverified result for the whole snapshot.
pub fn check_push_guard<'a>(config: &str, expected: &[PushGuard<'a>]) -> GuardReport<'a> {
    let Some(entries) = entries(config) else {
        return GuardReport::Unverified;
    };
    let missing: BTreeSet<_> = expected
        .iter()
        .copied()
        .filter(|entry| !entries.contains(entry))
        .collect();
    if missing.is_empty() {
        GuardReport::Present
    } else {
        GuardReport::Missing(missing.into_iter().collect())
    }
}

fn entries(config: &str) -> Option<BTreeSet<PushGuard<'_>>> {
    if config.len() > 1024 * 1024 {
        return None;
    }
    let mut found = BTreeSet::new();
    let mut section = None;
    let mut url = None;
    for line in config.lines() {
        let line = uncomment(line)?.trim_matches([' ', '\t']);
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            let header = header.strip_suffix(']')?;
            let (name, subsection) = match header.split_once([' ', '\t']) {
                Some((name, subsection)) => (
                    name,
                    Some(unquote(subsection.trim_start_matches([' ', '\t']))?),
                ),
                None => (header, None),
            };
            if !section_name(name)
                || name.eq_ignore_ascii_case("include")
                || name.eq_ignore_ascii_case("includeIf")
            {
                return None;
            }
            section = Some(name);
            url = if name.eq_ignore_ascii_case("url") {
                Some(subsection.filter(|url| !url.is_empty())?)
            } else {
                None
            };
            continue;
        }
        section?;
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (
                key.trim_end_matches([' ', '\t']),
                Some(value.trim_matches([' ', '\t'])),
            ),
            None => (line, None),
        };
        if !key.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) || !section_name(key) {
            return None;
        }
        let value = match value {
            Some(value) if value.starts_with('"') => Some(unquote(value)?),
            Some(value) if value.contains('"') => return None,
            value => value,
        };
        if let Some(url) = url {
            if key.eq_ignore_ascii_case("pushInsteadOf") {
                found.insert(PushGuard {
                    url,
                    instead_of: value.filter(|value| !value.is_empty())?,
                });
            }
        }
    }
    Some(found)
}

fn section_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn unquote(text: &str) -> Option<&str> {
    let text = text.strip_prefix('"')?.strip_suffix('"')?;
    (!text.contains('"')).then_some(text)
}

fn uncomment(line: &str) -> Option<&str> {
    let mut quoted = false;
    for (offset, ch) in line.char_indices() {
        match ch {
            '#' | ';' if !quoted => return Some(&line[..offset]),
            '"' => quoted = !quoted,
            '\\' => return None,
            ch if ch.is_control() && ch != '\t' => return None,
            _ => {}
        }
    }
    (!quoted).then_some(line)
}
