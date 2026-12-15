//! The subcommands.

use anyhow::{Context as _, Result, ensure};
use oci_arm_catcher_core::{Api as _, Client, Profile};

use crate::args::{Args, Command, CommonArgs, DiscoverArgs, LaunchArgs};
use crate::exit::UsageError;
use crate::hunt::Mode;
use crate::settings::{self, EnvFile};
use crate::{hunt, mcp, state};

pub fn run(args: &Args) -> Result<()> {
    let (env_path, file) = settings::load_env_file(&args.common)?;
    match &args.command {
        None => catch(&args.launch, &args.common, &file, Mode::Run),
        Some(Command::Run(launch)) => {
            catch(&launch.or(&args.launch), &args.common, &file, Mode::Run)
        }
        Some(Command::DryRun(launch)) => {
            catch(&launch.or(&args.launch), &args.common, &file, Mode::DryRun)
        }
        Some(Command::Resume(launch)) => {
            catch(&launch.or(&args.launch), &args.common, &file, Mode::Resume)
        }
        Some(Command::Check) => check(&args.common),
        Some(Command::Discover(discover)) => self::discover(discover, &args.common, &file),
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

fn catch(launch: &LaunchArgs, common: &CommonArgs, file: &EnvFile, mode: Mode) -> Result<()> {
    let plan = settings::plan(launch, file)?;
    let client = client(common)?;
    let region =
        settings::pick(None, file, "REGION")?.unwrap_or_else(|| "ap-singapore-1".to_owned());
    ensure!(
        client.region() == region,
        "configured REGION must match the OCI profile"
    );
    hunt::run(&client, &plan, file, mode)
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
