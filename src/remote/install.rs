//! Toolchain installs a member asks for: the asking side names the exact rustup toolchain and
//! its components (and, for a member of another host, a target whose std to add); the serving
//! side installs it with its own rustup, side by side, when its `accept_toolchain_installs` is
//! on (default on). Never a Homebrew toolchain, never a default or a profile changed.

use crate::daemon::state::State;
use crate::remote::peers::SyncFail;
use crate::remote::proto::{NodeId, PeerMsg, PeerReply, Purpose};
use crate::remote::server::PeerConn;
use crate::remote::transport::Link;
use crate::toolchain::{LocalOnly, Toolchain, ToolchainOrigin};
use std::time::Duration;

/// Longest an install may run before the asking side gives up.
pub const INSTALL_MAX: Duration = Duration::from_secs(30 * 60);

/// Ask the member behind `link` (as node `node`) to install `local`'s toolchain. `Err` says
/// why not, with its fix.
pub fn request(link: &Link, node: NodeId, local: &Toolchain) -> Result<(), SyncFail> {
    let (toolchain, components) = rustup_want(local)?;
    // This machine's host's build, also on a peer that runs it emulated.
    let toolchain = format!("{toolchain}-{}", local.host);
    let msg = PeerMsg::InstallToolchain {
        toolchain: toolchain.clone(),
        components,
    };
    Ok(ask(link, node, msg, &toolchain)?)
}

/// Ask the member behind `link` (as node `node`) to install `local`'s release (as its own
/// host's build) and add `target`'s std to it. `Err` says why not, with its fix.
pub fn request_target(
    link: &Link,
    node: NodeId,
    local: &Toolchain,
    target: &str,
) -> Result<(), SyncFail> {
    let (toolchain, components) = rustup_want(local)?;
    let msg = PeerMsg::InstallTarget {
        toolchain: toolchain.clone(),
        components,
        target: target.to_string(),
    };
    Ok(ask(
        link,
        node,
        msg,
        &format!("{toolchain} with the {target} std"),
    )?)
}

/// The rustup toolchain and components that match `local` on another machine; a toolchain
/// that is not a rustup one is [`SyncFail::LocalOnly`].
fn rustup_want(local: &Toolchain) -> Result<(String, Option<Vec<String>>), SyncFail> {
    let origin = crate::toolchain::origin(local);
    if let ToolchainOrigin::Rustup { toolchain } = &origin {
        return Ok((
            crate::setup::want_there(toolchain, &local.release, &local.sysroot),
            crate::setup::wanted_components(&local.sysroot),
        ));
    }
    match LocalOnly::from_origin(&origin, &local.sysroot, &local.release) {
        Some(l) => Err(SyncFail::LocalOnly(l)),
        None => Err(SyncFail::Fix("no rustup toolchain to install".into())),
    }
}

/// Open an install session to the member behind `link` with `msg` (installing `what`) and wait
/// for its answer, heartbeats keeping the session, at most [`INSTALL_MAX`].
fn ask(link: &Link, node: NodeId, msg: PeerMsg, what: &str) -> Result<(), String> {
    let host = link.target().name.clone();
    let (mut s, _) = link
        .connect(Purpose::Install, node, Duration::from_secs(30))
        .map_err(|e| format!("asking {host} to install {what}: {e}"))?;
    s.send(&msg)
        .map_err(|e| format!("asking {host} to install {what}: {e}"))?;
    let deadline = std::time::Instant::now() + INSTALL_MAX;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(format!(
                "{host} took over {INSTALL_MAX:?} installing {what}"
            ));
        }
        match s.recv(left.min(Duration::from_secs(60))) {
            Ok(PeerReply::Installed(r)) => return r,
            Ok(PeerReply::Heartbeat) => {}
            Ok(PeerReply::Refuse(r)) => return Err(format!("{host}: {r}")),
            Ok(other) => return Err(format!("{host} answered the install with {other:?}")),
            Err(e) => return Err(format!("installing {what} on {host}: {e}")),
        }
    }
}

/// Held by an install for another machine: one at a time on this one.
pub(super) static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serve an install session whose first frame is `msg`: `InstallToolchain`, or
/// `InstallTarget`.
pub fn serve(state: &State, conn: PeerConn, msg: PeerMsg) -> anyhow::Result<()> {
    let (toolchain, components, target) = match msg {
        PeerMsg::InstallToolchain {
            toolchain,
            components,
        } => (toolchain, components, None),
        PeerMsg::InstallTarget {
            toolchain,
            components,
            target,
        } => (toolchain, components, Some(target)),
        other => anyhow::bail!("install session opened with {other:?}"),
    };
    let word = |w: &str| {
        !w.is_empty()
            && !w.starts_with('-')
            && w.len() <= 128
            && w.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    if !word(&toolchain) || !components.iter().flatten().all(|c| word(c)) {
        conn.send(&PeerReply::Installed(Err(format!(
            "{toolchain:?} is not a toolchain name rustup takes"
        ))))?;
        return Ok(());
    }
    if let Some(t) = target.as_deref().filter(|t| !word(t)) {
        conn.send(&PeerReply::Installed(Err(format!(
            "{t:?} is not a target name rustup takes"
        ))))?;
        return Ok(());
    }
    let what = match &target {
        Some(t) => format!("{toolchain} with the {t} std"),
        None => toolchain.clone(),
    };
    if !state.cfg().accept_toolchain_installs() {
        conn.send(&PeerReply::Installed(Err(format!(
            "{} does not install toolchains for other machines \
             (accept_toolchain_installs = false): install {what} there",
            state.membership.name()
        ))))?;
        return Ok(());
    }
    // The asker's heartbeats keep the session while another install is under way.
    conn.beating(true);
    conn.waiting(true);
    let res = {
        let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
        tracing::info!("installing toolchain {what} for a member");
        let name = state.membership.name();
        crate::setup::install_toolchain_here(name, &toolchain, components.as_deref()).and_then(
            |()| match &target {
                Some(t) => crate::setup::add_target_here(name, &toolchain, t),
                None => Ok(()),
            },
        )
    };
    conn.waiting(false);
    match &res {
        Ok(()) => tracing::info!("installed toolchain {what}"),
        Err(e) => tracing::warn!("installing toolchain {what}: {e}"),
    }
    conn.send(&PeerReply::Installed(res))?;
    Ok(())
}
