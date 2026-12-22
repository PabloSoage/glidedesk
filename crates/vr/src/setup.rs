//! Adding the driver to SteamVR and taking it out, on the computer that renders.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use driver_glidedesk::config::{self, Config};

/// The driver as it is shipped, next to this program.
fn shipped() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("no folder")?;
    let driver = dir.join("driver").join("glidedesk");
    ensure!(
        driver
            .join("bin")
            .join("win64")
            .join("driver_glidedesk.dll")
            .exists(),
        "the driver should be in {} (keep the files of the .zip together)",
        driver.display()
    );
    Ok(driver)
}

/// Where SteamVR loads it from: a place that stays when the .zip's folder goes.
fn installed() -> PathBuf {
    config::dir().join("vr-driver").join("glidedesk")
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), &target).with_context(|| {
                format!(
                    "writing {} (is SteamVR running? close it first)",
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

/// SteamVR's own tool for its list of drivers.
fn vrpathreg(action: &str, driver: &Path) -> Result<()> {
    let tool = crate::steamvr::runtime()?
        .join("bin")
        .join("win64")
        .join("vrpathreg.exe");
    let status = Command::new(&tool)
        .arg(action)
        .arg(driver)
        .status()
        .with_context(|| format!("running {}", tool.display()))?;
    ensure!(
        status.success(),
        "{} {action} failed ({status})",
        tool.display()
    );
    Ok(())
}

pub fn install(
    gpu: String,
    port: Option<u16>,
    send_mbps: Option<u32>,
    password: Option<String>,
) -> Result<()> {
    let from = shipped()?;
    let mut c = Config::load().unwrap_or_default();
    if !gpu.is_empty() {
        c.gpu = gpu;
    }
    c.port = port.or(c.port);
    c.send_mbps = send_mbps.or(c.send_mbps);
    let password = match password {
        Some(p) => p,
        None => {
            let p = rpassword::prompt_password(
                "Password for the computer with the headset (8 characters or more): ",
            )?;
            if p != rpassword::prompt_password("Again: ")? {
                bail!("the two passwords are different");
            }
            p
        }
    };
    ensure!(
        password.chars().count() >= 8,
        "the password needs 8 characters or more"
    );
    c.set_password(&password);

    let to = installed();
    copy_tree(&from, &to)?;
    // A second registration of the same folder is not an error for SteamVR, but it would
    // be listed twice.
    let _ = vrpathreg("removedriver", &to);
    vrpathreg("adddriver", &to)?;
    c.save()?;
    println!("Done. Start SteamVR here, then on the computer with the headset:");
    println!("  glidedesk-vr connect <this computer> --port {}", c.port());
    println!(
        "Certificate fingerprint of this computer:\n  {}",
        driver_glidedesk::fingerprint()?
    );
    println!("If the Windows firewall asks about vrserver.exe, allow it on private networks.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let to = installed();
    vrpathreg("removedriver", &to)?;
    if to.exists() {
        std::fs::remove_dir_all(&to)
            .context("deleting the driver (is SteamVR running? close it first)")?;
    }
    println!(
        "SteamVR is as it was. The settings stay in {}",
        config::dir().display()
    );
    Ok(())
}
