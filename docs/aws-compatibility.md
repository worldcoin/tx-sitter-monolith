# AWS compatibility

The existing HTTP listener also serves the AWS-compatible [v2 API](v2-openapi.yaml). Configure `aws_compatibility` to enable it. Clients submit to a relayer or group, look up transactions, and proxy JSON-RPC through the relayer's chain. They should keep a stable transaction ID across retries. The request reserves a nonce and writes the submission in one Postgres transaction.

The dispatcher stores signed bytes before submitting them. A timeout or process restart retries the same bytes. Indexing examines every signed hash for the request, including replacements and late mining after a drop. Disabling a relayer drops its outstanding v2 work. Operators can requeue eligible nonces after resolving the cause. Finalized transaction IDs and results stay available for at least 30 days after the last update.

Managed relayers also get periodic recovery for aged signed transactions and verified gaps in the allocated nonce range. The recovery worker reports backlog and oldest outstanding age. Deploy the compatibility build across the fleet before granting v2 traffic or starting a write worker.

## Configure the API and publishers

Add a private configuration overlay with authorities scoped to the migration slice. Inject real tokens using the deployment's secret configuration.

```toml
[aws_compatibility.callers.bundler]
bearer_tokens = ["replace-with-injected-service-token"]
send_groups = ["wc:wallet-verification"]
transaction_types = ["walletAddressVerification"]

[aws_compatibility.operators.relayer-admin]
bearer_tokens = ["replace-with-injected-operator-token"]
actions = ["assignRelayerGroup", "setIsActiveRelayerGroupMember", "requeue"]
relayer_ids = ["1b908a34-5dc1-4d2d-a146-5eb46e975830"]
group_ids = ["wc:wallet-verification"]

[aws_compatibility.outbox.transactions]
bus = "replace-with-existing-event-bus"
detail_type = "replace-with-deployed-detail-type"

[aws_compatibility.outbox]
relayer_stream_arn = "arn:aws:kinesis:us-east-1:000000000000:stream/replace-with-existing-stream"
```

Add `send_relayers`, `read_relayers`, `rpc_relayers`, and `rpc_methods` as each caller needs them. Use `relayer_names` for operator create and copy targets, and `all_targets = true` only for an operator who can manage every target. Operator requests require a stable `Idempotency-Key`. The AWS runtime identity needs permission to publish to the configured bus and stream and to use the configured relayer keys.

Outbox events are ordered per transaction or relayer and delivered at least once. After resolving a publish failure, an operator can replay the stored event by clearing `failed_at`, resetting `attempts`, and setting `next_attempt_at` to the current time. Preserve its payload and destination. Fetch a deployed EventBridge and Kinesis example before switching consumers to confirm the configured detail type and the data lake's envelope and deduplication fields.

## Adopt a signer

Register the chain and its RPC endpoints in the monolith before adding a signer. Fence its AWS writer and reconcile the old transaction IDs, nonces, and outstanding work, including any queued submissions and callbacks. Configure an `[[aws_compatibility.adopt_relayers]]` entry with the legacy `id`, `name`, `chain_id`, immutable `kms_key_id`, and expected `address`. Carry over the `group_id`, priority and transaction type, `max_l1_gas_price`, `max_l2_gas_price`, and `funding_amount`. Encode uint256 values as hex strings in this configuration.

On startup the monolith verifies the signer address, RPC chain ID, and matching latest and pending nonces. It records the chain nonce as the initial allocator state and creates the relayer disabled and inactive in its group. Enable the relayer through the existing admin API after confirming that the AWS writer is fenced. Activate group membership separately. Adopting a signer creates its monolith record. Historical AWS transaction IDs and pending callback records require reconciliation with the original store during cutover.

If a create or copy command reports `command_pending`, look up its intent in `aws_operator_commands`. KMS keys are created with a `RelayerName` tag containing the stored `key_intent`. If KMS reported an ambiguous result, reconcile the tag and verify the single matching key before recording its immutable key ID in `provisioned_key_id`. Retrying the identical request with the same operator and idempotency key then resumes the command. An existing command result is safe to replay.

## Enable a worker

Each configured job runs on one replica at a time using a Postgres lease. A newly enabled worker can pick up the current slot on startup. Paymaster, funding, and roots use dedicated internal submission identities and the same durable transaction pipeline as v2 clients.

| Worker | Configuration and behavior |
| --- | --- |
| Paymaster observation | Define `[aws_compatibility.jobs.paymaster]` with `chain_id`, `paymaster`, `entry_point`, `relayer_id`, and `tokens`. Observation runs every five minutes and reports EntryPoint deposit, relayer ETH, and fee-token balances. |
| PaymasterSettlement | Set `settlement_enabled = true` after fencing the AWS settlement schedule. Each hourly slot starts at minute 20 UTC. Each token uses `symbol`, `address`, `decimals`, and hex `settlement_threshold`. The World Chain WLD threshold is `0x1043561a8829300000` and USDC is `0x5f5e100`. The worker preflights `settleFees(token, 10000)` and keeps the existing gas floor and buffer. |
| Funding Alerts | Load [aws-funding-alerts.toml](aws-funding-alerts.toml) to install the legacy balance and allowance rules. Register Ethereum, Optimism, and World Chain RPCs. The worker emits the legacy metric keys and tags through the service's DogStatsD recorder every six minutes. Check the effective metric names and tags in Datadog, including any namespace set by the deployment. |
| Automatic relayer funding | Add an `[[aws_compatibility.jobs.automatic_funding]]` entry with `chain_id` and `source_relayer_id` for each funding source. Register the source and recipients with their legacy caps and funding amounts. The source must have a positive L2 cap. This worker runs hourly and reserves transfer value, L2 gas, and L1 data fees before admitting a top-up. |
| Staging Roots | Define `[aws_compatibility.jobs.staging_roots]` with `source_chain_id`, `source_contract`, `destination_chain_id`, `destination_contract`, and `relayer_id`. Use a relayer authorized by the destination contract. The worker checks every ten minutes and submits a changed root through the transaction engine. |

Fence each old schedule before enabling the corresponding write worker. Check accepted jobs, pending attempts, and unresolved events before transferring ownership back. The paymaster settlement, automatic funding, and staging roots modules can be moved independently once their behavior has been verified.
