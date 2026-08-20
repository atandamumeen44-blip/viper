# Your side (Phase next)

1. Alchemy / private Polygon RPC → RPC_URLS
2. openssl rand -hex 32 → new key if needed; fund POL
3. Remix deploy contracts/FlashArb.sol (no constructor args)
4. Railway variables from .env.example
5. DRY_RUN=true for first day; watch logs for each pair
6. DRY_RUN=false when sims look good
7. Optional: ALERT_WEBHOOK_URL (Discord)
