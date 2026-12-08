use std::time::Duration;

use oxidepm_adapter_kit::scrub::digest_hex;
use oxidepm_adapter_sdk::Host;
use oxidepm_core::validate::check_app_name;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{policy::valid_name, Error, Policy, Target};

pub(crate) const KIND: &str = "secrets.use";
pub(crate) const ROTATE_KIND: &str = "secrets.rotate";

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Recipient {
    App { name: String, id: Option<u32> },
    Run,
    Rotate { generation: u64 },
}

impl Recipient {
    pub fn label(&self) -> &str {
        match self {
            Self::App { name, .. } => name,
            Self::Run => "run",
            Self::Rotate { .. } => "rotate",
        }
    }

    pub fn mode(&self) -> &'static str {
        match self {
            Self::App { .. } => "app",
            Self::Run => "run",
            Self::Rotate { .. } => "rotate",
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::App { .. } | Self::Run => KIND,
            Self::Rotate { .. } => ROTATE_KIND,
        }
    }

    pub fn valid(&self) -> bool {
        match self {
            Self::App { name, id } => check_app_name(name).is_ok() && *id != Some(0),
            Self::Run | Self::Rotate { .. } => true,
        }
    }

    fn binding(&self) -> String {
        match self {
            Self::App { name, id: Some(id) } => format!("app:{name}:{id}"),
            Self::App { name, id: None } => format!("app:{name}"),
            Self::Run => "run".into(),
            Self::Rotate { generation } => format!("rotate:{generation}"),
        }
    }

    pub async fn app_info(&self, host: &Host) -> Result<Option<App>, Error> {
        self.app_info_within(host, Duration::from_secs(10)).await
    }

    pub async fn app_info_within(
        &self,
        host: &Host,
        timeout: Duration,
    ) -> Result<Option<App>, Error> {
        let Self::App { name, id } = self else {
            return Ok(None);
        };
        let selector = match id {
            Some(id) => json!({"by": "id", "value": id}),
            None => json!({"by": "name", "value": name}),
        };
        let response = tokio::time::timeout(
            timeout,
            host.request(json!({"type": "show", "selector": selector})),
        )
        .await
        .map_err(|_| Error::AppUnavailable)?
        .map_err(|_| Error::AppUnavailable)?;
        match (response["type"].as_str(), response["code"].as_str()) {
            (Some("show"), _) => {
                let app: App = serde_json::from_value(response["app"]["spec"].clone())
                    .map_err(|_| Error::AppUnavailable)?;
                if app.name != *name || app.id == 0 || id.is_some_and(|id| app.id != id) {
                    return Err(Error::Denied(
                        "The registered app does not match the request.",
                    ));
                }
                Ok(Some(app))
            }
            (Some("error"), Some("E_APP_NOT_FOUND")) if id.is_none() => Ok(None),
            (Some("error"), Some("E_APP_NOT_FOUND")) => {
                Err(Error::Denied("The registered app no longer exists."))
            }
            _ => Err(Error::AppUnavailable),
        }
    }

    pub fn bind_app(&mut self, app: Option<&App>) {
        if let (Self::App { id, .. }, Some(app)) = (self, app) {
            *id = Some(app.id);
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct App {
    pub(crate) id: u32,
    pub(crate) name: String,
    pub(crate) tags: Vec<String>,
}

pub(crate) struct Decision {
    pub digest: String,
    pub ttl_secs: u32,
    pub max_uses: u32,
}

pub(crate) fn decide(
    policy: &Policy<'_>,
    name: &str,
    purpose: Option<&str>,
    recipient: &Recipient,
    app: Option<&App>,
) -> Result<Decision, Error> {
    let entry = policy
        .entry(name)
        .ok_or(Error::Denied("The name is absent from policy."))?;
    if purpose.is_some_and(|purpose| purpose != entry.purpose) {
        return Err(Error::Denied("The purpose does not match policy."));
    }
    let tags: Vec<_> = app
        .into_iter()
        .flat_map(|app| app.tags.iter().map(String::as_str))
        .collect();
    let target = match recipient {
        Recipient::App { name, .. } => Target::App { name, tags: &tags },
        Recipient::Run => Target::Run,
        Recipient::Rotate { .. } => return Err(Error::Binding),
    };
    if !policy.allows(name, &entry.purpose, target) {
        return Err(Error::Denied("The target is outside policy."));
    }
    Ok(Decision {
        digest: binding_digest(policy, name, recipient).ok_or(Error::Binding)?,
        ttl_secs: entry.ttl_secs,
        max_uses: entry.max_uses,
    })
}

pub(crate) fn binding_digest(
    policy: &Policy<'_>,
    name: &str,
    target: &Recipient,
) -> Option<String> {
    let entry = policy.entry(name)?;
    let exec_digest = match target {
        Recipient::Run => digest_hex(&serde_json::to_vec(entry.exec.as_ref()?).ok()?),
        Recipient::App { .. } => String::new(),
        Recipient::Rotate { .. } => return None,
    };
    // The name and target exclude pipes. The last two fields are fixed digests
    // (or an empty exec field), so a pipe in the purpose cannot shift a boundary.
    Some(digest_hex(
        format!(
            "{KIND}|{name}|{}|{}|{}|{exec_digest}",
            target.binding(),
            entry.purpose,
            policy.digest()
        )
        .as_bytes(),
    ))
}

pub(crate) fn rotation_binding_digest(
    policy: &Policy<'_>,
    name: &str,
    generation: u64,
) -> Option<String> {
    let entry = policy.entry(name)?;
    let key_digest = digest_hex(entry.key.as_bytes());
    Some(digest_hex(
        format!(
            "{ROTATE_KIND}|{name}|{key_digest}|{}|{generation}",
            policy.digest()
        )
        .as_bytes(),
    ))
}

pub(crate) fn audit_name(name: &str) -> &str {
    if valid_name(name) {
        name
    } else {
        "invalid name"
    }
}
