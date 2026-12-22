use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use clap::{Parser, Subcommand};
use waytrans_shot::backend::HyprlandBackend;
use waytrans_shot::model::{
    build_jobs, split_command_line, CropMode, JobStatus, MouseButton, Resolution, RunDefaults,
    ShotError,
};
use waytrans_shot::runner::run_jobs;
use waytrans_shot::session::{
    click_session, default_sessions_dir, key_session, layers_session, list_sessions, move_session,
    scroll_session, shot_session, start_session, stop_all_sessions, stop_session,
    SessionStartConfig,
};

#[derive(Parser, Debug)]
#[command(
    name = "waytrans-shot",
    version,
    about = "Launch GUI apps on isolated headless Wayland outputs in parallel, drive keyboard/mouse input, and capture screenshots"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<TopCommand>,

    #[arg(long = "app", value_name = "CMD")]
    apps: Vec<String>,

    #[arg(long, value_name = "PATH")]
    manifest: Option<PathBuf>,

    #[arg(long, value_name = "CMD")]
    sidecar: Option<String>,

    #[arg(long, default_value_t = 500)]
    sidecar_delay_ms: u64,

    #[arg(long)]
    isolate_xdg: bool,

    #[arg(long, default_value = "screenshots")]
    out_dir: PathBuf,

    #[arg(short = 'j', long, default_value_t = 4)]
    jobs: usize,

    #[arg(long, value_enum, default_value_t = CropMode::Output)]
    crop: CropMode,

    #[arg(long, default_value_t = 500)]
    settle_ms: u64,

    #[arg(long, default_value_t = 10000)]
    timeout_ms: u64,

    #[arg(long, value_name = "WxH")]
    resolution: Option<String>,

    #[arg(long)]
    json: bool,
}

#[derive(Subcommand, Debug)]
enum TopCommand {
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
}

#[derive(Subcommand, Debug)]
enum SessionAction {
    Start {
        #[arg(long)]
        name: String,

        #[arg(long = "app", value_name = "CMD")]
        app: String,

        #[arg(long, value_name = "CMD")]
        sidecar: Option<String>,

        #[arg(long, default_value_t = 500)]
        sidecar_delay_ms: u64,

        #[arg(long)]
        isolate_xdg: bool,

        #[arg(long, default_value_t = 500)]
        settle_ms: u64,

        #[arg(long, default_value_t = 10000)]
        timeout_ms: u64,

        #[arg(long, value_name = "WxH")]
        resolution: Option<String>,

        #[arg(long)]
        json: bool,
    },
    Shot {
        #[arg(long)]
        name: String,

        #[arg(long)]
        out: PathBuf,

        #[arg(long, value_enum, default_value_t = CropMode::Output)]
        crop: CropMode,

        #[arg(long)]
        json: bool,
    },
    Key {
        #[arg(long)]
        name: String,

        #[arg(long)]
        key: String,

        #[arg(long, default_value = "")]
        mods: String,

        #[arg(long, default_value_t = 1)]
        repeat: u32,

        #[arg(long, default_value_t = 120)]
        delay_ms: u64,

        #[arg(long, default_value_t = 0)]
        hold_ms: u64,
    },
    Click {
        #[arg(long)]
        name: String,

        #[arg(long)]
        x: f64,

        #[arg(long)]
        y: f64,

        #[arg(long)]
        norm: bool,

        #[arg(long, value_enum, default_value_t = MouseButton::Left)]
        button: MouseButton,

        #[arg(long)]
        double: bool,
    },
    Move {
        #[arg(long)]
        name: String,

        #[arg(long)]
        x: f64,

        #[arg(long)]
        y: f64,

        #[arg(long)]
        norm: bool,
    },
    Scroll {
        #[arg(long)]
        name: String,

        #[arg(long)]
        x: Option<f64>,

        #[arg(long)]
        y: Option<f64>,

        #[arg(long)]
        norm: bool,

        #[arg(long, default_value_t = 0)]
        dx: i32,

        #[arg(long, default_value_t = 0)]
        dy: i32,
    },
    Layers {
        #[arg(long)]
        name: String,

        #[arg(long)]
        json: bool,
    },
    List {
        #[arg(long)]
        json: bool,
    },
    Stop {
        #[arg(long)]
        name: Option<String>,

        #[arg(long)]
        all: bool,
    },
}

