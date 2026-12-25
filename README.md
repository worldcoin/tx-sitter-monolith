# Tx Sitter Monolith

> ⚠️ **Internal Service — Do Not Expose to the Internet**

**Note that this software is still under development. Use at your own discretion**

An easy to run transaction relayer.

## Quickstart

Copy `.env.example` to `.env` or set `RUST_LOG=info,service=debug` to enable logging.

1. Spin up the database `docker run --rm -e POSTGRES_HOST_AUTH_METHOD=trust -p 5432:5432 postgres`
2. Spin up a chain `anvil --chain-id 31337 --block-time 2`
3. Start the service `cargo run`
4. Visit <http://localhost:3000/swagger> or <http://localhost:3000/rapidoc> to interact with the api. Redoc ui is also available at <http://localhost:3000/redoc> but it's not interactive.

API schema can be downloaded from <http://localhost:3000/schema.json> or <http://localhost:3000/schema.yml>

This will use the `config.toml` configuration.

### Error reporting & debugging

For a better local development experience the `.env.example` enables color-eyre reporting.

But that by default doesn't include the backtrace or code snippets. In order to enable snippets run with `RUST_LIB_BACKTRACE=full`.

## Configuration

The Tx Sitter can be configured in 2 ways:

1. Using the config file, refer to `config.rs` and `config.toml` for more info
2. Using env vars. Every field in the config can also be set via an env var.
   For example the following config

   ```toml
    [service]
    escalation_interval = "1m"

    [server]
    host = "127.0.0.1:3000"
    username = "admin"
    password = "local-dev-password"

    [database]
    connection_string = "postgres://postgres:postgres@127.0.0.1:5432/database"

    [keys]
    kind = "local"
    ```

    Can also be expressed with env vars

    ```
    TX_SITTER__SERVICE__ESCALATION_INTERVAL="1m"
    TX_SITTER__SERVICE__MAX_ESCALATIONS="100"
    TX_SITTER__SERVER__HOST="127.0.0.1:3000"
    TX_SITTER__SERVER__USERNAME="admin"
    TX_SITTER__SERVER__PASSWORD="local-dev-password"
    TX_SITTER__DATABASE__CONNECTION_STRING="postgres://postgres:postgres@127.0.0.1:5432/database"
    TX_SITTER__KEYS__KIND="local"
    ```

Set both server credentials to enable the admin API. When both are absent, the
service still runs and admin requests receive HTTP 401. Docker Compose passes
the two credential environment variables through from the local environment.

### Ethereum relayer funding

Register a dedicated funding relayer and the recipient relayer on the same
Ethereum network in Tx Sitter. Deposit ETH on that network into the funding
relayer's address and use Tx Sitter as the only sender from it. The optional
configuration below enables one funding rule per deployment.

```toml
[service.relayer_funding]
chain_id = 11155111 # Ethereum Sepolia. Use 1 for Ethereum mainnet.
source_relayer_id = "<registered funding relayer ID>"
recipient_relayer_id = "<registered recipient relayer ID>"
minimum_balance_wei = "1000000000000000000"
target_balance_wei = "5000000000000000000"
```

At startup and every five minutes, the service checks the recipient's balance.
Below the minimum, it queues the amount needed to reach the target, provided the
source can cover the transfer and a gas reserve. It waits for the source's
outstanding transactions to be mined before queuing another top-up. Funding
uses the regular transaction queue and only supports recipient accounts without
code. The `relayer_funding.queued` and `relayer_funding.failed` counters track
admission and check failures. Remove the configuration to stop new top-ups.

## Running tests

While you obviously can run tests with

```
cargo test --workspace
```

some tests take quite a long time (due to spinning up an anvil node, sending txs, etc.).

Therefore I recommend [cargo-nextest](https://nexte.st/) as it runs all the tests in parallel. Once installed

```
cargo nextest run --workspace
```

can be used instead.

## Client

Run `./generate_api_client.sh` from the repository root to regenerate `crates/tx-sitter-client`.
The script exports the OpenAPI schema, runs the pinned generator with the templates in
`client-template/`, and applies Clippy fixes and formatting.
