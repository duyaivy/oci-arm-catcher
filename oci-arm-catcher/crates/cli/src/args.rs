//! Command-line arguments.
//!
//! Every launch setting can come from a flag, an environment variable, or the `.env` file the
//! shell scripts use — in that order of precedence — so an existing `.env` keeps working.

use std::path::PathBuf;

use clap::{Args as ClapArgs, Parser, Subcommand};

/// Guarded OCI Ampere A1 provisioning, resize and posted cost monitoring.
#[derive(Debug, Parser)]
#[command(name = "oci-arm-catcher", version)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub launch: LaunchArgs,

    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Retry launching until capacity appears (the default).
    Run(LaunchArgs),
    /// Check that your OCI config and API key work (read-only).
    Check,
    /// Perform a read-only provisioning preflight.
    DryRun(LaunchArgs),
    /// Save a named hunt without starting a worker.
    Prepare(LaunchArgs),
    /// List A1 instances in the configured compartment (read-only).
    ListInstances,
    /// Resize the explicitly selected A1 instance. OCI can reboot it.
    Resize {
        /// Verify OCI state, posted billing and quotas without issuing an update.
        #[arg(long, conflicts_with = "prepare")]
        dry_run: bool,
        /// Save the resize operation without issuing an update.
        #[arg(long)]
        prepare: bool,
    },
    /// Show persistent operation status.
    Status,
    /// Archive a resolved terminal operation while retaining its journal and outbox.
    Archive,
    /// Check posted costs, subscription and tenancy allowance.
    Billing {
        /// Clear an account cost hold after operator review and a fresh successful check.
        #[arg(long)]
        review: bool,
    },
    /// Recheck a blocked operation and reconcile resize results without a mutation.
    Resume {
        #[command(flatten)]
        launch: LaunchArgs,
        /// Accept a changed resize billing policy after fresh verification.
        #[arg(long)]
        review_billing_policy: bool,
    },
    /// Record a rejected request after verifying its outcome with OCI Audit or Support.
    ResolveRejected(LaunchArgs),
    /// Discover and verify Discord Notify MCP, without sending a message.
    CheckNotify,
    /// Drain pending notifications without accessing OCI.
    Notify,
    /// Print the OCIDs you need, as lines ready to paste into .env (read-only).
    Discover(DiscoverArgs),
}

/// Where credentials and settings come from.
#[derive(Debug, Clone, ClapArgs)]
pub struct CommonArgs {
    /// Settings file in KEY=value form [default: ./.env if present].
    #[arg(long, global = true, env = "OCI_ARM_CATCHER_ENV", value_name = "FILE")]
    pub env_file: Option<PathBuf>,

    /// OCI config file [default: ~/.oci/config].
    #[arg(long, global = true, env = "OCI_CONFIG_FILE", value_name = "FILE")]
    pub oci_config: Option<PathBuf>,

    /// Operation ID for a named journal [default: legacy hunt, resize for resize].
    #[arg(long, global = true)]
    pub operation_id: Option<String>,

    /// Named resize settings in resize.d/NAME.env beside the shared env file.
    #[arg(long, global = true)]
    pub resize_profile: Option<String>,

    /// Profile in the OCI config file.
    #[arg(
        long,
        global = true,
        env = "OCI_CLI_PROFILE",
        default_value = "DEFAULT"
    )]
    pub profile: String,
}

impl LaunchArgs {
    /// `run`'s options, each one not given after `run` taken from `before` — the options given
    /// before the subcommand (`oci-arm-catcher --ocpus 2 run`).
    pub fn or(&self, before: &LaunchArgs) -> LaunchArgs {
        LaunchArgs {
            compartment_id: self
                .compartment_id
                .clone()
                .or_else(|| before.compartment_id.clone()),
            availability_domains: self
                .availability_domains
                .clone()
                .or_else(|| before.availability_domains.clone()),
            subnet_id: self.subnet_id.clone().or_else(|| before.subnet_id.clone()),
            assign_public_ip: self.assign_public_ip.or(before.assign_public_ip),
            image_id: self.image_id.clone().or_else(|| before.image_id.clone()),
            ssh_key_file: self
                .ssh_key_file
                .clone()
                .or_else(|| before.ssh_key_file.clone()),
            ocpus: self.ocpus.or(before.ocpus),
            memory_gb: self.memory_gb.or(before.memory_gb),
            display_name: self
                .display_name
                .clone()
                .or_else(|| before.display_name.clone()),
            boot_volume_gb: self.boot_volume_gb.or(before.boot_volume_gb),
            retry_interval: self.retry_interval.or(before.retry_interval),
            max_attempts: self.max_attempts.or(before.max_attempts),
            allow_paid: self.allow_paid || before.allow_paid,
        }
    }
}

