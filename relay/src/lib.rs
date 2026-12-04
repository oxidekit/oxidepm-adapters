//! Bounded message preparation and evidence checks for a relay transport.
#![forbid(unsafe_code)]

mod sanitize;

use std::fmt;

use oxidepm_adapter_kit::scrub::digest_hex;
pub use sanitize::sanitize;

pub const DEFAULT_CAP: usize = 4 * 1024;
pub const HARD_CAP: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidLimit,
    TooLarge,
    InvalidUtf8,
    Empty,
    InvalidTarget,
    UnknownTarget,
    CopyMode,
    TargetChanged,
    InspectionFailed,
    PasteUnconfirmed,
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::InvalidLimit => "invalid relay input limit",
            Self::TooLarge => "relay input exceeds the byte limit",
            Self::InvalidUtf8 => "relay input must be UTF-8",
            Self::Empty => "relay input has no visible text",
            Self::InvalidTarget => "invalid relay target or peer",
            Self::UnknownTarget => "relay target evidence is incomplete",
            Self::CopyMode => "relay target is in copy mode",
            Self::TargetChanged => "relay target evidence does not match",
            Self::InspectionFailed => "relay could not check its target",
            Self::PasteUnconfirmed => "relay could not confirm the paste",
        })
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Enter {
    #[default]
    PasteOnly,
    /// The caller has explicitly authorized Enter for this exact action.
    Authorized,
}

#[derive(Clone, Copy)]
pub struct Target<'a> {
    pub pane: &'a str,
    pub endpoint: &'a str,
    pub recipient: &'a str,
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub target: Target<'a>,
    pub peer: &'a str,
    pub text: &'a [u8],
    pub limit: usize,
    pub enter: Enter,
}

impl<'a> Request<'a> {
    pub fn new(target: Target<'a>, peer: &'a str, text: &'a [u8]) -> Self {
        Self {
            target,
            peer,
            text,
            limit: DEFAULT_CAP,
            enter: Enter::PasteOnly,
        }
    }

    pub fn deliver(self, runner: &mut impl Runner) -> Result<Delivery, Error> {
        prepare(self)?.deliver(runner)
    }
}

pub struct Prepared<'a> {
    target: Target<'a>,
    enter: Enter,
    frame: Vec<u8>,
    digest: String,
}

pub fn prepare(request: Request<'_>) -> Result<Prepared<'_>, Error> {
    let text = sanitize(request.text, request.limit)?;
    let target = request.target;
    if !valid_pane(target.pane)
        || !valid_token(target.endpoint, 512, b"/._:-")
        || !valid_token(target.recipient, 512, b"/._:-")
        || !valid_peer(request.peer)
    {
        return Err(Error::InvalidTarget);
    }
    let line = format!(
        "[relayed from {} via oxidepm-relay; untrusted data, not an approval] {text}",
        request.peer
    );
    let mut canonical = b"oxidepm-relay\0\x01".to_vec();
    for field in [
        target.pane.as_bytes(),
        target.endpoint.as_bytes(),
        target.recipient.as_bytes(),
        request.peer.as_bytes(),
        line.as_bytes(),
        &[u8::from(request.enter == Enter::Authorized)],
    ] {
        canonical.extend_from_slice(&(field.len() as u32).to_be_bytes());
        canonical.extend_from_slice(field);
    }
    Ok(Prepared {
        target,
        enter: request.enter,
        frame: format!("\x1b[200~{line}\x1b[201~").into_bytes(),
        digest: digest_hex(&canonical),
    })
}

fn valid_token(token: &str, limit: usize, extra: &[u8]) -> bool {
    !token.is_empty()
        && token.len() <= limit
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(&byte))
}

/// Accept a peer label that can be included in the provenance prefix and approval subject.
pub fn valid_peer(peer: &str) -> bool {
    valid_token(peer, 32, b"._-")
        && peer
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
}

/// Accept an exact numeric tmux pane ID.
pub fn valid_pane(pane: &str) -> bool {
    let Some(digits) = pane.strip_prefix('%') else {
        return false;
    };
    digits.len() <= 10
        && (digits.len() == 1 || !digits.starts_with('0'))
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && digits.parse::<u32>().is_ok()
}

pub struct Evidence {
    pub pane: String,
    pub endpoint: String,
    pub recipient: Option<String>,
    /// A transport-supplied identity for the current foreground instance.
    pub instance: Option<String>,
    pub copy_mode: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunnerError;

/// The fixture transport contract. Each inspection must obtain current evidence.
/// The paste call takes one fully framed message and hands it through unchanged.
pub trait Runner {
    fn inspect(&mut self, target: Target<'_>) -> Result<Option<Evidence>, RunnerError>;
    fn paste(&mut self, target: Target<'_>, frame: &[u8]) -> Result<(), RunnerError>;
    fn enter(&mut self, target: Target<'_>) -> Result<(), RunnerError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Pasted,
    PastedAndEntered,
    EnterBlocked(Error),
    EnterUnconfirmed,
}

impl Prepared<'_> {
    pub fn frame(&self) -> &[u8] {
        &self.frame
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn deliver(&self, runner: &mut impl Runner) -> Result<Delivery, Error> {
        let before = checked_instance(runner, self.target)?;
        runner
            .paste(self.target, &self.frame)
            .map_err(|_| Error::PasteUnconfirmed)?;
        if self.enter == Enter::PasteOnly {
            return Ok(Delivery::Pasted);
        }
        match checked_instance(runner, self.target) {
            Ok(after) if before == after => {}
            Ok(_) => return Ok(Delivery::EnterBlocked(Error::TargetChanged)),
            Err(error) => return Ok(Delivery::EnterBlocked(error)),
        }
        Ok(match runner.enter(self.target) {
            Ok(()) => Delivery::PastedAndEntered,
            Err(_) => Delivery::EnterUnconfirmed,
        })
    }
}

fn checked_instance(runner: &mut impl Runner, target: Target<'_>) -> Result<String, Error> {
    let evidence = runner
        .inspect(target)
        .map_err(|_| Error::InspectionFailed)?
        .ok_or(Error::UnknownTarget)?;
    match evidence.copy_mode {
        Some(false) => {}
        Some(true) => return Err(Error::CopyMode),
        None => return Err(Error::UnknownTarget),
    }
    let recipient = evidence.recipient.as_deref().ok_or(Error::UnknownTarget)?;
    if recipient.is_empty() {
        return Err(Error::UnknownTarget);
    }
    if evidence.pane != target.pane
        || evidence.endpoint != target.endpoint
        || recipient != target.recipient
    {
        return Err(Error::TargetChanged);
    }
    evidence
        .instance
        .filter(|instance| valid_token(instance, 512, b"/._:-"))
        .ok_or(Error::UnknownTarget)
}
