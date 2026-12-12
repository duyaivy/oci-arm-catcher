<p align="center"><img src=".github/oci-arm-catcher-256.png" width="128" height="128" alt="oci-arm-catcher icon"></p>

# oci-arm-catcher

[![CI](https://img.shields.io/github/actions/workflow/status/deeplabua/oci-arm-catcher/ci.yml?branch=main&logo=github&label=CI)](https://github.com/deeplabua/oci-arm-catcher/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/oci-arm-catcher?label=crates.io&color=e37933)](https://crates.io/crates/oci-arm-catcher)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Stars](https://img.shields.io/github/stars/deeplabua/oci-arm-catcher?style=flat&logo=github&label=Star)](https://github.com/deeplabua/oci-arm-catcher/stargazers)

**Grab Oracle Cloud's free ARM capacity the moment it appears.** A single,
dependency-free binary that retries `LaunchInstance` for the Always Free
`VM.Standard.A1.Flex` shape until Oracle finally has capacity — then launches
your instance and pings you.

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

Use the [Ubuntu systemd runbook](deploy/README.md) and [configuration template](.env.example).
Build from this checkout with `cargo build --release --locked`. Upstream release binaries and the legacy scripts have their own behavior.

The default request is one private `VM.Standard.A1.Flex` instance in Singapore with 1 OCPU, 6 GB RAM, a 50 GB boot volume and a standard Ubuntu 24.04 ARM64 image. The process allows up to 2,016 launch attempts or seven days at a 300-second capacity retry interval. Change launch settings in the configuration file, subject to the verified Free Tier rules in the runbook.

1. Create the least-privilege Oracle profile and fill in the configuration.
2. Run `oci-arm-catcher check` to test signed OCI reads and `oci-arm-catcher discover --private` to discover image, AD and subnet OCIDs.
3. Run `oci-arm-catcher dry-run` to check the request and usage limits.
4. Run `oci-arm-catcher check-notify` with the Discord Notify credential to discover the tools and verify the `custom` thread.
5. Start the provisioner and, when configured, the independent notification timer.

HTTP 429 uses a 15/30/60/120 minute exponential hold with positive jitter, extended by `Retry-After` when applicable. The fifth consecutive 429 stops provisioning. After a timeout or ambiguous server reply, the journal keeps the same request and token, reconciles OCI instances first, and stops near token expiry. The terminal journal prevents automatic reallocation after reboot. Read the [source review](AUDIT.md) for findings and verification limits.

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

Use the systemd journal in the `oci-arm-catcher` namespace. Logs report OCI request IDs, status and code without the remote error body. The [runbook](deploy/README.md) covers credential checks, outbox delivery and recovery when a pending launch requires operator intervention.

## Development & tests

The core crate handles signing, HTTP transport and OCI response classification. The CLI owns the persistent hunt, Free Tier guard and Discord outbox. The integration fixture uses Python 3 and local loopback only.

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --locked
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
