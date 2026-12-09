use serde::Serialize;

use crate::backend::ordered_backend_candidates;
use crate::config::CliArgs;
use crate::session::SessionContext;
use crate::video::{probe_encoders, EncoderProbe};

/// Structured diagnostic output for `ferrumd --probe [--json]`.
#[derive(Debug, Serialize)]
pub struct ProbeReport {
    pub version: &'static str,
    pub session: SessionContext,
    pub recommended_chain: Vec<&'static str>,
    pub video_encoders: Vec<EncoderProbe>,
}

/// Run environment diagnostics and print a report (JSON or human-readable table) to stdout.
pub fn run_probe(ctx: &SessionContext, args: &CliArgs) -> anyhow::Result<()> {
    let chain = ordered_backend_candidates(ctx, args.effective_backend(), args.fallback_virtual);
    let report = ProbeReport {
        version: env!("CARGO_PKG_VERSION"),
        session: ctx.clone(),
        recommended_chain: chain.iter().map(|c| c.as_str()).collect(),
        video_encoders: probe_encoders(),
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!(
        "FerrumDesk (ferrumd v{}) — Linux Desktop Compatibility Probe",
        report.version
    );
    println!("================================================================");
    println!(
        "Host OS          : {} ({})",
        ctx.os_pretty_name, ctx.hostname
    );
    println!("User UID         : {}", ctx.uid);
    println!("Display Server   : {}", ctx.display_server);
    println!("Desktop Env      : {}", ctx.desktop_env);
    if let Some(ref raw) = ctx.raw_xdg_current_desktop {
        println!("XDG_CURRENT_DE   : {raw}");
    }
    println!(
        "X11 DISPLAY      : {}",
        ctx.display.as_deref().unwrap_or("<none>")
    );
    println!(
        "XAUTHORITY       : {}",
        ctx.xauthority
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<none>".into())
    );
    println!(
        "WAYLAND_DISPLAY  : {}",
        ctx.wayland_display.as_deref().unwrap_or("<none>")
    );
    println!(
        "D-Bus Session    : {}",
        ctx.dbus_session_bus_address.as_deref().unwrap_or("<none>")
    );
    println!(
        "PipeWire Runtime : socket={}, libpipewire-0.3.so.0={}",
        yes_no(ctx.has_pipewire_socket),
        yes_no(ctx.has_libpipewire)
    );
    println!(
        "DRM/uinput       : /dev/dri/card*={}, /dev/uinput={}",
        yes_no(ctx.has_drm_device),
        yes_no(ctx.has_uinput_write)
    );
    println!("Virtual (Xvfb)   : {}", yes_no(ctx.has_xvfb));
    println!(
        "Video Encoders   : preference = {:?} (whole-frame H.264; GPU encoders first)",
        args.video_encoder
    );
    for probe in &report.video_encoders {
        let kind = if probe.hardware {
            "hardware"
        } else {
            "software"
        };
        match &probe.status {
            Ok(geometry) => println!("  {:<14} {kind:<8} OK, opened at {geometry}", probe.name),
            Err(reason) => println!("  {:<14} {kind:<8} unavailable: {reason}", probe.name),
        }
    }
    println!(
        "Backend Priority : {}",
        if report.recommended_chain.is_empty() {
            "<none available>".to_string()
        } else {
            report.recommended_chain.join(" -> ")
        }
    );
    if !ctx.discovery_notes.is_empty() {
        println!("Discovery Notes  :");
        for note in &ctx.discovery_notes {
            println!("  - {note}");
        }
    }
    Ok(())
}

fn yes_no(v: bool) -> &'static str {
    if v {
        "yes"
    } else {
        "no"
    }
}
