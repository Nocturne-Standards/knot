# knot-tool

Local signing tool + web UI for exercising [`knot-registry`](../knot-registry/README.md)
and [`knot-proposals`](../knot-proposals/README.md) against the real
Dusk testnet — account creation, quorum flows, governance, and the
multi-person propose/approve/finalize path. One binary, two skins: a CLI
(scriptable/headless) and a served local web UI (`serve` subcommand).

**TESTNET ONLY.** Never use with mainnet keys or funds — see "Security model"
below.

## For newcomers

Local signing Lab + web UI for Knot (registry / proposals / collector). Product
docs name: **Knot**.

Architecture and crate interaction diagram:
[docs.nocturne-standards.org — Knot](https://docs.nocturne-standards.org/v1/knot/)
· [source on GitHub](https://github.com/Nocturne-Standards/knot)

Cold-start: `cargo run -p knot-tool -- serve --bind 127.0.0.1:8877` from repo root.

Everything below is lab **Status**, env, and maintainer run notes. Dense on purpose.

## Quick start

From this repo root:

```bash
export RUSK_WALLET_PWD=...   # rusk-wallet keystore password (testnet)
# Optional scripting — both required, or omit both and type the keystore password:
export KNOT_ALLOW_ENV_PWD=1
export KNOT_PWD=...                      # unlocks default identity store (see Security model)

# Shared collector (if you use one) — password is the nginx htpasswd you handed out:
export KNOT_COLLECTOR_URL=https://collector.nocturne-standards.org
export KNOT_COLLECTOR_USER=demo                # collector htpasswd user (not WEN metadata user)
export KNOT_COLLECTOR_PASSWORD=...

DEMO_MODE=mock cargo run -p knot-tool -- serve --bind 127.0.0.1:8877
```

Set `DEMO_MODE=mock` or `DEMO_MODE=testnet`, then open the printed bootstrap URL
(`http://127.0.0.1:8877/?code=…`) — one-shot OTP sets an HttpOnly session cookie;
the secret is never embedded in HTML. Re-running `init` against an existing store
only unlocks + summarizes — it does not wipe identities.

| Env | Purpose |
|---|---|
| `RUSK_WALLET_PWD` | Gas-paying `rusk-wallet` unlock (chain writes) |
| `KNOT_PWD` + `KNOT_ALLOW_ENV_PWD=1` | Local identity keystore; refuse env pwd without the latch |
| `KNOT_COLLECTOR_*` | Optional HTTP Basic Auth client → shared relay |
| `KNOT_RUSK_ADDRESS`, `KNOT_RUSK_GAS_LIMIT`, `KNOT_RUSK_GAS_PRICE` | Optional sender account and gas for chain writes; each adds `--address`, `--gas-limit`, `--gas-price` to `rusk-wallet contract-call` |
| `KNOT_RUSK_WALLET_DIR` | `rusk-wallet` data directory; adds `--wallet-dir` (flag `--wallet-dir`) |
| `KNOT_NODE_URL` | Node for reads, and `--state` / `--prover` for writes (flag `--node-url`); see Node and wallet settings |
| `KNOT_STORE` | Identity store path (same as `--store`) |
| `KNOT_REGISTRY_ID`, `KNOT_PROPOSALS_ID` | Contract ids (see Contract ids below) |
| `KNOT_CHAIN_ID` | Overrides the digest chain id |
| `KNOT_ALLOW_CHANGE_ACCOUNT_NONCE=1` | Latch required for `change-account --nonce` |
| `DEMO_MODE=mock\|testnet` | Required by `serve` |

**Share the collector with co-signers:** give them the three `KNOT_COLLECTOR_*`
values (out of band). They run the same Quick start on their laptop — keys never
leave their machine. Ops detail (htpasswd, nginx, participant checklist): bring
your own reverse-proxy wiring — the collector HTTP API in
`crates/knot-collector/README.md` is the contract.

`knot-tool` covers registry, proposals, and the generic Lab only.

## Contract ids (testnet)

This repo holds no live contract ids. Set the ids of the contracts you run
against in the environment:

```bash
export KNOT_REGISTRY_ID=<64 hex chars>
export KNOT_PROPOSALS_ID=<64 hex chars>
```

A command that needs a contract fails with a message naming the missing
variable. The testnet node URL and chain id come from Dusk's published network
data, vendored in `data/dusk-networks/`. `KNOT_CHAIN_ID` still overrides the
digest chain id.
## Scope

This tool owns both ends of the wire — the contract's own source
(`knot-registry/src/call_types.rs`, included directly via `#[path = ...]`,
see `src/registry_types.rs`) and this client — so it skips the JSON/
data-driver round-trip every other deploy/wire script in this repo uses for
*other* contracts. Args are rkyv-serialized directly in Rust; chain
submission goes two ways:

- **Writes** (`create_account`, `verify_quorum`, `verify_quorum_aggregate`,
  `change_account`, `set_timelock`, `execute_pending`, `cancel_pending`, and the
  proposals calls `create`, `approve`, `finalize`, `execute`, `cancel`): shell
  out to the `rusk-wallet` CLI binary, real testnet transaction, costs gas,
  needs `RUSK_WALLET_PWD` set (unlock password for `rusk-wallet` gas-paying
  writes). Optional `KNOT_RUSK_ADDRESS`, `KNOT_RUSK_GAS_LIMIT` and
  `KNOT_RUSK_GAS_PRICE` add `--address`, `--gas-limit` and `--gas-price` to that
  call; unset, the call is unchanged.
- **Reads** (`account`, `account_meta`, `member_key_bytes`, `next_account_id`,
  …): a direct RUES HTTP call (`POST /on/contracts:<id>/<fn>`) — free, no
  gas, no wallet. Request and response bodies are **raw rkyv bytes** with
  `Content-Type: application/octet-stream` (and a `rusk-version` header),
  same as `agent-pay-lp`. Hex-encoding the request body is wrong: the node
  does not hex-decode it, so a hex ASCII `u64` is parsed as a huge id and
  every `account` lookup returns `None`. See `src/chain.rs`.

## Security model

**Test tooling only — not production key custody.** In production each identity
holds its own key in its own wallet. This local encrypted store exists so
developers can exercise multisig flows; do not treat it as a hardened wallet.

- Every identity's secret key lives only in this process (in memory) or the
  local encrypted keystore file (platform data dir by default, see below) —
  signing happens server-side; the web UI's JS never receives a secret key,
  only names/public keys/messages/signatures.
- Keystore v2: AES-256-GCM with header bytes as associated data; key derived via
  **Argon2id** (64 MiB, t=3, p=4) for new stores. Legacy v1 files (PBKDF2
  600k rounds, JSON plaintext) load once and are silently re-saved as v2.
  Saves are atomic (`tmp` + `rename` + directory fsync; `F_FULLFSYNC` on
  macOS), rotate a `.bak` copy, and create files at mode `0o600` / parent
  `0o700` on Unix. Over-permissive stores are refused on load.
  `identity export <name>` prints a public key for sharing;
  `identity import-pk <name> <pk>` adds a pk-only member. `KNOT_PWD` is honored
  only when `KNOT_ALLOW_ENV_PWD=1` is also set (scripting); otherwise the tool
  refuses the env password with a clear error. Not `rusk-wallet`'s wallet format
  (that's one BIP39-seed wallet — wrong shape for N independently-named
  identities); reuses vetted crates instead of inventing a new format.
- The local RPC (`serve`) binds loopback only — refuses any non-loopback
  address (see `rpc::validate_loopback_bind`). `serve` requires explicit
  `DEMO_MODE=mock` or `DEMO_MODE=testnet`. Session auth: CLI prints a
  one-shot bootstrap URL (`/?code=…`); visiting it sets an HttpOnly
  `SameSite=Strict` session cookie used for `/api/*`. No cookie → `401`.
  `X-Knot-Token` header is optional (tests/scripting only); HTML never
  embeds the session secret.
- `--network testnet` / the testnet RUES base URL are hard-coded, not
  configurable via any flag, env var, or UI control.
- All shelling-out uses argument arrays (`std::process::Command`), never a
  shell string — no injection surface from user-typed message text or names.

## Known caveats

- **Signing scheme**: uses post-hardfork secure `sign`/`sign_multisig`.
  Real testnet is past Aegis/`PreFork` and rejects `sign_insecure` —
  confirmed for this registry (`member_matches=1, sigs_ok=0` under insecure;
  secure `change_account` succeeds). `VM::ephemeral()` unit tests in
  `knot-registry` still sign with `_insecure` because dusk-vm defaults
  host-query policy to `HardFork::PreFork` with no public override — ephemeral
  VM tests cannot reach post-hardfork signing policy without upstream dusk-vm
  support. Matching the test suite's `_insecure` calls in this tool is wrong for
  live testnet.
- **RUES free-reads must use raw bodies** (see Scope). An early client bug
  hex-encoded requests and looked like “stuck `account` not found” /
  upstream lag; that was not a node or contract-state failure.
- **Free-read `verify_quorum` / `verify_quorum_aggregate` / `diagnose_quorum`:**
  the contract function is the same one a transaction calls. It asks the
  host `abi::verify_bls`. A free read is a RUES query
  (`POST /on/contracts:{id}/verify_quorum`), so that host call runs in the
  node's query VM. `dusk-vm`'s `VM::ephemeral()` defaults that host-query
  policy to `HardFork::PreFork`, and secure signatures then fail
  (`sigs_ok=0`) while the same bytes succeed in a real `change_account`
  transaction. The live free-read `false` matches that split. It is not the
  old hex-encoding client bug. Do not use the free read as the test. Send
  the transaction and read the account back. A fix belongs in dusk-vm /
  rusk, so the query path uses the post-hardfork verify policy.

## Status

- **Package version `0.2.0`** — see [CHANGELOG.md](CHANGELOG.md). Policy: [docs/versioning.md](../../docs/versioning.md). `knot-tool --version` prints the same string.
- **Nocturne Lab UI (2026-07-28)** — static HTML uses synced `static/lab/*`
  tokens/layout. Product override: `--you: #2b6cb0` in `static/style.css`.
- **Website demo Lab (2026-07-26)** — `serve` **requires** explicit
  `DEMO_MODE=mock` (in-process `MockLedger` for account/proposal APIs;
  approve still signs the digest with real local BLS; chain submit is skipped
  in mock only) or `DEMO_MODE=testnet` (live chain path). Unset or unknown
  values refuse start. Lab UI on **`:8877`**: cover /
  demo studio / use cases slides; default path is a **five-beat** proposals
  walkthrough (Cast → Form council → Look up → Propose & first approve →
  Threshold & finalize); advanced panels (Setup, Aggregate, Rotate, Unsafe
  UTF-8, Party finder) live in the **developer drawer**. Setup
  works in mock; Aggregate, Rotate, Unsafe UTF-8, and Party finder return 501 in mock — set `DEMO_MODE=testnet` and restart. Public
  story (no hosted signing):
  [`docs.nocturne-standards.org/v1/knot/`](https://docs.nocturne-standards.org/v1/knot/).
- **PM council resolve** — peeled to wen `pm-council-tool` (2026-08-04 public-launch P0).
  Knot no longer ships `pm-resolve` CLI/UI/RPC or `council_resolve_*` in
  `knot-encoding`. Collector may still relay `kind=pm_council_resolve` blobs
  for wen wire compatibility — see `knot-collector` README.
- **Signing preview/confirm (2026-07-24)** — proposal approve, blob sign,
  quorum submit, quorum-agg submit, and change-account submit print the
  fingerprint first; CLI requires `--confirm`; HTTP sign endpoints require
  `"confirm": true` (400 otherwise). UI: Preview → show fingerprint words → confirm →
  Submit. Prefer one signer identity per `serve` process (soft note when
  multiple local signers are requested). Quorum “type any message” lab panels
  remain an **unsafe demo** (arbitrary UTF-8, not a canonical intent) — use
  the five-beat proposals path for real authorizations.
- **`init` + first-run script (2026-07-23)** — `knot-tool init [--name
  alice] [--store path]` creates the local identity store if missing
  (prompts for a new password twice, refuses on mismatch), optionally with
  a first identity; against an existing store it's an idempotent
  unlock-check + summary (never overwrites, never silently adds an
  identity a rerun's `--name` implies). There is no `--serve` flag and no
  first-run wrapper script: run `init`, then `serve`, as two commands.
- **Collector client (2026-07-23)** — `blob push|pull` and `blob sign
  --collector <url> --id <id>` talk to `knot-collector` over plain HTTP
  (no `knot-collector` Cargo dependency — see `src/collector_client.rs`
  module doc). `party list|signup` drives the same server's
  party-finder roster (upsert-only; no leave/DELETE). Credentials are HTTP Basic Auth from
  `KNOT_COLLECTOR_URL`/`_USER`/`_PASSWORD` env vars (no `--user`/
  `--password` flags, so a password never lands in shell history). The
  collector never sees a secret key or an unsigned digest it could forge —
  every signer still gates+recomputes the proposal digest locally before signing.
  Local AC: `cargo test --test collector_roundtrip` (spawns the real
  `knot-collector` binary as its own process, drives a 2-of-3
  push → sign → sign → pull → aggregate over real HTTP).
- **v0.1.0 + M2 file blob (2026-07-23)** — topology B: `blob create|show|sign|
  aggregate|submit-agg` moves a JSON `ProposalBlob` over any BYO channel;
  combiner aggregates `MultisigSignature` and submits one
  `verify_quorum_aggregate`. Local AC:
  `cargo test --test blob_aggregate_local` (builds against registry WASM;
  PreFork insecure sigs). QR deferred. Collector holds no secret keys.
- **M3 fingerprint (2026-07-23)** — `blob show` / `blob fingerprint` /
  `proposal approve` print full-digest hex + 24 fingerprint words (BIP39 list) + safety
  number for out-of-band compare. Hardware keys: research note only (below).
- **M1 intent display (2026-07-23)** — structured `proposal create`
  (target / function / args / deadline), approve recomputes the proposal digest and
  prints **canonical fields first** (refuses on digest mismatch). Web UI
  applies the same gate.
- Against `knot-registry` / `knot-proposals` on Dusk testnet — confirm
  contract IDs with your operator before live writes.

| Check | Result |
|---|---|
| Registry create/query/change_account | Pass |
| Quorum submit + outcome / diagnose surfacing | Pass (free-read verify still untrusted) |
| Scenario web UI (slide Lab + five-beat mock walkthrough) | Pass |
| Proposal create / approve (canonical intent) / finalize+execute | Lab green; live proposals **v0.3.1** deployed+wired 2026-07-28 |
| Adversarial digest mismatch refuse | Pass (`knot-encoding` `gate_blob_for_signing`) |
| Pk-only import + refuse as signer | Pass |
| File/BYO blob 2-of-3 → aggregate → `verify_quorum_aggregate` | Pass (local `VM::ephemeral`) |
| Out-of-band full-digest mnemonic / safety-number | Pass (`knot-encoding` fingerprint tests) |

### Multi-person runbook (two machines)

1. Each person: `identity new <name>` (or import the other's pk for council creation).
2. One operator creates the registry account with everyone's PKs (mix of local + `import-pk`).
3. Anyone: `proposal create --account N --target <32-byte-hex> --function <name> [--args-hex ...] [--deadline N]`.
4. Each member on their own machine: `proposal approve --id ID --signer <me>`
   (prints fingerprint; re-run with `--confirm` to submit) — tool refuses if
   digest ≠ recomputed.
5. Anyone: `proposal finalize --id ID` when approvals ≥ threshold. Delay 0
   runs `call_raw` now; delay > 0 queues until `proposal execute --id ID`.
6. `proposal status --id ID` should show `Executed`, `Queued`, `Cancelled`,
   or `Tombstoned`. Cancel a queue with `proposal cancel --id ID --signer …`.

Same flow is in the web UI "Multi-person — on-chain proposals" panel.

### Out-of-band fingerprint (M3)

Before signing (topology A approve or topology B `blob sign`), co-signers must
compare the printed **full** digest fingerprint on a second channel (call,
Signal, in person) — not via the same machine that handed them the blob:

- `hex` — full `0x` + 64 hex chars
- fingerprint words (`digest_mnemonic` in JSON) — 24 BIP39 English words over the full 32-byte digest; a digest encoding, not a wallet seed
- `safety-number` — grouped decimal of all 256 bits

Never trust a short truncation alone (salt-grinding trap). Compromised
coordinator cannot forge matching fingerprint words for a different intent.

### Hardware keys (research only — no implementation in this plan)

Ledger / similar devices expose BLS12-381 primarily for Ethereum 2.0
validator paths, not as a general clear-signing surface for arbitrary
Dusk/Piecrust contract call payloads. Clear-signing limits (what the device
screen can show vs what our proposal intent preimage needs) are the blocker, not raw key
custody. Intent rendering stays in this tool for now; hardware adoption is a
later product decision if device firmware gains usable BLS clear-signing for
our preimage shape. **No follow-up work in the current suite plan.**

### Monitoring note

Atlas is outside this repo. On Atlas 0.3, `set_service` is immediate. A
service delay lives in [warden](../../docs/warden.md). The live id is in
[Deployments](https://docs.nocturne-standards.org/v1/deployments/).
Replacing the guardian waits `timelock_blocks` inside Atlas. Knot membership
and proposal execution still delay when the registry account's delay is
greater than 0. Operators should alarm on the change *and* on unexpected
silence. Registry `change_account` remains the membership path with built-in
nonce replay protection.

## Usage

### Build

```bash
cd crates/knot-tool
cargo build --release
```

### First run

```bash
cargo run -p knot-tool -- init [--name alice]
cargo run -p knot-tool -- serve [--store path] [--bind 127.0.0.1:8877]
```

`rusk-wallet` and `RUSK_WALLET_PWD` are needed for chain-writing commands,
not for `init` itself. Safe to re-run — `init` against an existing store is
just an unlock-check + summary.

### CLI

```bash
export RUSK_WALLET_PWD=...      # rusk-wallet keystore password (testnet); or --wallet-password-{stdin,fd,file}
# Scripting only — both required or the tool refuses the env password:
export KNOT_ALLOW_ENV_PWD=1
export KNOT_PWD=...    # or omit both to be prompted (init prompts twice on first creation)

knot-tool init --name alice   # creates the store if missing, else unlock-check + summary
knot-tool identity new alice
knot-tool identity list
knot-tool identity export alice
knot-tool change-password      # re-encrypt the store; new password is always prompted twice (never env); .bak rewritten too
# On another machine / store: import a foreign member PK (cannot sign):
# knot-tool identity import-pk bob <base58-or-hex-pk>

knot-tool account create --member alice --member bob --threshold 2
knot-tool account query 0
knot-tool account meta 0
knot-tool account keys 0
knot-tool account next-id
knot-tool account set-timelock --account 0 --blocks 5 --signer alice --signer bob --confirm
knot-tool account execute-pending --account 0
knot-tool account cancel-pending --account 0 --signer alice --signer bob --confirm

# Lab-only unsafe demo — arbitrary UTF-8 message, not a structured intent:
knot-tool quorum submit --account 0 --msg "hello" --signer alice --signer bob  # preview
knot-tool quorum submit --account 0 --msg "hello" --signer alice --signer bob --confirm
knot-tool quorum check --account 0 --msg "hello" --signer alice --signer bob
knot-tool quorum diagnose --account 0 --msg "hello" --signer alice --signer bob
knot-tool quorum-agg submit --account 0 --msg "hello" --signer alice --signer bob  # preview
knot-tool quorum-agg submit --account 0 --msg "hello" --signer alice --signer bob --confirm

knot-tool change-account submit --account 0 \
  --new-member alice --new-member carol --new-threshold 2 \
  --signer alice --signer bob   # preview fingerprint
knot-tool change-account submit --account 0 \
  --new-member alice --new-member carol --new-threshold 2 \
  --signer alice --signer bob --confirm
# optional: --nonce N to bypass account free-read when diagnosing

# Multi-person proposals (after deploy + `init_data`, `init_registry`, then `set_authorized_account`)
knot-tool proposal create --account 0 \
  --target <32-byte-hex-ContractId> --function set_value --args-hex <rkyv-hex>
knot-tool proposal approve --id 0 --signer alice            # preview fingerprint
knot-tool proposal approve --id 0 --signer alice --confirm  # sign + submit
knot-tool proposal approve --id 0 --signer bob --confirm
knot-tool proposal status --id 0
knot-tool proposal finalize --id 0
knot-tool proposal execute --id 0
knot-tool proposal cancel --id 0 --signer alice --signer bob --confirm

# Sign a 32-byte digest. Prints signer, domain, and digest, then asks.
# Refuses an empty domain and any digest that is not 32 bytes.
knot-tool sign-digest --signer alice --digest <64-hex-chars> --domain MYAPP/ACTION/v1 --confirm

# Topology B — file / BYO channel (QR deferred). Move the JSON between machines.
knot-tool blob create --out proposal.json --committee-id 0 --threshold 2 \
  --target <32-byte-hex> --function milestone_release --args-hex <hex>
knot-tool blob show proposal.json
# Machine A:
knot-tool blob sign --file proposal.json --signer alice --out proposal.json --confirm
# Machine B (after receiving the file):
knot-tool blob sign --file proposal.json --signer bob --out proposal.json --confirm
knot-tool blob aggregate proposal.json
knot-tool blob submit-agg --file proposal.json --account 0

# Topology B via knot-collector (untrusted relay — no keys held server-side).
export KNOT_COLLECTOR_URL=http://127.0.0.1:8899
export KNOT_COLLECTOR_USER=...       # optional; omit for no Basic Auth
export KNOT_COLLECTOR_PASSWORD=...   # optional
knot-tool blob push --file proposal.json           # prints the content-addressed id
knot-tool blob sign --id <id> --signer alice --confirm
knot-tool blob sign --id <id> --signer bob --out proposal.json --confirm
knot-tool blob pull --id <id> --out proposal.json
knot-tool blob aggregate proposal.json

# PM council resolve → wen pm-council-tool (not knot-tool)

knot-tool party signup --name alice --pk <base58-or-hex-pk>
knot-tool party list
# (no party leave — collector roster is upsert-only; clear the DB to remove a row)
```

Writes print `=== fn: tx included/propagated ===` or `=== fn: FAIL (contract panic) ===`
plus any `Panic: ...` line (governance counters). Quorum submit also runs a
free-read diagnose/check follow-up and warns when it looks untrusted.
`--store <path>` (global flag) or `KNOT_STORE` overrides the default keystore
location (platform data dir; legacy `~/.knot/identities.dat` read fallback).

### Node and wallet settings

Defaults are unchanged. Each flag is global and beats its environment variable.

| Setting | Flag | Environment | Effect |
|---|---|---|---|
| Node | `--node-url URL` | `KNOT_NODE_URL` | Reads (RUES, GraphQL) go to this node; writes get `--state URL --prover URL`. `https://`, or `http://` on loopback only. A warning is printed (or put in `notes`). Default: the node in the vendored testnet data |
| Wallet directory | `--wallet-dir PATH` | `KNOT_RUSK_WALLET_DIR` | `rusk-wallet --wallet-dir PATH` |
| Wallet profile (sender address) | `--wallet-address ADDR` | `KNOT_RUSK_ADDRESS` | `contract-call --address ADDR` |
| Gas | `--gas-limit N`, `--gas-price N` | `KNOT_RUSK_GAS_LIMIT`, `KNOT_RUSK_GAS_PRICE` | `contract-call --gas-limit/--gas-price` |
| Contract ids | none | `KNOT_REGISTRY_ID`, `KNOT_PROPOSALS_ID` | 64 hex chars each; a command that needs one names the missing variable (exit 1) |

The network itself stays `testnet`: `rusk-wallet` is always called with
`--network testnet`, and the chain id and DuskEVM chain id come from the testnet
data (`KNOT_CHAIN_ID` still overrides the digest chain id). `--node-url` points
at another node of the same testnet, for example a local one; it is not a way to
reach another network. Wallet passwords are in Password input below.

### Password input

Three secrets, each with at most one source. **No flag takes the password as a
value**, so a password never lands in argv, shell history or `ps`.

| Secret | Flags | Environment | Prompt |
|---|---|---|---|
| Identity store | `--password-stdin`, `--password-fd N`, `--password-file PATH` | `KNOT_PWD`, honoured only with `KNOT_ALLOW_ENV_PWD=1` | yes, on a terminal |
| New store password (`change-password`, and `init` when creating) | `--new-password-stdin`, `--new-password-fd N`, `--new-password-file PATH` | never (`init` alone also takes `KNOT_PWD` as before) | yes, asked twice |
| `rusk-wallet` keystore | `--wallet-password-stdin`, `--wallet-password-fd N`, `--wallet-password-file PATH` | `RUSK_WALLET_PWD` | no |

- Order: flag, then environment, then prompt. With no source and no terminal the
  command fails with `secret_missing` (exit 3) instead of waiting.
- Stdin, fd and file are read one line, byte by byte. One trailing `\n` or
  `\r\n` is removed, nothing else. An empty line, a line over 4096 bytes and
  non-UTF-8 are refused.
- Every secret flag you pass is read at startup, in the order store, new, wallet,
  even when the command does not need it, so a shared stream always hands out
  its lines in that order. `--password-stdin` on a terminal is refused (the typed
  password would echo); omit the flag to be prompted. fds are close-on-exec.
- Two secrets on stdin: one line each, in the order store, new, wallet. For
  example `change-password --password-stdin --new-password-stdin` reads the old
  password, then the new one. Prefer an fd or a file when a program drives this.
- A password file must be a regular file with mode 0600 or tighter (`chmod 600`),
  owned by you, or the tool refuses it. FIFOs and devices are refused. The check is skipped on Windows.
- `--*-fd` takes an already open descriptor of 3 or higher and is **Unix only**.
  On Windows use stdin or a file.
- Two sources for one secret is a usage error (exit 2).
- The environment is latched first thing in `main`, before any thread starts:
  `KNOT_PWD` and `RUSK_WALLET_PWD` are moved into zeroized memory and removed
  from the process environment, so no child process inherits them. The wallet
  password reaches `rusk-wallet` only through that one child's environment.
  `/proc/<pid>/environ` of the running process still shows the original block;
  that is an operating-system limit, so prefer stdin, an fd or a file when it
  matters.
- Errors name the source ("file /x: mode 644 is too open"), never the value.
- `KNOT_COLLECTOR_PASSWORD` is unchanged for now (read by the collector client).

```bash
printf '%s\n' "$PASSWORD" | knot-tool --password-stdin identity list
knot-tool --password-file ~/.config/knot/store.pw --wallet-password-file ~/.config/knot/wallet.pw \
  proposal finalize --id 0
knot-tool --password-fd 3 identity list 3< ~/.config/knot/store.pw
```

### Machine-readable output (`--json`)

Every CLI command takes `--format text|json` (global; `--json` is the same as
`--format json`). `KNOT_FORMAT=json` sets the default; a flag wins. Text is the
default and unchanged. `serve` is a server: it prints its envelope only when it
exits.

In json mode stdout is exactly one compact line, an envelope:

```json
{"schema":1,"ok":true,"command":"proposal.status","data":{"found":true,"id":0,"status":"Open","approvals":[]},"notes":[]}
{"schema":1,"ok":false,"command":"proposal.approve","error":{"kind":"confirm_required","message":"..."},"data":{"preview":{}},"notes":[]}
```

- `command` is the dotted command name (`account.next-id`, `quorum-agg.submit`,
  `sign-digest`). It is `null` when the arguments did not parse.
- `notes` holds the hints and warnings text mode prints (`hint:`, `warning:`).
  Human text is not printed in json mode.
- `data` carries the same facts the text view prints. New fields may be added
  within `schema:1`; removing or retyping one bumps `schema`.
- On an error `data` is present when there is a preview or a write log.

`error.kind` and exit codes (the exit code is the same in text mode):

| Exit | `error.kind` | Meaning |
|---|---|---|
| 0 | - | ok (a read of something that does not exist is still 0 with `"found":false`) |
| 1 | `internal`, `not_found` | anything else; `not_found` is a missing identity, account or proposal on a command that needs it |
| 2 | `usage` | bad arguments (clap's own code), bad `KNOT_FORMAT` |
| 3 | `secret_missing`, `secret_wrong` | a password is missing or wrong |
| 4 | `confirm_required` | a signing or sending command ran without `--confirm`; the preview is in `data.preview` |
| 5 | `node_unreachable` | could not connect to the node (any HTTP connect failure, the collector included, until the collector gets its own code) |
| 6 | `contract_panic` | the wallet log shows a contract panic; `data` has the log |
| 7 | `digest_mismatch` | the digest on chain or in a file does not match the recomputed one |

Write commands (`account create`, `proposal finalize`, ...) return
`{label, outcome:"ok"|"panic"|"unknown", tx_hash, tx_status, panic, log}`.
`ok` is true only when `outcome` is `ok`; `unknown` means the wallet log showed
no known result, so check the chain before retrying.

Examples:

```bash
knot-tool --json identity list
# data: {"identities":[{"name","kind":"signing"|"pk-only","pk_base58","pk_hex"}]}
knot-tool --json account query 0
# data: {"found","account_id","threshold","nonce","timelock_blocks","members_len","pending_execute_at","members":[{"pk_base58","pk_hex"}]}
knot-tool --json proposal approve --id 0 --signer alice          # exit 4
# data.preview: {"intent":{chain_id,epoch,committee_id,nonce,target,function,call_args,deadline},"digest","fingerprint":{hex,words,safety_number}}
knot-tool --json proposal approve --id 0 --signer alice --confirm
```

### DuskEVM

Status: testnet only, not audited yet.

These commands let a council whose members each keep their own identity
store publish the council's member set to `KnotEvmRoot` on DuskEVM, then
sign actions that `KnotEvmRoot.checkAction` accepts. Signatures travel in
one JSON file of public data (keys and signatures only). Each member runs
the sign command on their own machine with their own `--store`, then
passes the file on. Every command shows a preview; signing and submitting
need `--confirm`.

```bash
# 1. Publish the member set. Members, threshold and nonce are read from the
#    registry named by KNOT_REGISTRY_ID. The receiver is the KnotEvmRoot address the
#    registry was set up with (init_evm_root_receiver).
knot-tool --store <my-store> evm bootstrap-sign --account 0 \
  --receiver 0x<KnotEvmRoot> --signer alice --file bootstrap.json            # preview
knot-tool --store <my-store> evm bootstrap-sign --account 0 \
  --receiver 0x<KnotEvmRoot> --signer alice --file bootstrap.json --confirm
# ... next member signs the same file ...
knot-tool evm bootstrap-submit --file bootstrap.json             # preview
knot-tool evm bootstrap-submit --file bootstrap.json --confirm   # sends publish_bootstrap_root

# 2. Sign an action. Check the root first:
#    cast call <root> "membersRoot(uint64)(bytes32)" 0  (must match the preview)
#    cast call <root> "rotationNonce(uint64)(uint64)" 0
knot-tool --store <my-store> evm action-sign --account 0 --root 0x<KnotEvmRoot> \
  --evm-chain 745 --rotation-nonce 0 --consumer 0x<caller> \
  --digest 0x<32 bytes> --signer alice --file action.json --confirm
# ... next member signs the same file ...
knot-tool evm action-args --file action.json   # prints the cast send line
```

The tool refuses to add a signature to a file from a different round
(account, nonce, receiver or root, consumer, digest, members or message
differ), a signer who is not a member, and a second signature from the
same member. Submit and `action-args` check the threshold and verify
every signature locally first. `bootstrap-submit` also refuses when the
account changed since signing (a `change_account` moves the nonce, so
the signatures would no longer count).

`checkAction` must be sent by the consumer address, since it is bound
into the signed message. The member set is the account's set on DuskDS
when signing; it has to be the set the root holds. After a
`change_account` on DuskDS, the root keeps its old set until it is
rotated, and `action-args` warns when they differ.

### Web UI

```bash
knot-tool serve --bind 127.0.0.1:8877
```

Prints a loopback bootstrap URL (`http://127.0.0.1:8877/?code=…`) — open it
once to set the HttpOnly session cookie. `X-Knot-Token` is optional for
tests; the session secret is never embedded in served HTML.

The UI matches the Agent Pay demo visual language (Literata/Sora, cream/sky)
as **three slides**: cover → demo studio → use cases. Set
`DEMO_MODE=mock` or `DEMO_MODE=testnet` before `serve`. In the
studio, **Start walkthrough** runs the **five-beat** proposals path
(Cast → Form council → Look up → Propose & first approve → Threshold &
finalize) — creates alice/bob/carol, prefills fields, and advances on
success. A shared narrator updates per beat; each beat has a green
“Values to enter” card.

Advanced panels live in the **developer drawer** (not the default path):
**Setup** (keystore unlock status + collector URL from server-side
`KNOT_COLLECTOR_*` — browser never sees the Basic Auth password —
and first identity create), Aggregate verify, Rotate, Unsafe UTF-8,
**Party finder** (signs a local identity's *public* key up to the
collector roster via `/api/party`; multi-select prefills Form council;
roster is discovery only). Aggregate / Rotate / Unsafe / Party return 501
in mock (Setup does not). PM resolve was removed (see above).

*(Historical: the Lab used to be ten chapter tabs with Setup as the
default landing tab and Party finder as “chapter 8”; that tab strip is
gone — beats + drawer replaced it.)*

## Explicitly out of scope (this pass)

- Hosted / public Multisig Lab or signing subdomain (public docs only:
  [`docs.nocturne-standards.org/v1/knot/`](https://docs.nocturne-standards.org/v1/knot/)).
- Dusk Wallet Extension / Dusk Connect `dusk_signMessage` integration as an
  alternative signer — still unverified whether the real extension
  implements it and in what byte format.
- A polished `ratatui` TUI — plain CLI subcommands cover the
  scriptable/headless path today.
