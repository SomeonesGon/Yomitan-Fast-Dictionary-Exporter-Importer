mod discover;
mod export;
mod gecko;
mod gui;
mod import;
mod util;

use std::env;
use std::path::Path;

const VERSION: &str = env!("APP_VERSION");
const DEFAULT_COLLECTION_NAME: &str = "yomitan-dictionaries-extracted.json";

struct Args {
    gui: bool,
    profile: Option<String>,
    output: String,
    zips: Option<String>,
    import_json: Option<String>,
    help: bool,
    version: bool,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut parsed = Args {
        gui: false,
        profile: None,
        output: DEFAULT_COLLECTION_NAME.to_string(),
        zips: None,
        import_json: None,
        help: false,
        version: false,
    };
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (name, inline_value) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut take_value = |name: &str| -> Result<String, String> {
            if let Some(value) = inline_value.clone() {
                return Ok(value);
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("Missing value for {name}"))
        };
        match name {
            "--gui" => parsed.gui = true,
            "--profile" => parsed.profile = Some(take_value("--profile")?),
            "--output" => parsed.output = take_value("--output")?,
            "--zips" => parsed.zips = Some(take_value("--zips")?),
            "--import" => parsed.import_json = Some(take_value("--import")?),
            "-h" | "--help" => parsed.help = true,
            "-V" | "--version" => parsed.version = true,
            other => return Err(format!("Unknown argument: {other}\nUse --help for help.")),
        }
        i += 1;
    }
    Ok(parsed)
}

fn print_help() {
    println!(
        "Export Yomitan dictionaries from a Firefox profile with low RAM use.\n\n\
         Usage: yomitan-extract [OPTIONS]\n\n\
         Options:\n\
         \x20 --gui             Open the window interface\n\
         \x20 --profile PATH    Firefox profile folder, storage folder, or path to the IndexedDB .sqlite file\n\
         \x20 --output PATH     Output collection JSON file (default: {DEFAULT_COLLECTION_NAME})\n\
         \x20 --zips DIR        Write one Yomitan dictionary ZIP per dictionary into DIR instead of a collection JSON file\n\
         \x20 --import FILE     Import a Dexie collection JSON file directly into the browser's Yomitan database (close browser first)\n\
         \x20 -h, --help        Show this help\n\
         \x20 -V, --version     Show the version\n\n\
         With no arguments, the window opens when a display is available."
    );
}

fn display_available() -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

fn run() -> Result<(), String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let no_args = raw_args.is_empty();
    let args = parse_args(&raw_args)?;
    if args.help {
        print_help();
        return Ok(());
    }
    if args.version {
        println!("yomitan-extract {VERSION}");
        return Ok(());
    }

    if args.gui || no_args {
        if display_available() {
            match gui::run_gui() {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if args.gui {
                        return Err(format!("Cannot open the window: {err}"));
                    }
                    eprintln!("Could not open the window ({err}). Running without a window.");
                }
            }
        } else if args.gui {
            return Err("Cannot open the window: no display is available.".into());
        }
    }

    let mut log = |line: &str| eprintln!("{line}");
    let sqlite_path = discover::find_database(args.profile.as_deref(), &mut log)?;
    if let Some(import_file) = &args.import_json {
        let json_path = util::expanduser(import_file);
        if !json_path.is_file() {
            return Err(format!(
                "Import JSON file not found: {}",
                json_path.display()
            ));
        }
        log(&format!(
            "Target Yomitan database: {}",
            sqlite_path.display()
        ));
        log(&format!("Importing collection JSON: {}", json_path.display()));
        log("Note: close Firefox/Zen Browser before importing.");
        import::import_collection(&json_path, &sqlite_path, &mut log)?;
        return Ok(());
    }
    if let Some(zips) = &args.zips {
        let output_dir = util::expanduser(zips);
        if output_dir.exists() && !output_dir.is_dir() {
            return Err(format!(
                "ZIP output path is not a directory: {}",
                output_dir.display()
            ));
        }
        log(&format!(
            "Reading Yomitan database: {}",
            sqlite_path.display()
        ));
        log(&format!(
            "Writing dictionary ZIPs to: {}",
            output_dir.display()
        ));
        log("Tip: you can keep Firefox open while the tool runs.");
        export::export_zips(&sqlite_path, &output_dir, &mut log)?;
        return Ok(());
    }

    let output_path = util::expanduser(&args.output);
    if output_path.is_dir() {
        return Err(format!(
            "Output path is a directory: {}",
            output_path.display()
        ));
    }
    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_parents(parent)?;
    }
    log(&format!(
        "Reading Yomitan database: {}",
        sqlite_path.display()
    ));
    log(&format!(
        "Writing collection file: {}",
        output_path.display()
    ));
    log("Tip: you can keep Firefox open while the tool runs.");
    export::export_collection(&sqlite_path, &output_path, &mut log)?;
    let size = std::fs::metadata(&output_path)
        .map(|m| m.len())
        .unwrap_or(0);
    log(&format!(
        "Done. Wrote {} ({size} bytes).",
        output_path.display()
    ));
    Ok(())
}

fn create_parents(parent: &Path) -> Result<(), String> {
    std::fs::create_dir_all(parent)
        .map_err(|err| format!("Could not create folder {}: {err}", parent.display()))
}

fn main() {
    if let Err(message) = run() {
        eprintln!("{message}");
        std::process::exit(1);
    }
}
