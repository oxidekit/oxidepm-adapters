use serde_json::{json, Value};

use crate::decide::{audit_name, decide, Recipient, KIND};
use crate::policy::valid_name;
use crate::uses::{Batch, Grant, Uses};
use crate::{Error, Flow, Policy};

pub(crate) struct Request<'a> {
    name: &'a str,
    purpose: &'a str,
    target: Recipient,
    ttl: Option<u32>,
    count: u32,
}

impl<'a> Request<'a> {
    pub fn parse(name: &'a str, mut args: &[&'a str]) -> Result<Self, Error> {
        let mut purpose = None;
        let mut target = None;
        let mut ttl = None;
        let mut count = None;
        while !args.is_empty() {
            args = match args {
                ["--purpose", value, rest @ ..] if purpose.is_none() => {
                    purpose = Some(*value);
                    rest
                }
                ["--app", name, rest @ ..] if target.is_none() => {
                    target = Some(Recipient::App {
                        name: (*name).into(),
                        id: None,
                    });
                    rest
                }
                ["--run", rest @ ..] if target.is_none() => {
                    target = Some(Recipient::Run);
                    rest
                }
                ["--ttl", value, rest @ ..] if ttl.is_none() => {
                    ttl = Some(positive(value)?);
                    rest
                }
                ["--count", value, rest @ ..] if count.is_none() => {
                    count = Some(positive(value)?);
                    rest
                }
                _ => return Err(Error::InvalidCommand),
            };
        }
        Ok(Self {
            name,
            purpose: purpose.ok_or(Error::InvalidCommand)?,
            target: target.ok_or(Error::InvalidCommand)?,
            ttl,
            count: count.unwrap_or(1),
        })
    }
}

fn positive(value: &str) -> Result<u32, Error> {
    value
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or(Error::InvalidCommand)
}

impl Flow<'_> {
    pub async fn request(
        &self,
        uses: &mut Uses,
        name: &str,
        args: &[&str],
    ) -> Result<Value, Error> {
        match self.create_requests(uses, name, args).await {
            Ok(value) => Ok(value),
            Err(Error::UsesFile) => {
                self.notify(&format!("request denied: {}", audit_name(name)))
                    .await;
                Err(Error::UsesFile)
            }
            Err(error) => {
                self.record(uses, format!("request denied: {}", audit_name(name)))
                    .await?;
                Err(error)
            }
        }
    }

    async fn create_requests(
        &self,
        uses: &mut Uses,
        name: &str,
        args: &[&str],
    ) -> Result<Value, Error> {
        let mut request = Request::parse(name, args)?;
        if !valid_name(name) || !request.target.valid() {
            return Err(Error::Denied("The reference name or app name is invalid."));
        }
        let app = request.target.app_info(self.host).await?;
        request.target.bind_app(app.as_ref());
        let policy = Policy::load(self.state)?;
        let decision = decide(
            &policy,
            request.name,
            Some(request.purpose),
            &request.target,
            app.as_ref(),
        )?;
        if request.count > decision.max_uses {
            return Err(Error::Denied("The count exceeds policy."));
        }
        let ttl = request
            .ttl
            .unwrap_or(decision.ttl_secs)
            .min(decision.ttl_secs);
        let mut batch = Batch {
            name: name.into(),
            target: request.target,
            digest: decision.digest,
            total: request.count,
            used: 0,
            grants: Vec::new(),
        };
        let subject = batch.subject();
        let mut commands = Vec::new();
        for _ in 0..request.count {
            let approval = match self
                .approvals
                .request(KIND, &subject, request.purpose, &batch.digest, ttl.into())
                .await
            {
                Ok(approval) => approval,
                Err(error) => {
                    for grant in &batch.grants {
                        let _ = self.approvals.cancel(&grant.id).await;
                    }
                    return Err(Error::from_approval(error));
                }
            };
            let id = approval.id;
            commands.push(json!({
                "id": id,
                "expires_at": approval.expires_at,
                "next": [
                    format!("oxidepm approvals show {id}"),
                    format!("oxidepm approvals approve {id}"),
                    format!("oxidepm secrets use {id}"),
                ],
            }));
            batch.grants.push(Grant {
                id,
                expires: oxidepm_time::Timestamp::try_from(approval.expires_at)
                    .map_err(|_| Error::UsesFile)?,
                claiming: false,
            });
        }
        let notes: Vec<_> = batch
            .grants
            .iter()
            .map(|grant| {
                format!(
                    "requested {} for {} (approval {})",
                    batch.name,
                    batch.target.label(),
                    grant.id
                )
            })
            .collect();
        uses.batches.push(batch);
        for note in &notes {
            uses.note(note.clone());
        }
        if let Err(error) = uses.save(self.state) {
            let batch = uses.batches.pop().expect("batch was just added");
            for grant in batch.grants {
                let _ = self.approvals.cancel(&grant.id).await;
            }
            return Err(error);
        }
        for note in &notes {
            self.notify(note).await;
        }
        Ok(json!({ "requests": commands }))
    }
}
