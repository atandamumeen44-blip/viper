//! On-chain: convert a % of USDC profit → native POL for gas.
//! Default: 5% (GAS_REINVEST_RATE=0.05)

use ethers::prelude::*;
use std::sync::Arc;
use tracing::{info, warn};

abigen!(
    IERC20,
    r#"[
        function approve(address spender, uint256 amount) external returns (bool)
        function balanceOf(address account) external view returns (uint256)
    ]"#
);

abigen!(
    IUniswapV2RouterETH,
    r#"[
        function swapExactTokensForETH(uint amountIn, uint amountOutMin, address[] path, address to, uint deadline) external returns (uint[] amounts)
    ]"#
);

/// Polygon mainnet USDC.e and WMATIC + QuickSwap router
const USDC: &str = "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174";
const WMATIC: &str = "0x0d500B1d8E8eF31E21C99d1Db9A6444d3ADf1270";
const QUICKSWAP_ROUTER: &str = "0xa5E0829CaCEd8fFDD4De3c43696c57F7D7A678ff";

pub struct GasReinvestor<M: Middleware> {
    provider: Arc<SignerMiddleware<M, LocalWallet>>,
    rate: f64,
    enabled: bool,
}

impl<M: Middleware + 'static> GasReinvestor<M> {
    pub fn new(provider: Arc<SignerMiddleware<M, LocalWallet>>) -> Self {
        let rate = std::env::var("GAS_REINVEST_RATE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.05); // 5%
        let enabled = std::env::var("GAS_REINVEST_ONCHAIN")
            .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
            .unwrap_or(true);
        Self {
            provider,
            rate,
            enabled,
        }
    }

    /// `profit_usdc` is human units (e.g. 12.5). Swaps floor(profit * rate * 1e6) USDC → POL.
    pub async fn reinvest_from_profit(&self, profit_usdc: f64) -> Option<H256> {
        if !self.enabled || profit_usdc <= 0.0 || self.rate <= 0.0 {
            return None;
        }
        let usdc_amount = ((profit_usdc * self.rate) * 1e6).floor() as u128;
        // skip dust (< $0.10)
        if usdc_amount < 100_000 {
            return None;
        }

        let usdc: Address = USDC.parse().ok()?;
        let wmatic: Address = WMATIC.parse().ok()?;
        let router_addr: Address = QUICKSWAP_ROUTER.parse().ok()?;
        let wallet = self.provider.address();

        let usdc_c = IERC20::new(usdc, self.provider.clone());
        let router = IUniswapV2RouterETH::new(router_addr, self.provider.clone());

        let amount = U256::from(usdc_amount);
        let bal = usdc_c.balance_of(wallet).call().await.ok()?;
        if bal < amount {
            warn!(%bal, %amount, "USDC balance too low for gas reinvest");
            return None;
        }

        // approve
        match usdc_c.approve(router_addr, amount).send().await {
            Ok(pending) => {
                let _ = pending.await;
            }
            Err(e) => {
                warn!(error = %e, "USDC approve for gas reinvest failed");
                return None;
            }
        }

        let path = vec![usdc, wmatic];
        let deadline = U256::from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs()
                + 120,
        );

        match router
            .swap_exact_tokens_for_eth(amount, U256::zero(), path, wallet, deadline)
            .send()
            .await
        {
            Ok(pending) => match pending.await {
                Ok(Some(receipt)) => {
                    info!(
                        tx = ?receipt.transaction_hash,
                        usdc = usdc_amount as f64 / 1e6,
                        rate = self.rate,
                        "gas reinvest: USDC → POL"
                    );
                    Some(receipt.transaction_hash)
                }
                Ok(None) => {
                    warn!("gas reinvest: no receipt");
                    None
                }
                Err(e) => {
                    warn!(error = %e, "gas reinvest pending failed");
                    None
                }
            },
            Err(e) => {
                warn!(error = %e, "gas reinvest send failed");
                None
            }
        }
    }
}
