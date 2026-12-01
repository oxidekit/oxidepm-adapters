//! Runs in its own process because it sets proxy variables.
mod common;

use std::time::Duration;

use common::{completion, ok_json, serve};
use oxidepm_adapter_explainer::{Endpoint, ModelRequest, OpenAiCompat, Provider};

#[tokio::test]
async fn a_proxy_setting_never_receives_the_request() {
    let proxy = serve(|_| ok_json("proxy was used"));
    let target = serve(|_| ok_json(&completion("direct")));
    let proxy_url = format!("http://127.0.0.1:{}", proxy.port());
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTPS_PROXY",
        "https_proxy",
    ] {
        // SAFETY: this is the only test in this process, set before any client exists.
        std::env::set_var(name, &proxy_url);
    }
    std::env::remove_var("NO_PROXY");
    std::env::remove_var("no_proxy");
    let endpoint = Endpoint::parse(&target.endpoint()).unwrap();
    let client = OpenAiCompat::new(&endpoint, "m", Duration::from_secs(5)).unwrap();
    let reply = client
        .complete(&ModelRequest {
            system: "s",
            user: "u".to_owned(),
            max_output_tokens: 20,
            timeout: Duration::from_secs(5),
        })
        .await
        .unwrap();
    assert_eq!(reply.content, "direct");
    assert_eq!(proxy.connections(), 0);
}