fn run_session_action(action: SessionAction) -> Result<bool, ShotError> {
    let sessions_dir = default_sessions_dir();
    let backend = HyprlandBackend::new()?;

    match action {
        SessionAction::Start {
            name,
            app,
            sidecar,
            sidecar_delay_ms,
            isolate_xdg,
            settle_ms,
            timeout_ms,
            resolution,
            json,
        } => {
            let command = split_command_line(&app)?;
            let sidecar_cmd = match sidecar {
                Some(ref raw) => Some(split_command_line(raw)?),
                None => None,
            };
            let res = match resolution {
                Some(ref r) => Some(Resolution::parse(r)?),
                None => None,
            };
            let state = start_session(
                &backend,
                &sessions_dir,
                SessionStartConfig {
                    name,
                    command,
                    sidecar: sidecar_cmd.clone(),
                    sidecar_delay_ms,
                    isolate_xdg: isolate_xdg || sidecar_cmd.is_some(),
                    settle_ms,
                    timeout_ms,
                    resolution: res,
                    env: BTreeMap::new(),
                    sidecar_env: BTreeMap::new(),
                },
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&state)
                        .map_err(|e| ShotError::Session(e.to_string()))?
                );
            } else {
                println!(
                    "STARTED {} output={} ws={} addr={} pid={}",
                    state.name,
                    state.output_name,
                    state.workspace_id,
                    state.window_address,
                    state.app_pid
                );
            }
            Ok(true)
        }
        SessionAction::Shot {
            name,
            out,
            crop,
            json,
        } => {
            let state = shot_session(&backend, &sessions_dir, &name, &out, crop)?;
            if json {
                let payload = serde_json::json!({
                    "name": state.name,
                    "output_path": out,
                    "window_geometry": state.window_geometry,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload)
                        .map_err(|e| ShotError::Session(e.to_string()))?
                );
            } else {
                println!("SHOT {} -> {}", state.name, out.display());
            }
            Ok(true)
        }
        SessionAction::Key {
            name,
            key,
            mods,
            repeat,
            delay_ms,
            hold_ms,
        } => {
            let state = key_session(
                &backend,
                &sessions_dir,
                &name,
                &mods,
                &key,
                repeat,
                delay_ms,
                hold_ms,
            )?;
            println!(
                "KEY {} addr={} key={} repeat={} hold_ms={}",
                state.name, state.window_address, key, repeat, hold_ms
            );
            Ok(true)
        }
        SessionAction::Click {
            name,
            x,
            y,
            norm,
            button,
            double,
        } => {
            let (state, abs_x, abs_y) =
                click_session(&backend, &sessions_dir, &name, x, y, norm, button, double)?;
            println!(
                "CLICK {} abs=({abs_x},{abs_y}) button={button:?} double={double}",
                state.name
            );
            Ok(true)
        }
        SessionAction::Move { name, x, y, norm } => {
            let (state, abs_x, abs_y) = move_session(&backend, &sessions_dir, &name, x, y, norm)?;
            println!("MOVE {} abs=({abs_x},{abs_y})", state.name);
            Ok(true)
        }
        SessionAction::Scroll {
            name,
            x,
            y,
            norm,
            dx,
            dy,
        } => {
            let pos = match (x, y) {
                (Some(px), Some(py)) => Some((px, py)),
                _ => None,
            };
            let state = scroll_session(&backend, &sessions_dir, &name, pos, norm, dx, dy)?;
            println!("SCROLL {} dx={dx} dy={dy}", state.name);
            Ok(true)
        }
        SessionAction::Layers { name, json } => {
            let layers = layers_session(&backend, &sessions_dir, &name)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&layers)
                        .map_err(|e| ShotError::Session(e.to_string()))?
                );
            } else if layers.is_empty() {
                println!("No layer surfaces on session '{name}'.");
            } else {
                for l in layers {
                    println!(
                        "{} level={} ns={} geom={}",
                        l.output_name,
                        l.level,
                        l.namespace,
                        l.rect.to_grim_geometry()
                    );
                }
            }
            Ok(true)
        }
        SessionAction::List { json } => {
            let sessions = list_sessions(&sessions_dir)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&sessions)
                        .map_err(|e| ShotError::Session(e.to_string()))?
                );
            } else if sessions.is_empty() {
                println!("No active sessions.");
            } else {
                for s in sessions {
                    println!(
                        "{} output={} ws={} addr={} pid={} sidecar={:?}",
                        s.name,
                        s.output_name,
                        s.workspace_id,
                        s.window_address,
                        s.app_pid,
                        s.sidecar_pid
                    );
                }
            }
            Ok(true)
        }
        SessionAction::Stop { name, all } => {
            if all {
                let stopped = stop_all_sessions(&backend, &sessions_dir)?;
                println!("STOPPED {} session(s)", stopped.len());
                return Ok(true);
            }
            let target = name.ok_or_else(|| {
                ShotError::InvalidSpec("provide --name <NAME> or --all".to_string())
            })?;
            let state = stop_session(&backend, &sessions_dir, &target)?;
            println!("STOPPED {} ({})", state.name, state.output_name);
            Ok(true)
        }
    }
}

