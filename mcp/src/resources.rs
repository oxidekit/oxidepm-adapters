//! MCP static resources, resource templates, and URI reader.

use serde_json::{json, Value};

use crate::check::is_valid_adapter_name;
use crate::daemon::Daemon;
use crate::protocol::{ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_RESOURCE_NOT_FOUND};
use crate::tools::{
    fetch_adapter_detail_with_audit, fetch_adapters_list, fetch_app_detail, fetch_apps_merged,
    fetch_daemon_status, fetch_doctor, parse_single_app_selector, FetchError,
};

pub const MIME_JSON: &str = "application/json";

/// Static resources advertised by `resources/list`.
pub fn static_resources() -> Vec<Value> {
    vec![
        json!({
            "uri": "oxidepm://daemon/status",
            "name": "daemon_status",
            "description": "OxidePM daemon health, audit status, agent socket state, and OS sandbox capabilities.",
            "mimeType": MIME_JSON,
        }),
        json!({
            "uri": "oxidepm://apps",
            "name": "apps",
            "description": "Merged status and live metrics snapshot for all registered OxidePM apps.",
            "mimeType": MIME_JSON,
        }),
        json!({
            "uri": "oxidepm://adapters",
            "name": "adapters",
            "description": "Installed OxidePM adapters with parsed manifest and permission metadata.",
            "mimeType": MIME_JSON,
        }),
        json!({
            "uri": "oxidepm://doctor",
            "name": "doctor",
            "description": "Holistic health and security check across daemon, apps, survivors, and adapters.",
            "mimeType": MIME_JSON,
        }),
    ]
}

/// Parameterized resource templates advertised by `resources/templates/list`.
pub fn resource_templates() -> Vec<Value> {
    vec![
        json!({
            "uriTemplate": "oxidepm://apps/{name}",
            "name": "app_detail",
            "description": "Detailed redacted OxidePM app specification, runtime state, and resolved launch description.",
            "mimeType": MIME_JSON,
        }),
        json!({
            "uriTemplate": "oxidepm://adapters/{name}",
            "name": "adapter_detail",
            "description": "Detailed OxidePM adapter record, parsed grant and enforcement report, and security audit findings.",
            "mimeType": MIME_JSON,
        }),
    ]
}

/// Read one MCP resource URI, returning either the MCP `resources/read` payload
/// or a JSON-RPC `(code, message)` error.
pub async fn read_resource(daemon: &dyn Daemon, uri: &str) -> Result<Value, (i64, String)> {
    let data = match uri {
        "oxidepm://daemon/status" => fetch_daemon_status(daemon).await.map_err(map_fetch_error)?,
        "oxidepm://apps" => fetch_apps_merged(daemon, None, None, None)
            .await
            .map_err(map_fetch_error)?,
        "oxidepm://adapters" => fetch_adapters_list(daemon, None, None)
            .await
            .map_err(map_fetch_error)?,
        "oxidepm://doctor" => fetch_doctor(daemon).await.map_err(map_fetch_error)?,
        other => {
            if let Some(name) = other.strip_prefix("oxidepm://apps/") {
                if name.is_empty() || name.contains('/') {
                    return Err((
                        ERR_INVALID_PARAMS,
                        format!("invalid app resource URI '{uri}'"),
                    ));
                }
                let selector =
                    parse_single_app_selector(name).map_err(|msg| (ERR_INVALID_PARAMS, msg))?;
                fetch_app_detail(daemon, selector)
                    .await
                    .map_err(map_fetch_error)?
            } else if let Some(name) = other.strip_prefix("oxidepm://adapters/") {
                if name.is_empty() || name.contains('/') || !is_valid_adapter_name(name) {
                    return Err((
                        ERR_INVALID_PARAMS,
                        format!("invalid adapter resource URI '{uri}'"),
                    ));
                }
                fetch_adapter_detail_with_audit(daemon, name)
                    .await
                    .map_err(map_fetch_error)?
            } else {
                return Err((ERR_RESOURCE_NOT_FOUND, format!("resource not found: {uri}")));
            }
        }
    };

    let text = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
    Ok(json!({
        "contents": [{
            "uri": uri,
            "mimeType": MIME_JSON,
            "text": text,
        }]
    }))
}

fn map_fetch_error(err: FetchError) -> (i64, String) {
    if err.is_not_found() {
        (
            ERR_RESOURCE_NOT_FOUND,
            format!("resource not found: {}", err.message),
        )
    } else {
        (ERR_INTERNAL, format!("{}: {}", err.code, err.message))
    }
}
