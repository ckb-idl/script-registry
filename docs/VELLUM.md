# Vellum publication receipts

The registry can issue a public CKB Testnet Claim Cell to the publisher of each
new release. This records who published a package version. It conveys no guarantee
of authorship, deployment, script safety or usage. A receipt does not automatically
change a Vellum score.

Both the operator and the [publisher](API.md#optional-vellum-publisher-profiles)
must opt in. Existing profiles default to display only. There is no backfill.

## Operator setup

Stop any older issuer before applying migrations. Review previously failed or
cancelled rows that have transaction hashes for uncertain submissions before
resuming. Run the API once to apply all pending migrations. Keep the signing key outside
the API, repository, logs and container images. Prepare a separate worker process
with these environment variables.

| Variable | Purpose |
| --- | --- |
| `VELLUM_RELEASE_CLAIMS` | Set to `true` on the worker and on each API instance that should offer issuance. |
| `VELLUM_DATABASE_URL` | Private PostgreSQL connection to the same registry database. |
| `VELLUM_CKB_RPC_URL` | Trusted CKB Testnet node with indexer and transaction RPC enabled. |
| `VELLUM_ISSUER_DID` | Registry-controlled, live `did:ckb` issuer. |
| `VELLUM_ISSUER_KEY_FILE` | Private file containing the controller’s 32-byte secp256k1 key as 64 hex characters. Use owner-only permissions on Unix. |
| `VELLUM_DAILY_CLAIM_LIMIT` | Positive maximum number of new drafts signed per rolling 24 hours across the registry. Excess jobs wait. |

Use a dedicated standard secp256k1 sighash wallet with plain CKB cells for
capacity and fees. The recipient controls the claim output. The limit counts
receipts, so budget for variable cell sizes and keep only the intended allowance
in this wallet. The worker trusts the registry database and the configured RPC.
Restrict access to both, including the signed bytes in the queue.

From the repository root, with the worker environment already set, run

```sh
cargo run --manifest-path server/Cargo.toml --release --locked --features vellum-issuer --bin vellum-issuer
```

The worker uses `vellum-sdk` to resolve both DIDs, build and balance the claim,
then the CKB SDK for signing and submission. It checks testnet genesis.
Vellum supplies the public GitHub lookup. The registry owns the issuer DID,
funding, transaction submission and monitoring.

## Processing and recovery

The release transaction queues a row in `vellum_release_claims` only for an
active publisher with one GitHub identity and explicit consent. The worker
rechecks the same identity, consent and current Vellum match. It never switches
the recipient to a different DID. Publication makes no external requests.

The `ckb-idl.release-published.v1` schema hash is
`0xe6e38631218d79e597682399125f7205bdb5957ce7af211afd8c53884eac8789`.
The payload includes only `release_id`, `namespace`, `package`, `version` and
`published_at` in Unix seconds. The nonce is CKB_HASH of the UTF-8 string
`ckb-idl.release-published.v1:<release-uuid>`. Each release has one queue row.

Monitor using a restricted database connection.

```sql
SELECT release_id, status, attempts, retry_at, encode(tx_hash, 'hex') AS transaction
FROM vellum_release_claims
WHERE status <> 'committed'
ORDER BY retry_at;
```

The worker reserves the wallet for one signed transaction at a time. It records
`prepared` with the signed bytes, then commits `submitting` before the first
send. From that point a lost response can mean the node has the transaction.
A retry checks the hash and can only resend the original bytes while consent
is current and the node reports the transaction as unknown.

Withdrawal cancels unsent work. A draft still in `prepared` has never been
sent. If the node reports it as unknown after 24 hours, or the worker reaches
twelve consecutive errors before submission, the worker marks the draft
`failed`, clears its signed bytes and frees the wallet. The transaction hash
remains available for inspection.

Once a send may have occurred, withdrawal, the same timeout or retry exhaustion
stops further sends and leaves the wallet reserved. The worker checks the hash
in `reconciling` across restarts, even if the node loses sight of the transaction.
Commitment or rejection releases the reservation.

If a hash stays unknown, pause the worker and reconcile it against the chain
and the wallet’s inputs. Keep the reservation until the transaction is known
to have committed or can no longer commit. A timeout or missing RPC result
alone is insufficient. Never replace an uncertain transaction. Unsigned jobs
fail after twelve consecutive errors. After correcting the cause, a failed
row without a transaction hash can be returned to `queued` with zero attempts
and `retry_at = now()`.

Stopping the worker pauses processing. Disabling the API flag stops new jobs.

## Testing

The feature-enabled [registry tests](../README.md#validation) use a disposable
database and Redis, local Vellum and CKB servers, and an ephemeral key. They
require no funded wallet or live network.
