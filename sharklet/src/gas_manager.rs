// src/gas_manager.rs – tracks POL balance; reinvest rate for post-profit top-ups

use ethers::prelude::*;
use std::sync::Arc;

pub struct GasManager<M: Middleware> {
    wallet: Address,
    provider: Arc<M>,
    pub min_gas_balance_usd: f64,
    pub reinvestment_rate: f64,
    pub max_gas_reinvest_usd: f64,
    pub gas_balance_usd: f64,
}

impl<M: Middleware + 'static> GasManager<M> {
    pub fn new(wallet: Address, provider: Arc<M>) -> Self {
        let rate = std::env::var("GAS_REINVEST_RATE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.20);
        Self {
            wallet,
            provider,
            min_gas_balance_usd: 1.0,
            reinvestment_rate: rate,
            max_gas_reinvest_usd: 100.0,
            gas_balance_usd: 0.0,
        }
    }

    pub async fn update_balance(&mut self, pol_price: f64) -> f64 {
        let balance_wei = self
            .provider
            .get_balance(self.wallet, None)
            .await
            .unwrap_or_default();
        let pol = balance_wei.as_u128() as f64 / 1e18;
        self.gas_balance_usd = pol * pol_price;
        self.gas_balance_usd
    }

    pub fn calculate_gas_to_reinvest(&self, profit_usd: f64) -> f64 {
        if profit_usd <= 0.0 {
            return 0.0;
        }
        (profit_usd * self.reinvestment_rate).min(self.max_gas_reinvest_usd)
    }

    pub fn spend_gas(&mut self, amount_usd: f64) {
        self.gas_balance_usd = (self.gas_balance_usd - amount_usd).max(0.0);
    }

    pub fn add_gas(&mut self, amount_usd: f64) {
        self.gas_balance_usd += amount_usd;
    }

    pub fn needs_refill(&self) -> bool {
        self.gas_balance_usd < self.min_gas_balance_usd
    }
}