fn run() -> Result<bool, ShotError> {
    let cli = Cli::parse();

    if let Some(TopCommand::Session { action }) = cli.command {
        return run_session_action(action);
    }

    let resolution = match cli.resolution {
        Some(ref r) => Some(Resolution::parse(r)?),
        None => None,
    };

    let sidecar = match cli.sidecar {
        Some(ref raw) => Some(split_command_line(raw)?),
        None => None,
    };

    let defaults = RunDefaults {
        out_dir: cli.out_dir,
        crop: cli.crop,
        settle_ms: cli.settle_ms,
        timeout_ms: cli.timeout_ms,
        resolution,
        sidecar,
        sidecar_delay_ms: cli.sidecar_delay_ms,
        isolate_xdg: cli.isolate_xdg,
    };

    let manifest_raw = match cli.manifest {
        Some(manifest_path) => Some(fs::read_to_string(&manifest_path)?),
        None => None,
    };
    let jobs = build_jobs(manifest_raw.as_deref(), &cli.apps, &defaults)?;

    let backend = HyprlandBackend::new()?;

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_signal = Arc::clone(&cancel);
    let _ = ctrlc::set_handler(move || {
        cancel_signal.store(true, Ordering::SeqCst);
    });

    let run_dir = std::env::temp_dir().join(format!("waytrans-shot-{}", std::process::id()));
    let reports = run_jobs(&backend, jobs, cli.jobs, run_dir, cancel);

    if cli.json {
        let rendered = serde_json::to_string_pretty(&reports)
            .map_err(|e| ShotError::Capture(format!("failed to serialize JSON report: {e}")))?;
        println!("{rendered}");
    } else {
        for r in &reports {
            match r.status {
                JobStatus::Ok => {
                    println!(
                        "OK     {} -> {} ({} shots, {} ms)",
                        r.name,
                        r.output_path.display(),
                        r.screenshots.len(),
                        r.elapsed_ms
                    );
                }
                JobStatus::Failed => {
                    eprintln!(
                        "FAILED {} ({} ms): {}",
                        r.name,
                        r.elapsed_ms,
                        r.error.as_deref().unwrap_or("unknown error")
                    );
                }
            }
        }
    }

    Ok(reports.iter().all(|r| r.status == JobStatus::Ok))
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(2)
        }
    }
}
