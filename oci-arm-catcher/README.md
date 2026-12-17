<p align="center"><img src=".github/oci-arm-catcher-256.png" width="128" height="128" alt="oci-arm-catcher icon"></p>

# oci-arm-catcher

[![CI](https://img.shields.io/github/actions/workflow/status/duyaivy/oci-arm-catcher/ci.yml?branch=main&logo=github&label=CI)](https://github.com/duyaivy/oci-arm-catcher/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/oci-arm-catcher?label=crates.io&color=e37933)](https://crates.io/crates/oci-arm-catcher)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Stars](https://img.shields.io/github/stars/deeplabua/oci-arm-catcher?style=flat&logo=github&label=Star)](https://github.com/deeplabua/oci-arm-catcher/stargazers)

A single binary for Oracle Cloud `VM.Standard.A1.Flex` capacity hunts and
in-place resizing. It checks OCI usage, quotas and subscription eligibility
before changing resources and can continue to check posted costs after a
worker exits.

Part of [DeepLab](https://deeplab.tools/products/oci-arm-catcher/) — small, sharp tools that run
locally. Caught your instance? [oci-free-keeper](https://github.com/deeplabua/oci-free-keeper)
tells you how close it is to being reclaimed as idle, and
[oci-free-audit](https://github.com/deeplabua/oci-free-audit) checks that it — and the rest of your
tenancy — stays free.

![oci-arm-catcher in action: two "Out of host capacity" answers, then the instance is created](assets/demo.gif)

<sub>Recorded against a local mock of the OCI API (`assets/demo/`) with a 5-second interval; the real default is 5 minutes.</sub>

If you've ever tried to create a free Ampere A1 instance and hit this,
repeatedly, for days:

```
ServiceError:
  code: InternalError
  message: Out of host capacity.
```

…this is for you. Start it, walk away, get a notification when your instance is
up.

> Works on **macOS, Linux, and Windows**. One binary that talks to the OCI API
> directly. Looking for the original bash / PowerShell scripts? They're in
> [`legacy/`](legacy/).

---

## Deploy this checkout

Build this checkout with Rust 1.92 or newer and a C toolchain. The binary uses your OCI signing profile and talks directly to OCI over HTTPS.

The default request is one `VM.Standard.A1.Flex` instance without a public IPv4 address, with 1 OCPU, 6 GB RAM, a 50 GB boot volume and a standard Ubuntu 24.04 ARM64 image. Either a public or private subnet works with `ASSIGN_PUBLIC_IP=false`. Set it to `true` to request an ephemeral public IPv4 on a public IPv4 subnet. Oracle documents no separate charge for the address. Outbound traffic has a separate 10 TB/month Always Free allowance. [OCI public IPs](https://docs.oracle.com/en-us/iaas/Content/Network/Tasks/assign-public-ip-instance-launch.htm) · [OCI VCN pricing guidance](https://blogs.oracle.com/developers/setting-up-a-virtual-cloud-network-vcn-in-oci) · [Always Free](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm#OutboundDataTransfer)

Catcher defaults to OSP verification of one `FREE_TIER/PROMO` or `PAYG/UPGRADED` subscription. For a least-privilege OCI user whose OSP access is unavailable, an administrator can explicitly select `manual-payg` after checking the plan in the Console. The attestation is bound to the signing profile's tenancy and the home region verified live by OCI, and has a required validity period. An OSP HTTP 404 stops automatic verification. [OSP subscription model](https://docs.oracle.com/en-us/iaas/tools/python/latest/api/osp_gateway/models/oci.osp_gateway.models.SubscriptionSummary.html) · [Manual PAYG setup](deploy/ENV_SETUP.md#2-xác-minh-payg-và-cấu-hình-billing)

Catcher enforces home-region tenancy ceilings of 2 A1 OCPUs, 12 GB RAM and 100 GB combined boot and block storage. It checks both AD and regional A1 quotas for the tenancy and destination compartment. Resize accounts for added OCPUs and RAM, with zero additional storage. Oracle lists separate Always Free allowances of 1,500 OCPU-hours, 9,000 GB-hours of A1 memory per month and 200 GB of eligible storage. PAYG can still incur charges. [Always Free resources](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm)

PAYG requires `BILLING_MONITOR_ENABLED=true`, an explicit `BILLING_CURRENCY` and fresh, usable posted data before every submission. An optional `BILLING_BASELINE` approves exact historical rows in the signing tenancy by UTC day, SKU, resource and decimal amount. The monitor looks back 62 completed UTC days and requires recent observations. Posted data can lag 48 hours. A confirmed unapproved charge blocks future mutations until an operator reviews it and a fresh check passes. Enable the billing timer to keep checking after workers exit. [OCI Cost Analysis](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm) · [OCI Budgets](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/budgetsoverview.htm)

### macOS ARM64

Run these commands from `oci-arm-catcher/`. If you already have a settings file, use its path in the commands. Set `SSH_KEY_FILE` to your SSH public key and use the OCI region in your existing profile. The default state path is `~/Library/Application Support/oci-arm-catcher`. [Configuration guide](deploy/ENV_SETUP.md)

```bash
[ -e catcher.env ] || install -m 0600 .env.example catcher.env
cargo build --release --locked
./target/release/oci-arm-catcher --env-file catcher.env --oci-config "$HOME/.oci/config" check
./target/release/oci-arm-catcher --env-file catcher.env --oci-config "$HOME/.oci/config" dry-run
./target/release/oci-arm-catcher --env-file catcher.env check-notify
```

`check-notify` needs a Discord Notify bearer and validates the tool inputs and the `custom` thread without posting a message. `dry-run` uses read-only OCI requests to verify subscription, home region, subnet, platform image, quotas and billing when enabled.

### Ubuntu VPS

Follow the runbook to install the binary, credentials and systemd units, then enable the provisioner and the separate notification timer. The default hunt runs for up to seven days or 2,016 attempts, with 300 seconds between capacity retries. [Ubuntu systemd runbook](deploy/README.md)

Upgrade an existing VPS in place using the [VPS2 upgrade and rollback procedure](deploy/README.md#6-vps2-upgrade-and-rollback). Named operations retain independent journals. The legacy hunt and its Discord cursor stay at their original paths and remain visible through `status` and the notification worker.

### Hunt, resize and check costs

Use the same `--env-file` and `--oci-config` on every invocation. The following examples assume those common arguments are already part of the command or shell alias.

```bash
oci-arm-catcher dry-run --operation-id first-hunt
oci-arm-catcher prepare --operation-id first-hunt
oci-arm-catcher run --operation-id first-hunt
oci-arm-catcher list-instances
oci-arm-catcher resize --dry-run --operation-id a1-upgrade
oci-arm-catcher status
oci-arm-catcher billing
```

Set `RESIZE_INSTANCE_ID`, `RESIZE_TARGET_OCPUS` and `RESIZE_TARGET_MEMORY_GB` before resize preflight. A live resize uses the same command without `--dry-run`. OCI reboots a running instance for a shape change. The worker verifies the original boot volume, target CPU and RAM, and `RUNNING` state. [OCI instance update](https://docs.oracle.com/en-us/iaas/tools/oci-cli/latest/oci_cli_docs/cmdref/compute/instance/update.html)

For multiple targets, put each target's settings in `resize.d/NAME.env` beside the shared env file. Preview with `resize --resize-profile NAME --dry-run`. On systemd, `oci-arm-catcher-resize@NAME.service` uses the same profile and journal. [Named profiles and billing policy review](deploy/README.md#7-manage-operations-and-recover)

Create a new hunt with a new operation ID and display name. Use `--profile` for a named OCI signing profile and `--env-file` for that profile's compartment, attestation, currency and approvals. On one host, keep the same private state directory for workers acting on the same tenancy. Before running an ambiguous operation again, use `resume --operation-id NAME` to recheck OCI. HTTP 429 uses a persisted 15/30/60/120 minute hold, extended by `Retry-After`. An unconfirmed update stays pending for operator review. [Operation recovery and systemd commands](deploy/README.md#7-manage-operations-and-recover)

## Keeping your instance

After a long hunt, the instance is worth protecting. These are the ways people lose one:

1. **Idle reclamation.** Oracle [may reclaim](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm)
   an Always Free instance it considers idle: over 7 days, CPU (95th percentile), network
   **and** memory utilisation all below 20% (memory counts for A1 only). One metric above 20%
   is enough to stay safe — put the server to real use.
   [oci-free-keeper](https://github.com/deeplabua/oci-free-keeper) reads 7 days of your
   instance's metrics and shows which one keeps it safe, or that none does. The rule is written for Always Free
   accounts: on the PAYG tenancy above, an A1 instance "idle" by that definition since June 2026
   has not been reclaimed — a single observation, not a promise.
2. **The free trial ends.** Anything created during the 30-day trial that is *not* Always Free
   eligible — a bigger shape, A1 beyond the free allowance, extra storage — is stopped when the
   trial ends and deleted later, unless you upgrade to Pay-As-You-Go. Make sure the instance
   fits the Always Free limits below before the trial runs out.
3. **Limits change.** On 15 June 2026 the A1 allowance was halved without notice. On a PAYG
   account an instance above the allowance is not deleted, it starts costing money.
4. **Payment or terms problems.** On PAYG, a failed card payment can get the account suspended;
   any account can be terminated for breaking Oracle's terms (crypto mining is the classic).
5. **Your own mistake.** Terminating an instance deletes its boot volume unless you choose to
   keep it.

What helps:

- **Back up the boot volume.** Always Free includes 5 volume backups (boot and block together).
  A backup survives whatever happens to the instance; you can create a new one from it — and
  catch capacity for it with this tool again.
- **Is it idle?** Run [oci-free-keeper](https://github.com/deeplabua/oci-free-keeper): read-only,
  one line per instance — Safe, Close or At risk against Oracle's idle rule. Exit code 2 means
  at risk, so it fits in a daily cron job.
- **Is it still free?** Run [oci-free-audit](https://github.com/deeplabua/oci-free-audit): a
  read-only check of your tenancy against the Always Free limits and against what Oracle
  actually billed — A1 size, paid shapes, storage, backups, a budget alert. Exit code 0 means
  all free, so it fits in cron.
- **Set a budget alert** (Billing → Budgets, e.g. 1.00 with an email at 100% actual) so a charge
  reaches you the day it starts, not at the end of the month.

The full Always Free compute allowance, for reference: **A1.Flex — 2 OCPU and
12 GB in total** (one instance, or two smaller ones), plus up to two
**E2.1.Micro** (1/8 OCPU, 1 GB) instances, and **200 GB** of block storage
shared by all boot and block volumes. All in your home region.

---

## Logs and troubleshooting

Use the systemd journal in the `oci-arm-catcher` namespace. Logs report OCI request IDs, status, code and a recognized capacity message. The [runbook](deploy/README.md) covers credential checks, outbox delivery and recovery when a pending launch requires operator intervention.

## Development & tests

The core crate handles signing, HTTP transport and OCI response classification. The CLI owns the persistent hunt, Always Free guard and Discord outbox. The integration fixture uses Python 3 and local loopback only.

```bash
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
cargo test --locked
cargo build --release --locked
cargo audit
```

A read-only call against your own account:

```bash
cargo run -- check
```

The README GIFs are recorded with [VHS](https://github.com/charmbracelet/vhs)
against a local mock of the OCI API: `vhs assets/demo/demo.tape`. Tests for the
legacy scripts are described in [`legacy/README.md`](legacy/README.md#tests).

---

## OCI pricing

Check the tenancy's Always Free eligibility and billing in the OCI Console before running. Billing data is delayed. The catcher's safeguards limit what it requests and do not control other activity in the tenancy.

## Contributing

Issues and PRs welcome — especially: more OS/notification backends, smarter
backoff, and region/AD presets. Development happens in a private repository;
accepted PRs are applied there and show up here in the next release commit.

## Support

If `oci-arm-catcher` caught you a free server, two things help a lot:

- ⭐ **[Star the repo](https://github.com/deeplabua/oci-arm-catcher)** — it's how other people fighting "Out of host capacity" find it.
- ☕ **[Buy me a coffee](https://send.monobank.ua/jar/4Hq7auheaa)** — if it saved you some time and you feel like it.

Both are completely optional. The tool is free and always will be.

## License

[MIT](LICENSE)
