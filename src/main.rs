// Laras (Rust port of FineTune): the menu bar app, and a command line for the same engine.
//
//   laras-rs app                     menu bar app (also what you get with no arguments)
//   laras-rs list                    processes that talk to Core Audio (find bundle ids here)
//   laras-rs devices                 outputs and mics, with the default marked *
//   laras-rs run                     the engine: taps apps according to settings.json
//   laras-rs status                  show settings
//   laras-rs set <bundle> <0-1>      volume, 0.0 to 1.0
//   laras-rs mute|unmute <bundle>
//   laras-rs boost <bundle> <1|2>
//   laras-rs eq <bundle> flat|<10 dB values>   EQ bands 31Hz to 16kHz, each -12 to 12
//   laras-rs route <bundle> default|single <uid>|multi <uid>...   which output devices the app plays on
//   laras-rs reset <bundle>          back to normal, forget the app
//
// set/mute/boost only edit settings.json. A running engine picks the change up within half a second.

mod audio;
mod devices;
mod engine;
mod eq;
mod hud;
mod limiter;
mod login_item;
mod media_keys;
mod settings;
mod tap;
mod ui;
mod widgets;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use settings::{AppSettings, OutputRouting, Settings};

static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_signal: i32) {
    QUIT.store(true, Ordering::SeqCst);
}

const USAGE: &str = "usage: laras-rs [app] | list | devices | run | status | set <bundle> <0-1> | mute <bundle> | unmute <bundle> | boost <bundle> <1|2> | eq <bundle> flat|<10 dB values> | route <bundle> default|single <uid>|multi <uid>... | reset <bundle>";

fn describe(app: &AppSettings) -> String {
    let output = match &app.output {
        OutputRouting::SystemDefault => String::new(),
        OutputRouting::Single(uid) => format!("  output {uid}"),
        OutputRouting::Multi(uids) => format!("  outputs {}", uids.join(", ")),
    };
    format!("volume {:.0}%  boost {}x  {}{output}", app.volume * 100.0, app.boost, if app.muted { "MUTED" } else { "" })
}

/// Loads settings, applies one change, saves them.
fn edit_settings(path: &PathBuf, change: impl FnOnce(&mut Settings) -> Result<String, String>) -> Result<(), String> {
    let mut settings = settings::load(path)?;
    let message = change(&mut settings)?;
    settings::save(path, &settings)?;
    println!("{message}");
    Ok(())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = settings::default_path()?;
    let command = args.first().map(|arg| arg.as_str());
    let bundle = args.get(1).cloned().unwrap_or_default();

    let needs_bundle = matches!(command, Some("set" | "mute" | "unmute" | "boost" | "eq" | "route" | "reset"));
    if needs_bundle && bundle.is_empty() {
        return Err(format!("{} needs an app bundle id (see `laras-rs list`)", command.unwrap_or("")));
    }

    match command {
        Some("list") => {
            for process in audio::describe_processes()? {
                let state = format!("{}{}", if process.is_playing { " playing" } else { "" }, if process.is_capturing { " recording" } else { "" });
                println!("pid {:>6}  {:<40}{state}  output devices {:?}", process.pid, process.bundle_id, process.output_device_ids);
            }
            Ok(())
        }
        Some("devices") => {
            let default_out = devices::default_output().unwrap_or(0);
            let default_in = devices::default_input().unwrap_or(0);
            println!("outputs:");
            for device in devices::output_devices()? {
                let volume = devices::volume(device.id).map_or("no volume control".to_string(), |v| format!("{:.0}%", v * 100.0));
                println!("  {} {:<28} {:?}{}  {volume}  uid {}", if device.id == default_out { "*" } else { " " }, device.name, device.kind(), if device.is_external() { " external" } else { "" }, device.uid);
                for inside in devices::sub_devices(device.id) {
                    let inside_volume = devices::volume(inside.id).map_or("no volume control".to_string(), |v| format!("{:.0}%", v * 100.0));
                    println!("        - {:<26} {inside_volume}", inside.name);
                }
            }
            println!("mics:");
            for device in devices::input_devices()? {
                println!("  {} {:<28}{}", if device.id == default_in { "*" } else { " " }, device.name, if device.is_external() { " external" } else { "" });
            }
            Ok(())
        }
        Some("run") => {
            unsafe {
                libc::signal(libc::SIGINT, handle_signal as *const () as usize);
                libc::signal(libc::SIGTERM, handle_signal as *const () as usize);
            }
            engine::run(&path, &QUIT)
        }
        Some("status") => {
            let settings = settings::load(&path)?;
            if settings.apps.is_empty() {
                println!("no apps set ({})", path.display());
            }
            for (key, app) in &settings.apps {
                println!("{key:<40} {}", describe(app));
            }
            Ok(())
        }
        Some("set") => {
            let volume: f32 = args.get(2).and_then(|value| value.parse().ok()).ok_or("set needs a volume from 0 to 1")?;
            edit_settings(&path, |settings| {
                let app = settings.apps.entry(bundle.clone()).or_default();
                app.set_volume(volume);
                Ok(format!("{bundle}: {}", describe(app)))
            })
        }
        Some("mute") | Some("unmute") => {
            let muted = command == Some("mute");
            edit_settings(&path, |settings| {
                let app = settings.apps.entry(bundle.clone()).or_default();
                app.muted = muted;
                Ok(format!("{bundle}: {}", describe(app)))
            })
        }
        Some("boost") => {
            let boost: u8 = args.get(2).and_then(|value| value.parse().ok()).ok_or("boost needs 1 or 2")?;
            edit_settings(&path, |settings| {
                let app = settings.apps.entry(bundle.clone()).or_default();
                app.set_boost(boost)?;
                Ok(format!("{bundle}: {}", describe(app)))
            })
        }
        Some("eq") => {
            let values = &args[2.min(args.len())..];
            let bands: [f32; eq::BAND_COUNT] = if values == ["flat"] {
                [0.0; eq::BAND_COUNT]
            } else {
                let parsed: Vec<f32> = values.iter().filter_map(|value| value.parse().ok()).collect();
                parsed.try_into().map_err(|_| format!("eq needs flat or {} numbers in dB", eq::BAND_COUNT))?
            };
            edit_settings(&path, |settings| {
                let app = settings.apps.entry(bundle.clone()).or_default();
                app.set_eq_gains(bands);
                Ok(format!("{bundle}: EQ {:?}", app.eq_gains))
            })
        }
        Some("route") => {
            let uids = &args[3.min(args.len())..];
            let routing = match (args.get(2).map(|mode| mode.as_str()), uids) {
                (Some("default"), []) => OutputRouting::SystemDefault,
                (Some("single"), [uid]) => OutputRouting::Single(uid.clone()),
                (Some("multi"), [_, ..]) => OutputRouting::Multi(uids.to_vec()),
                _ => return Err("route needs default, single <uid> or multi <uid>... (uids are in `laras-rs devices`)".to_string()),
            };
            edit_settings(&path, |settings| {
                let app = settings.apps.entry(bundle.clone()).or_default();
                app.output = routing;
                Ok(format!("{bundle}: {}", describe(app)))
            })
        }
        Some("reset") => edit_settings(&path, |settings| {
            settings.apps.remove(&bundle);
            Ok(format!("{bundle}: reset"))
        }),
        None | Some("app") => ui::run_app(path),
        _ => Err(USAGE.to_string()),
    }
}

fn main() {
    if let Err(message) = run() {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}
