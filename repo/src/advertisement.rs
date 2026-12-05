use std::collections::BTreeMap;
use std::fmt;

pub const MAX_ADVERTISEMENT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_REFS: usize = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    TooLarge,
    TooManyRefs,
    Malformed,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "ref advertisement exceeds the byte limit",
            Self::TooManyRefs => "ref advertisement exceeds the ref limit",
            Self::Malformed => "invalid or unsupported ref advertisement",
        })
    }
}

impl std::error::Error for ParseError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefValue {
    pub object: String,
    pub peeled: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot(BTreeMap<String, RefValue>);

impl Snapshot {
    pub fn refs(&self) -> &BTreeMap<String, RefValue> {
        &self.0
    }
}

fn packet<'a>(rest: &mut &'a [u8]) -> Result<Option<&'a [u8]>, ParseError> {
    let Some((header, payload)) = rest.split_at_checked(4) else {
        return Err(ParseError::Malformed);
    };
    if !header.iter().all(u8::is_ascii_hexdigit) {
        return Err(ParseError::Malformed);
    }
    let header = std::str::from_utf8(header).map_err(|_| ParseError::Malformed)?;
    let len = usize::from_str_radix(header, 16).map_err(|_| ParseError::Malformed)?;
    if len == 0 {
        *rest = payload;
        return Ok(None);
    }
    if !(5..=65_520).contains(&len) {
        return Err(ParseError::Malformed);
    }
    let (data, tail) = payload
        .split_at_checked(len - 4)
        .ok_or(ParseError::Malformed)?;
    *rest = tail;
    Ok(Some(data))
}

pub(crate) fn valid_ref(name: &str) -> bool {
    name.starts_with("refs/")
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace()
                || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

pub(crate) fn monitored(name: &str) -> bool {
    name.starts_with("refs/heads/") || name.starts_with("refs/tags/")
}

#[derive(Default)]
struct Capabilities<'a> {
    width: Option<usize>,
    head_target: Option<&'a str>,
}

impl<'a> Capabilities<'a> {
    fn parse(text: &'a str) -> Result<Self, ParseError> {
        let mut result = Self::default();
        for token in text.split(' ').filter(|token| !token.is_empty()) {
            if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
                return Err(ParseError::Malformed);
            }
            if let Some(format) = token.strip_prefix("object-format=") {
                let width = match format {
                    "sha1" => 40,
                    "sha256" => 64,
                    _ => return Err(ParseError::Malformed),
                };
                if result.width.replace(width).is_some() {
                    return Err(ParseError::Malformed);
                }
            } else if let Some(target) = token.strip_prefix("symref=HEAD:") {
                if !valid_ref(target) || result.head_target.replace(target).is_some() {
                    return Err(ParseError::Malformed);
                }
            }
        }
        Ok(result)
    }
}

/// Parse a protocol v0 smart-HTTP upload-pack advertisement, including its service header.
/// Only branch and tag refs appear in the result.
pub fn parse_advertisement(mut bytes: &[u8]) -> Result<Snapshot, ParseError> {
    if bytes.len() > MAX_ADVERTISEMENT_BYTES {
        return Err(ParseError::TooLarge);
    }
    if packet(&mut bytes)? != Some(b"# service=git-upload-pack\n") || packet(&mut bytes)?.is_some()
    {
        return Err(ParseError::Malformed);
    }

    let mut refs = BTreeMap::<String, RefValue>::new();
    let mut head = None;
    let mut capabilities = Capabilities::default();
    let mut first = true;
    let mut empty = false;
    while let Some(line) = packet(&mut bytes)? {
        if empty {
            return Err(ParseError::Malformed);
        }
        let line = std::str::from_utf8(line).map_err(|_| ParseError::Malformed)?;
        let line = line.strip_suffix('\n').unwrap_or(line);
        let record = match line.split_once('\0') {
            Some((record, caps)) if first => {
                capabilities = Capabilities::parse(caps)?;
                record
            }
            Some(_) => return Err(ParseError::Malformed),
            None => line,
        };
        let (object, name) = record.split_once(' ').ok_or(ParseError::Malformed)?;
        if object.len() != capabilities.width.unwrap_or(40)
            || !object.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(ParseError::Malformed);
        }
        if object.bytes().all(|byte| byte == b'0') {
            if !first || name != "capabilities^{}" {
                return Err(ParseError::Malformed);
            }
            empty = true;
        } else if name == "HEAD" {
            if !first {
                return Err(ParseError::Malformed);
            }
            head = Some(object);
        } else if let Some(tag) = name.strip_suffix("^{}") {
            if !tag.starts_with("refs/tags/") {
                return Err(ParseError::Malformed);
            }
            let value = refs.get_mut(tag).ok_or(ParseError::Malformed)?;
            if value.peeled.replace(object.to_ascii_lowercase()).is_some() {
                return Err(ParseError::Malformed);
            }
        } else {
            if !valid_ref(name) || refs.contains_key(name) {
                return Err(ParseError::Malformed);
            }
            if refs.len() == MAX_REFS {
                return Err(ParseError::TooManyRefs);
            }
            refs.insert(
                name.into(),
                RefValue {
                    object: object.to_ascii_lowercase(),
                    peeled: None,
                },
            );
        }
        first = false;
    }
    if !bytes.is_empty() {
        return Err(ParseError::Malformed);
    }
    if let Some((head, value)) =
        head.zip(capabilities.head_target.and_then(|target| refs.get(target)))
    {
        if !head.eq_ignore_ascii_case(&value.object) {
            return Err(ParseError::Malformed);
        }
    }
    for name in refs.keys() {
        if name
            .match_indices('/')
            .any(|(slash, _)| refs.contains_key(&name[..slash]))
        {
            return Err(ParseError::Malformed);
        }
    }
    refs.retain(|name, _| monitored(name));
    Ok(Snapshot(refs))
}
