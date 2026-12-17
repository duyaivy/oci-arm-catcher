//! The subcommands.

use anyhow::{Context as _, Result, ensure};
use oci_arm_catcher_core::{Api as _, Client, Profile};

use crate::args::{Args, Command, CommonArgs, DiscoverArgs, LaunchArgs};
use crate::exit::UsageError;
use crate::hunt::Mode;
use crate::settings::{self, EnvFile};
use crate::{billing, hunt, mcp, resize, state};

pub fn run(args: &Args) -> Result<()> {
    let (env_path, mut file) = settings::load_env_file(&args.common)?;
    let common = &args.common;
    let resize_profile = common.resize_profile.as_deref();
    if let Some(name) = resize_profile {
        state::validate_operation_id(name)?;
        ensure!(
            !matches!(name, "legacy" | "resize"),
            "legacy and resize are reserved journal names"
        );
        match &args.command {
            Some(
                Command::Resize { .. }
                | Command::Resume { .. }
                | Command::ResolveRejected(_)
                | Command::ListInstances,
            ) => resize::load_profile(&mut file, env_path.as_deref(), name)?,
            Some(Command::Status | Command::Archive) => {}
            _ => {
                anyhow::bail!("--resize-profile requires a resize or operation management command")
            }
        }
    }
    let operation = common.operation_id.as_deref().or(resize_profile);
    let hunt_id = operation.unwrap_or("legacy");
    match &args.command {
        None => catch(&args.launch, common, &file, Mode::Run, hunt_id),
        Some(Command::Run(launch)) => {
            catch(&launch.or(&args.launch), common, &file, Mode::Run, hunt_id)
        }
        Some(Command::Prepare(launch)) => {
            let id = operation.context("prepare requires --operation-id")?;
            catch(&launch.or(&args.launch), common, &file, Mode::Prepare, id)
        }
        Some(Command::DryRun(launch)) => catch(
            &launch.or(&args.launch),
            common,
            &file,
            Mode::DryRun,
            hunt_id,
        ),
        Some(Command::Resume { launch, .. } | Command::ResolveRejected(launch)) => {
            let (id, mode) = match &args.command {
                Some(Command::ResolveRejected(_)) => (
                    operation.context("resolve-rejected requires --operation-id")?,
                    Mode::ResolveRejected,
                ),
                Some(Command::Resume {
                    review_billing_policy: true,
                    ..
                }) => (
                    operation
                        .context("resume --review-billing-policy requires a resize operation ID")?,
                    Mode::ReviewBillingPolicy,
                ),
                _ => (hunt_id, Mode::Resume),
            };
            let dir = state::directory(&file)?;
            let path = state::operation(&dir, id, false)?;
            let s =
                state::read::<state::State>(&path)?.context("operation journal does not exist")?;
            if s.is_resize() {
                resize::run(&regional_client(common, &file)?, &file, mode, id)
            } else {
                ensure!(
                    resize_profile.is_none() && mode != Mode::ReviewBillingPolicy,
                    "resize profile and billing policy review require a resize journal"
                );
                catch(&launch.or(&args.launch), common, &file, mode, id)
            }
        }
        Some(Command::ListInstances) => resize::list(&regional_client(common, &file)?, &file),
        Some(Command::Resize { dry_run, prepare }) => resize::run(
            &regional_client(common, &file)?,
            &file,
            if *dry_run {
                Mode::DryRun
            } else if *prepare {
                Mode::Prepare
            } else {
                Mode::Run
            },
            operation.unwrap_or("resize"),
        ),
        Some(Command::Status) => {
            let dir = state::directory(&file)?;
            let paths = if let Some(id) = operation {
                vec![(id.into(), state::operation(&dir, id, false)?)]
            } else {
                state::operations(&dir)?
            };
            for (id, path) in paths {
                if let Some(s) = state::read::<state::State>(&path)? {
                    println!(
                        "{id} kind={} state={} attempts={} unresolved={} archived={}",
                        if s.is_resize() { "resize" } else { "hunt" },
                        crate::ui::identifier(s.ended.as_deref().unwrap_or("open")),
                        s.attempts,
                        s.unresolved(),
                        s.archived
                    );
                    if let Some((started, request_id)) = s
                        .pending
                        .as_ref()
                        .map(|p| (p.started, p.request_id.as_deref()))
                        .or_else(|| {
                            s.resize
                                .as_ref()?
                                .pending
                                .as_ref()
                                .map(|p| (p.started, p.request_id.as_deref()))
                        })
                    {
                        println!(
                            "  pending_since={} opc_request_id={}",
                            state::timestamp(started),
                            crate::ui::identifier(request_id.unwrap_or("-"))
                        );
                    }
                } else if operation.is_some() {
                    anyhow::bail!("operation journal does not exist");
                }
            }
            Ok(())
        }
        Some(Command::Archive) => {
            let id = operation.context("archive requires --operation-id")?;
            let dir = state::directory(&file)?;
            let _lock = state::lock(&dir, "hunt.lock")?;
            let path = state::operation(&dir, id, false)?;
            let mut s =
                state::read::<state::State>(&path)?.context("operation journal does not exist")?;
            ensure!(
                resize_profile.is_none() || s.is_resize(),
                "resize profile requires a resize journal"
            );
            ensure!(
                s.version == 1 && s.ended.is_some() && !s.unresolved(),
                "archive requires a resolved terminal operation"
            );
            s.archived = true;
            state::write(&path, &s)
        }
        Some(Command::Billing { review }) => {
            billing::poll(&regional_client(common, &file)?, &file, *review)
        }
        Some(Command::Check) => check(common),
        Some(Command::Discover(discover)) => self::discover(discover, common, &file),
        Some(Command::CheckNotify) => mcp::check(&file, env_path.as_deref()),
        Some(Command::Notify) => mcp::flush(&file, env_path.as_deref()),
    }
}

