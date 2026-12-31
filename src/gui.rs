//! A small window that finds Yomitan and runs the export.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use std::time::Duration;

use eframe::egui;
use rfd::MessageDialog;

use crate::discover;
use crate::export;
use crate::util;

const DEFAULT_COLLECTION_NAME: &str = "yomitan-dictionaries-extracted.json";

enum Msg {
    Log(String),
    DbDone {
        path: Option<PathBuf>,
        error: Option<String>,
    },
    JobDone {
        ok: bool,
        message: String,
    },
}

enum Status {
    Searching,
    Found,
    NotFound,
}

struct App {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    db_path: Option<PathBuf>,
    busy: bool,
    searching: bool,
    mode_zips: bool,
    output: String,
    log: String,
    status: Status,
    default_collection: String,
    default_zips: String,
    started: bool,
}

impl App {
    fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let output_home = discover::output_home();
        let default_collection = output_home
            .join(DEFAULT_COLLECTION_NAME)
            .display()
            .to_string();
        let default_zips = output_home.join("yomitan-zips").display().to_string();
        Self {
            tx,
            rx,
            db_path: None,
            busy: false,
            searching: false,
            mode_zips: true,
            output: default_zips.clone(),
            log: String::new(),
            status: Status::Searching,
            default_collection,
            default_zips,
            started: false,
        }
    }

    fn send_log(&self, text: &str) {
        let _ = self.tx.send(Msg::Log(text.to_string()));
    }

    fn start_search(&mut self, profile: Option<String>) {
        self.db_path = None;
        self.searching = true;
        self.status = Status::Searching;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let log_tx = tx.clone();
            let mut logger = |line: &str| {
                let _ = log_tx.send(Msg::Log(format!("{line}\n")));
            };
            match discover::find_database(profile.as_deref(), &mut logger) {
                Ok(path) => {
                    let _ = tx.send(Msg::DbDone {
                        path: Some(path),
                        error: None,
                    });
                }
                Err(error) => {
                    let _ = tx.send(Msg::DbDone {
                        path: None,
                        error: Some(error),
                    });
                }
            }
        });
    }

    fn choose_profile(&mut self) {
        if self.busy || self.searching {
            return;
        }
        let home = discover::output_home();
        let firefox = home.join(".mozilla").join("firefox");
        let initial = if firefox.is_dir() { firefox } else { home };
        if let Some(folder) = rfd::FileDialog::new()
            .set_title("Choose your Firefox or Zen profile folder")
            .set_directory(&initial)
            .pick_folder()
        {
            self.start_search(Some(folder.display().to_string()));
        }
    }

    fn browse(&mut self) {
        let current = util::expanduser(self.output.trim());
        let folder = current
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(discover::output_home);
        if self.mode_zips {
            if let Some(chosen) = rfd::FileDialog::new()
                .set_title("Choose output folder")
                .set_directory(&folder)
                .pick_folder()
            {
                self.output = chosen.display().to_string();
            }
        } else {
            let file_name = current
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| DEFAULT_COLLECTION_NAME.to_string());
            if let Some(chosen) = rfd::FileDialog::new()
                .set_title("Save collection file")
                .set_directory(&folder)
                .set_file_name(&file_name)
                .add_filter("JSON file", &["json"])
                .save_file()
            {
                self.output = chosen.display().to_string();
            }
        }
    }

    fn start_export(&mut self) {
        if self.busy || self.searching {
            return;
        }
        let Some(db_path) = self.db_path.clone() else {
            MessageDialog::new()
                .set_title("Yomitan not found")
                .set_description("Choose your Firefox or Zen profile folder first.")
                .set_level(rfd::MessageLevel::Warning)
                .show();
            return;
        };
        let raw_output = self.output.trim().to_string();
        if raw_output.is_empty() {
            MessageDialog::new()
                .set_title("No output")
                .set_description("Choose where to save the output.")
                .set_level(rfd::MessageLevel::Warning)
                .show();
            return;
        }
        let output = util::expanduser(&raw_output);
        let mode_zips = self.mode_zips;
        if mode_zips && output.exists() && !output.is_dir() {
            MessageDialog::new()
                .set_title("Bad output")
                .set_description(format!("This is not a folder:\n{}", output.display()))
                .set_level(rfd::MessageLevel::Error)
                .show();
            return;
        }
        if !mode_zips && output.is_dir() {
            MessageDialog::new()
                .set_title("Bad output")
                .set_description(format!(
                    "This is a folder, not a file:\n{}",
                    output.display()
                ))
                .set_level(rfd::MessageLevel::Error)
                .show();
            return;
        }
        self.busy = true;
        self.send_log("\nStarting export...\n");
        let tx = self.tx.clone();
        thread::spawn(move || {
            let log_tx = tx.clone();
            let mut logger = |line: &str| {
                let _ = log_tx.send(Msg::Log(format!("{line}\n")));
            };
            let result = if mode_zips {
                export::export_zips(&db_path, &output, &mut logger)
            } else {
                if let Some(parent) = output.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                export::export_collection(&db_path, &output, &mut logger)
            };
            match result {
                Ok(()) => {
                    let _ = tx.send(Msg::JobDone {
                        ok: true,
                        message: output.display().to_string(),
                    });
                }
                Err(err) => {
                    let _ = tx.send(Msg::JobDone {
                        ok: false,
                        message: err,
                    });
                }
            }
        });
    }

    fn handle_messages(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            match message {
                Msg::Log(text) => self.log.push_str(&text),
                Msg::DbDone { path, error } => {
                    self.searching = false;
                    if let Some(path) = path {
                        self.db_path = Some(path.clone());
                        self.status = Status::Found;
                        self.log
                            .push_str(&format!("Found Yomitan database: {}\n", path.display()));
                    } else {
                        self.status = Status::NotFound;
                        if let Some(error) = error {
                            self.log.push_str(error.trim_end());
                            self.log.push('\n');
                        }
                    }
                }
                Msg::JobDone { ok, message } => {
                    self.busy = false;
                    if ok {
                        self.log
                            .push_str(&format!("Finished. Saved to: {message}\n"));
                        MessageDialog::new()
                            .set_title("Export finished")
                            .set_description(format!("Dictionary export finished.\n\n{message}"))
                            .set_level(rfd::MessageLevel::Info)
                            .show();
                    } else {
                        self.log.push_str(&format!("Error: {message}\n"));
                        MessageDialog::new()
                            .set_title("Export failed")
                            .set_description(message)
                            .set_level(rfd::MessageLevel::Error)
                            .show();
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.started {
            self.started = true;
            self.start_search(None);
        }
        self.handle_messages();
        ui.ctx().request_repaint_after(Duration::from_millis(100));

        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(4.0);
            ui.label("Yomitan database:");
            match &self.status {
                Status::Searching => {
                    ui.label("Searching for Yomitan...");
                }
                Status::Found => {
                    let text = format!(
                        "Found: {}",
                        self.db_path
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default()
                    );
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(text).color(egui::Color32::from_rgb(60, 160, 60)),
                        )
                        .wrap(),
                    );
                }
                Status::NotFound => {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                "Not found automatically. Choose your Firefox or Zen profile folder, or click Search again.",
                            )
                            .color(egui::Color32::from_rgb(210, 140, 40)),
                        )
                        .wrap(),
                    );
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let can_search = !self.busy && !self.searching;
                if ui
                    .add_enabled(can_search, egui::Button::new("Search again"))
                    .clicked()
                {
                    self.start_search(None);
                }
                if ui
                    .add_enabled(
                        can_search,
                        egui::Button::new("Choose browser profile folder..."),
                    )
                    .clicked()
                {
                    self.choose_profile();
                }
            });

            ui.add_space(12.0);
            ui.label("What to write:");
            let mode_before = self.mode_zips;
            ui.radio_value(
                &mut self.mode_zips,
                true,
                "One ZIP per dictionary (restore one by one)",
            );
            ui.radio_value(&mut self.mode_zips, false, "One collection JSON file");
            if self.mode_zips != mode_before
                && (self.output == self.default_collection || self.output == self.default_zips)
            {
                self.output = if self.mode_zips {
                    self.default_zips.clone()
                } else {
                    self.default_collection.clone()
                };
            }

            ui.add_space(10.0);
            ui.label("Save to:");
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 90.0).max(120.0);
                ui.add_enabled(
                    !self.busy,
                    egui::TextEdit::singleline(&mut self.output).desired_width(width),
                );
                if ui
                    .add_enabled(!self.busy, egui::Button::new("Browse..."))
                    .clicked()
                {
                    self.browse();
                }
            });

            ui.add_space(12.0);
            let can_start = self.db_path.is_some() && !self.busy && !self.searching;
            if ui
                .add_enabled(
                    can_start,
                    egui::Button::new("Start export").min_size(egui::vec2(ui.available_width(), 28.0)),
                )
                .clicked()
            {
                self.start_export();
            }
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(
                    "You can keep Firefox or Zen open. The tool uses little memory.",
                )
                .weak(),
            );
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&self.log).monospace())
                            .wrap(),
                    );
                });
        });
    }
}

/// Open the window. Returns an error when no window can be opened.
pub fn run_gui() -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([680.0, 540.0])
            .with_min_inner_size([560.0, 440.0])
            .with_title("Yomitan Dictionary Extractor"),
        ..Default::default()
    };
    eframe::run_native(
        "Yomitan Dictionary Extractor",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
    .map_err(|err| err.to_string())
}
