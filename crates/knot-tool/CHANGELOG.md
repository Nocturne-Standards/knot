# Changelog

All notable changes to `knot-tool` are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/). Versioning: [docs/versioning.md](../../docs/versioning.md).

## [Unreleased]

### Added

- CLI: node and wallet settings by flag or environment, flag first: `--node-url`
  / `KNOT_NODE_URL` (reads, and `--state` / `--prover` on writes; `https://` or
  loopback `http://`), `--wallet-dir` / `KNOT_RUSK_WALLET_DIR`, `--wallet-address`,
  `--gas-limit`, `--gas-price` next to the existing `KNOT_RUSK_*` variables.
  Defaults are unchanged and the network stays testnet. `KNOT_REGISTRY_ID` and
  `KNOT_PROPOSALS_ID` are documented with them.
- CLI: more ways to give a password, never as an argument: `--password-stdin`
  / `--password-fd N` / `--password-file PATH` for the store,
  `--new-password-*` for `init` and `change-password`, `--wallet-password-*` for
  `rusk-wallet`. One source per secret; files must be mode 0600; fds are Unix
  only. `KNOT_PWD` with `KNOT_ALLOW_ENV_PWD=1` and the prompts keep working. With
  no source and no terminal the command exits 3 instead of waiting.
- CLI: global `--format text|json` (alias `--json`, default from `KNOT_FORMAT`).
  Json mode prints one envelope line `{schema, ok, command, data, notes}` for
  every command, with `data` shapes for reads, previews and write results. See
  the README for the schema.
- CLI: exit codes by failure kind in both modes: 2 usage, 3 secret, 4 confirm
  required (a signing or sending command without `--confirm`, preview in
  `data.preview`), 5 node unreachable, 6 contract panic, 7 digest mismatch, 1
  anything else. A write whose wallet log shows a contract panic now exits 6
  instead of 0.
- CLI: `change-password` re-encrypts the identity store under a new password.
  The current password comes from the prompt or `KNOT_PWD` with
  `KNOT_ALLOW_ENV_PWD=1`; the new one is always prompted for, twice.
- CLI: `sign-digest --signer --digest --domain [--confirm]`, `account list
  [--limit]`, `blob fingerprint`, `proposal approve --expect-digest`, and
  `--nonce` on `proposal create`, `blob create` and `change-account` (the
  last also needs `KNOT_ALLOW_CHANGE_ACCOUNT_NONCE=1`).
- CLI/RPC: `account set-timelock` / `execute-pending` / `cancel-pending`,
  `proposal execute` / `cancel`. Mock ledger shows queued + eta.
- CLI: `evm bootstrap-sign` / `bootstrap-submit` / `action-sign` / `action-args`
  for `KnotEvmRoot` on DuskEVM, one signer per store, partials in a public JSON
  file. `--evm-chain` defaults from the network data. Testnet only, not audited
  yet.
- Chain writes: optional `KNOT_RUSK_ADDRESS`, `KNOT_RUSK_GAS_LIMIT` and
  `KNOT_RUSK_GAS_PRICE` add `--address`, `--gas-limit` and `--gas-price` to the
  `rusk-wallet contract-call`. Unset, the call is unchanged. A value that is not
  a number is refused.
- Lab: intent targets are labelled and blocklisted accounts warn; untrusted text
  is shown and name-checked with `app-core`; a private-testnet loopback skin
  serves `/api/loopback/*`.

### Changed

- `KNOT_PWD` and `RUSK_WALLET_PWD` are read once at startup, before any thread,
  and removed from the process environment. The wallet password is passed to
  `rusk-wallet` on that child only; before, every child inherited it.
- `serve` needs `DEMO_MODE=mock` or `DEMO_MODE=testnet`; unset or unknown is
  refused.
- The digest words are called "fingerprint words", not "mnemonic".
- The Atlas pin hard-fails when unset, and proposal deadlines are capped.
- Testnet node URL, chain id, DuskEVM chain id, labels and blocklist come from
  Dusk's published network data, vendored in `data/dusk-networks/` and
  embedded at build time, instead of constants here. `KNOT_CHAIN_ID` still
  overrides the chain id. No git dependency.
- Contract ids come from `KNOT_REGISTRY_ID` and `KNOT_PROPOSALS_ID`.
- `dusk-core` and `dusk-vm` dev-dependencies move from the rusk git tag to
  crates.io `=1.7.0`.
- Registry diagnostics (`diagnose_quorum`, `account_meta`, `member_key_bytes`) moved
  off-chain: `knot-tool` derives them from `account()` + local BLS verify. On-chain
  ABI keeps only `next_account_id` among scalar probes.

### Removed

- The `nocturne-deployments` pins reader, `NOCTURNE_PINS`, `NOCTURNE_DEPLOYMENTS`
  and the `deployments-crate` feature.
- `pm-resolve` (CLI, UI and RPC) and the `pm_council_resolve` blob kind, peeled
  out of Knot in 2026-08.

## [0.2.0] — 2026-07-24

### Added

- `pm_council_resolve` blob kind + `pm-resolve` UI/CLI (init/push/sign/aggregate against collector).
- `knot-tool --version` (clap from `CARGO_PKG_VERSION`).

### Changed

- Collector client lockstep with collector `0.2.0` wire (`kind` on summaries/bodies).

## [0.1.0] — 2026-07-23

### Added

- Initial registry/proposals tooling + collector Topology B (pre-versioning baseline).