fn client(common: &CommonArgs) -> Result<Client> {
    let path = common
        .oci_config
        .clone()
        .or_else(Profile::default_path)
        .ok_or_else(|| UsageError::new("cannot find your home directory; pass --oci-config"))?;
    state::private(&path, false)?;
    let profile = Profile::load(&path, &common.profile)
        .map_err(|_| UsageError::new("cannot load OCI signing profile"))?;
    state::private(&profile.key_file, false)?;
    oci_arm_catcher_core::connect(&profile).context("could not configure OCI request signing")
}

fn catch(
    launch: &LaunchArgs,
    common: &CommonArgs,
    file: &EnvFile,
    mode: Mode,
    id: &str,
) -> Result<()> {
    let plan = settings::plan(launch, file)?;
    hunt::run(&regional_client(common, file)?, &plan, file, mode, id)
}

fn regional_client(common: &CommonArgs, file: &EnvFile) -> Result<Client> {
    let client = client(common)?;
    let region =
        settings::pick(None, file, "REGION")?.unwrap_or_else(|| "ap-singapore-1".to_owned());
    ensure!(
        client.region() == region,
        "configured REGION must match the OCI profile"
    );
    Ok(client)
}

fn check(common: &CommonArgs) -> Result<()> {
    let client = client(common)?;
    let ads = client.availability_domains()?;
    println!(
        "OK: authenticated to {} as tenancy {}",
        client.region(),
        client.tenancy()
    );
    match client.home_region().ok().flatten() {
        Some(home) if home == client.region() => {
            println!("  home region: {home} (Always Free applies here)")
        }
        Some(home) => println!("{}", not_home_region(client.region(), &home)),
        None => {}
    }
    for ad in ads {
        println!("  availability domain: {}", ad.name);
    }
    Ok(())
}

/// Always Free instances can only be created in the tenancy's home region.
fn not_home_region(region: &str, home: &str) -> String {
    format!(
        "{region} is outside your home region ({home}). Always Free instances can only be \
         created in the home region; set region={home} in ~/.oci/config or pick another --profile."
    )
}

fn discover(args: &DiscoverArgs, common: &CommonArgs, env_file: &EnvFile) -> Result<()> {
    let client = client(common)?;
    let compartment = args
        .compartment_id
        .clone()
        .or_else(|| env_file.get("COMPARTMENT_ID").cloned())
        .unwrap_or_else(|| client.tenancy().to_owned());

    println!(
        "# Region: {} — paste what you need into .env\n",
        client.region()
    );
    println!("COMPARTMENT_ID=\"{compartment}\"");

    let ads = client.availability_domains()?;
    let names: Vec<_> = ads.iter().map(|ad| ad.name.as_str()).collect();
    if names.len() > 1 {
        println!("AVAILABILITY_DOMAINS=\"{}\"", names.join(","));
    } else if let Some(ad) = names.first() {
        println!("AVAILABILITY_DOMAIN=\"{ad}\"");
    }

    let subnets = client.subnets(&compartment)?;
    let visibility = if args.private { "private" } else { "public" };
    if args.private {
        println!("ASSIGN_PUBLIC_IP=false");
    }
    let matching: Vec<_> = subnets
        .iter()
        .filter(|s| s.prohibit_public_ip_on_vnic == Some(args.private))
        .collect();
    match matching.as_slice() {
        [] => println!("# No {visibility} subnet found in this compartment."),
        [only] => println!("SUBNET_ID=\"{}\"", only.id),
        many => {
            println!("# Matching {visibility} subnets (pick one):");
            for (i, s) in many.iter().enumerate() {
                let line = format!("SUBNET_ID=\"{}\"", s.id);
                let name = s.display_name.as_deref().unwrap_or("");
                let cidr = s.cidr_block.as_deref().unwrap_or("");
                if i == 0 {
                    println!("{line}  # {name} {cidr}");
                } else {
                    println!("# {line}  # {name} {cidr}");
                }
            }
        }
    }

    let images = client.a1_images(&compartment, &args.os)?;
    let ubuntu = env_file
        .get("UBUNTU_VERSION")
        .map_or("24.04", String::as_str);
    let prefix = format!("Canonical-Ubuntu-{ubuntu}-aarch64-");
    match images.iter().find(|image| {
        args.os != "Canonical Ubuntu"
            || image
                .display_name
                .as_deref()
                .is_some_and(|name| name.starts_with(&prefix))
    }) {
        Some(image) => println!(
            "IMAGE_ID=\"{}\"  # {}",
            image.id,
            image.display_name.as_deref().unwrap_or(&args.os)
        ),
        None => println!(
            "# No A1 image found for \"{}\"; try --os \"Oracle Linux\"",
            args.os
        ),
    }

    for key in ["id_ed25519.pub", "id_rsa.pub"] {
        let path = oci_arm_catcher_core::expand_home(&format!("~/.ssh/{key}"));
        if path.is_file() {
            // $HOME keeps the line portable; .env parsing expands it.
            println!("SSH_KEY_FILE=\"$HOME/.ssh/{key}\"");
            break;
        }
    }
    println!("OCPUS=1\nMEMORY_GB=6");
    Ok(())
}
