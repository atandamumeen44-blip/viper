use ethers::prelude::*;
use ethers::abi::{encode, Token};
use std::sync::Arc;
use std::future::Future;
use tokio::time::{sleep, Duration};
use tracing::{warn, info};

abigen!(
    FlashArb,
    r#"[
        function executeFlashLoan(uint256 amount, bytes params) external
        event ArbExecuted(uint256 profit, uint256 amountIn, address tokenBorrow, address initiator)
    ]"#
);

#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("simulation reverted: {0}")]
    SimulationReverted(String),
    #[error("send failed: {0}")]
    SendFailed(String),
    #[error("no receipt")]
    NoReceipt,
    #[error("nonce error: {0}")]
    NonceError(String),
}

pub struct ArbParams {
    pub buy_router: Address,
    pub sell_router: Address,
    pub token_borrow: Address,
    pub token_mid: Address,
    pub expected_mid_out: U256,
    pub min_profit: U256,
}

pub struct Executor<M: Middleware> {
    contract: FlashArb<SignerMiddleware<M, LocalWallet>>,
    read_provider: Arc<M>,
    max_retries: u32,
    nonce: Option<U256>,
    owner: Address,
}

#[derive(Debug, Clone)]
pub struct ExecutionResult {
    pub tx_hash: H256,
    pub realized_profit_usdc: f64,
    pub gas_used: U256,
    pub gas_cost_usd: f64,
    pub effective_gas_price_gwei: f64,
}

impl<M: Middleware + 'static> Executor<M> {
    pub fn new(
        contract_address: Address,
        wallet: LocalWallet,
        signer_provider: Arc<SignerMiddleware<M, LocalWallet>>,
        read_provider: Arc<M>,
    ) -> Self {
        let owner = wallet.address();
        let contract = FlashArb::new(contract_address, signer_provider);
        Executor {
            contract,
            read_provider,
            max_retries: 3,
            nonce: None,
            owner,
        }
    }

    pub async fn sync_nonce(&mut self) -> Result<(), ExecutorError> {
        let nonce = self
            .read_provider
            .get_transaction_count(self.owner, None)
            .await
            .map_err(|e| ExecutorError::NonceError(format!("{e:?}")))?;
        self.nonce = Some(nonce);
        info!(%nonce, "nonce synced");
        Ok(())
    }

    pub async fn recover_nonce(&mut self) -> Result<(), ExecutorError> {
        warn!("recovering nonce");
        self.sync_nonce().await
    }

    pub fn encode_params(p: &ArbParams) -> Bytes {
        Bytes::from(encode(&[
            Token::Address(p.buy_router),
            Token::Address(p.sell_router),
            Token::Address(p.token_borrow),
            Token::Address(p.token_mid),
            Token::Uint(p.expected_mid_out),
            Token::Uint(p.min_profit),
        ]))
    }

    pub async fn simulate(&self, amount: U256, p: &ArbParams) -> Result<(), ExecutorError> {
        let params = Self::encode_params(p);
        self.contract
            .execute_flash_loan(amount, params)
            .call()
            .await
            .map_err(|e| ExecutorError::SimulationReverted(format!("{e:?}")))?;
        Ok(())
    }

    pub async fn estimate_gas(&self, amount: U256, p: &ArbParams) -> Result<U256, ExecutorError> {
        let params = Self::encode_params(p);
        self.contract
            .execute_flash_loan(amount, params)
            .estimate_gas()
            .await
            .map_err(|e| ExecutorError::SimulationReverted(format!("{e:?}")))
    }

    fn gas_cost_usd(gas_used: U256, price: U256, pol_usd: f64) -> f64 {
        (gas_used.as_u128() as f64 * price.as_u128() as f64 / 1e18) * pol_usd
    }

    pub async fn simulate_and_execute(
        &mut self,
        amount: U256,
        p: &ArbParams,
        pol_usd: f64,
    ) -> Result<ExecutionResult, ExecutorError> {
        let mut last_err = None;
        for attempt in 0..self.max_retries {
            match self.simulate(amount, p).await {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt + 1 < self.max_retries {
                        sleep(Duration::from_millis(150 * 2u64.pow(attempt))).await;
                    }
                }
            }
        }
        if let Some(e) = last_err {
            return Err(e);
        }

        if self.nonce.is_none() {
            self.sync_nonce().await?;
        }

        let params = Self::encode_params(p);
        let mut call = self.contract.execute_flash_loan(amount, params);
        call.tx.set_nonce(self.nonce.unwrap_or_default());

        let pending = match call.send().await {
            Ok(pend) => {
                self.nonce = Some(self.nonce.unwrap_or_default() + 1);
                pend
            }
            Err(e) => {
                let _ = self.recover_nonce().await;
                return Err(ExecutorError::SendFailed(format!("{e:?}")));
            }
        };

        let receipt = pending
            .await
            .map_err(|e| ExecutorError::SendFailed(format!("{e:?}")))?
            .ok_or(ExecutorError::NoReceipt)?;

        let gas_used = receipt.gas_used.unwrap_or_default();
        let eff = receipt.effective_gas_price.unwrap_or_default();
        let gas_cost_usd = Self::gas_cost_usd(gas_used, eff, pol_usd);

        let realized = receipt
            .logs
            .iter()
            .find_map(|log| {
                self.contract
                    .decode_event::<ArbExecutedFilter>(
                        "ArbExecuted",
                        log.topics.clone(),
                        log.data.clone(),
                    )
                    .ok()
            })
            .map(|ev| ev.profit.as_u128() as f64 / 1e6)
            .unwrap_or(0.0);

        Ok(ExecutionResult {
            tx_hash: receipt.transaction_hash,
            realized_profit_usdc: realized,
            gas_used,
            gas_cost_usd,
            effective_gas_price_gwei: eff.as_u128() as f64 / 1e9,
        })
    }

    pub async fn execute_loop<F, Fut>(
        &mut self,
        mut amount: U256,
        mut p: ArbParams,
        max_repeats: u32,
        pol_usd: f64,
        max_loss_usd: f64,
        mut next: F,
    ) -> Vec<Result<ExecutionResult, ExecutorError>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Option<(U256, ArbParams)>>,
    {
        let mut results = Vec::new();
        let mut cum = 0.0f64;
        for i in 0..max_repeats {
            if i > 0 {
                match next().await {
                    Some((a, np)) => {
                        amount = a;
                        p = np;
                    }
                    None => break,
                }
            }
            if cum <= -max_loss_usd {
                break;
            }
            match self.simulate_and_execute(amount, &p, pol_usd).await {
                Ok(r) => {
                    cum += r.realized_profit_usdc - r.gas_cost_usd;
                    results.push(Ok(r));
                }
                Err(e) => {
                    let _ = self.recover_nonce().await;
                    results.push(Err(e));
                    break;
                }
            }
        }
        results
    }
}
