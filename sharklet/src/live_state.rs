use serde::Serialize;
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Serialize, Default)]
pub struct LiveOpp {
    pub pair: String,
    pub buy_dex: String,
    pub sell_dex: String,
    pub spread_pct: f64,
    pub predicted_net_usd: f64,
    pub size_usd: f64,
    pub status: String,
}

#[derive(Debug, Clone, Default)]
pub struct LiveSnapshot {
    pub opportunities: Vec<LiveOpp>,
    pub last_message: String,
    pub wallet_usd: f64,
    pub circuit_paused: bool,
}

pub type SharedLive = Arc<RwLock<LiveSnapshot>>;

pub fn new_shared() -> SharedLive {
    Arc::new(RwLock::new(LiveSnapshot::default()))
}