/// What to launch. Each flag falls back to the variable of the same name in .env.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct LaunchArgs {
    /// Compartment OCID (the tenancy OCID works).
    #[arg(long, env = "COMPARTMENT_ID", value_name = "OCID")]
    pub compartment_id: Option<String>,

    /// Availability domain(s); comma-separated to rotate one per attempt.
    #[arg(long, env = "AVAILABILITY_DOMAINS", value_name = "AD[,AD...]")]
    pub availability_domains: Option<String>,

    /// Subnet OCID. The subnet must allow public IPs when --assign-public-ip is true.
    #[arg(long, env = "SUBNET_ID", value_name = "OCID")]
    pub subnet_id: Option<String>,

    /// Assign a public IPv4 address [default: false].
    #[arg(long, env = "ASSIGN_PUBLIC_IP", value_name = "true|false")]
    pub assign_public_ip: Option<bool>,

    /// ARM (aarch64) image OCID.
    #[arg(long, env = "IMAGE_ID", value_name = "OCID")]
    pub image_id: Option<String>,

    /// SSH public key file (.pub).
    #[arg(long, env = "SSH_KEY_FILE", value_name = "FILE")]
    pub ssh_key_file: Option<String>,

    /// OCPUs (catcher tenancy ceiling: 2).
    #[arg(long, env = "OCPUS")]
    pub ocpus: Option<f32>,

    /// Memory in GB (catcher tenancy ceiling: 12 GB).
    #[arg(long, env = "MEMORY_GB")]
    pub memory_gb: Option<f32>,

    /// Instance name in the console [default: arm-free-1].
    #[arg(long, env = "DISPLAY_NAME")]
    pub display_name: Option<String>,

    /// Boot volume size in GB [default: Oracle's, 50].
    #[arg(long, env = "BOOT_VOLUME_GB", value_name = "GB")]
    pub boot_volume_gb: Option<u64>,

    /// Seconds between attempts [default: 300].
    #[arg(long, env = "RETRY_INTERVAL", value_name = "SECONDS")]
    pub retry_interval: Option<u64>,

    /// Give up after this many attempts [default: 2016].
    #[arg(long, env = "MAX_ATTEMPTS", value_name = "N")]
    pub max_attempts: Option<u64>,

    /// Obsolete option. Paid provisioning is disabled.
    #[arg(long, hide = true)]
    pub allow_paid: bool,
}

#[derive(Debug, Clone, ClapArgs)]
pub struct DiscoverArgs {
    /// Operating system to find the latest A1 image for.
    #[arg(long, default_value = "Canonical Ubuntu")]
    pub os: String,

    /// Compartment to look in [default: COMPARTMENT_ID, else the tenancy].
    #[arg(long, value_name = "OCID")]
    pub compartment_id: Option<String>,

    /// List private subnets and write ASSIGN_PUBLIC_IP=false.
    #[arg(long)]
    pub private: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_options_go_before_or_after_the_subcommand() {
        for argv in [
            ["oci-arm-catcher", "--profile", "OTHER", "check"],
            ["oci-arm-catcher", "check", "--profile", "OTHER"],
        ] {
            let args = Args::try_parse_from(argv).unwrap();
            assert!(matches!(args.command, Some(Command::Check)));
            assert_eq!(args.common.profile, "OTHER");
        }
    }

    #[test]
    fn launch_options_before_run_are_kept() {
        let args = Args::try_parse_from([
            "oci-arm-catcher",
            "--assign-public-ip",
            "false",
            "--ocpus",
            "2",
            "run",
            "--memory-gb",
            "12",
        ])
        .unwrap();
        let Some(Command::Run(after)) = &args.command else {
            panic!("{args:?}")
        };
        let launch = after.or(&args.launch);
        assert_eq!((launch.ocpus, launch.memory_gb), (Some(2.0), Some(12.0)));
        assert_eq!(launch.assign_public_ip, Some(false));
        // After `run` wins.
        let args = Args::try_parse_from(["oci-arm-catcher", "--ocpus", "2", "run", "--ocpus", "4"])
            .unwrap();
        let Some(Command::Run(after)) = &args.command else {
            panic!("{args:?}")
        };
        assert_eq!(after.or(&args.launch).ocpus, Some(4.0));
    }
}
