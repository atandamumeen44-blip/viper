//! Optional webhook alerts (Discord/Telegram-compatible JSON POST)

use tracing::{info, warn};

pub async fn notify(message: &str) {
    let url = match std::env::var("ALERT_WEBHOOK_URL") {
        Ok(u) if !u.is_empty() => u,
        _ => return,
    };
    let body = serde_json::json!({ "content": message, "text": message });
    match reqwest::Client::new()
        .post(&url)
        .json(&body)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => info!("alert sent"),
        Ok(resp) => warn!(status = %resp.status(), "alert webhook non-200"),
        Err(e) => warn!(error = %e, "alert webhook failed"),
    }
}
